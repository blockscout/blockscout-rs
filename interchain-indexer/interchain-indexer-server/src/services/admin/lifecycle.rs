// SPDX-License-Identifier: LicenseRef-Blockscout

//! `StopBridgeIndexer` and `StartBridgeIndexer`.
//!
//! A runtime action cannot share a transaction with its audit row, so the row is
//! committed before the action: a bridge never changes without a trace, and a
//! row whose action then failed is possible.

use super::{InterchainAdminServiceImpl, audit::AuditedTx, error::AdminError, validate_reason};
use crate::{
    auth::Actor,
    proto::BridgeLifecycleResponse,
    supervisor::{BridgeGuard, BridgePhase, BridgeSupervisor, ExclusiveError, SessionsOpen},
};
use anyhow::Context;
use interchain_indexer_logic::{InterchainDatabase, StopMode};
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};
use tokio::time::Instant;

const SESSIONS_STILL_OPEN: &str = "database sessions of the indexer are still open; retry";

/// The state an operator asks for.
#[derive(Clone, Copy)]
pub(super) enum Requested {
    Stopped,
    Running,
}

impl Requested {
    pub(super) fn method(self) -> &'static str {
        match self {
            Self::Stopped => "StopBridgeIndexer",
            Self::Running => "StartBridgeIndexer",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Running => "running",
        }
    }
}

impl InterchainAdminServiceImpl {
    pub(super) async fn apply_lifecycle(
        &self,
        actor: Arc<Actor>,
        requested: Requested,
        bridge_id: i32,
        reason: &str,
    ) -> Result<BridgeLifecycleResponse, AdminError> {
        let reason = validate_reason(reason)?;
        if !self.supervisor.has_slot(bridge_id) {
            Err(AdminError::InvalidArgument(format!(
                "bridge {bridge_id} is not a configured, enabled bridge with an indexer"
            )))?;
        }

        let supervisor = self.supervisor.clone();
        let db = self.db.clone();
        // The task goes on when the request is dropped.
        let operation =
            self.supervisor
                .exclusive(&BTreeSet::from([bridge_id]), move |guards| async move {
                    change_bridge(&supervisor, &guards[0], &db, &actor, requested, reason).await
                })?;
        operation
            .await
            .context("the bridge operation task failed")?
    }
}

/// Audits and then performs the change, under the lock of the bridge.
async fn change_bridge(
    supervisor: &BridgeSupervisor,
    guard: &BridgeGuard,
    db: &InterchainDatabase,
    actor: &Actor,
    requested: Requested,
    reason: String,
) -> Result<BridgeLifecycleResponse, AdminError> {
    let method = requested.method();
    let bridge_id = guard.bridge_id();
    let phase = guard.phase();
    let state_before = phase.to_string();
    let unchanged = match requested {
        // After a failed fence the flag is set too, but the phase is `Failed`:
        // another stop has the fence to complete.
        Requested::Stopped => phase == BridgePhase::Stopped && guard.operator_stopped(),
        Requested::Running => phase == BridgePhase::Running,
    };
    if unchanged {
        return Ok(BridgeLifecycleResponse {
            audit_id: None,
            state_after: state_before.clone(),
            state_before,
            changed: false,
            drained: None,
        });
    }

    let audit_id = AuditedTx::begin(db, actor, method, reason, json!({"bridge_id": bridge_id}))
        .await
        .context("failed to begin the audit transaction")?
        .commit(json!({"state_before": state_before, "requested": requested.as_str()}))
        .await
        .with_context(|| format!("failed to write the audit row for bridge {bridge_id}"))?;

    // Logged here as well as by the caller: this one names the audit row, and is
    // written when the request is gone.
    let failed = |err: &anyhow::Error| {
        tracing::warn!(
            method,
            actor = %actor,
            audit_id,
            bridge_id,
            err = %format!("{err:#}"),
            "write api change failed after its audit row"
        );
    };
    let settings = supervisor.lifecycle_settings();
    let drained = match requested {
        Requested::Stopped => {
            let deadline = Instant::now() + settings.drain_timeout();
            let mode = StopMode::Graceful { deadline };
            supervisor
                .stop(guard, mode, deadline + settings.fence_timeout(), true)
                .await
                .inspect_err(failed)
                .map_err(|_| AdminError::Aborted(SESSIONS_STILL_OPEN.to_string()))?
                .map(|report| report.drained)
        }
        Requested::Running => {
            supervisor
                .start(guard)
                .await
                .inspect_err(failed)
                .map_err(|err| match err.downcast::<ExclusiveError>() {
                    Ok(closing) => closing.into(),
                    Err(err) if err.is::<SessionsOpen>() => {
                        AdminError::Aborted(SESSIONS_STILL_OPEN.to_string())
                    }
                    // Redacted by the supervisor.
                    Err(err) => AdminError::FailedPrecondition(format!(
                        "failed to start the indexer: {err:#}"
                    )),
                })?;
            None
        }
    };

    let state_after = guard.phase().to_string();
    tracing::info!(
        method,
        actor = %actor,
        audit_id,
        bridge_id,
        state_after = %state_after,
        drained = ?drained,
        "write api change applied"
    );
    Ok(BridgeLifecycleResponse {
        audit_id: Some(audit_id),
        state_before,
        state_after,
        changed: true,
        drained,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::{
            WriteApiAuth,
            test_support::{auth_with_key, request_with_key},
        },
        proto::{
            StartBridgeIndexerRequest, StopBridgeIndexerRequest,
            interchain_admin_service_server::InterchainAdminService,
        },
        settings::IndexerLifecycleSettings,
        supervisor::tests::{
            Fake, FakeStart, Harness, Work, blocked_session, eventually, harness, harness_with,
            healthy, stuck,
        },
    };
    use futures::FutureExt;
    use interchain_indexer_entity::write_api_audit_log;
    use interchain_indexer_logic::{TokenInfoService, TokenInfoServiceSettings};
    use pretty_assertions::assert_eq;
    use sea_orm::{ConnectionTrait, EntityTrait, QueryOrder, TransactionTrait};
    use std::{collections::BTreeMap, time::Duration};
    use tokio::sync::Notify;
    use tonic::{Code, metadata::AsciiMetadataValue};

    const KEY: &str = "test-key";

    struct Fixture {
        harness: Harness,
        service: Arc<InterchainAdminServiceImpl>,
    }

    fn service(harness: &Harness, auth: WriteApiAuth) -> InterchainAdminServiceImpl {
        let db = Arc::new(InterchainDatabase::new(harness.db.client()));
        let token_info = Arc::new(TokenInfoService::new(
            db.clone(),
            Default::default(),
            TokenInfoServiceSettings::default(),
        ));
        InterchainAdminServiceImpl::new(
            Arc::new(auth),
            db,
            token_info,
            Arc::new(Vec::new()),
            Arc::new(BTreeMap::new()),
            harness.supervisor.clone(),
        )
    }

    fn over(harness: Harness) -> Fixture {
        Fixture {
            service: Arc::new(service(&harness, auth_with_key("tester", KEY))),
            harness,
        }
    }

    async fn fixture(name: &str) -> Fixture {
        over(harness(name, vec![(1, healthy())]).await)
    }

    fn stop_request(bridge_id: i32, reason: &str) -> StopBridgeIndexerRequest {
        StopBridgeIndexerRequest {
            bridge_id,
            reason: reason.to_string(),
        }
    }

    fn start_request(bridge_id: i32, reason: &str) -> StartBridgeIndexerRequest {
        StartBridgeIndexerRequest {
            bridge_id,
            reason: reason.to_string(),
        }
    }

    impl Fixture {
        async fn stop(&self, bridge_id: i32) -> Result<BridgeLifecycleResponse, tonic::Status> {
            self.service
                .stop_bridge_indexer(request_with_key(stop_request(bridge_id, "TICKET-1"), KEY))
                .await
                .map(tonic::Response::into_inner)
        }

        async fn start(&self, bridge_id: i32) -> Result<BridgeLifecycleResponse, tonic::Status> {
            self.service
                .start_bridge_indexer(request_with_key(start_request(bridge_id, "TICKET-2"), KEY))
                .await
                .map(tonic::Response::into_inner)
        }

        async fn audit_log(&self) -> Vec<write_api_audit_log::Model> {
            write_api_audit_log::Entity::find()
                .order_by_asc(write_api_audit_log::Column::Id)
                .all(self.harness.db.client().as_ref())
                .await
                .unwrap()
        }

        async fn rename(&self, from: &str, to: &str) {
            self.harness
                .db
                .client()
                .execute_unprepared(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .await
                .unwrap();
        }
    }

    fn assert_unchanged(response: &BridgeLifecycleResponse, state: &str) {
        assert_eq!(
            response,
            &BridgeLifecycleResponse {
                audit_id: None,
                state_before: state.to_string(),
                state_after: state.to_string(),
                changed: false,
                drained: None,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_stop_and_start_bridge_write_ahead_audit_rows() {
        let fx = fixture("admin_handler_stop_start").await;

        let stopped = fx.stop(1).await.unwrap();
        let stop_id = stopped.audit_id.expect("a change has an audit row");
        assert_eq!(
            stopped,
            BridgeLifecycleResponse {
                audit_id: Some(stop_id),
                state_before: "running".to_string(),
                state_after: "stopped".to_string(),
                changed: true,
                drained: Some(true),
            }
        );
        assert_eq!(fx.harness.pool_name(1), None);
        assert_eq!(fx.harness.sessions(1).await, 0);

        let started = fx.start(1).await.unwrap();
        let start_id = started.audit_id.expect("a change has an audit row");
        assert_eq!(
            started,
            BridgeLifecycleResponse {
                audit_id: Some(start_id),
                state_before: "stopped".to_string(),
                state_after: "running".to_string(),
                changed: true,
                drained: None,
            }
        );
        assert_eq!(fx.harness.builds(), 2);

        let rows: Vec<_> = fx
            .audit_log()
            .await
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    row.actor,
                    row.method,
                    row.reason,
                    row.request,
                    row.result,
                )
            })
            .collect();
        let row = |id, method: &str, reason: &str, before: &str, requested: &str| {
            (
                id,
                "tester".to_string(),
                method.to_string(),
                reason.to_string(),
                json!({"bridge_id": 1}),
                json!({"state_before": before, "requested": requested}),
            )
        };
        assert_eq!(
            rows,
            vec![
                row(
                    stop_id,
                    "StopBridgeIndexer",
                    "TICKET-1",
                    "running",
                    "stopped"
                ),
                row(
                    start_id,
                    "StartBridgeIndexer",
                    "TICKET-2",
                    "stopped",
                    "running"
                ),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_bridge_in_the_requested_state_is_not_audited() {
        let fx = fixture("admin_handler_stop_twice").await;

        assert_unchanged(&fx.start(1).await.unwrap(), "running");
        assert_eq!(fx.audit_log().await.len(), 0);
        assert_eq!(fx.harness.builds(), 1);

        fx.stop(1).await.unwrap();
        assert_unchanged(&fx.stop(1).await.unwrap(), "stopped");
        assert_eq!(fx.audit_log().await.len(), 1);
    }

    /// Ends with an error once `die` is notified.
    fn failing(die: Arc<Notify>) -> Work {
        Arc::new(move |_, _| {
            let die = die.clone();
            async move {
                die.notified().await;
                anyhow::bail!("boom")
            }
            .boxed()
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_start_and_stop_a_failed_bridge() {
        let die = Arc::new(Notify::new());
        let broken = Fake {
            work: healthy(),
            start: FakeStart::Fails("no provider"),
        };
        let fx = over(
            harness_with(
                "admin_handler_failed_bridge",
                Default::default(),
                vec![(1, failing(die.clone()).into()), (2, broken)],
            )
            .await,
        );
        let fail = async || {
            die.notify_one();
            eventually("the failure", async || fx.harness.pool_name(1).is_none()).await;
        };

        fail().await;
        let started = fx.start(1).await.unwrap();
        assert_eq!(started.state_before, "failed: boom");
        assert_eq!(started.state_after, "running");
        assert!(started.changed);

        fail().await;
        let stopped = fx.stop(1).await.unwrap();
        assert_eq!(stopped.state_before, "failed: boom");
        assert_eq!(stopped.state_after, "stopped");
        assert!(stopped.changed);
        assert_eq!(stopped.drained, None, "nothing was running");
        assert_unchanged(&fx.stop(1).await.unwrap(), "stopped");

        // A start that fails: the row stays, the slot is `Failed`. The operator
        // wants the bridge to run, so it no longer counts as stopped by them.
        fx.stop(2).await.unwrap();
        let operator_stopped = || fx.harness.supervisor.bridge(2).unwrap().operator_stopped;
        assert!(operator_stopped());
        let status = fx.start(2).await.expect_err("the indexer cannot start");
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        assert!(status.message().contains("no provider"), "{status:?}");
        assert!(matches!(fx.harness.phase(2), BridgePhase::Failed(_)));
        assert!(!operator_stopped());
        assert_eq!(fx.audit_log().await.len(), 4);
    }

    /// The operator-stopped flag is set, but the phase is `Failed`: a second
    /// stop is not a no-op, it completes the fence.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_stop_after_a_failed_fence_completes_it() {
        let fx = fixture("admin_handler_stop_unfenced").await;
        let supervisor = fx.harness.supervisor.clone();
        let operation = supervisor.clone();
        supervisor
            .exclusive(&BTreeSet::from([1]), move |guards| async move {
                operation
                    .stop(&guards[0], StopMode::Forced, Instant::now(), true)
                    .await
                    .map(drop)
            })
            .unwrap()
            .await
            .unwrap()
            .expect_err("there is no time to fence");
        assert!(fx.harness.pool_name(1).is_some());

        let stopped = fx.stop(1).await.unwrap();
        assert!(stopped.changed);
        assert_eq!(stopped.state_after, "stopped");
        assert_eq!(fx.harness.pool_name(1), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_bridge_with_open_sessions_is_aborted() {
        let lifecycle = IndexerLifecycleSettings {
            drain_timeout_secs: 0,
            fence_timeout_secs: 0,
            ..Default::default()
        };
        let fx = over(
            harness_with(
                "admin_handler_open_sessions",
                lifecycle,
                vec![(1, healthy().into())],
            )
            .await,
        );

        for status in [
            fx.stop(1).await.expect_err("the fence has no time"),
            fx.start(1).await.expect_err("the fence has no time"),
        ] {
            assert_eq!(status.code(), Code::Aborted, "{status:?}");
            assert_eq!(status.message(), SESSIONS_STILL_OPEN);
        }
        assert_eq!(fx.harness.builds(), 1);
        assert_eq!(fx.audit_log().await.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_bridge_is_not_touched_without_its_audit_row() {
        let fx = fixture("admin_handler_stop_audit_fails").await;
        let pool = fx.harness.pool_name(1);

        fx.rename("write_api_audit_log", "audit_away").await;
        let status = fx.stop(1).await.expect_err("the audit insert fails");
        assert_eq!(status.code(), Code::Internal, "{status:?}");
        assert_eq!(fx.harness.phase(1), BridgePhase::Running);
        assert_eq!(fx.harness.pool_name(1), pool);

        fx.rename("audit_away", "write_api_audit_log").await;
        fx.stop(1).await.unwrap();
        fx.rename("write_api_audit_log", "audit_away").await;
        let status = fx.start(1).await.expect_err("the audit insert fails");
        assert_eq!(status.code(), Code::Internal, "{status:?}");
        assert_eq!(fx.harness.phase(1), BridgePhase::Stopped);
        assert_eq!(fx.harness.builds(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_bridge_refuses_unknown_busy_and_closing() {
        let fx = fixture("admin_handler_bridge_refusals").await;

        for status in [
            fx.stop(7).await.expect_err("no such bridge"),
            fx.start(7).await.expect_err("no such bridge"),
            fx.service
                .stop_bridge_indexer(request_with_key(stop_request(1, "  "), KEY))
                .await
                .expect_err("no reason"),
        ] {
            assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
        }

        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let holder = fx
            .harness
            .supervisor
            .exclusive(&BTreeSet::from([1]), |_guards| async move {
                released.await.ok();
            })
            .unwrap();
        for status in [
            fx.stop(1).await.expect_err("busy"),
            fx.start(1).await.expect_err("busy"),
        ] {
            assert_eq!(status.code(), Code::Aborted, "{status:?}");
            assert!(status.message().contains("retry"), "{status:?}");
        }
        release.send(()).unwrap();
        holder.await.unwrap();

        let soon = Instant::now() + Duration::from_secs(5);
        fx.harness.supervisor.shutdown_all(soon, soon).await;
        for status in [
            fx.stop(1).await.expect_err("shutting down"),
            fx.start(1).await.expect_err("shutting down"),
        ] {
            assert_eq!(status.code(), Code::Aborted, "{status:?}");
            assert!(status.message().contains("shutting down"), "{status:?}");
        }
        assert_eq!(fx.harness.builds(), 1);
        assert_eq!(fx.audit_log().await.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_stop_goes_on_when_the_request_is_dropped() {
        let stopping = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let work: Work = {
            let (stopping, release) = (stopping.clone(), release.clone());
            Arc::new(move |stop, _| {
                let (stopping, release) = (stopping.clone(), release.clone());
                async move {
                    stop.cancelled().await;
                    stopping.notify_one();
                    release.notified().await;
                    Ok(())
                }
                .boxed()
            })
        };
        let fx = over(harness("admin_handler_stop_dropped", vec![(1, work)]).await);

        let caller = tokio::spawn({
            let service = fx.service.clone();
            async move {
                let request = request_with_key(stop_request(1, "TICKET-1"), KEY);
                service.stop_bridge_indexer(request).await
            }
        });
        stopping.notified().await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        release.notify_one();

        eventually("the stop", async || {
            fx.harness.phase(1) == BridgePhase::Stopped && fx.harness.pool_name(1).is_none()
        })
        .await;
        assert_eq!(fx.harness.sessions(1).await, 0);
        assert_eq!(fx.audit_log().await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_stop_and_start_reject_bad_auth_and_change_nothing() {
        let fx = fixture("admin_handler_bridge_bad_auth").await;
        let empty_catalogue = service(
            &fx.harness,
            WriteApiAuth::from_settings(&Default::default()).unwrap(),
        );
        fn non_ascii<T>(body: T) -> tonic::Request<T> {
            let mut request = tonic::Request::new(body);
            request.metadata_mut().insert(
                "x-api-key",
                AsciiMetadataValue::try_from(&[0xff_u8, b'k'][..]).unwrap(),
            );
            request
        }
        // Each method against a bridge it would change.
        let assert_rejected = async |start: bool| {
            let requests = |label: &str| match label {
                "no key" => (&*fx.service, None),
                "wrong key" => (&*fx.service, Some("wrong-key")),
                "empty key" => (&*fx.service, Some("")),
                "empty catalogue" => (&empty_catalogue, Some(KEY)),
                _ => (&*fx.service, None),
            };
            for label in [
                "no key",
                "wrong key",
                "empty key",
                "non-ASCII key",
                "empty catalogue",
            ] {
                let (service, key) = requests(label);
                fn request<T>(body: T, label: &str, key: Option<&str>) -> tonic::Request<T> {
                    match key {
                        _ if label == "non-ASCII key" => non_ascii(body),
                        Some(key) => request_with_key(body, key),
                        None => tonic::Request::new(body),
                    }
                }
                let outcome = match start {
                    true => service
                        .start_bridge_indexer(request(start_request(1, "r"), label, key))
                        .await
                        .map(drop),
                    false => service
                        .stop_bridge_indexer(request(stop_request(1, "r"), label, key))
                        .await
                        .map(drop),
                };
                let status = outcome.expect_err(label);
                assert_eq!(status.code(), Code::Unauthenticated, "{label} {start}");
            }
        };

        assert_rejected(false).await;
        assert_eq!(fx.harness.phase(1), BridgePhase::Running);
        assert_eq!(fx.audit_log().await.len(), 0);

        fx.stop(1).await.unwrap();
        assert_rejected(true).await;
        assert_eq!(fx.harness.phase(1), BridgePhase::Stopped);
        assert_eq!(fx.harness.builds(), 1);
        assert_eq!(fx.audit_log().await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_stop_by_force_is_reported_as_not_drained() {
        let lifecycle = IndexerLifecycleSettings {
            drain_timeout_secs: 0,
            ..Default::default()
        };
        let fx = over(
            harness_with(
                "admin_handler_stop_by_force",
                lifecycle,
                vec![(1, stuck().into())],
            )
            .await,
        );
        eventually("a session", async || fx.harness.sessions(1).await == 1).await;

        let stopped = fx.stop(1).await.unwrap();

        assert_eq!(stopped.state_after, "stopped");
        assert_eq!(stopped.drained, Some(false));
        assert_eq!(fx.harness.sessions(1).await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs database"]
    async fn admin_handler_start_is_refused_when_the_shutdown_overtakes_it() {
        let fx = fixture("admin_handler_start_closing").await;
        fx.stop(1).await.unwrap();
        // The start parks at its audit row.
        let client = fx.harness.db.client();
        let table_lock = client.begin().await.unwrap();
        table_lock
            .execute_unprepared("LOCK TABLE write_api_audit_log IN EXCLUSIVE MODE")
            .await
            .unwrap();
        let service = fx.service.clone();
        let caller = tokio::spawn(async move {
            service
                .start_bridge_indexer(request_with_key(start_request(1, "TICKET-2"), KEY))
                .await
        });
        blocked_session(&fx.harness.db).await;

        fx.harness.begin_closing();
        table_lock.commit().await.unwrap();

        let status = caller.await.unwrap().expect_err("the service is closing");
        assert_eq!(status.code(), Code::Aborted, "{status:?}");
        assert!(status.message().contains("shutting down"), "{status:?}");
        assert_eq!(fx.harness.phase(1), BridgePhase::Stopped);
        assert_eq!(fx.harness.builds(), 1);
    }
}
