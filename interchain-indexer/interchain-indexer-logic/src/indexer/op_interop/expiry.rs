// SPDX-License-Identifier: LicenseRef-Blockscout

//! The clock expiry job (ADR-023): moves `initiated` messages to `expired`
//! once the destination chain's confirmed frontier is later than their relay
//! deadline. Nothing happens on chain at the deadline, so the clock is the
//! destination's own block time, never the wall clock.
//!
//! # Why the gate is sound
//!
//! The job acts for a destination `d` only when `d`'s catch-up is complete
//! with no open failed block, and then reads the timestamp of the block `F` =
//! `ChainProgress.sweep_frontier`. Every destination block at or below `F` was
//! read by the confirmed stream: realtime up to `F`, catch-up below the
//! realtime start, no failure still open. `F` is raised only after the buffer
//! actions of the batches up to it, so a valid relay (execution time at or
//! below `ts(F)`) is already in its entry or in the database. A message whose
//! deadline is strictly before `ts(F)` and which has no relay is therefore
//! past its deadline for good.
//!
//! Catch-up covers only `[start_block(d), F]`, and a valid relay has
//! `exec_ts >= init_ts`. So candidates are bounded by `init_timestamp >=
//! floor_time(d)`, the block time of `start_block(d)`: a message sent earlier
//! could have been relayed below the scan floor, in a block never read, and
//! stays `initiated`. `F` is loaded before the failure check because the
//! driver records a failed range before it raises the frontier.
//!
//! # Why the job writes through the buffer
//!
//! The status is a fold over the entry's legs (`lifecycle::status`), and the
//! fold sees a relay that was read but is not flushed yet; a direct `UPDATE`
//! of the canonical row would race it, leave the entry in `pending_messages`
//! forever and make the stored status differ from the fold. So the job puts a
//! clock fact into the entry (`alter_existing_durably`) and runs one
//! maintenance cycle: the fold decides, and an `expired` entry is final, so it
//! is flushed and evicted. The terminal guard of the upsert keeps `expired`
//! against any later `initiated` flush (a rescan of the source block), and
//! keeps `completed` against an `expired` one.
//!
//! The fact goes in only where it proves expiry now
//! (`Message::prove_clock_expiry`): an entry that cannot expire yet is not
//! versioned on every tick, and a fact held from an earlier source candidate
//! never stands in for a later one. One pass walks the due rows in keyset
//! order, so rows that do not expire never hide the rows after them, and it
//! skips rows whose stored source is provisional.
//!
//! The one direct write is the fallback for a selected row that has no
//! entry in either tier, which is not expected: an `initiated` message is
//! never final and cold entries are never deleted.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime};
use interchain_indexer_entity::sea_orm_active_enums::MessageStatus;
use sea_orm::{ActiveEnum, ConnectionTrait, DbBackend, Statement};
use thiserror::Error;

use crate::{
    indexer::progress::{CatchupProgress, CheckpointCursors},
    log_stream::block_timestamp,
    message_buffer::Key,
    protocol_metadata::OpInteropEventState,
};

use super::{
    expiry_queue::QueueAdjust,
    indexer::{ChainProgress, RunContext},
    metrics::{OP_INTEROP_EXPIRY_ERRORS_TOTAL, OP_INTEROP_MESSAGES_EXPIRED_TOTAL},
    types::{ClockExpiry, Message},
};

/// At most this many messages per batch. Bounds the time
/// `alter_existing_durably` holds the maintenance lock.
pub(super) const EXPIRY_BATCH: u64 = 1000;

/// What one `expire_chain` call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExpiryOutcome {
    /// The destination's catch-up is unfinished, it has an open failure, or
    /// its frontier is not known yet: nothing was looked at.
    Gated,
    /// The messages that are `expired` after the call's batches.
    Expired(u64),
}

/// What one `tick` did, per destination chain.
#[derive(Debug, Default)]
pub(super) struct ExpiryReport {
    pub(super) outcomes: Vec<(i64, ExpiryOutcome)>,
    /// `(chain_id, stage)` of every failed destination.
    pub(super) failures: Vec<(i64, &'static str)>,
}

/// A failure of one destination, with the stage that failed (the `stage` label
/// of `OP_INTEROP_EXPIRY_ERRORS_TOTAL`).
#[derive(Debug, Error)]
#[error("OP interop expiry failed at stage {stage}: {source:#}")]
pub(super) struct ExpiryError {
    pub(super) stage: &'static str,
    #[source]
    source: anyhow::Error,
}

fn at(stage: &'static str) -> impl FnOnce(anyhow::Error) -> ExpiryError {
    move |source| ExpiryError { stage, source }
}

/// The job of one bridge, forever. Ticks every `expiry_check_interval_secs`
/// (`MissedTickBehavior::Delay`). Never returns; dropped with the indexer's
/// driver.
pub(super) async fn run(ctx: RunContext) {
    let mut interval = tokio::time::interval(ctx.settings.expiry_check_interval_secs);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        tick(&ctx).await;
    }
}

/// One tick: every chain of the bridge as a destination. Never returns an
/// error: a failure is logged, counted by `stage`, and the next chain goes on.
pub(super) async fn tick(ctx: &RunContext) -> ExpiryReport {
    let mut report = ExpiryReport::default();
    for chain in &ctx.chains {
        let chain_id = chain.chain_id;
        match expire_chain(ctx, chain_id).await {
            Ok(outcome) => report.outcomes.push((chain_id, outcome)),
            Err(err) => {
                tracing::warn!(
                    err = ?err.source,
                    bridge_id = ctx.bridge_id,
                    chain_id,
                    stage = err.stage,
                    "OP interop expiry failed"
                );
                count_error(ctx, chain_id, err.stage);
                report.failures.push((chain_id, err.stage));
            }
        }
    }
    report
}

fn count_error(ctx: &RunContext, chain_id: i64, stage: &str) {
    OP_INTEROP_EXPIRY_ERRORS_TOTAL
        .with_label_values(&[&ctx.bridge_id.to_string(), &chain_id.to_string(), stage])
        .inc();
}

/// Expires the messages to destination `chain_id` whose stored deadline is
/// strictly before the timestamp of the destination's `sweep_frontier` block.
pub(super) async fn expire_chain(
    ctx: &RunContext,
    chain_id: i64,
) -> Result<ExpiryOutcome, ExpiryError> {
    expire_chain_in_batches(ctx, chain_id, EXPIRY_BATCH).await
}

/// [`expire_chain`] with an explicit batch size.
pub(super) async fn expire_chain_in_batches(
    ctx: &RunContext,
    chain_id: i64,
    batch: u64,
) -> Result<ExpiryOutcome, ExpiryError> {
    let bridge_id = ctx.bridge_id;

    // 1. The frontier is read BEFORE the gate's failure check. The driver
    // records a failed range first and raises `sweep_frontier` only after
    // that; reading the failure totals first and the frontier second could see
    // "no failure" and then a frontier raised past a failure recorded in
    // between. With the frontier first, any failure of a block at or below the
    // loaded `F` is already recorded when the totals are read.
    let Some(progress) = ctx.progress.get(&chain_id) else {
        return Ok(ExpiryOutcome::Gated);
    };
    let frontier = progress
        .sweep_frontier
        .load(std::sync::atomic::Ordering::SeqCst);

    // 2. Gate.
    if !destination_is_complete(ctx, chain_id)
        .await
        .map_err(at("gate"))?
    {
        tracing::debug!(
            bridge_id,
            chain_id,
            "OP interop expiry waits for the destination catch-up"
        );
        return Ok(ExpiryOutcome::Gated);
    }
    if frontier == 0 {
        return Ok(ExpiryOutcome::Gated);
    }

    // 3. The frontier's time, and the scan floor's time.
    let Some(frontier_time) = block_time(ctx, chain_id, frontier)
        .await
        .map_err(at("head"))?
    else {
        tracing::debug!(
            bridge_id,
            chain_id,
            frontier_block = frontier,
            "OP interop expiry: the destination node has no frontier block yet"
        );
        return Ok(ExpiryOutcome::Gated);
    };
    let Some(floor_time) = floor_time(ctx, chain_id, progress)
        .await
        .map_err(at("head"))?
    else {
        tracing::debug!(
            bridge_id,
            chain_id,
            "OP interop expiry: the destination node has no start block"
        );
        return Ok(ExpiryOutcome::Gated);
    };

    // 4. Batches.
    let key_bridge_id = i16::try_from(bridge_id)
        .context("bridge_id out of range")
        .map_err(at("select"))?;
    let fact = ClockExpiry {
        frontier_block: frontier,
        frontier_timestamp: frontier_time,
        provisional: false,
    };
    let mut expired_total = 0u64;
    // One pass walks every due row once, in keyset order: a batch that
    // expires nothing (rows that cannot expire yet) must not hide the rows
    // after it.
    let mut after: Option<DueKey> = None;
    loop {
        let due = select_due(ctx, chain_id, floor_time, frontier_time, after, batch)
            .await
            .map_err(at("select"))?;
        let Some(&last) = due.last() else {
            break;
        };
        let full = due.len() as u64 >= batch;
        let ids: Vec<i64> = due.iter().map(|key| key.id).collect();
        let keys: Vec<Key> = ids.iter().map(|id| Key::new(*id, key_bridge_id)).collect();

        // The mutator runs under the maintenance lock: trivial, no I/O. It
        // changes, and so versions, only an entry the fact proves expired
        // now; an entry that cannot expire yet is left as it is. A previous
        // call stopped before its flush left its entry dirty, in memory or
        // in `pending_messages`, so the cycle below flushes it anyway.
        let existing = ctx
            .expiry
            .alter_existing_durably(&ctx.buffer, &keys, |message: &mut Message| {
                (message.prove_clock_expiry(fact), QueueAdjust::Follow)
            })
            .await
            .context("failed to put the clock expiry into the buffer")
            .map_err(at("alter"))?;

        let missing: Vec<i64> = keys
            .iter()
            .filter(|key| !existing.contains(key))
            .map(|key| key.message_id)
            .collect();
        if !missing.is_empty() {
            tracing::warn!(
                bridge_id,
                chain_id,
                message_ids = ?missing,
                "OP interop messages due to expire have no buffer entry; expiring the rows directly"
            );
            count_error(ctx, chain_id, "missing_entry");
            expire_rows_directly(ctx, &missing)
                .await
                .map_err(at("missing_entry"))?;
        }

        ctx.buffer
            .run()
            .await
            .context("failed to flush the expired OP interop entries")
            .map_err(at("flush"))?;

        // Entries holding a relay complete instead of expiring.
        let expired = count_expired(ctx, &ids).await.map_err(at("flush"))?;
        expired_total += expired;
        if !full {
            break;
        }
        after = Some(last);
    }

    // 5. Report.
    if expired_total > 0 {
        OP_INTEROP_MESSAGES_EXPIRED_TOTAL
            .with_label_values(&[&bridge_id.to_string(), &chain_id.to_string()])
            .inc_by(expired_total);
        tracing::info!(
            bridge_id,
            chain_id,
            expired = expired_total,
            frontier_block = frontier,
            frontier_timestamp = %frontier_time,
            "OP interop messages expired"
        );
    }
    Ok(ExpiryOutcome::Expired(expired_total))
}

/// Catch-up complete with no failed block, built exactly as the status
/// endpoint does.
async fn destination_is_complete(ctx: &RunContext, chain_id: i64) -> Result<bool> {
    let Some(chain) = ctx.chains.iter().find(|chain| chain.chain_id == chain_id) else {
        return Ok(false);
    };
    let checkpoint = ctx
        .db
        .get_checkpoint(
            u64::try_from(ctx.bridge_id).context("bridge_id out of range")?,
            u64::try_from(chain_id).context("chain_id out of range")?,
        )
        .await
        .with_context(|| format!("failed to read the checkpoint of chain {chain_id}"))?;
    let cursors = checkpoint.map(|checkpoint| CheckpointCursors {
        catchup_min_cursor: checkpoint.validated_catchup_min_cursor(),
        catchup_max_cursor: checkpoint.validated_catchup_cursor(),
        realtime_cursor: checkpoint.validated_realtime_cursor(),
    });
    let failed_blocks = ctx
        .db
        .indexer_failure_totals(Some(ctx.bridge_id), Some(chain_id))
        .await
        .with_context(|| format!("failed to read the failed blocks of chain {chain_id}"))?
        .into_iter()
        .map(|(_, _, blocks, _)| blocks)
        .next()
        .unwrap_or(0);
    Ok(CatchupProgress::compute(chain.start_block, cursors).catchup_complete(failed_blocks))
}

/// The block time of `block` on the destination's provider, as naive UTC;
/// `None` when the node has no such block.
async fn block_time(ctx: &RunContext, chain_id: i64, block: u64) -> Result<Option<NaiveDateTime>> {
    let chain = ctx
        .chains
        .iter()
        .find(|chain| chain.chain_id == chain_id)
        .with_context(|| format!("chain {chain_id} is not configured"))?;
    let Some(seconds) = block_timestamp(&chain.provider, block).await? else {
        return Ok(None);
    };
    let seconds = i64::try_from(seconds).context("block timestamp does not fit i64")?;
    let time = DateTime::from_timestamp(seconds, 0)
        .with_context(|| format!("block timestamp {seconds} is out of range"))?;
    Ok(Some(time.naive_utc()))
}

/// The block time of the destination's configured `start_block`, cached for
/// the life of the run; `None` (not cached) when the node has no such block.
async fn floor_time(
    ctx: &RunContext,
    chain_id: i64,
    progress: &ChainProgress,
) -> Result<Option<NaiveDateTime>> {
    if let Some(time) = progress.floor_time.get() {
        return Ok(Some(*time));
    }
    let start_block = ctx
        .chains
        .iter()
        .find(|chain| chain.chain_id == chain_id)
        .with_context(|| format!("chain {chain_id} is not configured"))?
        .start_block;
    let Some(time) = block_time(ctx, chain_id, start_block).await? else {
        return Ok(None);
    };
    Ok(Some(
        *progress.floor_time.get_or_init(|| async { time }).await,
    ))
}

/// A due row's position in the pass: the select's `ORDER BY`.
#[derive(Clone, Copy, Debug)]
struct DueKey {
    init_timestamp: NaiveDateTime,
    id: i64,
}

/// Up to `limit` `initiated` messages to `chain_id` sent at or after
/// `floor_time` whose stored deadline is strictly before `frontier_time` and
/// whose stored source is confirmed, oldest first, after `after`.
/// `init_timestamp` is naive UTC and so is `frontier_time`; the deadline is
/// stored in `extra` as RFC 3339 with a `Z`, so it is compared as a UTC
/// `timestamptz`. Counted rows (`stats_processed > 0`) are never touched.
///
/// A row whose stored source is provisional cannot expire (the fold needs a
/// confirmed source), so it is not selected: the job would restore its entry
/// on every tick for nothing. A row stored before legs carried a `safety` is
/// selected. A source confirmed in its entry but not flushed yet is found by
/// a later tick.
async fn select_due(
    ctx: &RunContext,
    chain_id: i64,
    floor_time: NaiveDateTime,
    frontier_time: NaiveDateTime,
    after: Option<DueKey>,
    limit: u64,
) -> Result<Vec<DueKey>> {
    // No index of its own (ADR-023): the scan walks the bridge's messages by
    // send time. The status is a literal, not a bind parameter, so a future
    // partial index on status can serve this select: the planner proves a
    // partial-index predicate only against constants.
    let sql = format!(
        r"SELECT id, init_timestamp
FROM crosschain_messages
WHERE bridge_id = $1
  AND dst_chain_id = $2
  AND status = '{initiated}'
  AND stats_processed = 0
  AND init_timestamp >= $3
  AND init_timestamp < $4
  AND (protocol_metadata #>> '{{op_interop,expiry_deadline}}')::timestamptz < $5
  AND COALESCE(protocol_metadata #>> '{{op_interop,source,safety}}', '{confirmed}') = '{confirmed}'
  AND ($7::timestamp IS NULL OR (init_timestamp, id) > ($7::timestamp, $8::bigint))
ORDER BY init_timestamp, id
LIMIT $6",
        initiated = MessageStatus::Initiated.to_value(),
        confirmed = OpInteropEventState::Confirmed.as_str(),
    );
    let rows = ctx
        .db
        .db
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            [
                ctx.bridge_id.into(),
                chain_id.into(),
                floor_time.into(),
                frontier_time.into(),
                frontier_time.and_utc().into(),
                i64::try_from(limit)
                    .context("expiry batch size does not fit i64")?
                    .into(),
                after.map(|key| key.init_timestamp).into(),
                after.map(|key| key.id).into(),
            ],
        ))
        .await
        .with_context(|| {
            format!(
                "failed to select the due OP interop messages (bridge {}, chain {chain_id})",
                ctx.bridge_id
            )
        })?;
    rows.iter()
        .map(|row| {
            Ok(DueKey {
                init_timestamp: row
                    .try_get("", "init_timestamp")
                    .context("failed to read a message send time")?,
                id: row
                    .try_get("", "id")
                    .context("failed to read a message id")?,
            })
        })
        .collect()
}

/// The fallback for rows with no buffer entry: the status moves directly. Only
/// an uncounted `initiated` row changes.
async fn expire_rows_directly(ctx: &RunContext, ids: &[i64]) -> Result<()> {
    ctx.db
        .db
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r"UPDATE crosschain_messages
SET status = $3::message_status
WHERE bridge_id = $1
  AND id = ANY($2)
  AND status::text = $4
  AND stats_processed = 0",
            [
                ctx.bridge_id.into(),
                ids.to_vec().into(),
                MessageStatus::Expired.to_value().into(),
                MessageStatus::Initiated.to_value().into(),
            ],
        ))
        .await
        .with_context(|| {
            format!(
                "failed to expire OP interop rows without a buffer entry (bridge {})",
                ctx.bridge_id
            )
        })?;
    Ok(())
}

/// How many of `ids` are `expired` now.
async fn count_expired(ctx: &RunContext, ids: &[i64]) -> Result<u64> {
    let row = ctx
        .db
        .db
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r"SELECT count(*) AS expired
FROM crosschain_messages
WHERE bridge_id = $1
  AND id = ANY($2)
  AND status::text = $3",
            [
                ctx.bridge_id.into(),
                ids.to_vec().into(),
                MessageStatus::Expired.to_value().into(),
            ],
        ))
        .await
        .context("failed to count the expired OP interop messages")?
        .context("the expired count returned no row")?;
    let count = row
        .try_get::<i64>("", "expired")
        .context("failed to read the expired count")?;
    u64::try_from(count).context("negative expired count")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy::rpc::types::Log;
    use interchain_indexer_entity::{
        bridges, crosschain_messages, indexer_checkpoints, indexer_failures, pending_messages,
        sea_orm_active_enums::{BridgeType, MessageStatus},
    };
    use pretty_assertions::assert_eq;
    use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

    use super::*;
    use crate::{
        InterchainDatabase,
        indexer::{
            failure_ledger::BlockRange,
            op_interop::{
                events::ReadMode,
                indexer::{
                    OpInteropIndexer,
                    tests::{
                        BRIDGE_ID, DESTINATION, SOURCE, feed, feed_overlay, in_block, message_0,
                        messages, new_buffer, op_interop, pending_count, run_context, send_batch,
                        setup,
                    },
                },
                test_fixtures::{relay_logs, send_calls},
            },
        },
        log_stream::test_support::HeadMockService,
        message_buffer::MessageBuffer,
        protocol_metadata::rfc3339_millis_z,
    };

    /// The block time of the send fixture's `SentMessage` (the `timestamp` of
    /// its `ExecutingMessage` identifier).
    const SEND_TS: i64 = 1_794_670_098;
    const WINDOW: i64 = 604_800;
    const DEADLINE: i64 = SEND_TS + WINDOW;
    const FRONTIER: u64 = 895_701;
    /// The block time of the destination's `start_block` (1) in `stand`.
    const FLOOR_TS: i64 = SEND_TS - 1000;

    fn utc(secs: i64) -> NaiveDateTime {
        DateTime::from_timestamp(secs, 0).unwrap().naive_utc()
    }

    struct Stand {
        db: InterchainDatabase,
        buffer: std::sync::Arc<MessageBuffer<Message>>,
        ctx: RunContext,
        mock: HeadMockService,
        _guard: blockscout_service_launcher::test_database::TestDbGuard,
    }

    /// Destination `DESTINATION` with a completed catch-up, no failure, its
    /// frontier at `FRONTIER` and `ts(FRONTIER)` = `frontier_ts`.
    async fn stand(name: &str, frontier_ts: i64) -> Stand {
        let (guard, db) = setup(name).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let mut ctx = run_context(&db, buffer.clone());
        let mock = HeadMockService::new(0, vec![]);
        for chain in &mut ctx.chains {
            chain.provider = mock.provider();
            chain.start_block = 1;
        }
        mock.set_block_timestamp(FRONTIER, frontier_ts as u64);
        mock.set_block_timestamp(1, FLOOR_TS as u64);
        ctx.progress[&DESTINATION]
            .sweep_frontier
            .store(FRONTIER, std::sync::atomic::Ordering::SeqCst);
        set_checkpoint(&db, 0, 0, 1000).await;
        Stand {
            db,
            buffer,
            ctx,
            mock,
            _guard: guard,
        }
    }

    async fn set_checkpoint(db: &InterchainDatabase, min: i64, max: i64, realtime: i64) {
        indexer_checkpoints::Entity::delete_many()
            .exec(db.db.as_ref())
            .await
            .unwrap();
        indexer_checkpoints::Entity::insert(indexer_checkpoints::ActiveModel {
            bridge_id: Set(BRIDGE_ID),
            chain_id: Set(DESTINATION),
            catchup_min_cursor: Set(min),
            catchup_max_cursor: Set(max),
            finality_cursor: Set(0),
            realtime_cursor: Set(realtime),
            ..Default::default()
        })
        .exec(db.db.as_ref())
        .await
        .unwrap();
    }

    async fn status_of(db: &InterchainDatabase, id: i64) -> MessageStatus {
        crosschain_messages::Entity::find()
            .filter(crosschain_messages::Column::Id.eq(id))
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("the row exists")
            .status
    }

    /// A canonical row with no buffer entry.
    async fn insert_row(
        db: &InterchainDatabase,
        id: i64,
        bridge_id: i32,
        dst_chain_id: i64,
        status: MessageStatus,
        deadline_ms: i64,
        stats_processed: i16,
    ) {
        let deadline = DateTime::from_timestamp_millis(deadline_ms).unwrap();
        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(bridge_id),
            status: Set(status),
            init_timestamp: Set(utc(SEND_TS)),
            src_chain_id: Set(SOURCE),
            dst_chain_id: Set(Some(dst_chain_id)),
            stats_processed: Set(stats_processed),
            protocol_metadata: Set(Some(serde_json::json!({
                "op_interop": {
                    "nonce": "0",
                    "expiry_deadline":
                        deadline.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                }
            }))),
            ..Default::default()
        })
        .exec(db.db.as_ref())
        .await
        .unwrap();
    }

    async fn feed_send(stand: &Stand) {
        feed(&stand.ctx, SOURCE, send_batch()).await;
        stand.buffer.run().await.unwrap();
    }

    /// Whether the buffer still holds message 0 hot.
    async fn entry_is_hot(stand: &Stand) -> bool {
        let id = message_0(&stand.db).await.expect("the row exists").id;
        stand.buffer.contains_hot(&Key::new(id, BRIDGE_ID as i16))
    }

    async fn assert_untouched(stand: &Stand) {
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Initiated
        );
        assert!(entry_is_hot(stand).await, "the entry stays");
    }

    fn expired(count: u64) -> ExpiryOutcome {
        ExpiryOutcome::Expired(count)
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_gate_and_the_strict_deadline() {
        let stand = stand("op_expiry_gate", DEADLINE + 1).await;
        feed_send(&stand).await;
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(
            op_interop(&row)["expiry_deadline"],
            rfc3339_millis_z(utc(DEADLINE))
        );

        // No checkpoint: the catch-up is unknown.
        indexer_checkpoints::Entity::delete_many()
            .exec(stand.db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            ExpiryOutcome::Gated
        );
        assert_untouched(&stand).await;

        // Catch-up not complete.
        set_checkpoint(&stand.db, 0, 500, 1000).await;
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            ExpiryOutcome::Gated
        );
        assert_untouched(&stand).await;

        // Complete, but a failed range is open.
        set_checkpoint(&stand.db, 0, 0, 1000).await;
        stand
            .db
            .record_indexer_failures(
                BRIDGE_ID,
                DESTINATION,
                &[(BlockRange { from: 10, to: 10 }, "test".to_string())],
            )
            .await
            .unwrap();
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            ExpiryOutcome::Gated
        );
        assert_untouched(&stand).await;
        indexer_failures::Entity::delete_many()
            .exec(stand.db.db.as_ref())
            .await
            .unwrap();

        // The frontier is 0.
        let progress = &stand.ctx.progress[&DESTINATION];
        progress
            .sweep_frontier
            .store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            ExpiryOutcome::Gated
        );
        // The node has no block at the frontier.
        progress
            .sweep_frontier
            .store(FRONTIER + 1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            ExpiryOutcome::Gated
        );
        progress
            .sweep_frontier
            .store(FRONTIER, std::sync::atomic::Ordering::SeqCst);
        assert_untouched(&stand).await;

        // `ts(F)` equal to the deadline: a relay at the deadline is valid.
        stand.mock.set_block_timestamp(FRONTIER, DEADLINE as u64);
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(0)
        );
        assert_untouched(&stand).await;

        // One second after: expired, the entry is gone from both tiers.
        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 1);
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(1)
        );
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_eq!(row.dst_tx_hash, None);
        assert_eq!(row.last_update_timestamp, None);
        assert_eq!(
            op_interop(&row)["expiry_deadline"],
            rfc3339_millis_z(utc(DEADLINE))
        );
        assert!(!entry_is_hot(&stand).await, "evicted from the hot tier");
        assert_eq!(pending_count(&stand.db).await, 0, "and from the cold tier");
        assert_eq!(row.stats_processed, 0, "expired is never counted");
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_messages_sent_before_the_scan_floor_stay_initiated() {
        // Sent one second before the start block's time: a relay below the
        // scan floor could not have been read, so it never expires.
        let before = stand("op_expiry_floor_before", DEADLINE + 1).await;
        feed_send(&before).await;
        before.mock.set_block_timestamp(1, SEND_TS as u64 + 1);
        assert_eq!(
            expire_chain(&before.ctx, DESTINATION).await.unwrap(),
            expired(0)
        );
        assert_untouched(&before).await;

        // Sent exactly at the start block's time: bounded, expires.
        let at = stand("op_expiry_floor_at", DEADLINE + 1).await;
        feed_send(&at).await;
        at.mock.set_block_timestamp(1, SEND_TS as u64);
        assert_eq!(
            expire_chain(&at.ctx, DESTINATION).await.unwrap(),
            expired(1)
        );
        assert_eq!(
            message_0(&at.db).await.unwrap().status,
            MessageStatus::Expired
        );

        // The floor is cached for the run: a later change is not seen.
        at.mock.set_block_timestamp(1, SEND_TS as u64 + 5);
        assert_eq!(
            at.ctx.progress[&DESTINATION].floor_time.get().copied(),
            Some(utc(SEND_TS))
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_missing_start_block_gates() {
        let mut stand = stand("op_expiry_floor_missing", DEADLINE + 1).await;
        feed_send(&stand).await;
        // The node has no block 2.
        for chain in &mut stand.ctx.chains {
            chain.start_block = 2;
        }
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            ExpiryOutcome::Gated
        );
        assert_untouched(&stand).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_relay_already_in_the_entry_wins() {
        for overlay in [false, true] {
            let stand = stand(
                if overlay {
                    "op_expiry_relay_overlay"
                } else {
                    "op_expiry_relay_confirmed"
                },
                DEADLINE + 1,
            )
            .await;
            feed_send(&stand).await;
            // Read, not flushed.
            if overlay {
                feed_overlay(&stand.ctx, DESTINATION, relay_logs()).await;
            } else {
                feed(&stand.ctx, DESTINATION, relay_logs()).await;
            }

            let outcome = expire_chain(&stand.ctx, DESTINATION).await.unwrap();

            let row = message_0(&stand.db).await.unwrap();
            if overlay {
                assert_eq!(row.status, MessageStatus::PendingFinality);
            } else {
                assert_eq!(row.status, MessageStatus::Completed);
                assert_eq!(pending_count(&stand.db).await, 0);
            }
            assert_eq!(outcome, expired(0), "the relay won: nothing expired");
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_runs_in_batches_until_nothing_is_left() {
        let stand = stand("op_expiry_batches", DEADLINE + 1).await;
        for call in send_calls() {
            feed(&stand.ctx, SOURCE, call).await;
        }
        stand.buffer.run().await.unwrap();
        assert_eq!(messages(&stand.db).await.len(), 2);

        let outcome = expire_chain_in_batches(&stand.ctx, DESTINATION, 1)
            .await
            .unwrap();

        assert_eq!(outcome, expired(2));
        for row in messages(&stand.db).await {
            assert_eq!(row.status, MessageStatus::Expired);
        }
        assert_eq!(pending_count(&stand.db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_rescan_keeps_expired_and_is_not_reselected() {
        let stand = stand("op_expiry_rescan", DEADLINE + 1).await;
        feed_send(&stand).await;
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(1)
        );

        // A rescan of the source block builds a fresh source-only entry.
        feed_send(&stand).await;

        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired,
            "the terminal guard keeps expired against an initiated flush"
        );
        assert!(entry_is_hot(&stand).await, "a fresh source-only entry");
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(0)
        );
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_scope_and_the_no_entry_fallback() {
        let stand = stand("op_expiry_scope", DEADLINE + 1).await;
        let t = DEADLINE * 1000 + 1000; // the frontier time in ms
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(BRIDGE_ID + 1),
            name: Set("Other".to_string()),
            r#type: Set(Some(BridgeType::OpInterop)),
            ..Default::default()
        })
        .exec(stand.db.db.as_ref())
        .await
        .unwrap();

        // In scope, with no entry: one millisecond on each side of `ts(F)`
        // and exactly at it.
        insert_row(
            &stand.db,
            1,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::Initiated,
            t - 1,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            2,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::Initiated,
            t,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            3,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::Initiated,
            t + 1,
            0,
        )
        .await;
        // Out of scope.
        insert_row(
            &stand.db,
            10,
            BRIDGE_ID + 1,
            DESTINATION,
            MessageStatus::Initiated,
            0,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            11,
            BRIDGE_ID,
            SOURCE,
            MessageStatus::Initiated,
            0,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            12,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::PendingFinality,
            0,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            13,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::Completed,
            0,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            14,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::Invalidated,
            0,
            0,
        )
        .await;
        insert_row(
            &stand.db,
            15,
            BRIDGE_ID,
            DESTINATION,
            MessageStatus::Initiated,
            0,
            1,
        )
        .await;

        let outcome = expire_chain(&stand.ctx, DESTINATION).await.unwrap();

        assert_eq!(outcome, expired(1));
        assert_eq!(status_of(&stand.db, 1).await, MessageStatus::Expired);
        assert_eq!(status_of(&stand.db, 2).await, MessageStatus::Initiated);
        assert_eq!(status_of(&stand.db, 3).await, MessageStatus::Initiated);
        for (id, status) in [
            (10, MessageStatus::Initiated),
            (11, MessageStatus::Initiated),
            (12, MessageStatus::PendingFinality),
            (13, MessageStatus::Completed),
            (14, MessageStatus::Invalidated),
            (15, MessageStatus::Initiated),
        ] {
            assert_eq!(status_of(&stand.db, id).await, status, "row {id}");
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_head_error_changes_nothing_and_recovers() {
        let stand = stand("op_expiry_head_error", DEADLINE + 1).await;
        feed_send(&stand).await;

        stand.mock.set_block_error(true);
        let err = expire_chain(&stand.ctx, DESTINATION)
            .await
            .expect_err("the head request fails");
        assert_eq!(err.stage, "head");
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Initiated
        );

        // `tick` reports it and goes on.
        let report = tick(&stand.ctx).await;
        assert!(report.failures.contains(&(DESTINATION, "head")));

        stand.mock.set_block_error(false);
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(1)
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_window_setting_flows_into_the_deadline() {
        let (_guard, db) = setup("op_expiry_window_setting").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let mut ctx = run_context(&db, buffer.clone());
        ctx.settings.expiry_window_secs = Duration::from_secs(3600);

        let logs: Vec<Log> = send_batch();
        OpInteropIndexer::process_batch(&ctx, SOURCE, &logs, ReadMode::Confirmed)
            .await
            .unwrap_or_else(|err| panic!("process_batch failed: {:#}", err.error));
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(
            op_interop(&row)["expiry_deadline"],
            rfc3339_millis_z(utc(SEND_TS + 3600))
        );
    }

    /// Send -> clock expiry (the job) -> `MessageExpired` -> `RefundETH`: the
    /// status stays `expired`, and the two late events reach the stored row
    /// through the detached-evidence channel, each in a fresh entry.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_then_late_message_expired_and_refund_attach_to_the_row() {
        use crate::indexer::op_interop::indexer::tests::{
            late_expire, late_refund, late_send, message_0_key,
        };

        // The expiry fixture's send is 62 seconds after the base fixture's.
        let send_ts = SEND_TS + 62;
        let stand = stand("op_expiry_then_late_facts", send_ts + WINDOW + 1).await;
        let hot = |stand: &Stand| stand.buffer.contains_hot(&message_0_key());

        feed(&stand.ctx, SOURCE, late_send()).await;
        stand.buffer.run().await.unwrap();
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(1)
        );
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert!(!hot(&stand), "the clock job evicted the entry");
        let created_at = row.created_at;

        // 8+ days later: a fresh entry with no source.
        feed(&stand.ctx, SOURCE, late_expire()).await;
        assert!(hot(&stand), "a fresh entry holds the fact");
        stand.buffer.run().await.unwrap();
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_eq!(op_interop(&row)["message_expired"]["block_number"], 498_953);
        assert!(op_interop(&row).get("refund").is_none());
        assert!(op_interop(&row)["source"].is_object());
        assert!(!hot(&stand), "the evidence-only entry is resolved");
        assert_eq!(pending_count(&stand.db).await, 0);

        feed(&stand.ctx, SOURCE, late_refund()).await;
        stand.buffer.run().await.unwrap();
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_eq!(op_interop(&row)["refund"]["log_index"], 5);
        assert_eq!(
            op_interop(&row)["message_expired"]["log_index"],
            3,
            "the earlier attribute survives the later patch"
        );
        assert!(!hot(&stand));
        assert_eq!(pending_count(&stand.db).await, 0);
        assert_eq!(
            messages(&stand.db).await.len(),
            1,
            "no second canonical row"
        );
        assert_eq!(row.created_at, created_at);
        assert_eq!(row.stats_processed, 0);

        // A replay of every batch changes nothing.
        let before = messages(&stand.db).await;
        for logs in [late_send(), late_expire(), late_refund()] {
            feed(&stand.ctx, SOURCE, logs).await;
        }
        stand.buffer.run().await.unwrap();
        let after = messages(&stand.db).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].status, MessageStatus::Expired);
        assert_eq!(after[0].protocol_metadata, before[0].protocol_metadata);
        assert_eq!(after[0].created_at, created_at);
        assert_eq!(pending_count(&stand.db).await, 0);
    }

    /// A second send, one second after message 0, confirmed: due at
    /// `DEADLINE + 1`.
    fn later_send() -> Vec<Log> {
        let first = send_batch()[0].block_number.unwrap();
        in_block(
            send_calls().remove(1),
            0xD1,
            Some(first + 1),
            Some((SEND_TS + 1) as u64),
        )
    }

    async fn id_sent_at(db: &InterchainDatabase, secs: i64) -> i64 {
        messages(db)
            .await
            .into_iter()
            .find(|row| row.init_timestamp == utc(secs))
            .expect("the row exists")
            .id
    }

    /// The `version` of a message's `pending_messages` payload.
    async fn pending_version(db: &InterchainDatabase, id: i64) -> u64 {
        let row = pending_messages::Entity::find_by_id((id, BRIDGE_ID))
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("the entry is persisted");
        row.payload["version"].as_u64().expect("a version")
    }

    /// An entry holds a clock fact from before its source was retracted (the
    /// rule before 2026-12-07 kept the first fact whatever the source). The
    /// source is re-included 10 s later, so its deadline moves past the held
    /// fact; a later frontier still expires it.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_reincluded_source_expires_against_a_later_frontier() {
        let stand = stand("op_expiry_reincluded_source", DEADLINE + 1).await;
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        stand.buffer.run().await.unwrap();
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(0),
            "a provisional source cannot expire"
        );
        let id = message_0(&stand.db).await.unwrap().id;
        let held = ClockExpiry {
            frontier_block: FRONTIER,
            frontier_timestamp: utc(DEADLINE + 1),
            provisional: false,
        };
        stand
            .ctx
            .expiry
            .alter_existing_durably(
                &stand.buffer,
                &[Key::new(id, BRIDGE_ID as i16)],
                |message: &mut Message| {
                    message.clock_expiry = Some(held);
                    (true, QueueAdjust::Follow)
                },
            )
            .await
            .unwrap();

        // The source block is replaced; the same send lands 10 s later.
        super::super::sweep::sweep(&stand.ctx, SOURCE, 498_922)
            .await
            .unwrap();
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Invalidated
        );
        feed(
            &stand.ctx,
            SOURCE,
            in_block(
                send_batch(),
                0xC1,
                Some(498_932),
                Some((SEND_TS + 10) as u64),
            ),
        )
        .await;
        stand.buffer.run().await.unwrap();
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(
            op_interop(&row)["expiry_deadline"],
            rfc3339_millis_z(utc(DEADLINE + 10))
        );

        // The destination passes the new deadline.
        stand.ctx.progress[&DESTINATION]
            .sweep_frontier
            .store(FRONTIER + 20, std::sync::atomic::Ordering::SeqCst);
        stand
            .mock
            .set_block_timestamp(FRONTIER + 20, (DEADLINE + 20) as u64);
        assert_eq!(
            expire_chain(&stand.ctx, DESTINATION).await.unwrap(),
            expired(1)
        );
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
    }

    /// A row whose stored source is provisional (here: its confirmed read
    /// failed, while a later block of the source chain was read) is not
    /// selected, so it does not hold back a later due message.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_provisional_source_is_not_selected() {
        let stand = stand("op_expiry_provisional_not_selected", DEADLINE + 100).await;
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        let first = send_batch()[0].block_number.unwrap();
        stand
            .db
            .record_indexer_failures(
                BRIDGE_ID,
                SOURCE,
                &[(
                    BlockRange {
                        from: first,
                        to: first,
                    },
                    "source batch failed".into(),
                )],
            )
            .await
            .unwrap();
        feed(&stand.ctx, SOURCE, later_send()).await;
        stand.buffer.run().await.unwrap();
        let later = id_sent_at(&stand.db, SEND_TS + 1).await;
        let due = select_due(
            &stand.ctx,
            DESTINATION,
            utc(FLOOR_TS),
            utc(DEADLINE + 100),
            None,
            EXPIRY_BATCH,
        )
        .await
        .unwrap();
        assert_eq!(
            due.iter().map(|due| due.id).collect::<Vec<_>>(),
            vec![later],
            "the provisional source is not selected"
        );

        assert_eq!(
            expire_chain_in_batches(&stand.ctx, DESTINATION, 1)
                .await
                .unwrap(),
            expired(1)
        );
        assert_eq!(status_of(&stand.db, later).await, MessageStatus::Expired);
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Initiated
        );
    }

    /// A selected row that cannot expire (its stored source has no `safety`,
    /// as before legs carried one, but its entry's source is provisional)
    /// neither hides the rows after it in the pass nor is re-versioned on
    /// every tick: the entry's `u16` version would overflow after ~45 days of
    /// one-minute ticks.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_row_that_cannot_expire_neither_blocks_the_pass_nor_is_touched() {
        let stand = stand("op_expiry_keyset_pass", DEADLINE + 100).await;
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        feed(&stand.ctx, SOURCE, later_send()).await;
        stand.buffer.run().await.unwrap();
        let stuck = message_0(&stand.db).await.unwrap().id;
        let later = id_sent_at(&stand.db, SEND_TS + 1).await;
        stand
            .db
            .db
            .execute_unprepared(&format!(
                "UPDATE crosschain_messages \
                 SET protocol_metadata = protocol_metadata #- '{{op_interop,source,safety}}' \
                 WHERE id = {stuck}"
            ))
            .await
            .unwrap();
        // The unsettled entry was written through at its flush.
        let version = pending_version(&stand.db, stuck).await;

        assert_eq!(
            expire_chain_in_batches(&stand.ctx, DESTINATION, 1)
                .await
                .unwrap(),
            expired(1),
            "the pass goes on past a batch that expired nothing"
        );
        assert_eq!(status_of(&stand.db, later).await, MessageStatus::Expired);
        assert_eq!(status_of(&stand.db, stuck).await, MessageStatus::Initiated);

        for _ in 0..3 {
            assert_eq!(
                expire_chain_in_batches(&stand.ctx, DESTINATION, 1)
                    .await
                    .unwrap(),
                expired(0)
            );
        }
        assert_eq!(
            pending_version(&stand.db, stuck).await,
            version,
            "an entry the fact cannot expire is not touched"
        );
        assert_eq!(status_of(&stand.db, stuck).await, MessageStatus::Initiated);
    }

    /// The job's own steps, with a maintenance cycle and a re-read of the
    /// source block between `select_due` and the alter: the clock fact lands
    /// in a source-only leftover of a message that completed meanwhile. The
    /// upsert guard keeps `completed` (ADR-023, decision 10).
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_never_turns_a_completed_message_expired() {
        let stand = stand("op_expiry_completed_stays", DEADLINE + 1).await;
        feed_send(&stand).await;
        // The relay is read, not flushed yet.
        feed(&stand.ctx, DESTINATION, relay_logs()).await;
        let due = select_due(
            &stand.ctx,
            DESTINATION,
            utc(FLOOR_TS),
            utc(DEADLINE + 1),
            None,
            EXPIRY_BATCH,
        )
        .await
        .unwrap();
        assert_eq!(due.len(), 1, "still initiated in the database");

        // A maintenance cycle completes, counts and evicts the message.
        stand.buffer.run().await.unwrap();
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed);
        let stats_processed = row.stats_processed;
        // A retry or rescan of the source block leaves a source-only entry.
        feed_send(&stand).await;

        // The job goes on with what it selected.
        let fact = ClockExpiry {
            frontier_block: FRONTIER,
            frontier_timestamp: utc(DEADLINE + 1),
            provisional: false,
        };
        let keys: Vec<Key> = due
            .iter()
            .map(|due| Key::new(due.id, BRIDGE_ID as i16))
            .collect();
        stand
            .ctx
            .expiry
            .alter_existing_durably(&stand.buffer, &keys, |message: &mut Message| {
                (message.prove_clock_expiry(fact), QueueAdjust::Follow)
            })
            .await
            .unwrap();
        stand.buffer.run().await.unwrap();

        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed);
        assert_eq!(row.stats_processed, stats_processed);
        assert!(row.dst_tx_hash.is_some(), "the destination stays");
    }
}
