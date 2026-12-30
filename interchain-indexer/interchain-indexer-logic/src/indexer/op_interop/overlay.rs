// SPDX-License-Identifier: LicenseRef-Blockscout

//! The optimistic overlay loop (ADR-022): per chain, reads the unsafe window
//! above the confirmed stream, hands it to the indexer as provisional, and
//! runs the confirmation sweep. It is not a scanner of record: it writes no
//! checkpoint and no failure row, and its errors are counted, never retried.

use alloy::{
    network::Ethereum,
    providers::{DynProvider, Provider},
    rpc::types::Log,
};
use anyhow::Context;

use crate::{
    indexer::metrics::LOG_STREAM_HEAD_BLOCK,
    log_stream::{fetch_logs, is_get_logs_error_silent, resolve_head_block},
    secret::sanitize_transport_error,
};

use super::{
    CONFIRMATION_TAG,
    events::ReadMode,
    indexer::{OpInteropIndexer, RunContext},
    metrics::OP_INTEROP_OVERLAY_ERRORS_TOTAL,
    sweep::{SweepOutcome, sweep},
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

/// What step 6 of one tick applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AppliedTick {
    /// `max(from, reach + 1)`, with the reach read under the lock in step 6.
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
struct LatestHeader {
    number: alloy::primitives::U64,
    timestamp: alloy::primitives::U64,
}

/// `eth_getBlockByNumber("latest", false)`: the head number and its block time
/// (naive UTC). `None` when the node answers `null`.
async fn resolve_latest_header(
    provider: &DynProvider<Ethereum>,
) -> anyhow::Result<Option<(u64, chrono::NaiveDateTime)>> {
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
            Ok((block.number.to::<u64>(), time))
        })
        .transpose()
}

/// What survives between ticks of one chain's overlay. Not persisted: after
/// a restart the first tick starts above the confirmation tag head.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OverlayState {
    pub(super) next_from: Option<u64>,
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
    let mut state = OverlayState::default();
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

/// One tick (ADR-022). Never returns an error: every failure is logged with
/// bridge and chain, counted in `OP_INTEROP_OVERLAY_ERRORS_TOTAL` by `stage`,
/// and ends the tick.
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
    let (head, head_time) = match latest {
        Ok(Some((head, head_time))) => {
            LOG_STREAM_HEAD_BLOCK
                .with_label_values(&[&bridge_id.to_string(), &chain_id.to_string(), "latest"])
                .set(head as f64);
            (head, head_time)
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

    // 3. First tick after a start: start above the confirmation tag head.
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

    // 4. Range.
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
    let to = head.min(from.saturating_add(ctx.settings.batch_size.saturating_sub(1)));
    tracing::info!(
        bridge_id,
        chain_id,
        from_block = from,
        to_block = to,
        size =? (to - from + 1),
        "scanning OVERLAY  logs"
    );

    // 5. Fetch, no lock held.
    let filter = match ctx.registry.filter_for_chain(chain_id) {
        Ok(filter) => filter,
        Err(err) => {
            tracing::warn!(err = ?err, bridge_id, chain_id, "overlay has no log filter");
            count_error(ctx, chain_id, "fetch");
            return report;
        }
    };
    let fetch = fetch_logs(provider.clone(), &filter, from, to);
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
                tracing::warn!(err = %sanitize_transport_error(&err), bridge_id, chain_id, from, to, "overlay failed to fetch logs");
            }
            count_error(ctx, chain_id, "fetch");
            return report;
        }
    };
    report.read = Some((from, to));
    tracing::debug!(
        bridge_id,
        chain_id,
        from,
        to,
        count = logs.len(),
        "overlay read a range"
    );

    // 6. Process, under the reach lock: the confirmed stream raises the reach
    // before it writes, so a log at or below it is its own.
    if ctx.stop.is_cancelled() {
        return report;
    }
    let missing_block = logs.iter().any(|log| log.block_number.is_none());
    {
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
        progress.update_overlay_run(|run| {
            after_tick(
                run,
                AppliedTick {
                    applied_from,
                    to,
                    end_time: (to == head).then_some(head_time),
                    clean: ok && !missing_block,
                },
            )
        });
    }

    // 7.
    state.next_from = Some(to.saturating_add(1));
    report
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use interchain_indexer_entity::op_interop_events;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::{
        InterchainDatabase,
        indexer::{
            op_interop::{
                indexer::tests::{
                    BRIDGE_ID, DESTINATION, SOURCE, feed_overlay, ledger, ledger_lock_waiters,
                    lock_ledger, messages, new_buffer, run_context, send_batch, setup,
                    wait_for_ledger_lock_waiters,
                },
                test_fixtures::relay_logs,
            },
            range_driver::RangeProcessor,
        },
        log_stream::{
            LogBatch, ScanDirection,
            test_support::{HeadMockService, LogsGate, ScriptedLogs, TaggedHead},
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
        let mut state = OverlayState::default();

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
        let mut state = OverlayState::default();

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
        let mut state = OverlayState::default();

        tick(&ctx, DESTINATION, &mut state).await;
        assert_eq!(state.next_from, Some(895_751));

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
}
