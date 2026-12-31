// SPDX-License-Identifier: LicenseRef-Blockscout

//! The optimistic overlay loop (ADR-022): per chain, reads the unsafe window
//! above the confirmed stream, hands it to the indexer as provisional, and
//! runs the confirmation sweep. It is not a scanner of record: it writes no
//! checkpoint and no failure row. A failed step is counted, and the next tick
//! repeats it, except for logs that could not be processed: the confirmed stream
//! delivers those later.
//!
//! It also follows reorgs of the unsafe chain (ADR-026): it remembers the hashes
//! of the heads it has seen, and when one was replaced it reads the heights above
//! the last common one again and retracts the rows of the replaced blocks.

use std::collections::{BTreeMap, HashSet};

use alloy::{
    eips::BlockNumHash,
    network::Ethereum,
    primitives::B256,
    providers::{DynProvider, Provider},
    rpc::types::Log,
};
use anyhow::Context;

use crate::{
    indexer::{failure_ledger::interval::narrowed_width, metrics::LOG_STREAM_HEAD_BLOCK},
    log_stream::{
        block_hash, fetch_logs, fetch_logs_on_chain, is_get_logs_error_silent, resolve_head_block,
        widened_width,
    },
    message_buffer::{LedgerEvent, op_interop_events_in_range},
    protocol_metadata::OpInteropEventState,
    secret::sanitize_transport_error,
};

use super::{
    CONFIRMATION_TAG,
    events::ReadMode,
    finality::ledger_key,
    indexer::{ChainProgress, OpInteropChainConfig, OpInteropIndexer, RunContext},
    metrics::{OP_INTEROP_OVERLAY_ERRORS_TOTAL, OP_INTEROP_UNSAFE_REORGS_TOTAL},
    sweep::{SweepOutcome, retract, sweep},
};

/// The overlay's current run of contiguous applied blocks (ADR-022, ADR-023).
/// Every block in `start..=end` was applied by `process_batch(Overlay)`
/// returning `Ok`; logs at or below the confirmed reach were left to the
/// confirmed stream, and the run starts above that reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OverlayRun {
    pub(super) start: u64,
    pub(super) end: u64,
    /// `ts(end)`, known only when `end` was the `latest` head of the tick that extended it.
    pub(super) end_time: Option<chrono::NaiveDateTime>,
}

/// What step 7 of one tick applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AppliedTick {
    /// `max(from, reach + 1)`, with the reach read under the lock in step 7.
    pub(super) applied_from: u64,
    pub(super) to: u64,
    /// `Some(ts(head))` when `to == head`, else `None`.
    pub(super) end_time: Option<chrono::NaiveDateTime>,
    /// `process_batch` returned `Ok` (or there were no logs) and no fetched
    /// log lacked a block number.
    pub(super) clean: bool,
}

pub(super) fn after_tick(run: Option<OverlayRun>, tick: AppliedTick) -> Option<OverlayRun> {
    if !tick.clean || tick.applied_from > tick.to {
        return None; // a cut; the next good tick starts a new run above `to`
    }
    match run {
        Some(run) if run.end.checked_add(1) == Some(tick.applied_from) => Some(OverlayRun {
            start: run.start,
            end: tick.to,
            end_time: tick.end_time,
        }),
        _ => Some(OverlayRun {
            start: tick.applied_from,
            end: tick.to,
            end_time: tick.end_time,
        }),
    }
}

/// `U` and `ts(U)` when the run joins the confirmed frontier: no block lies
/// between `frontier` and the run, the run reaches above `frontier`, and
/// `ts(run.end)` is known. `None` means "use the frontier".
pub(super) fn coverage_clock(
    frontier: u64,
    run: Option<OverlayRun>,
) -> Option<(u64, chrono::NaiveDateTime)> {
    let run = run?;
    (run.start <= frontier.saturating_add(1) && run.end > frontier)
        .then_some(run.end)
        .zip(run.end_time)
}

/// The minimal decode of a block, as `log_stream`'s `HeadBlock` does: a
/// Lagoon block carries a transaction type alloy's types do not decode.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LatestHeader {
    number: alloy::primitives::U64,
    hash: B256,
    parent_hash: B256,
    timestamp: alloy::primitives::U64,
}

impl LatestHeader {
    fn block(&self) -> BlockNumHash {
        BlockNumHash::new(self.number.to(), self.hash)
    }
}

/// `eth_getBlockByNumber("latest", false)`: the head and its block time (naive
/// UTC). `None` when the node answers `null`.
async fn resolve_latest_header(
    provider: &DynProvider<Ethereum>,
) -> anyhow::Result<Option<(LatestHeader, chrono::NaiveDateTime)>> {
    let block: Option<LatestHeader> = provider
        .raw_request("eth_getBlockByNumber".into(), ("latest", false))
        .await
        .context("failed to fetch the latest block")?;
    block
        .map(|block| {
            let secs = i64::try_from(block.timestamp.to::<u64>())
                .context("latest block timestamp does not fit i64")?;
            let time = chrono::DateTime::from_timestamp(secs, 0)
                .with_context(|| format!("latest block timestamp {secs} is out of range"))?
                .naive_utc();
            Ok((block, time))
        })
        .transpose()
}

/// What survives between ticks of one chain's overlay. Not persisted: after
/// a restart the first tick starts above the confirmation tag head.
///
/// The invariant (ADR-026): for every height above the reach that was read,
/// `heads` holds a head at or above it that was seen before the read, or held one
/// that was replaced since. So:
///
/// - while a remembered head is still on the chain, every height at or below it
///   holds the block that was read;
/// - once no remembered head is above the current one, a row above the current
///   head is of a replaced block.
///
/// One tick speaks about one fork: with `detect_unsafe_reorgs` on, every block
/// hash and every log comes from a node that has the block `latest` named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OverlayState {
    /// The next height to read; `None`: start above the confirmation tag head.
    pub(super) next_from: Option<u64>,
    /// The `latest` heads seen above the reach, number to hash, all on one chain.
    heads: BTreeMap<u64, B256>,
    /// Blocks per read: halved after a refused read, doubled after a good one.
    width: u64,
}

impl OverlayState {
    fn new(batch_size: u64) -> Self {
        Self {
            next_from: None,
            heads: BTreeMap::new(),
            width: batch_size,
        }
    }
}

/// Step 3: drops the remembered heads that were replaced and remembers the new
/// one. `false` ends the tick.
async fn compare_heads(
    ctx: &RunContext,
    chain: &OpInteropChainConfig,
    progress: &ChainProgress,
    state: &mut OverlayState,
    latest: &LatestHeader,
) -> bool {
    let (bridge_id, chain_id) = (ctx.bridge_id, chain.chain_id);
    let head = latest.number.to::<u64>();
    let seen = state.heads.len();
    let compare = drop_replaced_heads(&chain.provider, state, latest);
    let Some(compared) = ctx.stop.run_until_cancelled(compare).await else {
        return false;
    };
    // Also when the search then ended with an error.
    if state.heads.len() < seen {
        // The run claims heights that were read from replaced blocks.
        progress.update_overlay_run(|_| None);
        OP_INTEROP_UNSAFE_REORGS_TOTAL
            .with_label_values(&[&bridge_id.to_string(), &chain_id.to_string()])
            .inc();
        tracing::info!(
            bridge_id,
            chain_id,
            head,
            head_hash = %latest.hash,
            next_from = state.next_from,
            "overlay found a replaced unsafe block"
        );
    }

    // Heights at or below the reach are the confirmed stream's. Not before the
    // search: a head the reach has just passed can be the only one that shows
    // the reorg. Also when the search failed: a head the node has no answer for
    // must not stop the overlay for longer than until `safe` passes it.
    let reach = *progress.confirmed_reach.lock().await;
    state.heads = state.heads.split_off(&reach.saturating_add(1));
    if let Err(err) = compared {
        step_failed(ctx, chain_id, "head", &err);
        return false;
    }
    if let Some((top, _)) = state.heads.last_key_value()
        && *top > head
    {
        tracing::debug!(
            bridge_id,
            chain_id,
            head,
            top,
            "overlay waits for the chain to pass the heads it has seen"
        );
        return false;
    }
    // Before the read: see the invariant of `OverlayState`.
    state.heads.insert(head, latest.hash);
    true
}

/// Drops the remembered heads that are not on the chain any more and moves
/// `next_from` back to just above the highest one left. With none left the
/// overlay starts again above the confirmation tag head.
///
/// The number of heads dropped without a check doubles, so a reorg of n heads
/// costs about log2(n) requests, and at most twice the heights are read again.
async fn drop_replaced_heads(
    provider: &DynProvider<Ethereum>,
    state: &mut OverlayState,
    latest: &LatestHeader,
) -> anyhow::Result<()> {
    let head = latest.number.to::<u64>();
    let mut skip = 0u64;
    while let Some((&number, &hash)) = state.heads.range(..=head).next_back() {
        let canonical = match head - number {
            0 => latest.hash,
            1 => latest.parent_hash,
            _ => block_hash(provider, number, latest.block()).await?,
        };
        if canonical == hash {
            break;
        }
        // Everything above a replaced block is replaced too.
        state.heads.retain(|seen, _| *seen < number);
        for _ in 0..skip {
            state.heads.pop_last();
        }
        skip = 2 * skip + 1;
        let kept = state.heads.last_key_value().map(|(kept, _)| *kept);
        state.next_from = kept.and_then(|kept| Some(state.next_from?.min(kept + 1)));
    }
    Ok(())
}

/// One clean read, for the settle step.
struct Answer {
    /// Above the reach.
    from: u64,
    to: u64,
    head: BlockNumHash,
    /// The blocks the answer holds a log of.
    blocks: HashSet<B256>,
}

/// Step 8: retracts the provisional rows this read proves gone. `false` ends the
/// tick, and the range is read again.
async fn settle(ctx: &RunContext, chain: &OpInteropChainConfig, answer: &Answer) -> bool {
    let (bridge_id, chain_id) = (ctx.bridge_id, chain.chain_id);
    let gone = async {
        let from = i64::try_from(answer.from).context("block number does not fit i64")?;
        let rows = op_interop_events_in_range(
            ctx.db.db.as_ref(),
            bridge_id,
            chain_id,
            OpInteropEventState::Provisional,
            from,
            i64::MAX,
        )
        .await
        .context("failed to select the provisional OP interop rows")?;
        gone_rows(&chain.provider, rows, answer).await
    };
    // Only reads up to here; the retraction runs to its end.
    let Some(gone) = ctx.stop.run_until_cancelled(gone).await else {
        return false;
    };
    let retracted = match gone {
        Ok(gone) => retract(ctx, chain_id, &gone).await,
        Err(err) => Err(err),
    };
    match retracted {
        Ok(outcome) => {
            if outcome.retracted > 0 {
                tracing::info!(
                    bridge_id,
                    chain_id,
                    from_block = answer.from,
                    to_block = answer.to,
                    head = answer.head.number,
                    retracted = outcome.retracted,
                    "overlay retracted the rows of replaced blocks"
                );
            }
            true
        }
        Err(err) => {
            step_failed(ctx, chain_id, "settle", &err);
            false
        }
    }
}

/// Those of the provisional `rows` (lowest block first) whose block is not on
/// the chain: they are above the head, or the canonical block at their height is
/// another one, or they are at or above such a row. Asks for one block hash,
/// unless the node left out logs of blocks that still exist.
async fn gone_rows(
    provider: &DynProvider<Ethereum>,
    rows: Vec<LedgerEvent>,
    answer: &Answer,
) -> anyhow::Result<Vec<LedgerEvent>> {
    // Above the head: see the invariant of `OverlayState`.
    let mut gone_from = answer.head.number + 1;
    let mut gone = Vec::new();
    for row in rows {
        let number = u64::try_from(row.block_number).context("negative block number")?;
        let (hash, _) = ledger_key(&row)?;
        let waits_for_its_read = answer.to < number && number <= answer.head.number;
        if waits_for_its_read || answer.blocks.contains(&hash) {
            continue;
        }
        if number < gone_from {
            if block_hash(provider, number, answer.head).await? == hash {
                continue; // the node left the log out
            }
            gone_from = number;
        }
        gone.push(row);
    }
    Ok(gone)
}

/// What one tick did, for tests and logs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TickReport {
    pub(super) swept: Option<SweepOutcome>,
    /// The `eth_getLogs` range read, if any.
    pub(super) read: Option<(u64, u64)>,
    /// Logs passed to `process_batch` after the reach filter.
    pub(super) processed_logs: usize,
}

/// One chain's overlay. Ticks every `pull_interval_ms`
/// (`MissedTickBehavior::Delay`) until the stop, at which it returns.
pub(super) async fn run_chain(ctx: RunContext, chain_id: i64) {
    let mut interval = tokio::time::interval(ctx.settings.pull_interval_ms);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut state = OverlayState::new(ctx.settings.batch_size);
    loop {
        if ctx
            .stop
            .run_until_cancelled(interval.tick())
            .await
            .is_none()
        {
            return;
        }
        tick(&ctx, chain_id, &mut state).await;
    }
}

fn count_error(ctx: &RunContext, chain_id: i64, stage: &str) {
    OP_INTEROP_OVERLAY_ERRORS_TOTAL
        .with_label_values(&[&ctx.bridge_id.to_string(), &chain_id.to_string(), stage])
        .inc();
}

/// Logs and counts a failure of step 3 or 8. A node that is behind or on another
/// fork is expected behind a balancer, so it is no warning.
fn step_failed(ctx: &RunContext, chain_id: i64, stage: &str, err: &anyhow::Error) {
    let bridge_id = ctx.bridge_id;
    let text = sanitize_transport_error(err);
    if is_get_logs_error_silent(err) {
        tracing::debug!(
            err = %text,
            bridge_id,
            chain_id,
            stage,
            "the node that answered the overlay is behind or on another fork; the next tick repeats the step"
        );
    } else {
        tracing::warn!(
            err = %text,
            bridge_id,
            chain_id,
            stage,
            "an overlay step failed; the next tick repeats it"
        );
    }
    count_error(ctx, chain_id, stage);
}

/// One tick (ADR-022, ADR-026). Never returns an error: every failure is logged
/// with bridge and chain, counted in `OP_INTEROP_OVERLAY_ERRORS_TOTAL` by
/// `stage`, and ends the tick.
pub(super) async fn tick(ctx: &RunContext, chain_id: i64, state: &mut OverlayState) -> TickReport {
    let bridge_id = ctx.bridge_id;
    let mut report = TickReport::default();
    let (Some(chain), Some(progress)) = (
        ctx.chains.iter().find(|chain| chain.chain_id == chain_id),
        ctx.progress.get(&chain_id),
    ) else {
        tracing::error!(
            bridge_id,
            chain_id,
            "overlay tick for an unconfigured chain"
        );
        return report;
    };
    let provider = &chain.provider;

    // 1. Sweep. The read below does not depend on it.
    let frontier = progress
        .sweep_frontier
        .load(std::sync::atomic::Ordering::SeqCst);
    match sweep(ctx, chain_id, frontier).await {
        Ok(outcome) => report.swept = Some(outcome),
        Err(err) => {
            tracing::warn!(err = ?err, bridge_id, chain_id, frontier, "overlay sweep failed");
            count_error(ctx, chain_id, "sweep");
        }
    }

    // 2. Latest.
    let latest = resolve_latest_header(provider);
    let Some(latest) = ctx.stop.run_until_cancelled(latest).await else {
        return report;
    };
    let (latest, head_time) = match latest {
        Ok(Some((latest, head_time))) => {
            LOG_STREAM_HEAD_BLOCK
                .with_label_values(&[&bridge_id.to_string(), &chain_id.to_string(), "latest"])
                .set(latest.number.to::<u64>() as f64);
            (latest, head_time)
        }
        Ok(None) => {
            tracing::debug!(bridge_id, chain_id, "the latest block is not available yet");
            count_error(ctx, chain_id, "head");
            return report;
        }
        Err(err) => {
            tracing::warn!(
                err = %sanitize_transport_error(&err),
                bridge_id,
                chain_id,
                "overlay could not resolve the latest block"
            );
            count_error(ctx, chain_id, "head");
            return report;
        }
    };

    let head = latest.number.to::<u64>();

    // 3. Compare the chain with the heads seen before.
    if ctx.settings.detect_unsafe_reorgs
        && !compare_heads(ctx, chain, progress, state, &latest).await
    {
        return report;
    }

    // 4. First tick after a start, or every remembered head was replaced: start
    // above the confirmation tag head.
    let next_from = match state.next_from {
        Some(next_from) => next_from,
        None => {
            let tag = CONFIRMATION_TAG;
            let tag_head = resolve_head_block(provider, tag);
            let Some(tag_head) = ctx.stop.run_until_cancelled(tag_head).await else {
                return report;
            };
            match tag_head {
                Ok(Some(tag_head)) => {
                    let next_from = tag_head.saturating_add(1);
                    state.next_from = Some(next_from);
                    tracing::info!(
                        bridge_id,
                        chain_id,
                        next_from,
                        "overlay starts above the confirmation tag head"
                    );
                    next_from
                }
                Ok(None) => {
                    tracing::debug!(
                        bridge_id,
                        chain_id,
                        confirmation_block_tag = tag.as_str(),
                        "the confirmation tag head is not available yet"
                    );
                    count_error(ctx, chain_id, "head");
                    return report;
                }
                Err(err) => {
                    tracing::warn!(
                        err = %sanitize_transport_error(&err),
                        bridge_id,
                        chain_id,
                        confirmation_block_tag = tag.as_str(),
                        "overlay could not resolve the confirmation tag head"
                    );
                    count_error(ctx, chain_id, "head");
                    return report;
                }
            }
        }
    };

    // 5. Range.
    let reach = *progress.confirmed_reach.lock().await;
    let from = next_from.max(reach.saturating_add(1));
    if from > head {
        tracing::debug!(
            bridge_id,
            chain_id,
            from,
            head,
            "overlay has nothing to read"
        );
        return report;
    }
    let to = head.min(from.saturating_add(state.width.saturating_sub(1)));
    tracing::info!(
        bridge_id,
        chain_id,
        from_block = from,
        to_block = to,
        size =? (to - from + 1),
        "scanning OVERLAY  logs"
    );

    // 6. Fetch, no lock held.
    let filter = match ctx.registry.filter_for_chain(chain_id) {
        Ok(filter) => filter,
        Err(err) => {
            tracing::warn!(err = ?err, bridge_id, chain_id, "overlay has no log filter");
            count_error(ctx, chain_id, "fetch");
            return report;
        }
    };
    let fetch = async {
        if ctx.settings.detect_unsafe_reorgs {
            fetch_logs_on_chain(provider, &filter, from, to, latest.block()).await
        } else {
            fetch_logs(provider.clone(), &filter, from, to).await
        }
    };
    let Some(fetched) = ctx.stop.run_until_cancelled(fetch).await else {
        return report;
    };
    let logs: Vec<Log> = match fetched {
        Ok(logs) => logs,
        Err(err) => {
            if is_get_logs_error_silent(&err) {
                tracing::debug!(
                    err = %sanitize_transport_error(&err), bridge_id, chain_id, from, to,
                    "overlay logs are not available at the reported latest block yet"
                );
            } else {
                state.width = narrowed_width(state.width);
                tracing::warn!(err = %sanitize_transport_error(&err), bridge_id, chain_id, from, to, next_window = state.width, "overlay failed to fetch logs");
            }
            count_error(ctx, chain_id, "fetch");
            return report;
        }
    };
    report.read = Some((from, to));
    state.width = widened_width(state.width, ctx.settings.batch_size);
    tracing::debug!(
        bridge_id,
        chain_id,
        from,
        to,
        count = logs.len(),
        "overlay read a range"
    );

    // 7. Process, under the reach lock: the confirmed stream raises the reach
    // before it writes, so a log at or below it is its own.
    if ctx.stop.is_cancelled() {
        return report;
    }
    let missing_block = logs.iter().any(|log| log.block_number.is_none());
    let blocks: HashSet<B256> = logs.iter().filter_map(|log| log.block_hash).collect();
    let (applied_from, clean) = {
        let reach = progress.confirmed_reach.lock().await;
        let applied_from = from.max(reach.saturating_add(1));
        let logs: Vec<Log> = logs
            .into_iter()
            .filter(|log| log.block_number.is_some_and(|number| number > *reach))
            .collect();
        report.processed_logs = logs.len();
        let ok = if logs.is_empty() {
            true
        } else {
            match OpInteropIndexer::process_batch(ctx, chain_id, &logs, ReadMode::Overlay).await {
                Ok(_) => true,
                Err(err) => {
                    tracing::warn!(
                        err = ?err.error,
                        bridge_id,
                        chain_id,
                        from,
                        to,
                        "overlay failed to process logs"
                    );
                    count_error(ctx, chain_id, "process");
                    false
                }
            }
        };
        let clean = ok && !missing_block;
        progress.update_overlay_run(|run| {
            after_tick(
                run,
                AppliedTick {
                    applied_from,
                    to,
                    end_time: (to == head).then_some(head_time),
                    clean,
                },
            )
        });
        (applied_from, clean)
    };

    // 8. Settle the range.
    if clean && ctx.settings.detect_unsafe_reorgs {
        let answer = Answer {
            from: applied_from,
            to,
            head: latest.block(),
            blocks,
        };
        if !settle(ctx, chain, &answer).await {
            return report;
        }
    }

    // 9.
    state.next_from = Some(to.saturating_add(1));
    report
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy::primitives::U64;
    use interchain_indexer_entity::{op_interop_events, sea_orm_active_enums::MessageStatus};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::{
        InterchainDatabase,
        indexer::{
            op_interop::{
                indexer::tests::{
                    BRIDGE_ID, DESTINATION, SOURCE, assert_status_matches_fold, feed, feed_overlay,
                    in_block, ledger, ledger_lock_waiters, lock_ledger, message_0, messages,
                    new_buffer, run_context, send_batch, setup, wait_for_ledger_lock_waiters,
                },
                test_fixtures::{foreign_read, relay_logs},
            },
            range_driver::RangeProcessor,
        },
        log_stream::{
            LogBatch, ScanDirection,
            test_support::{HeadMockService, LogsGate, ScriptedLogs, TaggedHead, fork_hash},
        },
        message_buffer::MessageBuffer,
    };

    /// Both chains on `mock` and `batch_size` 100. The
    /// `DESTINATION` reach and frontier are `895_600`.
    async fn overlay_context(
        db: &InterchainDatabase,
        buffer: std::sync::Arc<MessageBuffer<super::super::types::Message>>,
        mock: &HeadMockService,
    ) -> RunContext {
        let mut ctx = run_context(db, buffer);
        for chain in &mut ctx.chains {
            chain.provider = mock.provider();
        }
        ctx.settings.batch_size = 100;
        ctx.progress[&DESTINATION].reset(895_600).await;
        ctx
    }

    fn count(mock: &HeadMockService, method: &str) -> usize {
        mock.calls().iter().filter(|(m, _)| m == method).count()
    }

    fn count_params(mock: &HeadMockService, method: &str, first_param: &str) -> usize {
        mock.calls()
            .iter()
            .filter(|(m, params)| m == method && params[0] == first_param)
            .count()
    }

    /// The heights asked with `eth_getBlockByNumber(<number>)`.
    fn asked(mock: &HeadMockService) -> Vec<u64> {
        mock.calls()
            .iter()
            .filter(|(method, _)| method == "eth_getBlockByNumber")
            .filter_map(|(_, params)| params[0].as_str()?.strip_prefix("0x"))
            .map(|number| u64::from_str_radix(number, 16).unwrap())
            .collect()
    }

    /// [`asked`] without the mock's `latest` height.
    fn asked_below_latest(mock: &HeadMockService) -> Vec<u64> {
        let latest = mock.latest();
        asked(mock)
            .into_iter()
            .filter(|number| *number != latest)
            .collect()
    }

    fn empty() -> ScriptedLogs {
        ScriptedLogs::Logs(vec![])
    }

    async fn all_rows_have_state(db: &InterchainDatabase, state: &str) {
        let rows = ledger(db).await;
        assert!(!rows.is_empty(), "the ledger has rows");
        for row in rows {
            assert_eq!(row.state, state, "{row:?}");
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_first_tick_starts_above_the_tag_head() {
        let (_guard, db) = setup("op_overlay_loop_first_tick").await;
        let mock = HeadMockService::new(895_800, vec![TaggedHead::Block(895_650)])
            .with_logs(vec![ScriptedLogs::Logs(relay_logs())]);
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        let mut state = OverlayState::new(100);

        let report = tick(&ctx, DESTINATION, &mut state).await;

        let tag_calls: Vec<_> = mock
            .calls()
            .into_iter()
            .filter(|(method, params)| method == "eth_getBlockByNumber" && params[0] == "safe")
            .collect();
        assert_eq!(tag_calls.len(), 1);
        assert_eq!(tag_calls[0].1, json!(["safe", false]));
        assert_eq!(count_params(&mock, "eth_getBlockByNumber", "latest"), 1);
        assert_eq!(count(&mock, "eth_blockNumber"), 0);
        assert_eq!(report.read, Some((895_651, 895_750)));
        all_rows_have_state(&db, "provisional").await;
        assert!(
            db.open_indexer_failures(&[(BRIDGE_ID, DESTINATION)])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(state.next_from, Some(895_751));
        buffer.run().await.unwrap();
        assert!(
            messages(&db).await.is_empty(),
            "the destination leg waits in the buffer for its source"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_reads_nothing_while_the_tag_head_is_unavailable() {
        let (_guard, db) = setup("op_overlay_loop_tag_unavailable").await;
        let mock = HeadMockService::new(
            895_800,
            vec![
                TaggedHead::Null,
                TaggedHead::Error,
                TaggedHead::Block(895_650),
            ],
        )
        .with_logs(vec![empty()]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState::new(100);

        for _ in 0..2 {
            let report = tick(&ctx, DESTINATION, &mut state).await;
            assert_eq!(report.read, None);
            assert_eq!(state.next_from, None);
        }
        assert_eq!(count(&mock, "eth_getLogs"), 0);

        let report = tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(report.read, Some((895_651, 895_750)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_later_ticks_follow_next_from_and_the_reach() {
        let (_guard, db) = setup("op_overlay_loop_later_ticks").await;
        let mock = HeadMockService::new(895_800, vec![TaggedHead::Block(895_650)])
            .with_logs(vec![empty(), empty()]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState::new(100);

        tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(state.next_from, Some(895_751));

        mock.set_blocks(895_800..=895_800, vec![]);
        mock.set_latest(895_900);
        ctx.progress[&DESTINATION].raise_reach(895_760).await;
        let report = tick(&ctx, DESTINATION, &mut state).await;

        assert_eq!(report.read, Some((895_761, 895_860)));
        assert_eq!(
            count_params(&mock, "eth_getBlockByNumber", "safe"),
            1,
            "the tag head is resolved once per start"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_drops_logs_below_a_reach_raised_during_its_fetch() {
        let (_guard, db) = setup("op_overlay_loop_reach_during_fetch").await;
        let gate = LogsGate::default();
        let mock = HeadMockService::new(895_800, vec![])
            .with_logs(vec![ScriptedLogs::Gated(relay_logs(), gate.clone())]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        let task_ctx = ctx.clone();
        let task = tokio::spawn(async move {
            let report = tick(&task_ctx, DESTINATION, &mut state).await;
            (report, state)
        });
        gate.entered().await;

        // The confirmed stream raises the reach while the answer is held.
        tokio::time::timeout(
            Duration::from_secs(5),
            ctx.process(
                DESTINATION,
                &LogBatch {
                    from_block: 895_691,
                    to_block: 895_701,
                    direction: ScanDirection::Realtime,
                    logs: vec![],
                },
            ),
        )
        .await
        .expect("the overlay holds the reach lock across eth_getLogs")
        .unwrap_or_else(|err| panic!("{:#}", err.error));

        gate.release();
        let (report, state) = task.await.unwrap();

        assert_eq!(report.read, Some((895_690, 895_789)));
        assert_eq!(report.processed_logs, 0);
        assert!(
            ledger(&db)
                .await
                .iter()
                .all(|row: &op_interop_events::Model| row.block_number != 895_701)
        );
        assert_eq!(state.next_from, Some(895_790));
        assert_eq!(
            ctx.progress[&DESTINATION]
                .overlay_run()
                .map(|run| (run.start, run.end)),
            Some((895_702, 895_789)),
            "the run starts above the reach raised during the fetch"
        );
    }

    fn at(secs: i64) -> chrono::NaiveDateTime {
        chrono::DateTime::from_timestamp(secs, 0)
            .unwrap()
            .naive_utc()
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_records_the_head_time_only_at_the_head() {
        let (_guard, db) = setup("op_overlay_run_head_time").await;
        let mock = HeadMockService::new(895_800, vec![]).with_logs(vec![empty(), empty()]);
        mock.set_block_timestamp(895_800, 1_700_000_000);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(
            ctx.progress[&DESTINATION].overlay_run(),
            Some(OverlayRun {
                start: 895_690,
                end: 895_789,
                end_time: None
            })
        );

        tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(
            ctx.progress[&DESTINATION].overlay_run(),
            Some(OverlayRun {
                start: 895_690,
                end: 895_800,
                end_time: Some(at(1_700_000_000))
            })
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_process_error_cuts_the_run() {
        let (_guard, db) = setup("op_overlay_run_process_error").await;
        // The second tick's script is exhausted: the mock's default dummy log
        // has no transaction hash, so `process_batch` rejects it.
        let mock = HeadMockService::new(895_800, vec![]).with_logs(vec![empty()]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        tick(&ctx, DESTINATION, &mut state).await;
        assert!(ctx.progress[&DESTINATION].overlay_run().is_some());

        tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(ctx.progress[&DESTINATION].overlay_run(), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_log_without_block_number_cuts_the_run() {
        let (_guard, db) = setup("op_overlay_run_missing_block").await;
        let mut logs = relay_logs();
        logs[0].block_number = None;
        let mock = HeadMockService::new(895_800, vec![])
            .with_logs(vec![empty(), ScriptedLogs::Logs(logs)]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        tick(&ctx, DESTINATION, &mut state).await;
        assert!(ctx.progress[&DESTINATION].overlay_run().is_some());

        tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(ctx.progress[&DESTINATION].overlay_run(), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_head_error_leaves_the_run_unchanged() {
        let (_guard, db) = setup("op_overlay_run_head_error").await;
        let mock = HeadMockService::new(895_800, vec![]).with_logs(vec![empty()]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        tick(&ctx, DESTINATION, &mut state).await;
        let before = ctx.progress[&DESTINATION].overlay_run();
        assert!(before.is_some());

        mock.set_latest_error(true);
        let report = tick(&ctx, DESTINATION, &mut state).await;

        assert_eq!(report.read, None);
        assert_eq!(ctx.progress[&DESTINATION].overlay_run(), before);
    }

    fn run(start: u64, end: u64, end_time: Option<chrono::NaiveDateTime>) -> OverlayRun {
        OverlayRun {
            start,
            end,
            end_time,
        }
    }

    #[test]
    fn test_overlay_run_after_tick_table() {
        let t = |applied_from, to, end_time, clean| AppliedTick {
            applied_from,
            to,
            end_time,
            clean,
        };
        // A first tick gives a new run.
        assert_eq!(
            after_tick(None, t(10, 20, None, true)),
            Some(run(10, 20, None))
        );
        // A contiguous tick extends it, taking the tick's end time.
        assert_eq!(
            after_tick(Some(run(10, 20, None)), t(21, 30, Some(at(5)), true)),
            Some(run(10, 30, Some(at(5))))
        );
        // The extension drops a stale end time when the tick has none.
        assert_eq!(
            after_tick(Some(run(10, 20, Some(at(1))),), t(21, 30, None, true)),
            Some(run(10, 30, None))
        );
        // A gap starts a new run.
        assert_eq!(
            after_tick(Some(run(10, 20, None)), t(25, 30, None, true)),
            Some(run(25, 30, None))
        );
        // Nothing applied: a cut.
        assert_eq!(
            after_tick(Some(run(10, 20, None)), t(31, 30, None, true)),
            None
        );
        // Not clean: a cut.
        assert_eq!(
            after_tick(Some(run(10, 20, None)), t(21, 30, None, false)),
            None
        );
        assert_eq!(after_tick(None, t(10, 20, None, false)), None);
        // No overflow at the top of the range.
        assert_eq!(
            after_tick(
                Some(run(10, u64::MAX, None)),
                t(u64::MAX, u64::MAX, None, true)
            ),
            Some(run(u64::MAX, u64::MAX, None))
        );
    }

    #[test]
    fn test_overlay_coverage_clock_cases() {
        let time = Some(at(7));
        assert_eq!(
            coverage_clock(100, Some(run(101, 150, time))),
            Some((150, at(7)))
        );
        assert_eq!(
            coverage_clock(100, Some(run(90, 150, time))),
            Some((150, at(7)))
        );
        assert_eq!(coverage_clock(100, Some(run(102, 150, time))), None);
        assert_eq!(coverage_clock(100, Some(run(90, 100, time))), None);
        assert_eq!(coverage_clock(100, Some(run(90, 150, None))), None);
        assert_eq!(coverage_clock(100, None), None);
        assert_eq!(
            coverage_clock(u64::MAX, Some(run(90, u64::MAX, time))),
            None
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_holds_the_reach_lock_while_it_writes() {
        let (_guard, db) = setup("op_overlay_loop_holds_reach_lock").await;
        let mock = HeadMockService::new(895_800, vec![TaggedHead::Block(895_701)])
            .with_logs(vec![ScriptedLogs::Logs(relay_logs())]);
        // The confirmed batch below is checked against the node's final block.
        mock.set_blocks(895_701..=895_701, relay_logs());
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        let locker = lock_ledger(&db).await;
        let task_ctx = ctx.clone();
        let task = tokio::spawn(async move { tick(&task_ctx, DESTINATION, &mut state).await });
        wait_for_ledger_lock_waiters(&db, 1).await;

        assert!(
            ctx.progress[&DESTINATION]
                .confirmed_reach
                .try_lock()
                .is_err(),
            "the overlay holds the reach lock through its write and apply"
        );

        let confirmed_ctx = ctx.clone();
        let mut confirmed = tokio::spawn(async move {
            confirmed_ctx
                .process(
                    DESTINATION,
                    &LogBatch {
                        from_block: 895_700,
                        to_block: 895_710,
                        direction: ScanDirection::Realtime,
                        logs: relay_logs(),
                    },
                )
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut confirmed)
                .await
                .is_err(),
            "the confirmed batch waits for the reach lock"
        );
        assert_eq!(
            ledger_lock_waiters(&db).await,
            1,
            "the confirmed batch waits for the reach lock, not inside its own write"
        );

        locker.rollback().await.unwrap();
        let report = task.await.unwrap();
        assert_eq!(report.processed_logs, relay_logs().len());
        confirmed
            .await
            .unwrap()
            .unwrap_or_else(|err| panic!("{:#}", err.error));

        assert_eq!(
            *ctx.progress[&DESTINATION].confirmed_reach.lock().await,
            895_710
        );
        let rows = ledger(&db).await;
        assert!(!rows.is_empty());
        for row in rows {
            assert_eq!(row.state, "confirmed", "{row:?}");
            assert!(row.confirmed_seen_at.is_some(), "{row:?}");
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_fetch_error_keeps_next_from() {
        let (_guard, db) = setup("op_overlay_loop_fetch_error").await;
        let mock = HeadMockService::new(895_800, vec![]).with_logs(vec![ScriptedLogs::Error]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        let report = tick(&ctx, DESTINATION, &mut state).await;

        assert_eq!(report.read, None);
        assert_eq!(state.next_from, Some(895_690));
        assert!(ledger(&db).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_caps_the_range_at_latest_and_reads_nothing_above_it() {
        let (_guard, db) = setup("op_overlay_loop_cap_at_latest").await;
        let mock = HeadMockService::new(895_720, vec![]).with_logs(vec![empty()]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState {
            next_from: Some(895_690),
            ..OverlayState::new(100)
        };

        let report = tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(report.read, Some((895_690, 895_720)));
        assert_eq!(state.next_from, Some(895_721));

        let report = tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(report.read, None);
        assert_eq!(state.next_from, Some(895_721));
        assert_eq!(count(&mock, "eth_getLogs"), 1);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_tick_sweeps() {
        let (_guard, db) = setup("op_overlay_loop_on_sweeps").await;
        let mock = HeadMockService::new(895_800, vec![]).with_logs(vec![empty()]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        feed_overlay(&ctx, SOURCE, send_batch()).await;
        ctx.progress[&SOURCE].raise_frontier(498_922);
        let mut state = OverlayState {
            next_from: Some(895_790),
            ..OverlayState::new(100)
        };

        let report = tick(&ctx, SOURCE, &mut state).await;

        assert_eq!(report.swept.map(|outcome| outcome.retracted), Some(1));
        all_rows_have_state(&db, "retracted").await;
    }

    #[rstest::rstest]
    #[case::fetch_still_parked(false)]
    #[case::fetch_answered_at_the_stop(true)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_stop_during_a_fetch_processes_nothing(#[case] answered: bool) {
        let (_guard, db) = setup(&format!("op_overlay_stop_during_fetch_{answered}")).await;
        let gate = LogsGate::default();
        let mock = HeadMockService::new(895_800, vec![TaggedHead::Block(895_689)])
            .with_logs(vec![ScriptedLogs::Gated(relay_logs(), gate.clone())]);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;

        let task = tokio::spawn(run_chain(ctx.clone(), DESTINATION));
        gate.entered().await;
        // No await in between: the task sees both at once.
        if answered {
            gate.release();
        }
        ctx.stop.cancel();

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run_chain returns")
            .unwrap();
        assert!(ledger(&db).await.is_empty(), "nothing was processed");
    }

    // --- Unsafe reorgs (ADR-026) ---

    /// The confirmation tag head of the source chain in these tests.
    const TAG: u64 = 498_900;

    /// One state of the source chain: the heights from `from` to `latest` are of
    /// fork `id`, with message 0 sent at `send_at`.
    #[derive(Clone, Copy, Debug)]
    struct Fork {
        id: u8,
        from: u64,
        latest: u64,
        send_at: Option<u64>,
    }

    fn fork(id: u8, from: u64, latest: u64, send_at: Option<u64>) -> Fork {
        Fork {
            id,
            from,
            latest,
            send_at,
        }
    }

    fn set_chain(mock: &HeadMockService, fork: Fork) {
        let logs = fork.send_at.map_or_else(Vec::new, |number| {
            in_block(send_batch(), fork.id, Some(number), None)
        });
        mock.set_fork(fork.id, fork.from..=fork.latest, logs);
        mock.set_latest(fork.latest);
    }

    fn source_mock() -> HeadMockService {
        HeadMockService::new(TAG, vec![TaggedHead::Block(TAG)])
    }

    /// One source tick at each of `heads`.
    async fn ticks_at(
        ctx: &RunContext,
        mock: &HeadMockService,
        state: &mut OverlayState,
        heads: &[u64],
    ) {
        for head in heads {
            mock.set_latest(*head);
            tick(ctx, SOURCE, state).await;
        }
    }

    /// Block number, fork and state of every ledger row.
    async fn rows(db: &InterchainDatabase) -> Vec<(i64, u8, String)> {
        ledger(db)
            .await
            .into_iter()
            .map(|row| (row.block_number, row.block_hash[0], row.state))
            .collect()
    }

    fn row(number: i64, fork: u8, state: &str) -> (i64, u8, String) {
        (number, fork, state.to_string())
    }

    async fn status(db: &InterchainDatabase) -> Option<MessageStatus> {
        message_0(db).await.map(|row| row.status)
    }

    fn latest_header(fork: u8, number: u64) -> LatestHeader {
        LatestHeader {
            number: U64::from(number),
            hash: fork_hash(fork, number),
            parent_hash: fork_hash(fork, number - 1),
            timestamp: U64::ZERO,
        }
    }

    /// 750 remembered heads of fork `0xA0`, 251 to 1000. The heights from `fork_at`
    /// up are replaced by fork `0xB0`.
    #[rstest::rstest]
    #[case::same_head(1001, 1000, Some(1000), 0)]
    #[case::one_block_higher(1001, 1001, Some(1000), 0)]
    #[case::two_blocks_higher(1001, 1002, Some(1000), 1)]
    #[case::same_height_replaced(1000, 1000, Some(999), 0)]
    #[case::two_replaced(999, 1001, Some(997), 2)]
    #[case::many_replaced(852, 1001, Some(745), 8)]
    #[case::nearly_all_replaced(302, 1001, None, 9)]
    #[case::lower_head_same_hash(901, 900, Some(1000), 0)]
    #[case::lower_head_replaced(900, 900, Some(899), 0)]
    #[case::below_every_head(200, 210, Some(1000), 0)]
    #[tokio::test]
    async fn test_drop_replaced_heads_table(
        #[case] fork_at: u64,
        #[case] latest: u64,
        #[case] kept: Option<u64>,
        #[case] requests: usize,
    ) {
        let mock = HeadMockService::new(latest, vec![]);
        mock.set_fork(0xA0, 200..=1002, vec![]);
        mock.set_fork(0xB0, fork_at..=1002, vec![]);
        let hash = |number| fork_hash(if number < fork_at { 0xA0 } else { 0xB0 }, number);
        let latest = LatestHeader {
            number: U64::from(latest),
            hash: hash(latest),
            parent_hash: hash(latest - 1),
            timestamp: U64::ZERO,
        };
        let mut state = OverlayState {
            next_from: Some(1001),
            heads: (251..=1000).map(|n| (n, fork_hash(0xA0, n))).collect(),
            ..OverlayState::new(100)
        };

        drop_replaced_heads(&mock.provider(), &mut state, &latest)
            .await
            .unwrap();

        assert_eq!(state.heads.last_key_value().map(|(top, _)| *top), kept);
        assert_eq!(state.next_from, kept.map(|kept| kept + 1));
        assert_eq!(asked_below_latest(&mock).len(), requests);
    }

    #[tokio::test]
    async fn test_drop_replaced_heads_keeps_what_it_found_before_an_error() {
        let mock = HeadMockService::new(931, vec![]);
        mock.set_block_error(true);
        let mut state = OverlayState {
            next_from: Some(931),
            heads: [910, 920, 930].map(|n| (n, fork_hash(0xA0, n))).into(),
            ..OverlayState::new(100)
        };
        let latest = latest_header(0xB0, 931);

        let result = drop_replaced_heads(&mock.provider(), &mut state, &latest).await;

        assert!(result.is_err());
        assert_eq!(
            state.heads.keys().copied().collect::<Vec<_>>(),
            vec![910, 920]
        );
        assert_eq!(state.next_from, Some(921));
    }

    #[tokio::test]
    async fn test_drop_replaced_heads_does_not_skip_heights_not_read_yet() {
        let mock = HeadMockService::new(931, vec![]);
        mock.set_fork(0xA0, 900..=919, vec![]);
        mock.set_fork(0xB0, 920..=931, vec![]);
        // The window is wider than one read: 905 is next, 930 was already seen.
        let mut state = OverlayState {
            next_from: Some(905),
            heads: [910, 930].map(|n| (n, fork_hash(0xA0, n))).into(),
            ..OverlayState::new(5)
        };
        let latest = latest_header(0xB0, 931);

        drop_replaced_heads(&mock.provider(), &mut state, &latest)
            .await
            .unwrap();

        assert_eq!(state.heads.keys().copied().collect::<Vec<_>>(), vec![910]);
        assert_eq!(state.next_from, Some(905));
    }

    #[tokio::test]
    async fn test_gone_rows_table() {
        let mock = HeadMockService::new(130, vec![]);
        mock.set_fork(0xB0, 100..=130, vec![]);
        let row = |number: u64, fork: u8, log_index: i64| LedgerEvent {
            block_hash: fork_hash(fork, number).to_vec(),
            log_index,
            block_number: number as i64,
            event_kind: "sent_message".to_string(),
            message_id: None,
            message_hash: None,
        };
        let answer = Answer {
            from: 100,
            to: 110,
            head: BlockNumHash::new(130, fork_hash(0xB0, 130)),
            blocks: [103, 108].map(|n| fork_hash(0xB0, n)).into(),
        };
        let left_out = row(101, 0xB0, 0);
        let answered = [row(103, 0xB0, 0), row(108, 0xB0, 0)];
        let replaced = [row(105, 0xA0, 0), row(105, 0xA0, 1), row(107, 0xA0, 0)];
        let later_part = row(115, 0xA0, 0);
        let above_the_head = row(140, 0xA0, 0);

        let mut all = vec![left_out, answered[0].clone()];
        all.extend(replaced.clone());
        all.extend([
            answered[1].clone(),
            later_part.clone(),
            above_the_head.clone(),
        ]);
        let gone = gone_rows(&mock.provider(), all.clone(), &answer)
            .await
            .unwrap();
        let mut expected = replaced.to_vec();
        expected.push(above_the_head.clone());
        assert_eq!(gone, expected);
        assert_eq!(
            asked_below_latest(&mock),
            vec![101, 105],
            "one hash settles every row above it"
        );

        // Above the head no hash is asked.
        let gone = gone_rows(
            &mock.provider(),
            vec![later_part, above_the_head.clone()],
            &answer,
        )
        .await
        .unwrap();
        assert_eq!(gone, vec![above_the_head]);
        assert_eq!(asked_below_latest(&mock).len(), 2);

        mock.set_block_error(true);
        assert!(gone_rows(&mock.provider(), all, &answer).await.is_err());
    }

    #[rstest::rstest]
    #[case::dropped("dropped", vec![fork(0xB0, 498_915, 498_931, None)], MessageStatus::Invalidated)]
    #[case::moved_up("up", vec![fork(0xB0, 498_915, 498_931, Some(498_925))], MessageStatus::Initiated)]
    #[case::moved_down("down", vec![fork(0xB0, 498_915, 498_931, Some(498_916))], MessageStatus::Initiated)]
    #[case::same_height("same", vec![fork(0xB0, 498_915, 498_930, Some(498_922))], MessageStatus::Initiated)]
    #[case::rolled_back("rolled", vec![fork(0xB0, 498_915, 498_919, None)], MessageStatus::Invalidated)]
    #[case::flips_back(
        "flips",
        vec![fork(0xB0, 498_915, 498_931, None), fork(0xA0, 498_915, 498_932, Some(498_922))],
        MessageStatus::Initiated
    )]
    #[case::second_deeper(
        "deeper",
        vec![fork(0xB0, 498_920, 498_931, Some(498_923)), fork(0xC0, 498_910, 498_932, Some(498_912))],
        MessageStatus::Initiated
    )]
    #[case::second_shallower(
        "shallower",
        vec![fork(0xB0, 498_910, 498_931, Some(498_912)), fork(0xC0, 498_925, 498_932, None)],
        MessageStatus::Initiated
    )]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_after_a_reorg_the_state_is_that_of_a_fresh_read(
        #[case] name: &str,
        #[case] forks: Vec<Fork>,
        #[case] expected: MessageStatus,
    ) {
        let (_guard, db) = setup(&format!("op_overlay_reorg_{name}")).await;
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        let heads = [498_912, 498_914, 498_918, 498_919, 498_924, 498_930];
        ticks_at(&ctx, &mock, &mut state, &heads).await;
        buffer.run().await.unwrap();
        assert_eq!(status(&db).await, Some(MessageStatus::Initiated));

        for fork in forks {
            set_chain(&mock, fork);
            tick(&ctx, SOURCE, &mut state).await;
        }
        buffer.run().await.unwrap();

        // A new database that reads only the last chain.
        let (_fresh_guard, fresh) = setup(&format!("op_overlay_fresh_{name}")).await;
        let fresh_buffer = new_buffer(&fresh, Duration::from_secs(60));
        let fresh_ctx = overlay_context(&fresh, fresh_buffer.clone(), &mock).await;
        tick(&fresh_ctx, SOURCE, &mut OverlayState::new(100)).await;
        fresh_buffer.run().await.unwrap();

        let live: Vec<_> = rows(&db)
            .await
            .into_iter()
            .filter(|(_, _, state)| state != "retracted")
            .collect();
        assert_eq!(live, rows(&fresh).await);
        assert_eq!(status(&db).await.as_ref(), Some(&expected));
        if expected != MessageStatus::Invalidated {
            let shown = message_0(&db).await.unwrap();
            let fresh = message_0(&fresh).await.unwrap();
            assert_eq!(shown.status, fresh.status);
            assert_eq!(shown.init_timestamp, fresh.init_timestamp);
            assert_eq!(shown.protocol_metadata, fresh.protocol_metadata);
        }
        assert_status_matches_fold(&db).await;
    }

    #[rstest::rstest]
    #[case::dropped(false)]
    #[case::moved(true)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_relay_in_a_replaced_block(#[case] moved: bool) {
        let (_guard, db) = setup(&format!("op_overlay_relay_replaced_{moved}")).await;
        let mock = HeadMockService::new(895_700, vec![TaggedHead::Block(895_690)]);
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        feed(&ctx, SOURCE, send_batch()).await;
        // A raw read has no buffer entry: its row is retracted in the ledger only.
        let mut logs = relay_logs();
        logs.push(foreign_read(5));
        let old = in_block(logs.clone(), 0xA0, None, None);
        mock.set_fork(0xA0, 895_691..=895_710, old);
        let mut state = OverlayState::new(100);
        tick(&ctx, DESTINATION, &mut state).await;
        mock.set_latest(895_710);
        tick(&ctx, DESTINATION, &mut state).await;
        buffer.run().await.unwrap();
        assert_eq!(status(&db).await, Some(MessageStatus::PendingFinality));

        let new = if moved {
            in_block(logs, 0xB0, Some(895_704), None)
        } else {
            vec![]
        };
        mock.set_fork(0xB0, 895_701..=895_711, new);
        mock.set_latest(895_711);
        tick(&ctx, DESTINATION, &mut state).await;
        buffer.run().await.unwrap();

        let message = message_0(&db).await.unwrap();
        assert_eq!(message.dst_tx_hash.is_some(), moved);
        assert_eq!(
            message.status,
            if moved {
                MessageStatus::PendingFinality
            } else {
                MessageStatus::Initiated
            }
        );
        let old_rows: Vec<_> = rows(&db)
            .await
            .into_iter()
            .filter(|(number, _, _)| *number == 895_701)
            .collect();
        assert_eq!(old_rows, vec![row(895_701, 0xA0, "retracted"); 3]);
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_second_reorg_between_two_parts_of_a_re_read() {
        let (_guard, db) = setup("op_overlay_reorg_between_parts").await;
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let mut ctx = overlay_context(&db, buffer.clone(), &mock).await;
        ctx.settings.batch_size = 5;
        let mut state = OverlayState::new(5);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        let heads: Vec<u64> = (TAG + 1..=498_930).collect();
        ticks_at(&ctx, &mock, &mut state, &heads).await;

        set_chain(&mock, fork(0xB0, 498_905, 498_931, None));
        tick(&ctx, SOURCE, &mut state).await;
        let report = tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(report.read, Some((498_906, 498_910)));

        // The send is at a height that was already read again, from fork 0xB0.
        set_chain(&mock, fork(0xC0, 498_908, 498_932, Some(498_909)));
        while tick(&ctx, SOURCE, &mut state).await.read.is_some() {}
        buffer.run().await.unwrap();

        assert_eq!(
            rows(&db).await,
            vec![
                row(498_909, 0xC0, "provisional"),
                row(498_922, 0xA0, "retracted")
            ]
        );
        assert_eq!(status(&db).await, Some(MessageStatus::Initiated));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_does_not_remember_a_head_below_a_known_one() {
        let (_guard, db) = setup("op_overlay_head_below_known").await;
        let mock = source_mock();
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_914)));
        ticks_at(&ctx, &mock, &mut state, &[498_910, 498_920, 498_930]).await;

        // 498_910 is still there, and no other remembered head is as low.
        set_chain(&mock, fork(0xB0, 498_912, 498_915, Some(498_913)));
        let before = state.clone();
        let report = tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(report.read, None);
        assert_eq!(state, before);

        set_chain(&mock, fork(0xB0, 498_912, 498_921, Some(498_913)));
        tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(
            rows(&db).await,
            vec![
                row(498_913, 0xB0, "provisional"),
                row(498_914, 0xA0, "retracted")
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_finds_a_reorg_below_a_reach_raised_since_the_last_tick() {
        let (_guard, db) = setup("op_overlay_reorg_below_reach").await;
        let mock = source_mock();
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        ticks_at(&ctx, &mock, &mut state, &[498_910, 498_930]).await;

        set_chain(&mock, fork(0xB0, 498_905, 498_925, Some(498_921)));
        ctx.progress[&SOURCE].raise_reach(498_915).await;
        tick(&ctx, SOURCE, &mut state).await;

        assert_eq!(
            rows(&db).await,
            vec![
                row(498_921, 0xB0, "provisional"),
                row(498_922, 0xA0, "retracted")
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_a_head_the_node_lost_stops_it_only_until_the_reach_passes() {
        let (_guard, db) = setup("op_overlay_head_lost").await;
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_910, None));
        tick(&ctx, SOURCE, &mut state).await;

        // The node has no header for 498_910 any more.
        let mock = source_mock();
        let ctx = overlay_context(&db, buffer, &mock).await;
        set_chain(&mock, fork(0xA0, 498_911, 498_915, None));
        let report = tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(report.read, None);
        assert!(state.heads.contains_key(&498_910));

        ctx.progress[&SOURCE].raise_reach(498_910).await;
        let report = tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(report.read, None);
        assert!(state.heads.is_empty());

        let report = tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(report.read, Some((498_911, 498_915)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_cuts_the_run_when_the_search_fails_half_way() {
        let (_guard, db) = setup("op_overlay_failed_search").await;
        let mock = source_mock();
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_914, None));
        ticks_at(&ctx, &mock, &mut state, &[498_910, 498_914]).await;
        assert!(ctx.progress[&SOURCE].overlay_run().is_some());

        // `latest` itself shows that 498_914 was replaced. The header of 498_910
        // cannot be read, and the next search finds nothing more to drop.
        set_chain(&mock, fork(0xB0, 498_912, 498_915, None));
        mock.set_block_error(true);
        tick(&ctx, SOURCE, &mut state).await;

        assert_eq!(
            state.heads.keys().copied().collect::<Vec<_>>(),
            vec![498_910]
        );
        assert_eq!(ctx.progress[&SOURCE].overlay_run(), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_retracts_above_a_lower_head_after_a_failed_read() {
        let (_guard, db) = setup("op_overlay_failed_read_after_reorg").await;
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        ticks_at(&ctx, &mock, &mut state, &[498_910, 498_914, 498_930]).await;
        buffer.run().await.unwrap();
        assert!(ctx.progress[&SOURCE].overlay_run().is_some());

        set_chain(&mock, fork(0xB0, 498_913, 498_914, None));
        let mock = mock.with_logs(vec![ScriptedLogs::Error]);
        tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(
            ctx.progress[&SOURCE].overlay_run(),
            None,
            "the reorg cuts the run"
        );
        assert_eq!(state.next_from, Some(498_911));
        assert_eq!(state.width, 50);
        assert_eq!(status(&db).await, Some(MessageStatus::Initiated));

        // The head is still below the send, and nothing new is found replaced.
        tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(mock.latest(), 498_914);
        assert_eq!(rows(&db).await, vec![row(498_922, 0xA0, "retracted")]);
        assert_eq!(status(&db).await, Some(MessageStatus::Invalidated));
        assert_eq!(state.width, 100);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_first_tick_retracts_rows_of_the_previous_run_above_the_head() {
        let (_guard, db) = setup("op_overlay_previous_run_above_head").await;
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        tick(&ctx, SOURCE, &mut OverlayState::new(100)).await;
        buffer.run().await.unwrap();

        // The process was down while the chain rolled back.
        set_chain(&mock, fork(0xB0, 498_912, 498_915, None));
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        tick(&ctx, SOURCE, &mut OverlayState::new(100)).await;

        assert_eq!(rows(&db).await, vec![row(498_922, 0xA0, "retracted")]);
        assert_eq!(status(&db).await, Some(MessageStatus::Invalidated));
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_keeps_a_row_whose_log_the_node_left_out() {
        let (_guard, db) = setup("op_overlay_log_left_out").await;
        let mock = source_mock();
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        tick(&ctx, SOURCE, &mut OverlayState::new(100)).await;

        let mock = mock.with_logs(vec![empty()]);
        tick(&ctx, SOURCE, &mut OverlayState::new(100)).await;

        assert_eq!(rows(&db).await, vec![row(498_922, 0xA0, "provisional")]);
        assert_eq!(asked_below_latest(&mock), vec![498_922]);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_repeats_a_range_it_could_not_settle() {
        let (_guard, db) = setup("op_overlay_failed_settle").await;
        let mock = source_mock();
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_911)));
        tick(&ctx, SOURCE, &mut OverlayState::new(100)).await;
        ctx.buffer.run().await.unwrap();

        // A new run over the new chain. The node has no block 498_911 yet, whose
        // hash the settle step needs.
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        let mut state = OverlayState::new(100);
        mock.set_fork(0xA0, TAG + 1..=498_910, vec![]);
        set_chain(&mock, fork(0xB0, 498_912, 498_913, Some(498_913)));
        tick(&ctx, SOURCE, &mut state).await;
        buffer.run().await.unwrap();
        assert_eq!(state.next_from, Some(TAG + 1));
        assert_eq!(
            rows(&db).await,
            vec![
                row(498_911, 0xA0, "provisional"),
                row(498_913, 0xB0, "provisional")
            ]
        );
        assert_eq!(
            status(&db).await,
            Some(MessageStatus::Initiated),
            "the moved send is applied before the old one is retracted"
        );

        mock.set_fork(0xB0, 498_911..=498_911, vec![]);
        tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(state.next_from, Some(498_914));
        assert_eq!(
            rows(&db).await,
            vec![
                row(498_911, 0xA0, "retracted"),
                row(498_913, 0xB0, "provisional")
            ]
        );
        assert_eq!(status(&db).await, Some(MessageStatus::Initiated));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_retracts_nothing_when_it_cannot_process_the_new_logs() {
        let (_guard, db) = setup("op_overlay_failed_process").await;
        let mock = source_mock();
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = overlay_context(&db, buffer.clone(), &mock).await;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        ticks_at(&ctx, &mock, &mut state, &[498_910, 498_930]).await;
        buffer.run().await.unwrap();

        // The send moves, and the node gives its new log without a block time.
        let mut logs = in_block(send_batch(), 0xB0, Some(498_925), None);
        for log in &mut logs {
            log.block_timestamp = None;
        }
        mock.set_fork(0xB0, 498_915..=498_931, logs);
        mock.set_latest(498_931);
        tick(&ctx, SOURCE, &mut state).await;
        buffer.run().await.unwrap();

        assert_eq!(rows(&db).await, vec![row(498_922, 0xA0, "provisional")]);
        assert_eq!(
            status(&db).await,
            Some(MessageStatus::Initiated),
            "the message still exists, so it is not invalidated"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_narrows_a_refused_read() {
        let (_guard, db) = setup("op_overlay_narrows").await;
        let mock = source_mock().with_dense_blocks(498_901, 498_920, 5);
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        set_chain(&mock, fork(0xA0, TAG + 1, 498_990, Some(498_922)));
        let mut state = OverlayState::new(100);

        for _ in 0..30 {
            tick(&ctx, SOURCE, &mut state).await;
        }

        assert_eq!(state.next_from, Some(498_991));
        assert_eq!(state.width, 100);
        assert_eq!(rows(&db).await, vec![row(498_922, 0xA0, "provisional")]);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_with_detection_off_leaves_a_reorg_to_the_sweep() {
        let (_guard, db) = setup("op_overlay_detection_off").await;
        let mock = source_mock();
        let mut ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        ctx.settings.detect_unsafe_reorgs = false;
        let mut state = OverlayState::new(100);
        set_chain(&mock, fork(0xA0, TAG + 1, 498_930, Some(498_922)));
        tick(&ctx, SOURCE, &mut state).await;
        set_chain(&mock, fork(0xB0, 498_920, 498_940, Some(498_935)));
        tick(&ctx, SOURCE, &mut state).await;

        assert_eq!(
            rows(&db).await,
            vec![
                row(498_922, 0xA0, "provisional"),
                row(498_935, 0xB0, "provisional")
            ]
        );
        assert_eq!(asked(&mock), Vec::<u64>::new());
        assert!(state.heads.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_refuses_the_answers_of_a_node_on_another_fork() {
        let (_guard, db) = setup("op_overlay_other_fork").await;
        let mock = source_mock();
        let ctx = overlay_context(&db, new_buffer(&db, Duration::from_secs(60)), &mock).await;
        let old_chain = fork(0xA0, TAG + 1, 498_930, Some(498_922));
        // It also refuses a range above its own head.
        let old_node = source_mock().with_logs(vec![ScriptedLogs::Error]);
        set_chain(&old_node, old_chain);
        set_chain(&mock, old_chain);
        let mut state = OverlayState::new(100);
        ticks_at(&ctx, &mock, &mut state, &[498_910, 498_920, 498_930]).await;
        set_chain(&mock, fork(0xB0, 498_912, 498_935, Some(498_925)));

        // The search asks for 498_930, and the old node still has that head.
        mock.set_batch_nodes(vec![Some(old_node.clone())]);
        let before = state.clone();
        tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(state, before);

        // The search asks for 498_930 and 498_920, and then the logs are read.
        mock.set_batch_nodes(vec![None, None, Some(old_node)]);
        let report = tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(report.read, None);
        assert_eq!(state.width, 100, "not a window that is too dense");
        assert_eq!(rows(&db).await, vec![row(498_922, 0xA0, "provisional")]);

        tick(&ctx, SOURCE, &mut state).await;
        assert_eq!(
            rows(&db).await,
            vec![
                row(498_922, 0xA0, "retracted"),
                row(498_925, 0xB0, "provisional")
            ]
        );
    }
}
