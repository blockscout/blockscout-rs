// SPDX-License-Identifier: LicenseRef-Blockscout

//! The finality reader (ADR-025): one loop per chain that reads every block
//! again when `finalized` passes it. An L1 reorg can replace blocks the
//! confirmed stream already read at `safe`; `finalized` does not move back. The
//! reader applies every log of the final chain, retracts the confirmed ledger
//! rows that are not on it, and marks the legs final, which lets a message
//! settle. Its cursor is `indexer_checkpoints.finality_cursor`.
//!
//! The invariants:
//!
//! - **I1.** `final_frontier(chain)` = stored `finality_cursor - 1`. Every
//!   confirmed leg of the chain at or below it, in any buffer entry, is on the
//!   final chain. The reader finds those legs by the confirmed ledger rows of
//!   its range, so a confirmed write always leaves its row `confirmed`.
//!   (Exception: legs confirmed before the upgrade.)
//! - **I2.** After the frontier passed a block, no confirmed write at or below
//!   it is accepted without a check against the final chain
//!   ([`check_on_final_chain`]). Only a node that has itself finalized the
//!   blocks in question speaks for that chain (`log_stream::final_answer`).
//! - **I3.** The cursor moves only after every log of the range is durable in
//!   the buffer or in a settled row, the canonical rows are flushed, and the
//!   ledger is corrected. A ledger row is never proof that its log was applied.
//! - **I4.** A counted row (`stats_processed > 0`) is never moved back. So it is
//!   counted, and later changed, only from legs that are all final.
//!
//! The order of a tick follows I3: the range is read; under the
//! `confirmed_writes` write lock it is compared with the ledger (a missing row
//! forces a strict read by block hash first); then every log is applied, the
//! legs are settled and persisted, the buffer is flushed, the orphan rows are
//! retracted, and only then the cursor moves. A failure ends the tick before
//! the cursor, and the next one repeats the range; every step is idempotent.
//!
//! It is not a `LogStream`: those steps need this order.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    time::Duration,
};

use alloy::{
    network::Ethereum,
    primitives::{B256, ChainId},
    providers::{DynProvider, Provider},
    rpc::types::Log,
};
use anyhow::{Context, Result, anyhow, ensure};
use thiserror::Error;

use crate::{
    indexer::{failure_ledger::interval::narrowed_width, metrics::LOG_STREAM_HEAD_BLOCK},
    log_stream::{
        HeadBlockTag, fetch_final_logs, final_block_hash, resolve_head_block, widened_width,
    },
    message_buffer::{Key, LedgerEvent, op_interop_events_in_range, retract_op_interop_events},
    protocol_metadata::OpInteropEventState,
    secret::sanitize_transport_error,
};

use super::{
    events::ReadMode,
    expiry_queue::QueueAdjust,
    indexer::{OpInteropChainConfig, OpInteropIndexer, RunContext},
    metrics,
    types::{FinalRange, Message},
    version::OpInteropEvent,
};

/// How often a chain's `finalized` head is resolved. No pause while behind.
const TICK_INTERVAL: Duration = Duration::from_secs(12);
/// Entries per `alter_existing_durably` call: bounds one hold of the
/// maintenance lock.
const SETTLE_BATCH: usize = 1000;

#[derive(Debug, Error)]
#[error("OP interop finality reader failed at stage {stage}: {source:#}")]
pub(super) struct FinalityError {
    pub(super) stage: &'static str,
    #[source]
    source: anyhow::Error,
}

/// Attaches the stage to an error.
fn at_stage<E: Into<anyhow::Error>>(stage: &'static str) -> impl Fn(E) -> FinalityError {
    move |error| FinalityError {
        stage,
        source: error.into(),
    }
}

/// One read of a final range.
pub(super) struct FinalRead {
    pub(super) from: u64,
    pub(super) to: u64,
    pub(super) logs: Vec<Log>,
    /// Set for a strict read (block by block, by hash): height -> canonical
    /// hash.
    pub(super) strict: Option<HashMap<u64, B256>>,
}

/// What the comparison with the ledger says.
pub(super) enum Comparison {
    NeedsStrictRead,
    Verdict(Verdict),
}

pub(super) struct Verdict {
    /// `(block_hash, log_index)` of every log of the range on the final chain.
    pub(super) canonical: HashSet<(B256, u64)>,
    pub(super) orphans: Vec<Orphan>,
}

pub(super) struct Orphan {
    pub(super) row: LedgerEvent,
    pub(super) canonical_hash: B256,
}

pub(super) struct ReaderState {
    pub(super) window: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TickOutcome {
    Stopped,
    Idle,
    Advanced { from: u64, to: u64, behind: bool },
    Failed { stage: &'static str },
}

/// Refuses `logs` unless they are of the final chain, as far as `up_to`: the
/// highest block among them at or below it must have the final chain's hash.
/// One `eth_getLogs` answer comes from one chain, so the highest block vouches
/// for the lower ones. No request when no log is that low.
pub(super) async fn check_on_final_chain(
    provider: &DynProvider<Ethereum>,
    logs: &[Log],
    up_to: u64,
) -> Result<()> {
    let Some(highest) = logs
        .iter()
        .filter_map(|log| log.block_number)
        .filter(|number| *number <= up_to)
        .max()
    else {
        return Ok(());
    };
    let hash = final_block_hash(provider, highest).await?;
    for log in logs.iter().filter(|log| log.block_number == Some(highest)) {
        let log_hash = log
            .block_hash
            .with_context(|| format!("a log of block {highest} has no block hash"))?;
        ensure!(
            log_hash == hash,
            "a log of block {highest} is not on the final chain: its block hash is \
             {log_hash}, the final one is {hash}"
        );
    }
    Ok(())
}

/// Sets the chain's final frontier at start: from the stored cursor, or, on a
/// first start, from the current `finalized` head. Returns `false` when
/// stopped.
pub(super) async fn seed(ctx: &RunContext, chain: &OpInteropChainConfig) -> Result<bool> {
    let chain_id = chain.chain_id;
    let progress = ctx
        .progress
        .get(&chain_id)
        .with_context(|| format!("no progress for OP interop chain {chain_id}"))?;
    let cursor = ctx
        .db
        .get_checkpoint(ctx.bridge_id as u64, chain_id as u64)
        .await
        .with_context(|| format!("failed to read the checkpoint of chain {chain_id}"))?
        .map_or(0, |checkpoint| checkpoint.validated_finality_cursor());

    if cursor > 0 {
        progress.set_final_frontier(cursor - 1);
    } else {
        let resolve = resolve_head_block(&chain.provider, HeadBlockTag::Finalized);
        let Some(head) = ctx.stop.run_until_cancelled(resolve).await else {
            return Ok(false);
        };
        let head = head
            .with_context(|| format!("failed to resolve the finalized head of chain {chain_id}"))?
            .with_context(|| format!("chain {chain_id} has no finalized block yet"))?;
        ctx.db
            .raise_finality_cursor(ctx.bridge_id, chain_id, head.saturating_add(1))
            .await
            .with_context(|| format!("failed to seed the finality cursor of chain {chain_id}"))?;
        progress.set_final_frontier(head);
    }
    set_frontier_gauge(ctx, chain_id, progress.final_frontier());
    Ok(true)
}

/// The finality loop of one chain; returns when the context is stopped.
pub(super) async fn run_chain(ctx: RunContext, chain_id: i64) {
    let mut state = ReaderState {
        window: ctx.settings.batch_size,
    };
    loop {
        if ctx.stop.is_cancelled() {
            return;
        }
        match tick(&ctx, chain_id, &mut state).await {
            TickOutcome::Stopped => return,
            TickOutcome::Advanced { behind: true, .. } => continue,
            TickOutcome::Advanced { .. } | TickOutcome::Idle | TickOutcome::Failed { .. } => {}
        }
        let pause = tokio::time::sleep(TICK_INTERVAL);
        if ctx.stop.run_until_cancelled(pause).await.is_none() {
            return;
        }
    }
}

/// One step: resolves `finalized` and settles the next range up to it (and to
/// the sweep frontier).
pub(super) async fn tick(ctx: &RunContext, chain_id: i64, state: &mut ReaderState) -> TickOutcome {
    let bridge_id = ctx.bridge_id;
    let (Some(chain), Some(progress)) = (
        ctx.chains.iter().find(|chain| chain.chain_id == chain_id),
        ctx.progress.get(&chain_id),
    ) else {
        tracing::warn!(bridge_id, chain_id, "unknown OP interop chain");
        count_error(ctx, chain_id, "head");
        return TickOutcome::Failed { stage: "head" };
    };

    let resolve = resolve_head_block(&chain.provider, HeadBlockTag::Finalized);
    let Some(head) = ctx.stop.run_until_cancelled(resolve).await else {
        return TickOutcome::Stopped;
    };
    let head = match head {
        Ok(Some(head)) => head,
        Ok(None) => {
            tracing::debug!(
                bridge_id,
                chain_id,
                "the finalized block is not available yet"
            );
            count_error(ctx, chain_id, "head");
            return TickOutcome::Failed { stage: "head" };
        }
        Err(err) => {
            tracing::warn!(
                err = %sanitize_transport_error(&err),
                bridge_id,
                chain_id,
                "failed to resolve the finalized block"
            );
            count_error(ctx, chain_id, "head");
            return TickOutcome::Failed { stage: "head" };
        }
    };
    LOG_STREAM_HEAD_BLOCK
        .with_label_values(&[&bridge_id.to_string(), &chain_id.to_string(), "finalized"])
        .set(head as f64);

    let from = progress.final_frontier().saturating_add(1);
    let sweep_frontier = progress
        .sweep_frontier
        .load(std::sync::atomic::Ordering::SeqCst);
    let ready = head.min(sweep_frontier);
    if from > ready {
        return TickOutcome::Idle;
    }
    let to = ready.min(from.saturating_add(state.window.max(1) - 1));
    tracing::info!(
        bridge_id,
        chain_id,
        from_block = from,
        to_block = to,
        size =? (to - from + 1),
        "scanning FINALITY logs"
    );

    match settle_range(ctx, chain, from, to).await {
        Ok(true) => {
            state.window = widened_width(state.window, ctx.settings.batch_size);
            TickOutcome::Advanced {
                from,
                to,
                behind: to < ready,
            }
        }
        Ok(false) => TickOutcome::Stopped,
        Err(err) => {
            tracing::warn!(
                err = %sanitize_transport_error(&err),
                bridge_id,
                chain_id,
                from_block = from,
                to_block = to,
                stage = err.stage,
                "OP interop finality reader could not settle a range; it will be repeated"
            );
            count_error(ctx, chain_id, err.stage);
            if matches!(err.stage, "fetch" | "strict") {
                state.window = narrowed_width(state.window);
            }
            TickOutcome::Failed { stage: err.stage }
        }
    }
}

/// Reads and settles `[from, to]`; `false` when stopped before the verdict.
async fn settle_range(
    ctx: &RunContext,
    chain: &OpInteropChainConfig,
    from: u64,
    to: u64,
) -> Result<bool, FinalityError> {
    let chain_id = chain.chain_id;
    let read = read_range(ctx, chain, from, to);
    let Some(read) = ctx.stop.run_until_cancelled(read).await else {
        return Ok(false);
    };
    let mut read = read?;

    loop {
        // No RPC call is made while this is held.
        let guard = ctx.confirmed_writes.write().await;
        if ctx.stop.is_cancelled() {
            return Ok(false);
        }
        match compare(ctx, chain_id, &read).await? {
            Comparison::NeedsStrictRead => {
                drop(guard);
                let strict = read_range_strictly(ctx, chain, &read);
                let Some(strict) = ctx.stop.run_until_cancelled(strict).await else {
                    return Ok(false);
                };
                read = strict?;
            }
            // From here on the steps run to the end, whatever the stop token
            // says.
            Comparison::Verdict(verdict) => {
                apply_logs(ctx, chain_id, &read).await?;
                let settled = settle_legs(ctx, chain_id, &read, &verdict).await?;
                if !settled.is_empty() {
                    flush(ctx).await?;
                }
                retract_orphans(ctx, chain_id, &verdict.orphans, &settled).await?;
                advance(ctx, chain_id, to).await?;
                return Ok(true);
            }
        }
    }
}

/// The range's logs, from a node that has finalized the whole range.
pub(super) async fn read_range(
    ctx: &RunContext,
    chain: &OpInteropChainConfig,
    from: u64,
    to: u64,
) -> Result<FinalRead, FinalityError> {
    let fetch = async {
        let filter = ctx.registry.filter_for_chain(chain.chain_id)?;
        let logs = fetch_final_logs(&chain.provider, &filter, from, to).await?;
        check_on_final_chain(&chain.provider, &logs, to).await?;
        anyhow::Ok(logs)
    };
    let logs = fetch.await.map_err(at_stage("fetch"))?;
    Ok(FinalRead {
        from,
        to,
        logs,
        strict: None,
    })
}

/// The range block by block, each by its final hash. A node without the block
/// answers an error, not an empty list. Logs of another block are
/// refused, and so is an answer without a log that the range answer `read`
/// holds for the same block: a node that ignores `blockHash` can also answer
/// an empty list.
pub(super) async fn read_range_strictly(
    ctx: &RunContext,
    chain: &OpInteropChainConfig,
    read: &FinalRead,
) -> Result<FinalRead, FinalityError> {
    let (from, to) = (read.from, read.to);
    let fetch = async {
        let filter = ctx.registry.filter_for_chain(chain.chain_id)?;
        let mut logs = Vec::new();
        let mut hashes = HashMap::new();
        for number in from..=to {
            let hash = final_block_hash(&chain.provider, number).await?;
            let block_logs = chain
                .provider
                .get_logs(&filter.clone().at_block_hash(hash))
                .await
                .with_context(|| format!("failed to fetch the logs of block {number}"))?;
            // A node that ignores `blockHash` answers for another block.
            ensure!(
                block_logs.iter().all(|log| log.block_hash == Some(hash)),
                "the node answered the logs of another block for block {number} ({hash})"
            );
            ensure!(
                read.logs
                    .iter()
                    .filter(|log| log.block_hash == Some(hash))
                    .all(|log| block_logs
                        .iter()
                        .any(|other| other.log_index == log.log_index)),
                "the node left out logs of block {number} ({hash}) that its range answer holds"
            );
            logs.extend(block_logs);
            hashes.insert(number, hash);
        }
        anyhow::Ok((logs, hashes))
    };
    let (logs, hashes) = fetch.await.map_err(at_stage("strict"))?;
    Ok(FinalRead {
        from,
        to,
        logs,
        strict: Some(hashes),
    })
}

/// The confirmed ledger rows of the range.
async fn confirmed_rows(
    ctx: &RunContext,
    chain_id: i64,
    read: &FinalRead,
) -> Result<Vec<LedgerEvent>> {
    let from = i64::try_from(read.from).context("block number does not fit i64")?;
    let to = i64::try_from(read.to).context("block number does not fit i64")?;
    op_interop_events_in_range(
        ctx.db.db.as_ref(),
        ctx.bridge_id,
        chain_id,
        OpInteropEventState::Confirmed,
        from,
        to,
    )
    .await
    .context("failed to select the confirmed OP interop rows")
}

/// Compares the read with the confirmed rows of the range. A confirmed row
/// whose log the read does not hold is a suspect: it needs a strict read
/// before anything is written. With one, a suspect is an orphan, unless its
/// block is the final one of its height: then the node left the log out, and
/// going on would lose it if it was never applied (I3). The filter covers every
/// kind of row, whatever the config, so there is no other reason.
pub(super) async fn compare(
    ctx: &RunContext,
    chain_id: i64,
    read: &FinalRead,
) -> Result<Comparison, FinalityError> {
    let rows = confirmed_rows(ctx, chain_id, read)
        .await
        .map_err(at_stage("compare"))?;
    let canonical: HashSet<(B256, u64)> = read
        .logs
        .iter()
        .filter_map(|log| Some((log.block_hash?, log.log_index?)))
        .collect();

    let mut suspects = Vec::new();
    for row in rows {
        let key = ledger_key(&row).map_err(at_stage("compare"))?;
        if !canonical.contains(&key) {
            suspects.push((key, row));
        }
    }
    let hashes = match &read.strict {
        Some(hashes) => hashes,
        None if suspects.is_empty() => {
            return Ok(Comparison::Verdict(Verdict {
                canonical,
                orphans: Vec::new(),
            }));
        }
        None => return Ok(Comparison::NeedsStrictRead),
    };

    let mut orphans = Vec::new();
    for ((block_hash, log_index), row) in suspects {
        let canonical_hash = u64::try_from(row.block_number)
            .ok()
            .and_then(|number| hashes.get(&number).copied())
            .context("no canonical hash for a ledger row of the range")
            .map_err(at_stage("compare"))?;
        if block_hash == canonical_hash {
            return Err(at_stage("strict")(anyhow!(
                "the node left out log {log_index} of block {} ({block_hash}) that the ledger \
                 holds as {}",
                row.block_number,
                row.event_kind
            )));
        }
        orphans.push(Orphan {
            row,
            canonical_hash,
        });
    }
    Ok(Comparison::Verdict(Verdict { canonical, orphans }))
}

/// `(block_hash, log_index)` of a ledger row.
pub(super) fn ledger_key(row: &LedgerEvent) -> Result<(B256, u64)> {
    Ok((
        B256::try_from(row.block_hash.as_slice())
            .context("a ledger row holds a malformed block hash")?,
        u64::try_from(row.log_index).context("a ledger row holds a negative log index")?,
    ))
}

/// Applies **every** log of the range, whatever the ledger holds.
pub(super) async fn apply_logs(
    ctx: &RunContext,
    chain_id: i64,
    read: &FinalRead,
) -> Result<(), FinalityError> {
    OpInteropIndexer::process_batch(ctx, chain_id, &read.logs, ReadMode::Final)
        .await
        .map_err(|err| at_stage("apply")(err.error))
}

/// Applies the range's verdict to every entry named by its confirmed rows
/// (selected again, so it includes what `apply_logs` wrote) and persists them.
/// Returns the message ids that had an entry.
pub(super) async fn settle_legs(
    ctx: &RunContext,
    chain_id: i64,
    read: &FinalRead,
    verdict: &Verdict,
) -> Result<HashSet<i64>, FinalityError> {
    let settle = async {
        let ids: BTreeSet<i64> = confirmed_rows(ctx, chain_id, read)
            .await?
            .into_iter()
            .filter_map(|row| row.message_id)
            .collect();
        let bridge_id = i16::try_from(ctx.bridge_id).context("bridge_id out of range")?;
        let keys: Vec<Key> = ids.into_iter().map(|id| Key::new(id, bridge_id)).collect();
        let range = FinalRange {
            chain_id: ChainId::try_from(chain_id).context("negative chain id")?,
            from: read.from,
            to: read.to,
            canonical: &verdict.canonical,
        };

        let mut settled = HashSet::new();
        for chunk in keys.chunks(SETTLE_BATCH) {
            let existing = ctx
                .expiry
                .alter_existing_durably(&ctx.buffer, chunk, |message: &mut Message| {
                    (message.settle_range(&range), QueueAdjust::Follow)
                })
                .await
                .context("failed to settle OP interop legs in the buffer")?;
            settled.extend(existing.into_iter().map(|key| key.message_id));
        }
        anyhow::Ok(settled)
    };
    settle.await.map_err(at_stage("settle"))
}

/// One maintenance cycle: the canonical rows, the settled messages, their
/// stats.
pub(super) async fn flush(ctx: &RunContext) -> Result<(), FinalityError> {
    ctx.buffer.run().await.map_err(at_stage("flush"))
}

/// Retracts the orphan rows in the ledger and reports them. `with_entry` are
/// the message ids `settle_legs` found.
pub(super) async fn retract_orphans(
    ctx: &RunContext,
    chain_id: i64,
    orphans: &[Orphan],
    with_entry: &HashSet<i64>,
) -> Result<(), FinalityError> {
    if orphans.is_empty() {
        return Ok(());
    }
    let keys: Vec<(Vec<u8>, i64)> = orphans
        .iter()
        .map(|orphan| (orphan.row.block_hash.clone(), orphan.row.log_index))
        .collect();
    retract_op_interop_events(
        ctx.db.db.as_ref(),
        ctx.bridge_id,
        chain_id,
        OpInteropEventState::Confirmed,
        &keys,
    )
    .await
    .context("failed to retract the orphaned OP interop rows")
    .map_err(at_stage("retract"))?;

    let leg_kinds = [
        OpInteropEvent::SentMessage.as_str(),
        OpInteropEvent::RelayedMessage.as_str(),
    ];
    for Orphan {
        row,
        canonical_hash,
    } in orphans
    {
        metrics::OP_INTEROP_LEGS_ORPHANED_TOTAL
            .with_label_values(&[
                ctx.bridge_id.to_string().as_str(),
                chain_id.to_string().as_str(),
                row.event_kind.as_str(),
            ])
            .inc();
        let message_hash = row.message_hash.as_deref().map(alloy::hex::encode_prefixed);
        let block_hash = alloy::hex::encode_prefixed(&row.block_hash);
        tracing::warn!(
            bridge_id = ctx.bridge_id,
            chain_id,
            message_id = row.message_id,
            message_hash,
            event_kind = %row.event_kind,
            block_number = row.block_number,
            log_index = row.log_index,
            block_hash,
            canonical_hash = %canonical_hash,
            "OP interop ledger row is not on the final chain; retracted"
        );
        if leg_kinds.contains(&row.event_kind.as_str())
            && row.message_id.is_none_or(|id| !with_entry.contains(&id))
        {
            tracing::warn!(
                bridge_id = ctx.bridge_id,
                chain_id,
                message_id = row.message_id,
                message_hash,
                "no buffer entry; the canonical row is left as it is"
            );
        }
    }
    Ok(())
}

/// Moves the cursor past `to` and raises the final frontier to it.
pub(super) async fn advance(ctx: &RunContext, chain_id: i64, to: u64) -> Result<(), FinalityError> {
    let advance = async {
        let progress = ctx
            .progress
            .get(&chain_id)
            .with_context(|| format!("no progress for OP interop chain {chain_id}"))?;
        ctx.db
            .raise_finality_cursor(ctx.bridge_id, chain_id, to.saturating_add(1))
            .await?;
        set_frontier_gauge(ctx, chain_id, progress.raise_final_frontier(to));
        anyhow::Ok(())
    };
    advance.await.map_err(at_stage("cursor"))
}

fn set_frontier_gauge(ctx: &RunContext, chain_id: i64, frontier: u64) {
    metrics::OP_INTEROP_FINALITY_FRONTIER
        .with_label_values(&[&ctx.bridge_id.to_string(), &chain_id.to_string()])
        .set(i64::try_from(frontier).unwrap_or(i64::MAX));
}

fn count_error(ctx: &RunContext, chain_id: i64, stage: &str) {
    metrics::OP_INTEROP_FINALITY_ERRORS_TOTAL
        .with_label_values(&[
            ctx.bridge_id.to_string().as_str(),
            chain_id.to_string().as_str(),
            stage,
        ])
        .inc();
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy::primitives::B256;
    use interchain_indexer_entity::{
        crosschain_messages, indexer_checkpoints, indexer_failures, op_interop_events,
        pending_messages, sea_orm_active_enums::MessageStatus,
    };
    use pretty_assertions::assert_eq;
    use sea_orm::{ConnectionTrait, EntityTrait, TransactionTrait};

    use super::*;
    use crate::{
        IndexedChains, InterchainDatabase, MessageBufferSettings, StatsService,
        indexer::{
            op_interop::{
                indexer::{
                    seed_native_tokens_into,
                    tests::{
                        BRIDGE_ID, DESTINATION, SOURCE, assert_counted_once, feed, feed_overlay,
                        in_block, late_expire, late_refund, late_send, ledger, ledger_rows_of,
                        message_0, message_0_key, new_buffer, op_interop, pending_count, row_of,
                        run_context, send_batch, setup, transfers,
                    },
                },
                sweep,
                test_fixtures::{foreign_read, relay_logs, send_calls},
            },
            range_driver::RangeProcessor,
        },
        log_stream::{
            LogBatch, ScanDirection,
            test_support::{HeadMockService, LogsGate, ScriptedLogs, TaggedHead},
        },
        message_buffer::MessageBuffer,
    };

    const SEND_BLOCK: u64 = 498_922;
    const RELAY_BLOCK: u64 = 895_701;
    const LATE_BLOCK: u64 = 498_953;

    /// `(chain, final frontier, head)`.
    const CHAINS: [(i64, u64, u64); 2] =
        [(SOURCE, 498_900, 498_950), (DESTINATION, 895_690, 895_720)];

    struct Stand {
        db: InterchainDatabase,
        buffer: Arc<MessageBuffer<Message>>,
        ctx: RunContext,
        source: HeadMockService,
        destination: HeadMockService,
        _guard: blockscout_service_launcher::test_database::TestDbGuard,
    }

    impl Stand {
        fn mock(&self, chain_id: i64) -> &HeadMockService {
            if chain_id == SOURCE {
                &self.source
            } else {
                &self.destination
            }
        }

        fn chain(&self, chain_id: i64) -> OpInteropChainConfig {
            self.ctx
                .chains
                .iter()
                .find(|chain| chain.chain_id == chain_id)
                .unwrap()
                .clone()
        }

        /// Replaces the chain's node.
        fn set_mock(&mut self, chain_id: i64, mock: HeadMockService) {
            for chain in &mut self.ctx.chains {
                if chain.chain_id == chain_id {
                    chain.provider = mock.provider();
                }
            }
            if chain_id == SOURCE {
                self.source = mock;
            } else {
                self.destination = mock;
            }
        }
    }

    fn head_of(chain_id: i64) -> u64 {
        CHAINS.iter().find(|chain| chain.0 == chain_id).unwrap().2
    }

    fn frontier_of(chain_id: i64) -> u64 {
        CHAINS.iter().find(|chain| chain.0 == chain_id).unwrap().1
    }

    /// Both chains seeded at their frontier, with the canonical logs above it.
    async fn stand_at(
        name: &str,
        source_logs: Vec<Log>,
        destination_logs: Vec<Log>,
        hot_ttl: Duration,
    ) -> Stand {
        let (guard, db) = setup(name).await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, hot_ttl);
        let ctx = run_context(&db, buffer.clone());
        let source = HeadMockService::new(0, vec![]);
        let destination = HeadMockService::new(0, vec![]);
        let mut stand = Stand {
            db,
            buffer,
            ctx,
            source: source.clone(),
            destination: destination.clone(),
            _guard: guard,
        };
        stand.set_mock(SOURCE, source);
        stand.set_mock(DESTINATION, destination);
        for ((chain_id, frontier, head), logs) in
            CHAINS.into_iter().zip([source_logs, destination_logs])
        {
            stand
                .db
                .seed_catchup_floor(BRIDGE_ID, chain_id, 1, 1, head)
                .await
                .unwrap();
            stand
                .db
                .raise_finality_cursor(BRIDGE_ID, chain_id, frontier + 1)
                .await
                .unwrap();
            let progress = &stand.ctx.progress[&chain_id];
            progress.set_final_frontier(frontier);
            progress.raise_frontier(head);
            let mock = stand.mock(chain_id);
            mock.set_tagged_head(TaggedHead::Block(head));
            mock.set_blocks(frontier + 1..=head, logs);
        }
        stand
    }

    async fn stand(name: &str, source_logs: Vec<Log>, destination_logs: Vec<Log>) -> Stand {
        stand_at(name, source_logs, destination_logs, Duration::from_secs(60)).await
    }

    /// The confirmed read of `logs`, then one maintenance cycle.
    async fn confirm(stand: &Stand, chain_id: i64, logs: Vec<Log>) {
        feed(&stand.ctx, chain_id, logs).await;
        stand.buffer.run().await.unwrap();
    }

    /// A new buffer and context over the same database and nodes.
    async fn restart(stand: &mut Stand) {
        let buffer = new_buffer(&stand.db, Duration::from_secs(60));
        let mut ctx = run_context(&stand.db, buffer.clone());
        ctx.chains = stand.ctx.chains.clone();
        for chain in &ctx.chains {
            assert!(seed(&ctx, chain).await.unwrap());
            let head = head_of(chain.chain_id);
            ctx.progress[&chain.chain_id].raise_frontier(head);
        }
        stand.buffer = buffer;
        stand.ctx = ctx;
    }

    async fn tick_once(stand: &Stand, chain_id: i64) -> TickOutcome {
        let mut state = ReaderState {
            window: stand.ctx.settings.batch_size,
        };
        tick(&stand.ctx, chain_id, &mut state).await
    }

    /// Ticks until the chain's reader is idle.
    async fn settle_chain(stand: &Stand, chain_id: i64) {
        let mut state = ReaderState {
            window: stand.ctx.settings.batch_size,
        };
        loop {
            match tick(&stand.ctx, chain_id, &mut state).await {
                TickOutcome::Idle => return,
                TickOutcome::Advanced { .. } => {}
                other => panic!("chain {chain_id}: {other:?}"),
            }
        }
    }

    async fn row(stand: &Stand) -> crosschain_messages::Model {
        message_0(&stand.db).await.expect("the row exists")
    }

    async fn cursor_of(stand: &Stand, chain_id: i64) -> u64 {
        stand
            .db
            .get_checkpoint(BRIDGE_ID as u64, chain_id as u64)
            .await
            .unwrap()
            .expect("a checkpoint")
            .validated_finality_cursor()
    }

    async fn pending_rows(db: &InterchainDatabase) -> Vec<pending_messages::Model> {
        pending_messages::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    /// `(chain, block, state)` of the ledger rows of `kind`.
    async fn states_of(db: &InterchainDatabase, kind: &str) -> Vec<(u64, String)> {
        let mut states: Vec<(u64, String)> = ledger_rows_of(db, kind)
            .await
            .into_iter()
            .map(|row| (row.block_number as u64, row.state))
            .collect();
        states.sort();
        states
    }

    fn state_rows(rows: &[(u64, &str)]) -> Vec<(u64, String)> {
        rows.iter()
            .map(|(block, state)| (*block, state.to_string()))
            .collect()
    }

    /// Settled: `completed` with the marker, counted once, no entry anywhere.
    async fn assert_settled(stand: &Stand) {
        let row = row(stand).await;
        assert_eq!(row.status, MessageStatus::Completed);
        assert_eq!(op_interop(&row)["final"], true);
        assert_eq!(row.stats_processed, 1);
        assert_counted_once(&stand.db).await;
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!stand.buffer.contains_hot(&message_0_key()));
    }

    async fn assert_uncounted(stand: &Stand, status: MessageStatus) {
        let row = row(stand).await;
        assert_eq!(row.status, status);
        assert_eq!(row.stats_processed, 0);
        assert_eq!(transfers(&stand.db).await[0].stats_processed, 0);
    }

    /// The send moved to another block.
    fn moved_send(number: u64) -> Vec<Log> {
        in_block(send_batch(), 0xC7, Some(number), None)
    }

    fn sent_hash() -> B256 {
        send_batch()[0].block_hash.unwrap()
    }

    async fn strip_final_flags(db: &InterchainDatabase) {
        db.db
            .execute_unprepared(
                "UPDATE pending_messages SET payload = payload \
                 #- '{inner,sources,0,finalized}' #- '{inner,destinations,0,finalized}'",
            )
            .await
            .unwrap();
    }

    #[rstest::rstest]
    #[case::source_first("op_finality_settle_source_first", true, false)]
    #[case::destination_first("op_finality_settle_destination_first", false, false)]
    #[case::source_first_legacy("op_finality_settle_source_first_legacy", true, true)]
    #[case::destination_first_legacy("op_finality_settle_destination_first_legacy", false, true)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_settles_a_message_once_both_legs_are_final(
        #[case] name: &str,
        #[case] source_first: bool,
        #[case] legacy: bool,
    ) {
        let mut stand = stand(name, send_batch(), relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        if legacy {
            strip_final_flags(&stand.db).await;
            restart(&mut stand).await;
        }
        let order = if source_first {
            [SOURCE, DESTINATION]
        } else {
            [DESTINATION, SOURCE]
        };

        settle_chain(&stand, order[0]).await;
        assert_uncounted(&stand, MessageStatus::Completed).await;
        assert_eq!(op_interop(&row(&stand).await)["final"], false);
        assert_eq!(pending_count(&stand.db).await, 1);

        settle_chain(&stand, order[1]).await;
        assert_settled(&stand).await;
        for chain_id in order {
            assert_eq!(cursor_of(&stand, chain_id).await, head_of(chain_id) + 1);
        }
    }

    /// The end state of a source moved to `number`, settled on both chains.
    async fn assert_source_moved(stand: &Stand, number: u64) {
        assert_settled(stand).await;
        let row = row(stand).await;
        assert_eq!(op_interop(&row)["source"]["block_number"], number);
        assert_eq!(op_interop(&row)["source"]["safety"], "confirmed");
        let old = row_of(&stand.db, SOURCE, sent_hash(), 1).await;
        assert_eq!(old.state, "retracted");
        assert!(old.retracted_seen_at.is_some());
        let new = row_of(&stand.db, SOURCE, B256::repeat_byte(0xC7), 1).await;
        assert_eq!(new.state, "confirmed");
        assert_eq!(
            states_of(&stand.db, "relayed_message").await,
            state_rows(&[(RELAY_BLOCK, "confirmed")])
        );
    }

    #[rstest::rstest]
    #[case::down("op_finality_source_moved_down", SEND_BLOCK - 1)]
    #[case::up("op_finality_source_moved_up", SEND_BLOCK + 1)]
    #[case::same_height("op_finality_source_moved_same_height", SEND_BLOCK)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_source_moved(#[case] name: &str, #[case] number: u64) {
        let stand = stand(name, moved_send(number), relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        settle_chain(&stand, SOURCE).await;
        let shown = row(&stand).await;
        assert_eq!(shown.status, MessageStatus::Completed);
        assert_eq!(op_interop(&shown)["source"]["block_number"], number);

        settle_chain(&stand, DESTINATION).await;
        assert_source_moved(&stand, number).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_source_dropped() {
        let stand = stand("op_finality_source_dropped", vec![], relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        settle_chain(&stand, SOURCE).await;

        assert_uncounted(&stand, MessageStatus::Invalidated).await;
        assert_eq!(pending_count(&stand.db).await, 1, "the entry is kept");
        assert_eq!(
            states_of(&stand.db, "sent_message").await,
            state_rows(&[(SEND_BLOCK, "retracted")])
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_relay_dropped_then_relayed_again() {
        let stand = stand("op_finality_relay_dropped", send_batch(), vec![]).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;
        assert_uncounted(&stand, MessageStatus::Initiated).await;
        assert_eq!(row(&stand).await.dst_tx_hash, None);

        let again = in_block(relay_logs(), 0xC3, Some(895_730), None);
        stand
            .destination
            .set_blocks(895_721..=895_740, again.clone());
        stand
            .destination
            .set_tagged_head(TaggedHead::Block(895_740));
        confirm(&stand, DESTINATION, again).await;
        stand.ctx.progress[&DESTINATION].raise_frontier(895_740);
        assert_uncounted(&stand, MessageStatus::Completed).await;

        settle_chain(&stand, DESTINATION).await;
        assert_settled(&stand).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_both_legs_moved() {
        let stand = stand("op_finality_both_moved", moved_send(SEND_BLOCK - 1), vec![]).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;

        assert_uncounted(&stand, MessageStatus::Initiated).await;
        let row = row(&stand).await;
        assert_eq!(op_interop(&row)["source"]["block_number"], SEND_BLOCK - 1);
        assert_eq!(row.dst_tx_hash, None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_reads_a_log_the_confirmed_stream_never_saw() {
        let stand = stand("op_finality_never_seen", send_batch(), relay_logs()).await;

        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;

        assert_settled(&stand).await;
    }

    fn strict_reads(mock: &HeadMockService) -> usize {
        mock.calls()
            .iter()
            .filter(|(method, params)| {
                method == "eth_getLogs" && params[0].get("blockHash").is_some()
            })
            .count()
    }

    fn script_one_empty_answer(mock: &HeadMockService) {
        // The script is shared with the mock the context uses.
        let _ = mock.clone().with_logs(vec![ScriptedLogs::Logs(vec![])]);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_empty_answer_with_the_same_hashes_retracts_nothing() {
        let stand = stand("op_finality_empty_same", send_batch(), relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        script_one_empty_answer(&stand.source);

        settle_chain(&stand, SOURCE).await;

        assert!(strict_reads(&stand.source) > 0);
        for row in ledger(&stand.db).await {
            assert_eq!(row.state, "confirmed", "{row:?}");
        }
        assert_uncounted(&stand, MessageStatus::Completed).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_empty_answer_after_a_reorg_finds_the_moved_send() {
        let stand = stand(
            "op_finality_empty_reorg",
            moved_send(SEND_BLOCK - 1),
            relay_logs(),
        )
        .await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        script_one_empty_answer(&stand.source);

        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;

        assert!(strict_reads(&stand.source) > 0);
        assert_source_moved(&stand, SEND_BLOCK - 1).await;
    }

    /// The ledger, the row, the pending payloads and the cursor of `SOURCE`.
    async fn snapshot(
        stand: &Stand,
    ) -> (
        Vec<op_interop_events::Model>,
        crosschain_messages::Model,
        Vec<pending_messages::Model>,
        u64,
    ) {
        (
            ledger(&stand.db).await,
            row(stand).await,
            pending_rows(&stand.db).await,
            cursor_of(stand, SOURCE).await,
        )
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_refuses_logs_of_a_stale_fork() {
        let stand = stand(
            "op_finality_stale_fork",
            moved_send(SEND_BLOCK),
            relay_logs(),
        )
        .await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        let _ = stand
            .source
            .clone()
            .with_logs(vec![ScriptedLogs::Logs(send_batch())]);
        let before = snapshot(&stand).await;

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage: "fetch" }
        );
        assert_eq!(snapshot(&stand).await, before);

        settle_chain(&stand, SOURCE).await;
        assert_eq!(cursor_of(&stand, SOURCE).await, head_of(SOURCE) + 1);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_null_header_in_the_strict_read_changes_nothing() {
        let mut stand = stand("op_finality_null_header", vec![], relay_logs()).await;
        // A node that lacks one height.
        let mock = HeadMockService::new(0, vec![TaggedHead::Block(head_of(SOURCE))]);
        mock.set_blocks(frontier_of(SOURCE) + 1..=SEND_BLOCK - 2, vec![]);
        mock.set_blocks(SEND_BLOCK..=head_of(SOURCE), vec![]);
        stand.set_mock(SOURCE, mock);
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        let before = snapshot(&stand).await;

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage: "strict" }
        );
        assert_eq!(snapshot(&stand).await, before);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_strict_read_refuses_the_logs_of_another_block() {
        let mut stand = stand("op_finality_strict_stray", vec![], relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        settle_chain(&stand, DESTINATION).await;
        let before = snapshot(&stand).await;
        // The final chain does not hold the send. The range answer says so, the
        // answer by block hash holds the orphan.
        let node = stand
            .source
            .clone()
            .with_logs(vec![ScriptedLogs::Logs(vec![])]);
        node.set_answer_by_hash(SEND_BLOCK, send_batch());
        stand.set_mock(SOURCE, node.clone());

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage: "strict" }
        );
        assert_eq!(snapshot(&stand).await, before);
        assert_uncounted(&stand, MessageStatus::Completed).await;

        // The node is repaired: the same range is read again.
        node.set_blocks(SEND_BLOCK..=SEND_BLOCK, vec![]);
        settle_chain(&stand, SOURCE).await;
        assert_uncounted(&stand, MessageStatus::Invalidated).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_strict_read_refuses_an_answer_without_a_log_of_the_range() {
        // The send moved to a height the confirmed stream has passed: only the
        // final read can find it.
        let stand = stand(
            "op_finality_strict_empty",
            moved_send(SEND_BLOCK - 1),
            relay_logs(),
        )
        .await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        let before = snapshot(&stand).await;
        // The range answer holds the moved send, the answer by its block hash is
        // empty.
        let node = stand
            .source
            .clone()
            .with_logs(vec![ScriptedLogs::Logs(moved_send(SEND_BLOCK - 1))]);
        node.set_answer_by_hash(SEND_BLOCK - 1, vec![]);

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage: "strict" }
        );
        assert_eq!(snapshot(&stand).await, before);

        // The node is repaired: the same range is read again.
        node.set_answer_by_hash(SEND_BLOCK - 1, moved_send(SEND_BLOCK - 1));
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;
        assert_settled(&stand).await;
    }

    /// The steps of a tick up to `last`, without the stop.
    async fn run_steps(stand: &Stand, chain_id: i64, last: u8) {
        let ctx = &stand.ctx;
        let chain = stand.chain(chain_id);
        let (from, to) = (frontier_of(chain_id) + 1, head_of(chain_id));
        let mut read = read_range(ctx, &chain, from, to).await.unwrap();
        let verdict = loop {
            match compare(ctx, chain_id, &read).await.unwrap() {
                Comparison::Verdict(verdict) => break verdict,
                Comparison::NeedsStrictRead => {
                    read = read_range_strictly(ctx, &chain, &read).await.unwrap();
                }
            }
        };
        apply_logs(ctx, chain_id, &read).await.unwrap();
        if last < 7 {
            return;
        }
        let settled = settle_legs(ctx, chain_id, &read, &verdict).await.unwrap();
        if last < 8 {
            return;
        }
        flush(ctx).await.unwrap();
        if last < 9 {
            return;
        }
        retract_orphans(ctx, chain_id, &verdict.orphans, &settled)
            .await
            .unwrap();
    }

    #[rstest::rstest]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_resumes_after_a_stop(
        #[values(SOURCE, DESTINATION)] stopped: i64,
        #[values(6, 7, 8, 9)] step: u8,
    ) {
        let name = format!("op_finality_resume_{stopped}_{step}");
        let mut stand = stand(&name, moved_send(SEND_BLOCK - 1), relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        run_steps(&stand, stopped, step).await;
        restart(&mut stand).await;
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;

        assert_source_moved(&stand, SEND_BLOCK - 1).await;
    }

    #[rstest::rstest]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_resumes_with_only_the_other_side_stored(#[values(6, 7, 8, 9)] step: u8) {
        let name = format!("op_finality_resume_one_side_{step}");
        let mut stand = stand_at(&name, send_batch(), relay_logs(), Duration::ZERO).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        assert!(!stand.buffer.contains_hot(&message_0_key()), "offloaded");
        assert_eq!(pending_count(&stand.db).await, 1);

        run_steps(&stand, SOURCE, step).await;
        restart(&mut stand).await;
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;

        assert_settled(&stand).await;
    }

    #[rstest::rstest]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_and_the_sweep_agree(
        #[values(false, true)] sweep_around: bool,
        #[values(false, true)] raw: bool,
    ) {
        let name = format!("op_finality_sweep_{sweep_around}_{raw}");
        let (chain_id, logs, block) = if raw {
            (DESTINATION, vec![foreign_read(0)], RELAY_BLOCK)
        } else {
            (SOURCE, send_batch(), SEND_BLOCK)
        };
        let (source_logs, destination_logs) = if raw {
            (vec![], logs.clone())
        } else {
            (logs.clone(), vec![])
        };
        let mut stand = stand(&name, source_logs, destination_logs).await;
        feed_overlay(&stand.ctx, chain_id, logs).await;
        stand.buffer.run().await.unwrap();

        if sweep_around {
            let rows = sweep::select(&stand.ctx, chain_id, block).await.unwrap();
            assert!(!rows.is_empty());
            settle_chain(&stand, chain_id).await;
            sweep::retract_in_buffer(&stand.ctx, &rows).await.unwrap();
            stand.buffer.run().await.unwrap();
            sweep::retract_in_ledger(&stand.ctx, chain_id, &rows)
                .await
                .unwrap();
        } else {
            let outcome = sweep::sweep(&stand.ctx, chain_id, block).await.unwrap();
            assert!(outcome.retracted > 0);
            settle_chain(&stand, chain_id).await;
        }

        for restarted in [false, true] {
            if restarted {
                restart(&mut stand).await;
                settle_chain(&stand, chain_id).await;
                stand.buffer.run().await.unwrap();
            }
            for row in ledger(&stand.db).await {
                assert_eq!(row.state, "confirmed", "{restarted}: {row:?}");
            }
            if raw {
                assert!(message_0(&stand.db).await.is_none());
                continue;
            }
            assert_eq!(row(&stand).await.status, MessageStatus::Initiated);
            assert_eq!(
                op_interop(&row(&stand).await)["source"]["safety"],
                "confirmed"
            );
            let pending = pending_rows(&stand.db).await;
            assert_eq!(pending.len(), 1);
            let source = &pending[0].payload["inner"]["sources"][0];
            assert_eq!(source["state"], "confirmed", "{source}");
            assert_eq!(source["finalized"], true);
        }
    }

    fn late_logs(calls: Vec<Vec<Log>>) -> Vec<Log> {
        calls.into_iter().flatten().collect()
    }

    /// `SOURCE` with the head above the late events' block.
    async fn late_stand(name: &str, canonical: Vec<Log>) -> Stand {
        let stand = stand(name, vec![], vec![]).await;
        stand
            .source
            .set_blocks(frontier_of(SOURCE) + 1..=498_960, canonical);
        stand.source.set_tagged_head(TaggedHead::Block(498_960));
        stand.ctx.progress[&SOURCE].raise_frontier(498_960);
        stand
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_applies_facts_only_from_final_blocks() {
        let stand = late_stand(
            "op_finality_late_facts",
            late_logs(vec![late_send(), late_expire(), late_refund()]),
        )
        .await;
        assert_eq!(late_expire()[0].block_number, Some(LATE_BLOCK));
        confirm(&stand, SOURCE, late_send()).await;
        confirm(&stand, SOURCE, late_expire()).await;
        confirm(&stand, SOURCE, late_refund()).await;

        assert_eq!(ledger_rows_of(&stand.db, "message_expired").await.len(), 1);
        assert_eq!(ledger_rows_of(&stand.db, "refund_eth").await.len(), 1);
        let shown = row(&stand).await;
        assert_eq!(shown.status, MessageStatus::Initiated);
        assert!(op_interop(&shown).get("message_expired").is_none());

        settle_chain(&stand, SOURCE).await;

        let shown = row(&stand).await;
        assert_eq!(shown.status, MessageStatus::Expired);
        assert!(op_interop(&shown).get("message_expired").is_some());
        assert!(op_interop(&shown).get("refund").is_some());
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!stand.buffer.contains_hot(&message_0_key()));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_an_orphaned_fact_never_reaches_extra() {
        let stand = late_stand("op_finality_orphaned_fact", late_send()).await;
        confirm(&stand, SOURCE, late_send()).await;
        confirm(
            &stand,
            SOURCE,
            in_block(late_expire(), 0xAB, Some(498_955), None),
        )
        .await;

        settle_chain(&stand, SOURCE).await;

        assert_eq!(
            states_of(&stand.db, "message_expired").await,
            state_rows(&[(498_955, "retracted")])
        );
        let shown = row(&stand).await;
        assert_eq!(shown.status, MessageStatus::Initiated);
        assert!(op_interop(&shown).get("message_expired").is_none());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_orphan_without_an_entry_keeps_the_row() {
        let stand = stand("op_finality_orphan_no_entry", send_batch(), vec![]).await;
        for (chain_id, _, _) in CHAINS {
            stand.ctx.progress[&chain_id].set_final_frontier(u64::MAX);
        }
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        assert_settled(&stand).await;
        for (chain_id, frontier, _) in CHAINS {
            stand.ctx.progress[&chain_id].set_final_frontier(frontier);
        }

        settle_chain(&stand, DESTINATION).await;

        assert_eq!(
            states_of(&stand.db, "relayed_message").await,
            state_rows(&[(RELAY_BLOCK, "retracted")])
        );
        let row = row(&stand).await;
        assert_eq!(row.status, MessageStatus::Completed);
        assert_eq!(row.stats_processed, 1);
    }

    /// The node leaves the late facts out of both answers, although their block
    /// is on the final chain. Above the frontier a fact is only a ledger row, so
    /// a reader that passed it would never put it into `extra`.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_strict_read_refuses_an_answer_without_a_log_of_the_ledger() {
        let logs = late_logs(vec![late_send(), late_expire(), late_refund()]);
        let stand = late_stand("op_finality_strict_ledger", logs.clone()).await;
        confirm(&stand, SOURCE, late_send()).await;
        confirm(&stand, SOURCE, late_expire()).await;
        confirm(&stand, SOURCE, late_refund()).await;
        let before = snapshot(&stand).await;
        let refund_block = late_refund()[0].block_number.unwrap();
        stand.source.set_answer_by_hash(refund_block, vec![]);

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage: "strict" }
        );
        assert_eq!(snapshot(&stand).await, before);

        // The node is repaired: the same range is read again.
        stand.source.set_blocks(refund_block..=refund_block, logs);
        settle_chain(&stand, SOURCE).await;
        assert!(op_interop(&row(&stand).await).get("refund").is_some());
    }

    /// A pool that sends the first request of a second to `first` and the rest
    /// to `second`.
    fn pool(first: &HeadMockService, second: &HeadMockService) -> DynProvider<Ethereum> {
        let nodes = [1, 100]
            .into_iter()
            .map(|max_rps| crate::NodeConfig {
                name: format!("node-{max_rps}"),
                http_url: crate::Secret::new("http://localhost".to_string()),
                credential_header: None,
                max_rps,
                error_threshold: 1,
                cooldown_threshold: 1,
                cooldown: Duration::from_secs(60),
                multicall_batching_wait: Duration::ZERO,
            })
            .collect();
        crate::build_layered_provider_from_services(
            vec![first.clone(), second.clone()],
            nodes,
            Default::default(),
        )
    }

    /// `finalized` comes from a node on the final chain, the logs from one that
    /// is still on the old fork at that height and has not finalized it.
    #[rstest::rstest]
    #[case::it_has_the_dropped_relay("op_finality_lagging_dropped", true)]
    #[case::it_lacks_the_new_relay("op_finality_lagging_new", false)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_refuses_a_node_that_has_not_finalized_the_range(
        #[case] name: &str,
        #[case] dropped: bool,
    ) {
        let (old, new) = if dropped {
            (relay_logs(), vec![])
        } else {
            (vec![], relay_logs())
        };
        let mut stand = stand(name, send_batch(), new).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, old.clone()).await;
        settle_chain(&stand, SOURCE).await;
        let good = stand.destination.clone();
        let (frontier, head) = (frontier_of(DESTINATION), head_of(DESTINATION));
        let lagging = HeadMockService::new(0, vec![TaggedHead::Block(frontier)]);
        lagging.set_blocks(frontier + 1..=head, old);
        let provider = pool(&good, &lagging);
        stand
            .ctx
            .chains
            .iter_mut()
            .find(|chain| chain.chain_id == DESTINATION)
            .unwrap()
            .provider = provider;

        assert_eq!(
            tick_once(&stand, DESTINATION).await,
            TickOutcome::Failed { stage: "fetch" }
        );
        assert!(
            lagging
                .calls()
                .iter()
                .any(|(method, _)| method == "eth_getLogs"),
            "the lagging node was asked"
        );
        assert_eq!(cursor_of(&stand, DESTINATION).await, frontier + 1);

        stand.set_mock(DESTINATION, good);
        settle_chain(&stand, DESTINATION).await;
        if dropped {
            assert_uncounted(&stand, MessageStatus::Initiated).await;
        } else {
            assert_settled(&stand).await;
        }
    }

    /// The reader has dropped the relay; a retry then reads its block from a
    /// node that is still on the old fork.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_late_read_from_a_lagging_node_is_refused() {
        let mut stand = stand("op_finality_lagging_retry", send_batch(), vec![]).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;
        assert_uncounted(&stand, MessageStatus::Initiated).await;

        let lagging = HeadMockService::new(0, vec![TaggedHead::Block(frontier_of(DESTINATION))]);
        lagging.set_blocks(RELAY_BLOCK..=RELAY_BLOCK, relay_logs());
        stand.set_mock(DESTINATION, lagging);
        let late = LogBatch {
            from_block: RELAY_BLOCK,
            to_block: RELAY_BLOCK,
            direction: ScanDirection::Retry,
            logs: relay_logs(),
        };
        assert!(stand.ctx.process(DESTINATION, &late).await.is_err());

        stand.buffer.run().await.unwrap();
        assert_uncounted(&stand, MessageStatus::Initiated).await;
        assert_eq!(
            states_of(&stand.db, "relayed_message").await,
            state_rows(&[(RELAY_BLOCK, "retracted")])
        );
    }

    /// Swept, confirmed again, then dropped by the final chain: the row keeps
    /// the time of the first retraction.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_second_retraction_keeps_the_first_time() {
        let stand = stand("op_finality_retracted_twice", vec![], vec![]).await;
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        stand.buffer.run().await.unwrap();
        sweep::sweep(&stand.ctx, SOURCE, SEND_BLOCK).await.unwrap();
        let first = row_of(&stand.db, SOURCE, sent_hash(), 1).await;
        assert!(first.retracted_seen_at.is_some());

        confirm(&stand, SOURCE, send_batch()).await;
        settle_chain(&stand, SOURCE).await;

        let last = row_of(&stand.db, SOURCE, sent_hash(), 1).await;
        assert_eq!(last.state, "retracted");
        assert!(last.confirmed_seen_at.is_some());
        assert_eq!(last.retracted_seen_at, first.retracted_seen_at);
    }

    /// A range that fails after its logs reached the buffer is applied again on
    /// every tick. The entry's version is a persisted `u16`, so a repeat that
    /// changes nothing must not raise it.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_repeated_range_does_not_raise_the_version() {
        let stand = stand("op_finality_version", send_batch(), relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        let mut versions = Vec::new();
        for _ in 0..3 {
            run_steps(&stand, SOURCE, 7).await;
            versions.push(pending_rows(&stand.db).await[0].payload["version"].clone());
        }
        assert!(versions[0].is_u64(), "{versions:?}");
        assert!(
            versions.iter().all(|version| *version == versions[0]),
            "{versions:?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_block_it_cannot_process_holds_the_cursor() {
        let other = in_block(send_calls().remove(1), 0xD1, Some(498_930), None);
        let broken: Vec<Log> = other
            .iter()
            .cloned()
            .map(|mut log| {
                log.block_timestamp = None;
                log
            })
            .collect();
        let stand = stand(
            "op_finality_bad_block",
            [send_batch(), broken].concat(),
            vec![],
        )
        .await;

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage: "apply" }
        );
        assert!(ledger(&stand.db).await.is_empty());
        assert!(
            indexer_failures::Entity::find()
                .all(stand.db.db.as_ref())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(message_0(&stand.db).await.is_none());
        assert_eq!(cursor_of(&stand, SOURCE).await, frontier_of(SOURCE) + 1);

        stand.source.set_blocks(498_930..=498_930, other);
        settle_chain(&stand, SOURCE).await;
        assert_eq!(cursor_of(&stand, SOURCE).await, head_of(SOURCE) + 1);
        assert_eq!(ledger_rows_of(&stand.db, "sent_message").await.len(), 2);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_window_narrows_and_widens() {
        let mut stand = stand("op_finality_window", vec![], vec![]).await;
        let mock = HeadMockService::new(0, vec![TaggedHead::Block(head_of(SOURCE))])
            .with_dense_blocks(498_901, 498_920, 10);
        mock.set_blocks(frontier_of(SOURCE) + 1..=head_of(SOURCE), vec![]);
        stand.set_mock(SOURCE, mock);
        stand.ctx.settings.batch_size = 40;
        let mut state = ReaderState { window: 40 };
        let failed = TickOutcome::Failed { stage: "fetch" };
        let advanced = |from, to| TickOutcome::Advanced {
            from,
            to,
            behind: to < head_of(SOURCE),
        };

        for (expected, window) in [
            (failed, 20),
            (failed, 10),
            (advanced(498_901, 498_910), 20),
            (failed, 10),
            (advanced(498_911, 498_920), 20),
            (advanced(498_921, 498_940), 40),
            (advanced(498_941, 498_950), 40),
            (TickOutcome::Idle, 40),
        ] {
            assert_eq!(tick(&stand.ctx, SOURCE, &mut state).await, expected);
            assert_eq!(state.window, window, "{expected:?}");
        }
    }

    fn head_calls(mock: &HeadMockService) -> usize {
        mock.calls()
            .iter()
            .filter(|(method, params)| method == "eth_getBlockByNumber" && params[0] == "finalized")
            .count()
    }

    #[derive(Clone, Copy, Debug)]
    enum Start {
        NoCursor,
        StoredCursor,
        Genesis,
        AfterWipe,
    }

    #[rstest::rstest]
    #[case::no_cursor("op_finality_seed_none", Start::NoCursor)]
    #[case::stored("op_finality_seed_stored", Start::StoredCursor)]
    #[case::genesis("op_finality_seed_genesis", Start::Genesis)]
    #[case::after_wipe("op_finality_seed_wipe", Start::AfterWipe)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_seed(#[case] name: &str, #[case] start: Start) {
        let (_guard, db) = setup(name).await;
        let ctx = run_context(&db, new_buffer(&db, Duration::from_secs(60)));
        let mut chain = ctx.chains[0].clone();
        let head = if matches!(start, Start::Genesis) {
            0
        } else {
            700
        };
        let mock = HeadMockService::new(0, vec![TaggedHead::Block(head)]);
        chain.provider = mock.provider();
        db.seed_catchup_floor(BRIDGE_ID, SOURCE, 1, 1, 1000)
            .await
            .unwrap();
        match start {
            Start::NoCursor | Start::Genesis => {}
            Start::StoredCursor => {
                db.raise_finality_cursor(BRIDGE_ID, SOURCE, 501)
                    .await
                    .unwrap();
            }
            Start::AfterWipe => {
                db.raise_finality_cursor(BRIDGE_ID, SOURCE, 501)
                    .await
                    .unwrap();
                indexer_checkpoints::Entity::delete_many()
                    .exec(db.db.as_ref())
                    .await
                    .unwrap();
                db.seed_catchup_floor(BRIDGE_ID, SOURCE, 1, 1, 1000)
                    .await
                    .unwrap();
            }
        }

        assert!(seed(&ctx, &chain).await.unwrap());

        let (frontier, requests) = match start {
            Start::StoredCursor => (500, 0),
            Start::NoCursor | Start::Genesis | Start::AfterWipe => (head, 1),
        };
        assert_eq!(ctx.progress[&SOURCE].final_frontier(), frontier);
        assert_eq!(head_calls(&mock), requests);
        let checkpoint = db
            .get_checkpoint(BRIDGE_ID as u64, SOURCE as u64)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.validated_finality_cursor(), frontier + 1);
    }

    #[rstest::rstest]
    #[case::null("op_finality_seed_null", TaggedHead::Null)]
    #[case::error("op_finality_seed_error", TaggedHead::Error)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_seed_fails_without_a_finalized_head(
        #[case] name: &str,
        #[case] head: TaggedHead,
    ) {
        let (_guard, db) = setup(name).await;
        let ctx = run_context(&db, new_buffer(&db, Duration::from_secs(60)));
        let mut chain = ctx.chains[0].clone();
        chain.provider = HeadMockService::new(0, vec![head]).provider();
        db.seed_catchup_floor(BRIDGE_ID, SOURCE, 1, 1, 1000)
            .await
            .unwrap();

        seed(&ctx, &chain).await.expect_err("no finalized head");

        let checkpoint = db
            .get_checkpoint(BRIDGE_ID as u64, SOURCE as u64)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.finality_cursor, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_stops_during_a_fetch() {
        let stand = stand("op_finality_stop_fetch", send_batch(), vec![]).await;
        let gate = LogsGate::default();
        let _ = stand
            .source
            .clone()
            .with_logs(vec![ScriptedLogs::Gated(send_batch(), gate.clone())]);
        let reader = tokio::spawn(run_chain(stand.ctx.clone(), SOURCE));
        tokio::time::timeout(Duration::from_secs(10), gate.entered())
            .await
            .expect("the range is requested");

        stand.ctx.stop.cancel();

        tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .expect("the reader returns at the stop")
            .unwrap();
        assert!(ledger(&stand.db).await.is_empty());
        assert_eq!(cursor_of(&stand, SOURCE).await, frontier_of(SOURCE) + 1);
    }

    // --- Confirmed writes ---

    fn retry_batch() -> LogBatch {
        LogBatch {
            from_block: SEND_BLOCK,
            to_block: SEND_BLOCK,
            direction: ScanDirection::Retry,
            logs: send_batch(),
        }
    }

    fn header_requests(mock: &HeadMockService) -> usize {
        mock.calls()
            .iter()
            .filter(|(method, params)| {
                method == "eth_getBlockByNumber"
                    && params[0]
                        .as_str()
                        .is_some_and(|block| block.starts_with("0x"))
            })
            .count()
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_process_refuses_a_stale_batch_at_or_below_the_final_frontier() {
        let stand = stand("op_process_stale", vec![], vec![]).await;
        stand
            .source
            .set_blocks(SEND_BLOCK..=SEND_BLOCK, moved_send(SEND_BLOCK));
        stand.ctx.progress[&SOURCE].set_final_frontier(head_of(SOURCE));

        assert!(stand.ctx.process(SOURCE, &retry_batch()).await.is_err());

        assert!(ledger(&stand.db).await.is_empty());
        assert!(!stand.buffer.contains_hot(&message_0_key()));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_process_above_the_final_frontier_asks_for_no_header() {
        let stand = stand("op_process_above", send_batch(), vec![]).await;

        assert!(stand.ctx.process(SOURCE, &retry_batch()).await.is_ok());

        assert!(stand.source.calls().is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_process_repeats_the_check_when_the_frontier_rises() {
        let stand = stand("op_process_frontier_rises", vec![], vec![]).await;
        stand
            .source
            .set_blocks(SEND_BLOCK..=SEND_BLOCK, moved_send(SEND_BLOCK));

        let writer = stand.ctx.confirmed_writes.write().await;
        let ctx = stand.ctx.clone();
        let process =
            tokio::spawn(async move { ctx.process(SOURCE, &retry_batch()).await.is_err() });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!process.is_finished(), "waits for the writer");
        assert_eq!(header_requests(&stand.source), 0);
        stand.ctx.progress[&SOURCE].set_final_frontier(head_of(SOURCE));
        drop(writer);

        assert!(process.await.unwrap(), "the stale batch is refused");
        assert_eq!(header_requests(&stand.source), 1);
        assert!(ledger(&stand.db).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_sees_a_confirmed_write_made_during_its_fetch() {
        let stand = stand("op_finality_write_during_fetch", vec![], vec![]).await;
        let gate = LogsGate::default();
        let _ = stand
            .source
            .clone()
            .with_logs(vec![ScriptedLogs::Gated(vec![], gate.clone())]);
        let ctx = stand.ctx.clone();
        let reader = tokio::spawn(async move {
            let mut state = ReaderState { window: 1000 };
            tick(&ctx, SOURCE, &mut state).await
        });
        tokio::time::timeout(Duration::from_secs(10), gate.entered())
            .await
            .expect("the range is requested");

        assert!(stand.ctx.process(SOURCE, &retry_batch()).await.is_ok());
        gate.release();

        let outcome = reader.await.unwrap();
        assert!(
            matches!(outcome, TickOutcome::Advanced { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            states_of(&stand.db, "sent_message").await,
            state_rows(&[(SEND_BLOCK, "retracted")])
        );
        assert_eq!(row(&stand).await.status, MessageStatus::Invalidated);
    }

    // --- The lock (I2) ---

    /// A stale send of another message, fetched before a reorg.
    fn stale_retry() -> LogBatch {
        LogBatch {
            from_block: 498_930,
            to_block: 498_930,
            direction: ScanDirection::Retry,
            logs: in_block(send_calls().remove(1), 0xE1, Some(498_930), None),
        }
    }

    /// Blocks writes to `table` until the transaction ends; reads pass.
    async fn block_writes(db: &InterchainDatabase, table: &str) -> sea_orm::DatabaseTransaction {
        let blocker = db.db.begin().await.unwrap();
        blocker
            .execute_unprepared(&format!("LOCK TABLE {table} IN EXCLUSIVE MODE"))
            .await
            .unwrap();
        blocker
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_no_confirmed_write_between_the_verdict_and_the_frontier() {
        let stand = stand("op_finality_lock_reader", vec![], vec![]).await;
        confirm(&stand, SOURCE, send_batch()).await;
        // The reader has its verdict and waits in the flush.
        let blocker = block_writes(&stand.db, "crosschain_messages").await;
        let ctx = stand.ctx.clone();
        let reader =
            tokio::spawn(
                async move { tick(&ctx, SOURCE, &mut ReaderState { window: 1000 }).await },
            );
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!reader.is_finished());

        let ctx = stand.ctx.clone();
        let process =
            tokio::spawn(async move { ctx.process(SOURCE, &stale_retry()).await.is_ok() });
        tokio::time::sleep(Duration::from_millis(700)).await;
        blocker.commit().await.unwrap();

        assert!(matches!(
            reader.await.unwrap(),
            TickOutcome::Advanced { .. }
        ));
        assert!(!process.await.unwrap(), "the stale batch is refused");
        for row in ledger(&stand.db).await {
            assert_eq!(row.state, "retracted", "{row:?}");
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_waits_for_a_confirmed_batch_in_its_ledger_write() {
        let stand = stand("op_finality_lock_process", vec![], vec![]).await;
        let blocker = block_writes(&stand.db, "op_interop_events").await;
        let ctx = stand.ctx.clone();
        let process =
            tokio::spawn(async move { ctx.process(SOURCE, &stale_retry()).await.is_ok() });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ctx = stand.ctx.clone();
        let reader =
            tokio::spawn(
                async move { tick(&ctx, SOURCE, &mut ReaderState { window: 1000 }).await },
            );
        tokio::time::sleep(Duration::from_millis(700)).await;
        blocker.commit().await.unwrap();

        assert!(process.await.unwrap());
        assert!(matches!(
            reader.await.unwrap(),
            TickOutcome::Advanced { .. }
        ));
        for row in ledger(&stand.db).await {
            assert_eq!(row.state, "retracted", "{row:?}");
        }
    }

    // --- The step order (I3) ---

    #[rstest::rstest]
    #[case::settle("settle", "pending_messages", "true")]
    #[case::flush("flush", "crosschain_messages", "true")]
    #[case::retract("retract", "op_interop_events", "NEW.state = 'retracted'")]
    #[case::cursor(
        "cursor",
        "indexer_checkpoints",
        "NEW.finality_cursor > OLD.finality_cursor"
    )]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_failed_step_is_followed_by_no_later_one(
        #[case] stage: &'static str,
        #[case] table: &str,
        #[case] condition: &str,
    ) {
        let mut stand = stand(
            &format!("op_finality_failed_{stage}"),
            moved_send(SEND_BLOCK - 1),
            relay_logs(),
        )
        .await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        stand
            .db
            .db
            .execute_unprepared(&format!(
                "CREATE FUNCTION scripted_failure() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'scripted failure'; END $$; \
                 CREATE TRIGGER scripted_failure BEFORE UPDATE ON {table} FOR EACH ROW \
                 WHEN ({condition}) EXECUTE FUNCTION scripted_failure()"
            ))
            .await
            .unwrap();

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Failed { stage }
        );

        assert_eq!(cursor_of(&stand, SOURCE).await, frontier_of(SOURCE) + 1);
        assert_eq!(
            stand.ctx.progress[&SOURCE].final_frontier(),
            frontier_of(SOURCE)
        );
        let old = row_of(&stand.db, SOURCE, sent_hash(), 1).await;
        let expected = if stage == "cursor" {
            "retracted"
        } else {
            "confirmed"
        };
        assert_eq!(old.state, expected);

        stand
            .db
            .db
            .execute_unprepared(&format!("DROP TRIGGER scripted_failure ON {table}"))
            .await
            .unwrap();
        restart(&mut stand).await;
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;
        assert_source_moved(&stand, SEND_BLOCK - 1).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_stop_after_the_verdict_finishes_the_range() {
        let stand = stand(
            "op_finality_stop_after_verdict",
            moved_send(SEND_BLOCK - 1),
            vec![],
        )
        .await;
        confirm(&stand, SOURCE, send_batch()).await;
        // The reader waits in the ledger write of `apply_logs`.
        let blocker = block_writes(&stand.db, "op_interop_events").await;
        let reader = tokio::spawn(run_chain(stand.ctx.clone(), SOURCE));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        stand.ctx.stop.cancel();
        blocker.commit().await.unwrap();
        reader.await.unwrap();

        assert_eq!(cursor_of(&stand, SOURCE).await, head_of(SOURCE) + 1);
        assert_eq!(
            op_interop(&row(&stand).await)["source"]["block_number"],
            SEND_BLOCK - 1
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_never_passes_the_sweep_frontier() {
        let stand = stand("op_finality_sweep_bound", vec![], vec![]).await;
        stand.ctx.progress[&SOURCE]
            .sweep_frontier
            .store(498_910, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(
            tick_once(&stand, SOURCE).await,
            TickOutcome::Advanced {
                from: 498_901,
                to: 498_910,
                behind: false
            }
        );
        assert_eq!(tick_once(&stand, SOURCE).await, TickOutcome::Idle);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_judges_a_confirmed_leg_whose_ledger_row_is_retracted() {
        let mut stand = stand("op_finality_retracted_row", vec![], relay_logs()).await;
        // The overlay saw the send, its hot entry was lost, its row was swept.
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        restart(&mut stand).await;
        let swept = sweep::sweep(&stand.ctx, SOURCE, SEND_BLOCK).await.unwrap();
        assert_eq!(swept.retracted, 1);
        // The fork flips back and a restart reads the block again.
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        // The final chain does not hold the send.
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;

        assert_uncounted(&stand, MessageStatus::Invalidated).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_confirmed_read_revives_a_swept_leg_before_it_is_final() {
        let mut stand = stand("op_finality_flip_back", send_batch(), relay_logs()).await;
        // The overlay saw the send, the confirmed stream passed it on another
        // fork, and the sweep retracted it.
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        stand.buffer.run().await.unwrap();
        sweep::sweep(&stand.ctx, SOURCE, SEND_BLOCK).await.unwrap();
        assert_uncounted(&stand, MessageStatus::Invalidated).await;
        // The fork flips back and a restart reads the block again.
        restart(&mut stand).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        assert_uncounted(&stand, MessageStatus::Completed).await;
        assert_eq!(
            op_interop(&row(&stand).await)["source"]["safety"],
            "confirmed"
        );

        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;
        assert_settled(&stand).await;
    }

    /// The destination leaves the bridge's config while the send is confirmed
    /// but not final. No relay can be observed any more, so the send counts on
    /// its own (ADR-004), but only once it is final.
    #[rstest::rstest]
    #[case::kept(
        "op_finality_unindexed_kept",
        send_batch(),
        MessageStatus::Initiated,
        1
    )]
    #[case::orphaned("op_finality_unindexed_orphan", vec![], MessageStatus::Invalidated, 0)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_send_to_an_unindexed_chain_counts_once_it_is_final(
        #[case] name: &str,
        #[case] final_logs: Vec<Log>,
        #[case] status: MessageStatus,
        #[case] counted: i16,
    ) {
        let mut stand = stand(name, final_logs, vec![]).await;
        confirm(&stand, SOURCE, send_batch()).await;
        stand.buffer.drain().await.unwrap();

        // A restart without the destination, with `stats.backfill_on_start`.
        let indexed = IndexedChains::from_pairs([(BRIDGE_ID, SOURCE)]);
        stand.db.backfill_stats_until_idle(&indexed).await.unwrap();
        assert_uncounted(&stand, MessageStatus::Initiated).await;
        stand.buffer = MessageBuffer::new_with_stats(
            Arc::new(StatsService::new(
                Arc::new(stand.db.clone()),
                None,
                Default::default(),
                indexed.clone(),
            )),
            MessageBufferSettings {
                hot_ttl: Duration::from_secs(60),
                maintenance_interval: Duration::from_secs(60),
            },
        );
        let mut ctx = run_context(&stand.db, stand.buffer.clone());
        ctx.chains = vec![stand.chain(SOURCE)];
        ctx.configured_chains = Arc::new(HashSet::from([SOURCE as u64]));
        assert!(seed(&ctx, &ctx.chains[0]).await.unwrap());
        ctx.progress[&SOURCE].raise_frontier(head_of(SOURCE));
        stand.ctx = ctx;

        settle_chain(&stand, SOURCE).await;
        stand.db.backfill_stats_until_idle(&indexed).await.unwrap();

        let row = row(&stand).await;
        assert_eq!(row.status, status);
        assert_eq!(row.stats_processed, counted);
        assert_eq!(transfers(&stand.db).await[0].stats_processed, counted);
    }

    /// The stats backfill of a start without the destination in the config.
    async fn backfill_without_destination(stand: &Stand) {
        stand.buffer.drain().await.unwrap();
        let indexed = IndexedChains::from_pairs([(BRIDGE_ID, SOURCE)]);
        stand.db.backfill_stats_until_idle(&indexed).await.unwrap();
    }

    /// The send was counted while its destination was out of the config, then
    /// the destination came back. A counted row cannot be moved back, so it
    /// shows the relay only once the relay is final.
    #[rstest::rstest]
    #[case::relay_kept("op_finality_counted_relay_kept", relay_logs(), true)]
    #[case::relay_dropped("op_finality_counted_relay_drop", vec![], false)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_counted_send_takes_only_a_final_relay(
        #[case] name: &str,
        #[case] final_logs: Vec<Log>,
        #[case] delivered: bool,
    ) {
        let mut stand = stand(name, send_batch(), final_logs).await;
        confirm(&stand, SOURCE, send_batch()).await;
        settle_chain(&stand, SOURCE).await;
        backfill_without_destination(&stand).await;
        let counted = row(&stand).await;
        assert_eq!(counted.status, MessageStatus::Initiated);
        assert_eq!(counted.stats_processed, 1);

        restart(&mut stand).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        let at_safe = row(&stand).await;
        assert_eq!(at_safe.status, MessageStatus::Initiated);
        assert_eq!(at_safe.dst_tx_hash, None);
        assert_eq!(op_interop(&at_safe)["final"], true);

        settle_chain(&stand, DESTINATION).await;
        if delivered {
            assert!(row(&stand).await.dst_tx_hash.is_some());
            assert_settled(&stand).await;
        } else {
            let row = row(&stand).await;
            assert_eq!(row.status, MessageStatus::Initiated);
            assert_eq!(row.dst_tx_hash, None);
            assert_eq!(row.stats_processed, 1);
            assert_eq!(
                states_of(&stand.db, "relayed_message").await,
                state_rows(&[(RELAY_BLOCK, "retracted")])
            );
        }
    }

    /// The relay was still provisional when the destination left the config:
    /// the row shows it, so the row is not counted, and the sweep can take the
    /// relay back once the destination returns.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_final_send_with_a_provisional_relay_is_not_counted() {
        let mut stand = stand("op_finality_provisional_relay", send_batch(), vec![]).await;
        confirm(&stand, SOURCE, send_batch()).await;
        feed_overlay(&stand.ctx, DESTINATION, relay_logs()).await;
        settle_chain(&stand, SOURCE).await;

        backfill_without_destination(&stand).await;
        assert_uncounted(&stand, MessageStatus::PendingFinality).await;

        restart(&mut stand).await;
        sweep::sweep(&stand.ctx, DESTINATION, RELAY_BLOCK)
            .await
            .unwrap();
        assert_uncounted(&stand, MessageStatus::Initiated).await;
        assert_eq!(row(&stand).await.dst_tx_hash, None);
    }

    /// A message counted before the upgrade, whose blocks are both read again
    /// above the frontier: the new entry is not final, the counted row is.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_finality_a_counted_message_read_again_is_not_marked_open() {
        let stand = stand("op_finality_counted_again", send_batch(), relay_logs()).await;
        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;
        settle_chain(&stand, SOURCE).await;
        settle_chain(&stand, DESTINATION).await;
        for chain_id in [SOURCE, DESTINATION] {
            stand.ctx.progress[&chain_id].set_final_frontier(frontier_of(chain_id));
        }

        confirm(&stand, SOURCE, send_batch()).await;
        confirm(&stand, DESTINATION, relay_logs()).await;

        let row = row(&stand).await;
        assert_eq!(op_interop(&row)["final"], true);
        assert_eq!(row.stats_processed, 1);
    }
}
