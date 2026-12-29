// SPDX-License-Identifier: LicenseRef-Blockscout

//! `WipeBridge`: the challenge, and the job that deletes what the indexing of
//! one bridge has stored and starts its indexer from scratch.
//!
//! The job runs under the operation lock of the bridge. It deletes only after a
//! fence of every session of the bridge, and the delete and its audit row
//! commit in one transaction.

use super::{InterchainAdminServiceImpl, audit::AuditedTx, error::AdminError, validate_reason};
use crate::{
    auth::{Actor, WriteApiAuth},
    proto::{
        BridgeWipeStatus, WipeBridgeChain, WipeBridgeImpact, WipeBridgeRequest, WipeBridgeResponse,
        WipeBridgeTableRows,
    },
    services::utils::db_datetime_to_string,
    supervisor::{BridgeGuard, BridgeSupervisor, InstanceDb, WipePhase, WipeRecord},
};
use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use interchain_indexer_entity::sea_orm_active_enums::BridgeType;
use interchain_indexer_logic::{
    InterchainDatabase, StopMode, redact_urls,
    write_api::{self, WIPE_BRIDGE_METHOD},
};
use sea_orm::ConnectionTrait;
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};

const TOKEN_TTL: Duration = Duration::from_secs(10 * 60);
const TOKEN_VERSION: &str = "v1";
/// It must not send an operator whose first apply went through into a second one.
const STALE_TOKEN: &str = "confirmation token is expired or already used; do a dry run and read `last_wipe` before you apply again";
/// Between two attempts to learn the outcome of a `COMMIT`.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct WipeOptions {
    /// How long one delete waits for a row lock before the wipe fails.
    pub(super) lock_timeout: Duration,
    /// The answer to a successful `COMMIT` is replaced with an error.
    #[cfg(test)]
    pub(super) lose_commit_answer: bool,
    /// Holds back the next apply before it takes the lock: it reports that it
    /// got there, then waits for the release.
    #[cfg(test)]
    pub(super) before_lock: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl Default for WipeOptions {
    fn default() -> Self {
        Self {
            lock_timeout: Duration::from_secs(30),
            #[cfg(test)]
            lose_commit_answer: false,
            #[cfg(test)]
            before_lock: Default::default(),
        }
    }
}

/// What a confirmation token proves about one dry run.
struct Challenge {
    bridge_id: i32,
    expires_at: i64,
    /// A committed wipe changes it, which ends every earlier token.
    last_wipe_audit_id: i64,
}

impl Challenge {
    fn message(&self, actor: &Actor) -> String {
        format!(
            "{WIPE_BRIDGE_METHOD}\n{}\n{}\n{}\n{}",
            self.bridge_id,
            self.expires_at,
            actor.name(),
            self.last_wipe_audit_id
        )
    }

    fn token(&self, auth: &WriteApiAuth, actor: &Actor) -> Option<String> {
        let tag = auth.sign_challenge(actor, self.message(actor).as_bytes())?;
        Some(format!(
            "{TOKEN_VERSION}.{}.{}",
            self.expires_at,
            hex::encode(tag)
        ))
    }
}

/// `v1.{expires_unix}.{hex tag}`, split.
fn parse_token(token: &str) -> Option<(i64, Vec<u8>)> {
    let mut parts = token.split('.');
    let (version, expires_at, tag) = (parts.next()?, parts.next()?, parts.next()?);
    if version != TOKEN_VERSION || parts.next().is_some() {
        return None;
    }
    let tag = hex::decode(tag).ok().filter(|tag| tag.len() == 32)?;
    Some((expires_at.parse().ok()?, tag))
}

impl InterchainAdminServiceImpl {
    pub(super) async fn apply_wipe(
        &self,
        actor: Arc<Actor>,
        request: WipeBridgeRequest,
    ) -> Result<WipeBridgeResponse, AdminError> {
        let reason = validate_reason(&request.reason)?;
        let bridge_id = request.bridge_id;
        let Some(bridge) = self.supervisor.bridge(bridge_id) else {
            Err(AdminError::InvalidArgument(format!(
                "bridge {bridge_id} is not a configured, enabled bridge with an indexer"
            )))?
        };
        if request.dry_run == Some(true) {
            return self.wipe_dry_run(&actor, bridge_id).await;
        }

        if request.confirm_bridge_name.as_deref() != Some(bridge.bridge_name.as_str()) {
            Err(AdminError::InvalidArgument(
                "confirm_bridge_name must equal the configured name of the bridge".to_string(),
            ))?;
        }
        let (expires_at, tag) = request
            .confirmation_token
            .as_deref()
            .and_then(parse_token)
            .ok_or_else(|| {
                AdminError::InvalidArgument(
                    "confirmation_token from a dry run is required".to_string(),
                )
            })?;

        #[cfg(test)]
        {
            let held = self.wipe.before_lock.lock().expect("hook lock").take();
            if let Some((entered, release)) = held {
                let _ = entered.send(());
                let _ = release.await;
            }
        }

        let operation_id = format!("wipe-b{bridge_id}-{}", Utc::now().timestamp_millis());
        let job = WipeJob {
            supervisor: self.supervisor.clone(),
            db: self.db.clone(),
            actor,
            reason,
            bridge_id,
            bridge_name: bridge.bridge_name,
            operation_id: operation_id.clone(),
            lock_timeout: self.wipe.lock_timeout,
            #[cfg(test)]
            lose_commit_answer: self.wipe.lose_commit_answer,
        };
        let auth = self.auth.clone();
        let (accept, accepted) = oneshot::channel();
        let bridge_ids = BTreeSet::from([bridge_id]);
        // The task goes on when the request is dropped.
        let operation = self
            .supervisor
            .exclusive(&bridge_ids, move |guards| async move {
                let guard = &guards[0];
                // Under the lock: checked before it, a delayed second request
                // could pass, wait for the first wipe and wipe the bridge
                // again.
                let verdict = verify_challenge(&job, &auth, expires_at, &tag).await;
                let passed = verdict.is_ok();
                if passed {
                    guard.begin_wipe(job.operation_id.clone(), job.actor.name().to_string());
                }
                let _ = accept.send(verdict);
                if passed {
                    job.run(guard).await;
                }
            })?;
        let verdict = accepted.await.context("the wipe task failed")?;
        if verdict.is_err() {
            // The refusal must not overtake the release of the bridge: the next
            // request would find it busy.
            let _ = operation.await;
        }
        verdict?;

        Ok(WipeBridgeResponse {
            impact: None,
            confirmation_token: None,
            token_expires_at: None,
            operation_id: Some(operation_id),
            last_wipe: None,
        })
    }

    /// Takes no lock and writes nothing.
    async fn wipe_dry_run(
        &self,
        actor: &Actor,
        bridge_id: i32,
    ) -> Result<WipeBridgeResponse, AdminError> {
        let bridge = self
            .supervisor
            .bridge(bridge_id)
            .context("the bridge has no slot")?;
        // Before the counts: a wipe that commits meanwhile voids the token.
        let last_wipe_audit_id = write_api::last_wipe_audit_id(self.db.db.as_ref(), bridge_id)
            .await
            .context("failed to read the last wipe")?;
        let impact = write_api::bridge_wipe_impact(&self.db.db, bridge_id)
            .await
            .with_context(|| format!("failed to count the rows of bridge {bridge_id}"))?;
        let challenge = Challenge {
            bridge_id,
            expires_at: Utc::now().timestamp() + TOKEN_TTL.as_secs() as i64,
            last_wipe_audit_id,
        };
        let token = challenge
            .token(&self.auth, actor)
            .context("no key to sign the challenge with")?;
        let expires_at = DateTime::from_timestamp(challenge.expires_at, 0)
            .context("the expiry is out of range")?;

        let checkpoints: HashMap<i64, _> = impact
            .checkpoints
            .iter()
            .map(|checkpoint| (checkpoint.chain_id, checkpoint))
            .collect();
        let mut chains: Vec<WipeBridgeChain> = self
            .targets
            .iter()
            .filter(|target| target.bridge_id == bridge_id)
            .map(|target| {
                let checkpoint = checkpoints.get(&target.chain_id);
                WipeBridgeChain {
                    chain_id: target.chain_id,
                    realtime_cursor: checkpoint.map(|c| c.validated_realtime_cursor()),
                    catchup_max_cursor: checkpoint.map(|c| c.validated_catchup_cursor()),
                    start_block: target.start_block,
                }
            })
            .collect();
        chains.sort_by_key(|chain| chain.chain_id);

        // Its data goes too, and nothing indexes it again.
        let mut warnings: Vec<_> = impact
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.chain_id)
            .filter(|chain_id| chains.iter().all(|chain| chain.chain_id != *chain_id))
            .map(|chain_id| {
                format!(
                    "chain {chain_id} was indexed but is no longer configured for this bridge: \
                     its data will be deleted and not indexed again"
                )
            })
            .collect();
        if bridge.bridge_type == BridgeType::OpInterop {
            warnings.push(
                "OP interop provisional and retracted observations cannot be read again"
                    .to_string(),
            );
        }
        warnings.push("asset merges caused by this bridge are not undone".to_string());
        warnings
            .push("per-chain unique user counts are refreshed shortly after the wipe".to_string());
        if bridge.operator_stopped {
            warnings
                .push("the bridge is stopped by an operator and will not be started".to_string());
        }

        let rows: u64 = impact.rows.iter().map(|(_, rows)| rows).sum();
        tracing::info!(
            method = WIPE_BRIDGE_METHOD,
            actor = %actor,
            dry_run = true,
            bridge_id,
            rows,
            "write api dry run evaluated"
        );
        Ok(WipeBridgeResponse {
            impact: Some(WipeBridgeImpact {
                bridge_id,
                bridge_name: bridge.bridge_name,
                indexer: bridge.name,
                state: bridge.phase.to_string(),
                will_start: !bridge.operator_stopped,
                rows: impact
                    .rows
                    .into_iter()
                    .map(|(table, rows)| WipeBridgeTableRows {
                        table: table.to_string(),
                        rows,
                    })
                    .collect(),
                chains,
                open_failed_blocks: impact.open_failed_blocks,
                warnings,
            }),
            confirmation_token: Some(token),
            token_expires_at: Some(db_datetime_to_string(expires_at.naive_utc())),
            operation_id: None,
            last_wipe: bridge.last_wipe.map(wipe_status),
        })
    }
}

fn wipe_status(wipe: WipeRecord) -> BridgeWipeStatus {
    BridgeWipeStatus {
        operation_id: wipe.operation_id,
        phase: wipe.phase.to_string(),
        actor: wipe.actor,
        started_at: db_datetime_to_string(wipe.started_at.naive_utc()),
        finished_at: wipe
            .finished_at
            .map(|at| db_datetime_to_string(at.naive_utc())),
        audit_id: wipe.audit_id,
        error: wipe.error,
    }
}

/// Call it under the lock of the bridge.
async fn verify_challenge(
    job: &WipeJob,
    auth: &WriteApiAuth,
    expires_at: i64,
    tag: &[u8],
) -> Result<(), AdminError> {
    let last_wipe_audit_id = write_api::last_wipe_audit_id(job.db.db.as_ref(), job.bridge_id)
        .await
        .context("failed to read the last wipe")?;
    let challenge = Challenge {
        bridge_id: job.bridge_id,
        expires_at,
        last_wipe_audit_id,
    };
    let message = challenge.message(&job.actor);
    let valid = expires_at > Utc::now().timestamp()
        && auth.verify_challenge(&job.actor, message.as_bytes(), tag);
    match valid {
        true => Ok(()),
        false => Err(AdminError::FailedPrecondition(STALE_TOKEN.to_string())),
    }
}

struct WipeJob {
    supervisor: Arc<BridgeSupervisor>,
    /// The main pool: it reads, the delete has a session of its own.
    db: Arc<InterchainDatabase>,
    actor: Arc<Actor>,
    reason: String,
    bridge_id: i32,
    bridge_name: String,
    operation_id: String,
    lock_timeout: Duration,
    #[cfg(test)]
    lose_commit_answer: bool,
}

/// A committed delete.
struct Deleted {
    audit_id: i64,
    rows: serde_json::Value,
}

/// Marks the record of a job that ended without finishing it.
struct Unfinished<'a>(&'a BridgeGuard);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if self.0.wipe_unfinished() {
            self.0.update_wipe(|wipe| {
                wipe.phase = WipePhase::Failed;
                wipe.error = Some("the wipe task ended unexpectedly".to_string());
            });
        }
    }
}

impl WipeJob {
    async fn run(&self, guard: &BridgeGuard) {
        let _unfinished = Unfinished(guard);

        let deleted = match self.clear_sessions(guard).await {
            Ok(()) => {
                guard.update_wipe(|wipe| wipe.phase = WipePhase::Deleting);
                self.delete(guard).await
            }
            Err(err) => {
                let summary = format!("nothing was deleted: {err}");
                Err(err.context(summary))
            }
        };

        let audit_id = deleted.as_ref().ok().map(|deleted| deleted.audit_id);
        guard.update_wipe(|wipe| {
            wipe.phase = WipePhase::Starting;
            wipe.audit_id = audit_id;
        });
        if deleted.is_ok() {
            self.supervisor.wake_stats_recalculation();
        }
        // Also after a failure: the data is intact then, and the bridge
        // resumes. `start` completes an unfinished fence first.
        let started = match guard.operator_stopped() || self.supervisor.closing().is_cancelled() {
            true => Ok(()),
            false => self.supervisor.start(guard).await,
        };

        let outcome = match (deleted, started) {
            (Ok(deleted), Ok(())) => Ok(deleted),
            (Ok(_), Err(err)) => {
                Err(err.context("the data was deleted, but the indexer did not start"))
            }
            (Err(err), Ok(())) => Err(err),
            (Err(err), Err(start)) => {
                let summary = format!("{err}; and the indexer did not start");
                Err(anyhow!("{err:#}; {start:#}").context(summary))
            }
        };
        match outcome {
            Ok(deleted) => {
                guard.update_wipe(|wipe| wipe.phase = WipePhase::Done);
                tracing::info!(
                    method = WIPE_BRIDGE_METHOD,
                    actor = %self.actor,
                    audit_id = deleted.audit_id,
                    bridge_id = self.bridge_id,
                    operation_id = %self.operation_id,
                    rows = %deleted.rows,
                    "write api change applied"
                );
            }
            Err(err) => {
                // The dry run shows the summary; the causes from the database go
                // into the log only.
                let summary = err.to_string();
                let err = redact_urls(&format!("{err:#}"));
                tracing::error!(
                    method = WIPE_BRIDGE_METHOD,
                    actor = %self.actor,
                    audit_id = ?audit_id,
                    bridge_id = self.bridge_id,
                    operation_id = %self.operation_id,
                    err = %err,
                    "write api request failed"
                );
                guard.update_wipe(|wipe| {
                    wipe.phase = WipePhase::Failed;
                    wipe.error = Some(summary);
                });
            }
        }
    }

    /// Stops the indexer by force, with no drain since its data goes away, and
    /// ends every session of the bridge, those left by an earlier process
    /// included.
    async fn clear_sessions(&self, guard: &BridgeGuard) -> anyhow::Result<()> {
        let settings = self.supervisor.lifecycle_settings();
        let deadline = Instant::now() + settings.fence_timeout();
        self.supervisor
            .stop(guard, StopMode::Forced, deadline, false)
            .await?;
        self.supervisor.fence_bridge(guard).await
    }

    /// Deletes the bridge's rows and writes the audit row in one transaction.
    async fn delete(&self, guard: &BridgeGuard) -> anyhow::Result<Deleted> {
        // Not the main pool: the session must be one that can be ended.
        let session = self
            .supervisor
            .bridge_session(guard)
            .await
            .context("failed to open a session for the delete")?;
        let db = session.database();
        let prepare = async {
            let request = json!({
                "bridge_id": self.bridge_id,
                "bridge_name": self.bridge_name,
                "operation_id": self.operation_id,
            });
            let audited = AuditedTx::begin(
                &db,
                &self.actor,
                WIPE_BRIDGE_METHOD,
                self.reason.clone(),
                request,
            )
            .await
            .context("failed to begin the wipe transaction")?;
            audited
                .tx()
                .execute_unprepared(&format!(
                    "SET LOCAL lock_timeout = '{}ms'",
                    self.lock_timeout.as_millis()
                ))
                .await
                .context("failed to set the lock timeout")?;
            let checkpoints = write_api::bridge_checkpoints(audited.tx(), self.bridge_id)
                .await
                .context("failed to read the checkpoints")?;
            let rows = write_api::delete_bridge_rows(audited.tx(), self.bridge_id)
                .await
                .context("failed to delete the rows of the bridge")?;
            let rows: serde_json::Map<_, _> = rows
                .into_iter()
                .map(|(table, rows)| (table.to_string(), rows.into()))
                .collect();
            let checkpoints: Vec<_> = checkpoints
                .into_iter()
                .map(|checkpoint| {
                    json!({
                        "chain_id": checkpoint.chain_id,
                        "catchup_min_cursor": checkpoint.catchup_min_cursor,
                        "catchup_max_cursor": checkpoint.catchup_max_cursor,
                        "finality_cursor": checkpoint.finality_cursor,
                        "realtime_cursor": checkpoint.realtime_cursor,
                    })
                })
                .collect();
            anyhow::Ok((audited, serde_json::Value::from(rows), checkpoints))
        };
        let prepared = tokio::select! {
            biased;
            () = self.supervisor.closing().cancelled() => {
                Err(anyhow!("interrupted by shutdown; nothing was deleted"))
            }
            prepared = prepare => prepared,
        };

        let (audited, rows, checkpoints) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                // The transaction is dropped. A `DELETE` it left running would
                // hold its row locks for minutes.
                self.end_session(&session).await;
                return Err(err);
            }
        };
        // Raced with nothing: once sent, a `COMMIT` cannot be taken back.
        let committed = audited
            .commit(json!({"rows": rows, "checkpoints_before": checkpoints}))
            .await;
        #[cfg(test)]
        let committed = match self.lose_commit_answer {
            true => committed.and(Err(sea_orm::DbErr::Custom("answer lost".to_string()))),
            false => committed,
        };
        let audit_id = match committed {
            Ok(audit_id) => audit_id,
            Err(err) => self.resolve_commit(&session, err).await?,
        };
        Ok(Deleted { audit_id, rows })
    }

    /// Learns whether a `COMMIT` that returned an error took effect. Until it
    /// is known the lock stays held, so that no indexer starts on data that may
    /// still go away. Gives up only at shutdown.
    async fn resolve_commit(
        &self,
        session: &InstanceDb,
        commit: sea_orm::DbErr,
    ) -> anyhow::Result<i64> {
        tracing::warn!(
            bridge_id = self.bridge_id,
            operation_id = %self.operation_id,
            err = ?commit,
            "the commit of a wipe failed; looking for its audit row"
        );
        loop {
            // After the fence the commit cannot take effect any more.
            let fenced = self.supervisor.fence_session(session).await;
            let found = write_api::wipe_audit_id(self.db.db.as_ref(), &self.operation_id).await;
            match (found, fenced) {
                (Ok(Some(audit_id)), _) => return Ok(audit_id),
                (Ok(None), Ok(())) => {
                    return Err(anyhow::Error::new(commit)
                        .context("the commit failed; nothing was deleted"));
                }
                (found, fenced) => tracing::warn!(
                    bridge_id = self.bridge_id,
                    operation_id = %self.operation_id,
                    found = ?found,
                    fenced = ?fenced,
                    "the outcome of the commit is still unknown"
                ),
            }
            if self.supervisor.closing().is_cancelled() {
                return Err(anyhow::Error::new(commit)
                    .context("the outcome of the commit is unknown; check the audit log"));
            }
            tokio::select! {
                () = self.supervisor.closing().cancelled() => {}
                () = tokio::time::sleep(RESOLVE_INTERVAL) => {}
            }
        }
    }

    async fn end_session(&self, session: &InstanceDb) {
        if let Err(err) = self.supervisor.fence_session(session).await {
            tracing::error!(
                bridge_id = self.bridge_id,
                operation_id = %self.operation_id,
                err = %format!("{err:#}"),
                "failed to end the database session of an abandoned wipe"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::test_support::{auth_with_keys, request_with_key, sha256_hex},
        indexers::IndexingTarget,
        proto::{
            GetFullStatusRequest, IndexerStatus, StartBridgeIndexerRequest,
            interchain_admin_service_server::InterchainAdminService,
            status_service_server::StatusService,
        },
        services::StatusServiceImpl,
        supervisor::{
            BridgePhase,
            tests::{Fake, FakeStart, Harness, Work, count, eventually, harness, harness_with},
        },
    };
    use blockscout_service_launcher::database::{DatabaseConnectSettings, DatabaseSettings};
    use futures::FutureExt;
    use interchain_indexer_logic::{TokenInfoService, TokenInfoServiceSettings};
    use pretty_assertions::assert_eq;
    use sea_orm::{DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
    use std::{collections::BTreeMap, sync::Mutex};
    use tokio::sync::Notify;
    use tonic::{Code, metadata::AsciiMetadataValue};

    const KEY: &str = "test-key";
    const OTHER_KEY: &str = "other-key";
    const START_BLOCK: u64 = 50;

    /// `(bridge, checkpoints it saw)` for every instance that started.
    type Starts = Arc<Mutex<Vec<(i32, i64)>>>;

    /// Records its start; fails once `die` is notified.
    fn recording(bridge_id: i32, starts: Starts, die: Arc<Notify>) -> Work {
        Arc::new(move |stop, db| {
            let (starts, die) = (starts.clone(), die.clone());
            async move {
                let checkpoints = write_api::bridge_checkpoints(db.db.as_ref(), bridge_id).await?;
                starts
                    .lock()
                    .unwrap()
                    .push((bridge_id, checkpoints.len() as i64));
                tokio::select! {
                    () = stop.cancelled() => Ok(()),
                    () = die.notified() => Err(anyhow!("boom")),
                }
            }
            .boxed()
        })
    }

    struct Fixture {
        harness: Harness,
        service: Arc<InterchainAdminServiceImpl>,
        starts: Starts,
        /// Ends the indexer of bridge 1 with an error.
        die: Arc<Notify>,
    }

    fn auth() -> WriteApiAuth {
        auth_with_keys(&[("tester", KEY), ("other", OTHER_KEY)])
    }

    fn service_over(harness: &Harness, auth: WriteApiAuth) -> InterchainAdminServiceImpl {
        let db = Arc::new(InterchainDatabase::new(harness.db.client()));
        let token_info = Arc::new(TokenInfoService::new(
            db.clone(),
            Default::default(),
            TokenInfoServiceSettings::default(),
        ));
        let targets = [1, 2]
            .map(|bridge_id| IndexingTarget {
                bridge_id,
                chain_id: 1,
                start_block: START_BLOCK,
            })
            .to_vec();
        InterchainAdminServiceImpl::new(
            Arc::new(auth),
            db,
            token_info,
            Arc::new(targets),
            Arc::new(BTreeMap::new()),
            harness.supervisor.clone(),
        )
    }

    fn over(harness: Harness, starts: Starts, configure: impl FnOnce(&mut WipeOptions)) -> Fixture {
        let mut service = service_over(&harness, auth());
        configure(&mut service.wipe);
        Fixture {
            service: Arc::new(service),
            harness,
            starts,
            die: Default::default(),
        }
    }

    /// Two running bridges, both with rows in every table.
    async fn fixture_with(name: &str, configure: impl FnOnce(&mut WipeOptions)) -> Fixture {
        let starts = Starts::default();
        let die = Arc::new(Notify::new());
        let works = vec![
            (1, recording(1, starts.clone(), die.clone())),
            (2, recording(2, starts.clone(), Default::default())),
        ];
        let harness = harness(name, works).await;
        eventually("both indexers", async || starts.lock().unwrap().len() == 2).await;
        seed(&harness).await;
        Fixture {
            die,
            ..over(harness, starts, configure)
        }
    }

    async fn fixture(name: &str) -> Fixture {
        fixture_with(name, |_| {}).await
    }

    async fn execute(db: &DatabaseConnection, sql: &str) {
        db.execute_unprepared(sql).await.unwrap();
    }

    /// Both bridges share the chains, the token and the stats asset.
    async fn seed(harness: &Harness) {
        let db = harness.db.client();
        execute(
            &db,
            r#"
            INSERT INTO chains (id, name) VALUES (1, 'a'), (100, 'b');
            INSERT INTO bridges (id, name) VALUES (1, 'bridge-1'), (2, 'bridge-2');
            INSERT INTO tokens (chain_id, address) VALUES (1, '\x33');
            INSERT INTO avalanche_icm_blockchain_ids (blockchain_id, chain_id) VALUES ('\x01', 1);
            INSERT INTO stats_assets (id, name) VALUES (1, 'shared');
            INSERT INTO stats_asset_tokens (stats_asset_id, chain_id, token_address)
                VALUES (1, 1, '\x33');
            INSERT INTO stats_chains (chain_id, unique_message_users_count) VALUES (1, 2);
            INSERT INTO write_api_audit_log (actor, method, reason, request, result)
                VALUES ('x', 'RescanBlockRanges', 'r', '{"ranges": []}', '{}');
            "#,
        )
        .await;
        for bridge_id in [1, 2] {
            execute(
                &db,
                &format!(
                    r#"
            INSERT INTO bridge_contracts (bridge_id, chain_id, address)
                VALUES ({bridge_id}, 1, '\x44');
            INSERT INTO crosschain_messages (id, bridge_id, src_chain_id, dst_chain_id)
                VALUES (10, {bridge_id}, 1, 100), (11, {bridge_id}, 1, 100);
            INSERT INTO crosschain_transfers (message_id, bridge_id, token_src_chain_id,
                    token_dst_chain_id, src_stats_asset_id, dst_stats_asset_id)
                VALUES (10, {bridge_id}, 1, 100, 1, 1);
            INSERT INTO amb_messages_confirmations (message_id, bridge_id, validator_address,
                    tx_hash, block_number, block_timestamp)
                VALUES (10, {bridge_id}, '\x01', '\x02', 5, now());
            INSERT INTO amb_message_anomalies (bridge_id, buffer_key, native_id, event_kind,
                    chain_id, tx_hash, block_number, block_timestamp)
                VALUES ({bridge_id}, 10, '\x01', 'source_request', 1, '\x02', 5, now());
            INSERT INTO op_interop_events (bridge_id, chain_id, block_hash, log_index,
                    block_number, block_timestamp, tx_hash, event_kind, event_data)
                VALUES ({bridge_id}, 1, '\x01', 0, 5, now(), '\x02', 'sent_message', '{{}}');
            INSERT INTO pending_messages (message_id, bridge_id, payload)
                VALUES (12, {bridge_id}, '{{}}');
            INSERT INTO indexer_failures (bridge_id, chain_id, from_block, to_block)
                VALUES ({bridge_id}, 1, 60, 69);
            INSERT INTO indexer_checkpoints (bridge_id, chain_id, catchup_min_cursor,
                    catchup_max_cursor, finality_cursor, realtime_cursor)
                VALUES ({bridge_id}, 1, 50, 200, 0, 300);
            INSERT INTO stats_messages (bridge_id, src_chain_id, dst_chain_id, messages_count)
                VALUES ({bridge_id}, 1, 100, 2);
            INSERT INTO stats_messages_days (date, bridge_id, src_chain_id, dst_chain_id,
                    messages_count)
                VALUES ('2026-01-01', {bridge_id}, 1, 100, 2);
            INSERT INTO stats_asset_edges (bridge_id, src_stats_asset_id, dst_stats_asset_id,
                    src_chain_id, dst_chain_id, transfers_count, cumulative_amount, amount_side)
                VALUES ({bridge_id}, 1, 1, 1, 100, 1, 5, 'source');
            INSERT INTO stats_chains_by_bridge (bridge_id, chain_id) VALUES ({bridge_id}, 1);
            "#
                ),
            )
            .await;
        }
    }

    /// The rows of `table` that match `condition`, as text.
    async fn rows(db: &DatabaseConnection, table: &str, condition: &str) -> String {
        db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT COALESCE(string_agg(to_jsonb(t)::text, E'\\n' \
                 ORDER BY to_jsonb(t)::text), '') AS rows FROM {table} t WHERE {condition}"
            ),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "rows")
        .unwrap()
    }

    /// Everything a wipe of bridge 1 must leave alone.
    async fn kept(db: &DatabaseConnection) -> Vec<(String, String)> {
        let mut kept = Vec::new();
        for table in write_api::BRIDGE_DELETE_SET {
            kept.push((table.to_string(), rows(db, table, "bridge_id = 2").await));
        }
        for table in [
            "bridge_contracts",
            "bridges",
            "chains",
            "tokens",
            "avalanche_icm_blockchain_ids",
            "stats_assets",
            "stats_asset_tokens",
            "stats_chains",
        ] {
            kept.push((table.to_string(), rows(db, table, "true").await));
        }
        assert!(kept.iter().all(|(_, rows)| !rows.is_empty()), "{kept:?}");
        kept
    }

    /// The rows of bridge 1, per table of the delete set.
    async fn of_bridge_1(db: &DatabaseConnection) -> Vec<String> {
        let mut all = Vec::new();
        for table in write_api::BRIDGE_DELETE_SET {
            all.push(rows(db, table, "bridge_id = 1").await);
        }
        all
    }

    fn seeded_rows(table: &str) -> u64 {
        match table {
            "crosschain_messages" => 2,
            _ => 1,
        }
    }

    fn dry(bridge_id: i32) -> WipeBridgeRequest {
        WipeBridgeRequest {
            bridge_id,
            reason: "TICKET-7".to_string(),
            dry_run: Some(true),
            confirmation_token: None,
            confirm_bridge_name: None,
        }
    }

    fn confirmed(bridge_id: i32, token: &str) -> WipeBridgeRequest {
        WipeBridgeRequest {
            dry_run: None,
            confirmation_token: Some(token.to_string()),
            confirm_bridge_name: Some(format!("bridge-{bridge_id}")),
            ..dry(bridge_id)
        }
    }

    impl Fixture {
        fn db(&self) -> Arc<DatabaseConnection> {
            self.harness.db.client()
        }

        async fn call(
            &self,
            request: WipeBridgeRequest,
        ) -> Result<WipeBridgeResponse, tonic::Status> {
            self.service
                .wipe_bridge(request_with_key(request, KEY))
                .await
                .map(tonic::Response::into_inner)
        }

        async fn token(&self, bridge_id: i32) -> String {
            let response = self.call(dry(bridge_id)).await.unwrap();
            response.confirmation_token.expect("a token")
        }

        fn record(&self) -> Option<WipeRecord> {
            self.harness.supervisor.bridge(1).unwrap().last_wipe
        }

        fn phase(&self) -> BridgePhase {
            self.harness.phase(1)
        }

        /// Waits for the wipe to end; a closing service gives no lock to
        /// wait for.
        async fn finished_while_closing(&self, operation_id: &str) -> WipeRecord {
            eventually("the wipe", async || {
                self.record().is_some_and(|record| {
                    record.operation_id == operation_id && record.finished_at.is_some()
                })
            })
            .await;
            self.record().unwrap()
        }

        /// Waits for the wipe of bridge 1 to end and release the bridge.
        async fn finished(&self, operation_id: &str) -> WipeRecord {
            eventually("the wipe", async || {
                let ended = self.record().is_some_and(|record| {
                    record.operation_id == operation_id && record.finished_at.is_some()
                });
                let supervisor = &self.harness.supervisor;
                // Awaited: until it ends, the probe holds the lock itself.
                match supervisor.exclusive(&BTreeSet::from([1]), |_| async {}) {
                    Ok(probe) => probe.await.is_ok() && ended,
                    Err(_) => false,
                }
            })
            .await;
            self.record().unwrap()
        }

        /// Applies a confirmed wipe of bridge 1 and waits for its end.
        async fn wipe_with(&self, token: &str) -> WipeRecord {
            let response = self.call(confirmed(1, token)).await.unwrap();
            let operation_id = response.operation_id.expect("an operation id");
            self.finished(&operation_id).await
        }

        async fn wipe(&self) -> WipeRecord {
            let token = self.token(1).await;
            self.wipe_with(&token).await
        }

        async fn wipe_audit_rows(&self) -> u64 {
            count(
                &self.harness.db,
                "SELECT count(*) AS n FROM write_api_audit_log WHERE method = 'WipeBridge'",
            )
            .await as u64
        }

        /// How many instances of bridge 1 started, and how many checkpoints
        /// the last of them saw.
        fn starts_of_bridge_1(&self) -> (usize, i64) {
            let starts = self.starts.lock().unwrap();
            let of_bridge: Vec<i64> = starts
                .iter()
                .filter(|(bridge_id, _)| *bridge_id == 1)
                .map(|(_, checkpoints)| *checkpoints)
                .collect();
            (of_bridge.len(), *of_bridge.last().unwrap())
        }

        /// Stops bridge 1 by force, as an operator or not.
        async fn stop(&self, by_operator: bool) {
            let supervisor = self.harness.supervisor.clone();
            self.harness
                .supervisor
                .exclusive(&BTreeSet::from([1]), move |guards| async move {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    supervisor
                        .stop(&guards[0], StopMode::Forced, deadline, by_operator)
                        .await
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
        }

        /// Locks one message of bridge 1, so that its delete waits.
        async fn lock_a_message(&self) -> sea_orm::DatabaseTransaction {
            let lock = self.db().begin().await.unwrap();
            lock.execute_unprepared(
                "SELECT 1 FROM crosschain_messages WHERE bridge_id = 1 AND id = 11 FOR UPDATE",
            )
            .await
            .unwrap();
            lock
        }

        async fn status(&self) -> IndexerStatus {
            StatusServiceImpl::new(
                self.harness.supervisor.clone(),
                Arc::new(InterchainDatabase::new(self.db())),
                Arc::new(vec![]),
            )
            .get_full_status(tonic::Request::new(GetFullStatusRequest {}))
            .await
            .unwrap()
            .into_inner()
            .indexers
            .remove(0)
        }
    }

    /// Sessions of bridge 1 other than those of its live instance.
    async fn stray_sessions(fx: &Fixture) -> i64 {
        let live = fx.harness.pool_name(1).unwrap_or_default();
        count(
            &fx.harness.db,
            &format!(
                "SELECT count(*) AS n FROM pg_stat_activity \
                 WHERE datname = current_database() \
                 AND starts_with(application_name, 'iidx:b1:') AND application_name <> '{live}'"
            ),
        )
        .await
    }

    async fn waiting_on_a_lock(harness: &Harness, sessions: i64) {
        eventually("sessions waiting on a lock", async || {
            count(
                &harness.db,
                "SELECT count(*) AS n FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .await
                == sessions
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_db_deletes_only_the_rows_of_its_bridge() {
        let fx = fixture("admin_handler_wipe_rows").await;
        let kept_before = kept(&fx.db()).await;
        let wakeup = fx.harness.supervisor.stats_wakeup();

        let token = fx.token(1).await;
        let response = fx.call(confirmed(1, &token)).await.unwrap();
        let operation_id = response.operation_id.clone().unwrap();
        assert!(operation_id.starts_with("wipe-b1-"), "{operation_id}");
        assert_eq!(
            response,
            WipeBridgeResponse {
                impact: None,
                confirmation_token: None,
                token_expires_at: None,
                operation_id: Some(operation_id.clone()),
                last_wipe: None,
            }
        );
        let record = fx.finished(&operation_id).await;

        assert_eq!(record.phase, WipePhase::Done, "{record:?}");
        assert_eq!(record.error, None);
        assert_eq!(record.actor, "tester");
        assert_eq!(of_bridge_1(&fx.db()).await, vec![String::new(); 12]);
        assert_eq!(kept(&fx.db()).await, kept_before);
        tokio::time::timeout(Duration::from_secs(1), wakeup.notified())
            .await
            .expect("the stats worker was woken");

        assert_eq!(fx.wipe_audit_rows().await, 1);
        let audit = rows(&fx.db(), "write_api_audit_log", "method = 'WipeBridge'").await;
        let audit: serde_json::Value = serde_json::from_str(&audit).unwrap();
        assert_eq!(audit["id"], json!(record.audit_id.unwrap()));
        assert_eq!(audit["actor"], "tester");
        assert_eq!(audit["reason"], "TICKET-7");
        assert_eq!(
            audit["request"],
            json!({"bridge_id": 1, "bridge_name": "bridge-1", "operation_id": operation_id})
        );
        let deleted: serde_json::Map<_, _> = write_api::BRIDGE_DELETE_SET
            .iter()
            .map(|table| (table.to_string(), json!(seeded_rows(table))))
            .collect();
        assert_eq!(audit["result"]["rows"], json!(deleted));
        assert_eq!(
            audit["result"]["checkpoints_before"],
            json!([{
                "chain_id": 1,
                "catchup_min_cursor": 50,
                "catchup_max_cursor": 200,
                "finality_cursor": 0,
                "realtime_cursor": 300,
            }])
        );

        let status = fx.status().await;
        assert_eq!(status.state, "running");
        let last = fx.call(dry(1)).await.unwrap().last_wipe.unwrap();
        assert_eq!(
            (last.operation_id, last.phase.as_str(), last.audit_id),
            (operation_id, "done", record.audit_id)
        );
        assert!(last.finished_at.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_starts_over_without_a_checkpoint_unless_an_operator_stopped() {
        let fx = fixture("admin_handler_wipe_start").await;

        // Running.
        assert_eq!(fx.wipe().await.phase, WipePhase::Done);
        eventually("the new instance", async || fx.starts_of_bridge_1().0 == 2).await;
        assert_eq!(
            fx.starts_of_bridge_1(),
            (2, 0),
            "no checkpoint to resume from"
        );
        assert_eq!(fx.phase(), BridgePhase::Running);

        // Failed: started.
        fx.die.notify_one();
        eventually("the failure", async || fx.harness.pool_name(1).is_none()).await;
        assert_eq!(fx.phase(), BridgePhase::Failed("boom".to_string()));
        assert_eq!(fx.wipe().await.phase, WipePhase::Done);
        eventually("the new instance", async || fx.starts_of_bridge_1().0 == 3).await;
        assert_eq!(fx.phase(), BridgePhase::Running);

        // Stopped by an operator: left alone.
        fx.stop(true).await;
        assert_eq!(fx.wipe().await.phase, WipePhase::Done);
        assert_eq!(fx.phase(), BridgePhase::Stopped);
        assert_eq!(fx.harness.pool_name(1), None);
        assert_eq!(fx.harness.builds(), 4, "two bridges, two restarts");
        assert!(fx.harness.supervisor.bridge(1).unwrap().operator_stopped);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_demands_a_valid_challenge() {
        let fx = fixture("admin_handler_wipe_challenge").await;
        let before = of_bridge_1(&fx.db()).await;
        let auth = auth();
        let actor = auth
            .authenticate("Test", &request_with_key((), KEY))
            .unwrap();
        let signed = |expires_at| {
            Challenge {
                bridge_id: 1,
                expires_at,
                last_wipe_audit_id: 0,
            }
            .token(&auth, &actor)
            .unwrap()
        };
        let valid = fx.token(1).await;

        for (label, request) in [
            ("expired", confirmed(1, &signed(Utc::now().timestamp() - 1))),
            ("another bridge", confirmed(1, &fx.token(2).await)),
            (
                "a later expiry under the same tag",
                confirmed(
                    1,
                    &valid.replacen(
                        &parse_token(&valid).unwrap().0.to_string(),
                        &(Utc::now().timestamp() + 3600).to_string(),
                        1,
                    ),
                ),
            ),
        ] {
            let status = fx.call(request).await.expect_err(label);
            assert_eq!(status.code(), Code::FailedPrecondition, "{label}");
            assert_eq!(status.message(), STALE_TOKEN, "{label}");
        }
        let status = fx
            .service
            .wipe_bridge(request_with_key(confirmed(1, &valid), OTHER_KEY))
            .await
            .expect_err("another actor");
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");

        let tag = valid.rsplit('.').next().unwrap();
        for token in [
            "",
            "v1",
            "v1.x.00",
            "v2.9999999999.00",
            &format!("v2.9999999999.{tag}"),
            &format!("v1.9999999999.{tag}.more"),
            "v1.9999999999.abcd",
        ] {
            let status = fx.call(confirmed(1, token)).await.expect_err(token);
            assert_eq!(status.code(), Code::InvalidArgument, "{token}");
        }
        for (label, request) in [
            (
                "wrong name",
                WipeBridgeRequest {
                    confirm_bridge_name: Some("bridge-2".to_string()),
                    ..confirmed(1, &valid)
                },
            ),
            (
                "no name",
                WipeBridgeRequest {
                    confirm_bridge_name: None,
                    ..confirmed(1, &valid)
                },
            ),
            (
                "no token",
                WipeBridgeRequest {
                    confirmation_token: None,
                    ..confirmed(1, &valid)
                },
            ),
            (
                "no reason",
                WipeBridgeRequest {
                    reason: " ".to_string(),
                    ..confirmed(1, &valid)
                },
            ),
            ("unknown bridge", confirmed(7, &valid)),
        ] {
            let status = fx.call(request).await.expect_err(label);
            assert_eq!(status.code(), Code::InvalidArgument, "{label}");
        }
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.wipe_audit_rows().await, 0);
        assert!(fx.record().is_none());
        assert_eq!(fx.harness.builds(), 2);

        assert_eq!(fx.wipe_with(&valid).await.phase, WipePhase::Done);
        let status = fx
            .call(confirmed(1, &valid))
            .await
            .expect_err("the token was used");
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        assert_eq!(fx.wipe_audit_rows().await, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_token_applies_once_also_when_the_second_apply_is_late() {
        let (entered, is_entered) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let fx = fixture_with("admin_handler_wipe_once", |options| {
            *options.before_lock.lock().unwrap() = Some((entered, released));
        })
        .await;
        let token = fx.token(1).await;

        // The second request: everything checked before the lock has passed.
        let late = tokio::spawn({
            let service = fx.service.clone();
            let request = confirmed(1, &token);
            async move { service.wipe_bridge(request_with_key(request, KEY)).await }
        });
        is_entered.await.unwrap();
        assert_eq!(fx.wipe_with(&token).await.phase, WipePhase::Done);
        // What the second wipe would take.
        execute(
            &fx.db(),
            "INSERT INTO crosschain_messages (id, bridge_id, src_chain_id) VALUES (99, 1, 1)",
        )
        .await;
        release.send(()).unwrap();

        let status = late.await.unwrap().expect_err("the token was used");
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        assert_eq!(fx.wipe_audit_rows().await, 1);
        assert!(
            !rows(&fx.db(), "crosschain_messages", "id = 99")
                .await
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_dry_run_counts_and_writes_nothing() {
        let fx = fixture("admin_handler_wipe_dry_run").await;
        let before = (of_bridge_1(&fx.db()).await, kept(&fx.db()).await);
        let audit_before = rows(&fx.db(), "write_api_audit_log", "true").await;
        // It takes no lock: another operation on the bridge is no obstacle.
        let (release, released) = oneshot::channel::<()>();
        let holder = fx
            .harness
            .supervisor
            .exclusive(&BTreeSet::from([1]), |_guards| async move {
                released.await.ok();
            })
            .unwrap();

        let response = fx.call(dry(1)).await.unwrap();

        release.send(()).unwrap();
        holder.await.unwrap();
        let impact = response.impact.unwrap();
        assert_eq!(
            impact,
            WipeBridgeImpact {
                bridge_id: 1,
                bridge_name: "bridge-1".to_string(),
                indexer: "fake-1".to_string(),
                state: "running".to_string(),
                will_start: true,
                rows: write_api::BRIDGE_DELETE_SET
                    .iter()
                    .map(|table| WipeBridgeTableRows {
                        table: table.to_string(),
                        rows: seeded_rows(table),
                    })
                    .collect(),
                chains: vec![WipeBridgeChain {
                    chain_id: 1,
                    realtime_cursor: Some(300),
                    catchup_max_cursor: Some(200),
                    start_block: START_BLOCK,
                }],
                open_failed_blocks: 10,
                warnings: vec![
                    "asset merges caused by this bridge are not undone".to_string(),
                    "per-chain unique user counts are refreshed shortly after the wipe".to_string(),
                ],
            }
        );
        assert!(response.confirmation_token.unwrap().starts_with("v1."));
        assert!(response.token_expires_at.is_some());
        assert_eq!(response.operation_id, None);
        assert_eq!((of_bridge_1(&fx.db()).await, kept(&fx.db()).await), before);
        assert_eq!(
            rows(&fx.db(), "write_api_audit_log", "true").await,
            audit_before
        );
        assert_eq!(fx.harness.builds(), 2);
        assert!(fx.record().is_none());

        // A stopped bridge whose only checkpoint is of a chain that is not
        // configured any more.
        fx.stop(true).await;
        execute(
            &fx.db(),
            "UPDATE indexer_checkpoints SET chain_id = 100 WHERE bridge_id = 1",
        )
        .await;
        let impact = fx.call(dry(1)).await.unwrap().impact.unwrap();
        assert!(!impact.will_start);
        assert_eq!(impact.state, "stopped");
        assert_eq!(impact.chains.len(), 1);
        assert_eq!(impact.chains[0].realtime_cursor, None);
        assert_eq!(impact.chains[0].catchup_max_cursor, None);
        assert!(
            impact.warnings[0].starts_with("chain 100 was indexed but is no longer configured"),
            "{:?}",
            impact.warnings
        );
        assert!(
            impact
                .warnings
                .last()
                .unwrap()
                .contains("stopped by an operator"),
            "{:?}",
            impact.warnings
        );
    }

    /// Also: the token of a wipe that failed still works.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_failed_delete_leaves_the_data_and_restarts_the_bridge() {
        let fx = fixture_with("admin_handler_wipe_lock_timeout", |options| {
            options.lock_timeout = Duration::from_millis(500);
        })
        .await;
        let before = of_bridge_1(&fx.db()).await;
        let pool = fx.harness.pool_name(1);
        let lock = fx.lock_a_message().await;
        let token = fx.token(1).await;

        let record = fx.wipe_with(&token).await;

        assert_eq!(record.phase, WipePhase::Failed, "{record:?}");
        let last = fx.call(dry(1)).await.unwrap().last_wipe.unwrap();
        assert_eq!(last.phase, "failed");
        assert_eq!(last.audit_id, None);
        assert_eq!(
            last.error.unwrap(),
            "failed to delete the rows of the bridge",
            "no error of the database"
        );
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.wipe_audit_rows().await, 0);
        assert_eq!(fx.phase(), BridgePhase::Running);
        assert_ne!(fx.harness.pool_name(1), pool);
        assert_eq!(fx.harness.builds(), 3);
        assert_eq!(stray_sessions(&fx).await, 0);

        lock.rollback().await.unwrap();
        assert_eq!(fx.wipe_with(&token).await.phase, WipePhase::Done);
        assert_eq!(fx.wipe_audit_rows().await, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_interrupted_by_shutdown_is_rolled_back() {
        let fx = fixture("admin_handler_wipe_closing").await;
        let before = of_bridge_1(&fx.db()).await;
        let lock = fx.lock_a_message().await;
        let token = fx.token(1).await;
        let response = fx.call(confirmed(1, &token)).await.unwrap();
        let operation_id = response.operation_id.unwrap();
        waiting_on_a_lock(&fx.harness, 1).await;

        let status = fx.status().await;
        assert_eq!(status.state, "wiping");
        let last = fx.call(dry(1)).await.unwrap().last_wipe.unwrap();
        assert_eq!(last.phase, "deleting");
        assert_eq!(last.finished_at, None);

        fx.harness.begin_closing();
        let record = fx.finished_while_closing(&operation_id).await;

        assert_eq!(record.phase, WipePhase::Failed, "{record:?}");
        let error = record.error.unwrap();
        assert!(error.contains("interrupted by shutdown"), "{error}");
        // Before the lock is released: the statement is gone, not waiting.
        assert_eq!(fx.harness.sessions(1).await, 0);
        lock.commit().await.unwrap();
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.wipe_audit_rows().await, 0);
        assert_eq!(fx.harness.pool_name(1), None);
        assert_eq!(fx.harness.builds(), 2, "nothing is started");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_deletes_nothing_when_the_fence_fails() {
        let lifecycle = crate::settings::IndexerLifecycleSettings {
            fence_timeout_secs: 0,
            ..Default::default()
        };
        let starts = Starts::default();
        let works = [1, 2].map(|id| {
            let work = recording(id, starts.clone(), Default::default());
            (id, work.into())
        });
        let harness = harness_with("admin_handler_wipe_fence", lifecycle, works.into()).await;
        eventually("both indexers", async || starts.lock().unwrap().len() == 2).await;
        seed(&harness).await;
        let fx = over(harness, starts, |_| {});
        let before = of_bridge_1(&fx.db()).await;

        // The fence of the live instance cannot complete.
        let record = fx.wipe().await;

        assert_eq!(record.phase, WipePhase::Failed, "{record:?}");
        assert_eq!(record.audit_id, None);
        assert_eq!(
            record.error.unwrap(),
            "nothing was deleted: database sessions of the indexer are still open; \
             and the indexer did not start"
        );
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.wipe_audit_rows().await, 0);
        assert!(fx.harness.pool_name(1).is_some(), "still unfenced");
        assert_eq!(fx.harness.builds(), 2);
        let status = fx
            .service
            .start_bridge_indexer(request_with_key(
                StartBridgeIndexerRequest {
                    bridge_id: 1,
                    reason: "r".to_string(),
                },
                KEY,
            ))
            .await
            .expect_err("not startable until the fence completes");
        assert_eq!(status.code(), Code::Aborted, "{status:?}");

        // Now with no instance left: the fence of the bridge's prefix fails.
        fx.stop(true).await;
        assert_eq!(fx.harness.pool_name(1), None);
        let record = fx.wipe().await;
        assert_eq!(record.phase, WipePhase::Failed, "{record:?}");
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.wipe_audit_rows().await, 0);
    }

    /// The statement of the old instance, and one left by an earlier process.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_outlasts_a_blocked_statement_of_the_old_indexer() {
        const LATE_INSERT: &str = "WITH held AS (SELECT v FROM probe FOR UPDATE) \
             INSERT INTO pending_messages (message_id, bridge_id, payload) \
             SELECT 500 + $ID, 1, '{}' FROM held";
        let go = Arc::new(Notify::new());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let work: Work = {
            let (go, builds) = (go.clone(), builds.clone());
            Arc::new(move |stop, db| {
                let (go, builds) = (go.clone(), builds.clone());
                async move {
                    if builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        go.notified().await;
                        db.db
                            .execute_unprepared(&LATE_INSERT.replace("$ID", "1"))
                            .await?;
                    }
                    stop.cancelled().await;
                    Ok(())
                }
                .boxed()
            })
        };
        let harness = harness("admin_handler_wipe_blocked", vec![(1, work)]).await;
        let db = harness.db.client();
        execute(
            &db,
            "CREATE TABLE probe (v int); INSERT INTO probe VALUES (0); \
             INSERT INTO chains (id, name) VALUES (1, 'a'); \
             INSERT INTO bridges (id, name) VALUES (1, 'bridge-1')",
        )
        .await;
        let lock = db.begin().await.unwrap();
        lock.execute_unprepared("SELECT v FROM probe FOR UPDATE")
            .await
            .unwrap();
        let settings = DatabaseSettings {
            connect: DatabaseConnectSettings::Url(harness.db.db_url()),
            connect_options: Default::default(),
            create_database: false,
            run_migrations: false,
        };
        let earlier = InstanceDb::connect(&settings, "iidx:b1:earlier:1".to_string(), 1)
            .await
            .unwrap();
        let leftover = tokio::spawn({
            let db = earlier.database();
            async move {
                db.db
                    .execute_unprepared(&LATE_INSERT.replace("$ID", "2"))
                    .await
                    .map(drop)
            }
        });
        go.notify_one();
        waiting_on_a_lock(&harness, 2).await;
        let fx = over(harness, Starts::default(), |_| {});

        let record = fx.wipe().await;
        assert_eq!(record.phase, WipePhase::Done, "{record:?}");
        lock.commit().await.unwrap();
        // The statements would run now.
        waiting_on_a_lock(&fx.harness, 0).await;
        assert!(leftover.await.unwrap().is_err(), "cancelled");
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert_eq!(rows(&db, "pending_messages", "true").await, "");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_reports_a_commit_that_failed() {
        let fx = fixture("admin_handler_wipe_commit_fails").await;
        let before = of_bridge_1(&fx.db()).await;
        execute(
            &fx.db(),
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql \
                 AS $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$; \
             CREATE CONSTRAINT TRIGGER refuse_wipe AFTER INSERT ON write_api_audit_log \
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse()",
        )
        .await;

        let record = fx.wipe().await;

        assert_eq!(record.phase, WipePhase::Failed, "{record:?}");
        assert_eq!(record.audit_id, None);
        let error = record.error.unwrap();
        assert!(error.contains("the commit failed"), "{error}");
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.phase(), BridgePhase::Running);
        assert_eq!(fx.harness.builds(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_finds_a_commit_whose_answer_was_lost() {
        let fx = fixture_with("admin_handler_wipe_commit_lost", |options| {
            options.lose_commit_answer = true;
        })
        .await;

        let record = fx.wipe().await;

        assert_eq!(record.phase, WipePhase::Done, "{record:?}");
        assert!(record.audit_id.is_some());
        assert_eq!(of_bridge_1(&fx.db()).await, vec![String::new(); 12]);
        assert_eq!(fx.phase(), BridgePhase::Running);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_rejects_bad_auth_and_leaks_no_digest() {
        let fx = fixture("admin_handler_wipe_bad_auth").await;
        let before = of_bridge_1(&fx.db()).await;
        let token = fx.token(1).await;
        let empty_catalogue = service_over(
            &fx.harness,
            WriteApiAuth::from_settings(&Default::default()).unwrap(),
        );
        for body in [dry(1), confirmed(1, &token)] {
            let mut non_ascii = tonic::Request::new(body.clone());
            non_ascii.metadata_mut().insert(
                "x-api-key",
                AsciiMetadataValue::try_from(&[0xff_u8, b'k'][..]).unwrap(),
            );
            for (label, service, request) in [
                ("no key", &*fx.service, tonic::Request::new(body.clone())),
                (
                    "wrong key",
                    &*fx.service,
                    request_with_key(body.clone(), "wrong-key"),
                ),
                (
                    "empty key",
                    &*fx.service,
                    request_with_key(body.clone(), ""),
                ),
                ("non-ASCII key", &*fx.service, non_ascii),
                (
                    "empty catalogue",
                    &empty_catalogue,
                    request_with_key(body.clone(), KEY),
                ),
            ] {
                let status = service.wipe_bridge(request).await.expect_err(label);
                assert_eq!(status.code(), Code::Unauthenticated, "{label}");
            }
        }
        assert_eq!(of_bridge_1(&fx.db()).await, before);
        assert_eq!(fx.wipe_audit_rows().await, 0);
        assert!(fx.record().is_none());

        let auth = auth();
        let actor = auth
            .authenticate("Test", &request_with_key((), KEY))
            .unwrap();
        let rendered = format!("{actor:?} {auth:?}");
        let digest = sha256_hex(KEY);
        let bytes = format!("{:?}", hex::decode(&digest).unwrap());
        assert!(!rendered.contains(&digest), "{rendered}");
        assert!(
            !rendered.contains(bytes.trim_matches(['[', ']'])),
            "{rendered}"
        );
    }

    /// The counts it reports are of the data that wipe deleted: applying it
    /// would wipe the bridge a second time.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_token_is_void_when_a_wipe_commits_during_its_dry_run() {
        let fx = fixture("admin_handler_wipe_dry_run_race").await;
        let other = fx.db().begin().await.unwrap();
        other
            .execute_unprepared("LOCK TABLE stats_chains_by_bridge IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let counting = tokio::spawn({
            let service = fx.service.clone();
            async move { service.wipe_bridge(request_with_key(dry(1), KEY)).await }
        });
        waiting_on_a_lock(&fx.harness, 1).await;
        write_api::insert_audit_entry(
            &other,
            "other",
            WIPE_BRIDGE_METHOD,
            "r",
            json!({"bridge_id": 1, "operation_id": "x"}),
            json!({}),
        )
        .await
        .unwrap();
        other.commit().await.unwrap();

        let response = counting.await.unwrap().unwrap().into_inner();
        let token = response.confirmation_token.unwrap();
        let status = fx
            .call(confirmed(1, &token))
            .await
            .expect_err("the token is void");
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        assert_eq!(status.message(), STALE_TOKEN);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_wipe_reports_a_start_that_failed_after_the_delete() {
        let starts = Starts::default();
        let fake = Fake {
            work: recording(1, starts.clone(), Default::default()),
            start: FakeStart::Fails("no provider"),
        };
        let harness = harness_with(
            "admin_handler_wipe_start_fails",
            Default::default(),
            vec![(1, fake)],
        )
        .await;
        seed(&harness).await;
        let fx = over(harness, starts, |_| {});

        let record = fx.wipe().await;

        assert_eq!(record.phase, WipePhase::Failed, "{record:?}");
        assert!(record.audit_id.is_some());
        assert_eq!(
            record.error.unwrap(),
            "the data was deleted, but the indexer did not start"
        );
        assert_eq!(fx.wipe_audit_rows().await, 1);
        assert!(of_bridge_1(&fx.db()).await.iter().all(String::is_empty));
        assert!(matches!(fx.phase(), BridgePhase::Failed(_)));
    }
}
