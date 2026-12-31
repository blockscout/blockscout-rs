// SPDX-License-Identifier: LicenseRef-Blockscout

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use alloy::{
    network::Ethereum,
    primitives::{Address, B256, ChainId},
    providers::DynProvider,
    rpc::types::{Filter, Log},
};
use anyhow::{Context, Result, ensure};
use futures::FutureExt;
use interchain_indexer_entity::{sea_orm_active_enums::TokenType, tokens};
use sea_orm::ActiveValue;
use tokio_util::sync::CancellationToken;
use tonic::async_trait;

use crate::{
    CrosschainIndexer, CrosschainIndexerStatus, InstanceLifecycle, InstanceTasks,
    InterchainDatabase, MessageBufferSettings, StatsService,
    indexer::{
        failure_ledger::{BlockRange, FailureLedger},
        lifecycle::run_alongside,
        range_driver::{BatchError, RangeDriver, RangeProcessor},
        xdai::NATIVE_SENTINEL,
    },
    log_stream::{CatchupCompleteHook, LogBatch, ScanDirection},
    message_buffer::MessageBuffer,
};

use super::{
    CONFIRMATION_TAG,
    abi::OpInteropRegistry,
    consolidation,
    events::{self, EventContext, ReadMode, TxAction, TxPlan},
    expiry,
    expiry_queue::ExpiryQueue,
    finality,
    metrics::OP_INTEROP_SWEEP_FRONTIER,
    overlay::{self, OverlayRun},
    settings::OpInteropIndexerSettings,
    types::{LogRef, Message, key_from_message_hash},
};

/// One configured contract of one chain, valid from `started_at_block`.
#[derive(Clone, Debug)]
pub struct OpInteropContractConfig {
    pub address: Address,
    /// Raw `kind` from `bridges.json`; parsed and validated here, not in the server.
    pub kind: Option<String>,
    pub version: i16,
    pub started_at_block: u64,
}

/// One chain this bridge indexes: its provider and its four predeploy
/// entries (`cross_l2_inbox`, `l2_to_l2_messenger`, `superchain_eth_bridge`,
/// `undelivered_message_exporter`).
#[derive(Clone)]
pub struct OpInteropChainConfig {
    pub chain_id: i64,
    pub provider: DynProvider<Ethereum>,
    /// Lowest `started_at_block` among `contracts`.
    pub start_block: u64,
    pub contracts: Vec<OpInteropContractConfig>,
}

pub struct OpInteropIndexer {
    db: Arc<InterchainDatabase>,
    bridge_id: i32,
    chains: Vec<OpInteropChainConfig>,
    registry: Arc<OpInteropRegistry>,
    configured_chains: Arc<HashSet<ChainId>>,
    settings: OpInteropIndexerSettings,
    buffer: Arc<MessageBuffer<Message>>,
    expiry: Arc<ExpiryQueue>,
    progress: Arc<ProgressMap>,
    init_timestamp: chrono::NaiveDateTime,
    lifecycle: InstanceLifecycle,
}

/// Per-chain progress of one indexer, shared with the overlay loop, the expiry
/// job and the expiry queue (ADR-022).
pub(super) struct ChainProgress {
    /// The highest block of any realtime batch the confirmed stream has
    /// started to apply. Raised under this lock before the batch's ledger
    /// write; the overlay holds the lock while it writes and applies, and
    /// never writes or applies a block at or below it.
    pub(super) confirmed_reach: tokio::sync::Mutex<u64>,
    /// The end of the last realtime range that is fully handled: processed,
    /// its failures recorded. The sweep never looks above it.
    pub(super) sweep_frontier: AtomicU64,
    /// The highest block of the final chain this indexer has checked and applied
    /// (`finality_cursor - 1`). Every confirmed leg at or below it is final
    /// (ADR-025). Only rises while a run lasts.
    final_frontier: AtomicU64,
    /// The block time (naive UTC) of the chain's configured `start_block`,
    /// the lower bound of what the confirmed stream's catch-up reads. Fetched
    /// by the expiry job on first use; it never changes for the life of a run.
    pub(super) floor_time: tokio::sync::OnceCell<chrono::NaiveDateTime>,
    /// The overlay's run of contiguous applied blocks. Written only by the
    /// chain's overlay: extended in step 7, under the reach lock, and cut in
    /// step 3 when a block was replaced. Read by the expiry job; `None` after a
    /// start. A leaf lock: never held across an `.await`.
    pub(super) overlay_run: std::sync::Mutex<Option<OverlayRun>>,
}

impl ChainProgress {
    pub(super) fn new(start: u64, final_frontier: u64) -> Self {
        Self {
            confirmed_reach: tokio::sync::Mutex::new(start),
            sweep_frontier: AtomicU64::new(start),
            final_frontier: AtomicU64::new(final_frontier),
            floor_time: tokio::sync::OnceCell::new(),
            overlay_run: std::sync::Mutex::new(None),
        }
    }

    pub(super) async fn reset(&self, start: u64) {
        *self.confirmed_reach.lock().await = start;
        self.sweep_frontier.store(start, Ordering::SeqCst);
        self.update_overlay_run(|_| None);
    }

    pub(super) fn final_frontier(&self) -> u64 {
        self.final_frontier.load(Ordering::SeqCst)
    }

    pub(super) fn set_final_frontier(&self, block: u64) {
        self.final_frontier.store(block, Ordering::SeqCst);
    }

    /// `F` of the confirmed expiry clock (ADR-023, ADR-025): every destination
    /// block at or below it was handled by the confirmed stream and is final.
    pub(super) fn expiry_frontier(&self) -> u64 {
        self.sweep_frontier
            .load(Ordering::SeqCst)
            .min(self.final_frontier())
    }

    /// Returns the new frontier.
    pub(super) fn raise_final_frontier(&self, block: u64) -> u64 {
        self.final_frontier
            .fetch_max(block, Ordering::SeqCst)
            .max(block)
    }

    pub(super) fn overlay_run(&self) -> Option<OverlayRun> {
        *self
            .overlay_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn update_overlay_run(
        &self,
        f: impl FnOnce(Option<OverlayRun>) -> Option<OverlayRun>,
    ) {
        let mut run = self
            .overlay_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *run = f(*run);
    }

    pub(super) async fn raise_reach(&self, to_block: u64) {
        let mut reach = self.confirmed_reach.lock().await;
        *reach = (*reach).max(to_block);
    }

    /// Returns the new frontier.
    pub(super) fn raise_frontier(&self, to_block: u64) -> u64 {
        self.sweep_frontier
            .fetch_max(to_block, Ordering::SeqCst)
            .max(to_block)
    }
}

/// The catch-up completion hook of every OP stream. The completion write takes
/// the catch-up cursor below every block of the scan, so a restart right after
/// it re-reads none of them, and startup never loads `pending_messages` on its
/// own. So the hook first runs one maintenance cycle, which publishes what the
/// last batch made ready (a message whose relay was read earlier and whose
/// source came last), then writes the remaining hot entries to
/// `pending_messages`, where a later leg of the same key restores them. Without
/// the cycle a ready message would wait there for an event that never comes;
/// without the write a lost source would leave its message `initiated` for
/// good, and a lost relay would let the clock job expire a delivered message.
fn persist_hot_before_catchup_complete(
    buffer: &Arc<MessageBuffer<Message>>,
) -> CatchupCompleteHook {
    let buffer = buffer.clone();
    Arc::new(move || {
        let buffer = buffer.clone();
        Box::pin(async move {
            buffer.run().await?;
            buffer.persist_hot().await
        })
    })
}

/// The persisted `realtime_cursor − 1`, or 0 without a checkpoint. On a
/// restart `realtime_cursor` is processed, so this is one block late. It
/// trusts every block below the cursor to be applied or recorded as failed,
/// which a stop inside ADR-005's batch in flight breaks (ADR-023, not
/// closed). On a first start the checkpoint was just seeded with
/// `realtime_cursor` = the tag head, which realtime has not read yet, so
/// the value is `head − 1`; the overlay's first tick starts above a freshly
/// resolved tag head.
async fn initial_progress(db: &InterchainDatabase, bridge_id: i32, chain_id: i64) -> Result<u64> {
    let checkpoint = db
        .get_checkpoint(bridge_id as u64, chain_id as u64)
        .await
        .with_context(|| format!("failed to read the checkpoint of chain {chain_id}"))?;
    Ok(checkpoint.map_or(0, |cp| cp.validated_realtime_cursor().saturating_sub(1)))
}

/// The progress of every chain of one indexer, by chain id.
pub(super) type ProgressMap = HashMap<i64, ChainProgress>;

#[derive(Clone)]
pub(super) struct RunContext {
    pub(super) db: Arc<InterchainDatabase>,
    pub(super) bridge_id: i32,
    pub(super) chains: Vec<OpInteropChainConfig>,
    pub(super) registry: Arc<OpInteropRegistry>,
    pub(super) configured_chains: Arc<HashSet<ChainId>>,
    pub(super) settings: OpInteropIndexerSettings,
    pub(super) buffer: Arc<MessageBuffer<Message>>,
    pub(super) expiry: Arc<ExpiryQueue>,
    pub(super) progress: Arc<ProgressMap>,
    /// Read: a confirmed batch, from its check to the end of its apply. Write:
    /// the finality reader, from its comparison to the frontier raise. No RPC
    /// call is made under the write lock (ADR-025).
    pub(super) confirmed_writes: Arc<tokio::sync::RwLock<()>>,
    /// Cancelled by a graceful stop; the loops leave at their boundaries.
    pub(super) stop: CancellationToken,
}

impl OpInteropIndexer {
    pub fn new(
        stats: Arc<StatsService>,
        bridge_id: i32,
        chains: Vec<OpInteropChainConfig>,
        settings: &OpInteropIndexerSettings,
        buffer_settings: &MessageBufferSettings,
    ) -> Result<Self> {
        ensure!(
            !chains.is_empty(),
            "OP interop indexer requires at least one chain"
        );
        ensure!(
            settings.batch_size >= 1,
            "OP interop indexer batch_size must be at least 1"
        );
        ensure!(
            !settings.pull_interval_ms.is_zero(),
            "OP interop indexer pull_interval_ms must be non-zero"
        );
        ensure!(
            !settings.expiry_window_secs.is_zero(),
            "OP interop indexer expiry_window_secs must be non-zero"
        );
        ensure!(
            !settings.expiry_check_interval_secs.is_zero(),
            "OP interop indexer expiry_check_interval_secs must be non-zero"
        );
        ensure!(
            chrono::Duration::from_std(settings.expiry_check_interval_secs).is_ok(),
            "OP interop indexer expiry_check_interval_secs is too large"
        );
        settings
            .failure_retry
            .validate()
            .context("invalid OP interop indexer failure_retry settings")?;

        let configured_chains = chains
            .iter()
            .map(|chain| {
                ChainId::try_from(chain.chain_id).with_context(|| {
                    format!(
                        "OP interop bridge {bridge_id} has a negative chain id {}",
                        chain.chain_id
                    )
                })
            })
            .collect::<Result<HashSet<_>>>()?;
        if configured_chains.len() < 2 {
            tracing::warn!(
                bridge_id,
                chains_count = configured_chains.len(),
                "OP interop bridge has fewer than two chains; every message will be skipped"
            );
        }

        let registry = Arc::new(
            OpInteropRegistry::from_chains(&chains)
                .with_context(|| format!("invalid OP interop bridge {bridge_id} config"))?,
        );
        let db = stats.interchain_db_arc();
        let buffer = MessageBuffer::new_with_stats(stats, buffer_settings.clone());
        let progress: Arc<ProgressMap> = Arc::new(
            chains
                .iter()
                .map(|chain| (chain.chain_id, ChainProgress::new(0, 0)))
                .collect(),
        );
        let expiry = Arc::new(
            ExpiryQueue::new(bridge_id, settings.expiry_window_secs, progress.clone())
                .context("invalid OP interop expiry_window_secs")?,
        );

        Ok(Self {
            db,
            bridge_id,
            chains,
            registry,
            configured_chains: Arc::new(configured_chains),
            settings: settings.clone(),
            buffer,
            expiry,
            progress,
            init_timestamp: chrono::Utc::now().naive_utc(),
            lifecycle: InstanceLifecycle::new(bridge_id),
        })
    }

    fn run_context(&self) -> RunContext {
        RunContext {
            db: self.db.clone(),
            bridge_id: self.bridge_id,
            chains: self.chains.clone(),
            registry: self.registry.clone(),
            configured_chains: self.configured_chains.clone(),
            settings: self.settings.clone(),
            buffer: self.buffer.clone(),
            expiry: self.expiry.clone(),
            stop: self.lifecycle.stop_token(),
            progress: self.progress.clone(),
            confirmed_writes: Arc::default(),
        }
    }

    async fn run(ctx: RunContext) -> Result<()> {
        tracing::info!(
            bridge_id = ctx.bridge_id,
            chain_count = ctx.chains.len(),
            confirmation_block_tag = CONFIRMATION_TAG.as_str(),
            "starting OP interop indexer"
        );

        let mut streams = Vec::with_capacity(ctx.chains.len());
        for chain in &ctx.chains {
            let chain_id = chain.chain_id;
            let filter = ctx.registry.filter_for_chain(chain_id)?;
            let stream = crate::indexer::evm::build_log_stream_for_chain_with_head(
                chain.provider.clone(),
                chain_id,
                ctx.bridge_id,
                filter,
                chain.start_block,
                &ctx.db,
                ctx.settings.pull_interval_ms,
                ctx.settings.batch_size,
                CONFIRMATION_TAG,
                true,
                Some(persist_hot_before_catchup_complete(&ctx.buffer)),
                &ctx.stop,
            )
            .await?;
            streams.push((chain_id, stream));
        }

        if ctx.stop.is_cancelled() {
            return Ok(());
        }

        // After every stream is built: building seeds a missing checkpoint.
        for chain in &ctx.chains {
            let start = initial_progress(&ctx.db, ctx.bridge_id, chain.chain_id).await?;
            if let Some(progress) = ctx.progress.get(&chain.chain_id) {
                progress.reset(start).await;
            }
            if !finality::seed(&ctx, chain).await? {
                return Ok(());
            }
            OP_INTEROP_SWEEP_FRONTIER
                .with_label_values(&[&ctx.bridge_id.to_string(), &chain.chain_id.to_string()])
                .set(i64::try_from(start).unwrap_or(i64::MAX));
        }

        let ledger = Arc::new(FailureLedger::new(ctx.db.clone()));
        let failure_retry_settings = ctx.settings.failure_retry.clone();

        let overlays = futures::future::join_all(
            ctx.chains
                .iter()
                .map(|chain| overlay::run_chain(ctx.clone(), chain.chain_id)),
        );
        let expiry = expiry::run(ctx.clone());
        let finality = futures::future::join_all(
            ctx.chains
                .iter()
                .map(|chain| finality::run_chain(ctx.clone(), chain.chain_id)),
        );
        let stop = ctx.stop.clone();
        let driver = RangeDriver::new(ctx, ledger, failure_retry_settings)
            .with_stop_token(stop.clone())
            .run(streams);
        // The overlay loops, the expiry job and the finality readers return
        // only at the stop.
        let background = async {
            tokio::join!(overlays, expiry, finality);
        };
        run_alongside(driver, background, &stop).await
    }

    /// Makes no RPC call: everything comes from the log rows. It makes one
    /// database write per batch that holds executions or legs: every leg and
    /// every execution is written to the ledger before any buffer action of
    /// the batch is applied, and a write failure attributes the blocks of
    /// every written row, which then apply nothing to the buffer.
    ///
    /// A log row missing a field this indexer keeps is a processing error
    /// attributed to its block, never a skip: the checkpoint would otherwise
    /// certify a block whose data was lost. No log of a failed block is
    /// dispatched (and none at all when the failing row has no block number),
    /// so the retry replays that block from scratch. Failed transactions' blocks are
    /// returned as single-block ranges, exactly as
    /// `XDaiIndexer::process_batch` does, so the retry path replays only
    /// them.
    ///
    /// In `Final` mode (ADR-025) any failed row or transaction, or a failed
    /// ledger write, returns `Err` at once, with nothing applied: the finality
    /// reader repeats the whole range. The legs of already settled messages
    /// are not applied.
    pub(super) async fn process_batch(
        ctx: &RunContext,
        chain_id: i64,
        batch: &[Log],
        mode: ReadMode,
    ) -> Result<(), BatchError> {
        if batch.is_empty() {
            return Ok(());
        }
        let scanned_chain_id = ChainId::try_from(chain_id)
            .with_context(|| format!("negative OP interop chain id {chain_id}"))?;

        // Validation comes before grouping: `group_logs_by_transaction`
        // silently drops a log without a transaction hash, and the planner
        // relies on every log it sees having been validated.
        let mut failed_blocks: Vec<u64> = Vec::new();
        let mut whole_range_failed = false;
        let mut last_err: Option<anyhow::Error> = None;
        let mut failed_count = 0usize;
        let mut valid: Vec<Log> = Vec::with_capacity(batch.len());

        for log in batch {
            match events::log_ref(scanned_chain_id, log) {
                Ok(_) => valid.push(log.clone()),
                Err(err) => {
                    // The overlay reads the same logs the confirmed stream
                    // reads next, which reports an invalid row at `warn`.
                    match mode {
                        ReadMode::Confirmed | ReadMode::Final => tracing::warn!(
                            err = ?err,
                            bridge_id = ctx.bridge_id,
                            chain_id,
                            block_number = ?log.block_number,
                            tx_hash = ?log.transaction_hash,
                            log_index = ?log.log_index,
                            "invalid OP interop log row; attributing its block as failed"
                        ),
                        ReadMode::Overlay => tracing::debug!(
                            err = ?err,
                            bridge_id = ctx.bridge_id,
                            chain_id,
                            block_number = ?log.block_number,
                            tx_hash = ?log.transaction_hash,
                            log_index = ?log.log_index,
                            "invalid OP interop log row; attributing its block as failed"
                        ),
                    }
                    match log.block_number {
                        Some(block_number) => failed_blocks.push(block_number),
                        None => whole_range_failed = true,
                    }
                    failed_count += 1;
                    last_err = Some(err);
                }
            }
        }

        // A block with an invalid log is replayed whole by the retry path, so
        // none of its logs are dispatched now: a partially planned
        // transaction could finalize a message as an unpaired relay, and the
        // replay could never restore the lost `executing_message` leg. With a
        // failure that has no block number the whole range is retried, so
        // nothing is dispatched at all.
        if whole_range_failed {
            valid.clear();
        } else if !failed_blocks.is_empty() {
            valid.retain(|log| {
                log.block_number
                    .is_none_or(|number| !failed_blocks.contains(&number))
            });
        }

        let event_ctx = EventContext {
            bridge_id: ctx.bridge_id,
            chain_id: scanned_chain_id,
            registry: &ctx.registry,
            configured_chains: &ctx.configured_chains,
            buffer: &ctx.buffer,
            expiry: &ctx.expiry,
            mode,
            final_frontier: ctx
                .progress
                .get(&chain_id)
                .map_or(0, ChainProgress::final_frontier),
        };

        // Phase 1 for every transaction: pure plans plus their metrics.
        let mut planned: Vec<(B256, Vec<u64>, TxPlan)> = Vec::new();
        for (hash, mut logs) in crate::indexer::evm::group_logs_by_transaction(&valid) {
            // Catch-up batches arrive descending; the relay window needs ascending.
            logs.sort_by_key(|log| log.log_index);
            let blocks: Vec<u64> = logs.iter().filter_map(|log| log.block_number).collect();
            match events::plan_and_report(&event_ctx, &logs) {
                Ok(mut plan) => {
                    for action in &mut plan.actions {
                        action.set_state(mode.state());
                        if !action.stamp_expiry_deadline(ctx.settings.expiry_window_secs) {
                            tracing::warn!(
                                bridge_id = ctx.bridge_id,
                                chain_id,
                                tx_hash = %hash,
                                expiry_window_secs = ctx.settings.expiry_window_secs.as_secs(),
                                "OP interop relay deadline is not representable; the message never expires"
                            );
                        }
                    }
                    planned.push((hash, blocks, plan));
                }
                Err(err) => {
                    tracing::warn!(
                        err = ?err,
                        bridge_id = ctx.bridge_id,
                        chain_id,
                        tx_hash = %hash,
                        "failed to plan OP interop transaction"
                    );
                    failed_blocks.extend(blocks);
                    failed_count += 1;
                    last_err = Some(err);
                }
            }
        }

        // The finality reader repeats the whole range, and applying the good
        // logs again on every failed tick would run the entries' versions up.
        if mode == ReadMode::Final
            && let Some(err) = last_err.take()
        {
            return Err(batch_error(
                err,
                failed_count,
                whole_range_failed,
                failed_blocks,
            ));
        }

        // The ledger rows (every leg and every execution) are written before
        // any buffer effect of this batch exists. Maintenance flushes
        // concurrently and can move the checkpoint past a block whose entry it
        // flushed; with this order, every such block already has its rows
        // durable, or its failure is on the way to the failure ledger.
        let mut unwritten_blocks: BTreeSet<u64> = BTreeSet::new();
        if let Err(err) = write_ledger_rows(ctx, &planned, mode).await {
            // Every block of every row: batched_upsert may have committed some
            // chunks and not others.
            unwritten_blocks = ledger_row_blocks(&planned);
            tracing::warn!(
                err = ?err,
                bridge_id = ctx.bridge_id,
                chain_id,
                first_block = ?unwritten_blocks.first(),
                last_block = ?unwritten_blocks.last(),
                "failed to write OP interop ledger rows; attributing their blocks as failed"
            );
            failed_blocks.extend(unwritten_blocks.iter().copied());
            failed_count += 1;
            if mode == ReadMode::Final {
                return Err(batch_error(
                    err,
                    failed_count,
                    whole_range_failed,
                    failed_blocks,
                ));
            }
            last_err = Some(err);
        }

        if mode == ReadMode::Final {
            drop_settled_legs(ctx, &mut planned).await?;
        }

        // Phase 2: the buffer actions, except in blocks whose ledger rows were not
        // written. Those blocks are replayed whole, like a block with an
        // invalid row: applied now, a relay could finalize its message before
        // the replay, and the replay would then put that relay into a fresh
        // entry with no source, which never finalizes.
        for (hash, blocks, plan) in planned {
            if blocks.iter().any(|block| unwritten_blocks.contains(block)) {
                continue;
            }
            if let Err(err) =
                events::apply_actions(&event_ctx, plan.actions, hash, blocks.first().copied()).await
            {
                tracing::warn!(
                    err = ?err,
                    bridge_id = ctx.bridge_id,
                    chain_id,
                    tx_hash = %hash,
                    "failed to apply OP interop transaction"
                );
                failed_blocks.extend(blocks);
                failed_count += 1;
                last_err = Some(err);
            }
        }

        if let Some(err) = last_err {
            return Err(batch_error(
                err,
                failed_count,
                whole_range_failed,
                failed_blocks,
            ));
        }

        Ok(())
    }
}

/// The `BatchError` of a batch with failures: the failed blocks, or none (the
/// whole range) when a failure has no block number.
fn batch_error(
    err: anyhow::Error,
    failed_count: usize,
    whole_range_failed: bool,
    mut failed_blocks: Vec<u64>,
) -> BatchError {
    failed_blocks.sort_unstable();
    failed_blocks.dedup();
    // Empty means "the whole yielded range" to the driver.
    let attributed = if whole_range_failed {
        vec![]
    } else {
        failed_blocks
            .into_iter()
            .map(|number| BlockRange {
                from: number,
                to: number,
            })
            .collect()
    };

    BatchError {
        error: err.context(format!(
            "{failed_count} OP interop log(s) or transaction(s) failed to process"
        )),
        attributed,
    }
}

fn action_log_and_hash(action: &TxAction) -> (&LogRef, B256) {
    match action {
        TxAction::Send(leg) => (&leg.log, leg.message_hash),
        TxAction::Relay(leg) => (&leg.log, leg.message_hash),
        TxAction::Expire(fact) => (&fact.log, fact.message_hash),
        TxAction::Refund(fact) => (&fact.log, fact.message_hash),
    }
}

/// The distinct blocks of every row `write_ledger_rows` would write.
fn ledger_row_blocks(planned: &[(B256, Vec<u64>, TxPlan)]) -> BTreeSet<u64> {
    planned
        .iter()
        .flat_map(|(_, _, plan)| {
            plan.executions
                .iter()
                .map(|exec| exec.log.block_number)
                .chain(
                    plan.actions
                        .iter()
                        .map(|action| action_log_and_hash(action).0.block_number),
                )
                .chain(plan.lifecycle.iter().map(|event| event.log().block_number))
        })
        .collect()
}

/// The batch's one ledger write, before any buffer action of the batch: every
/// execution unlinked, every planned `SentMessage` / `RelayedMessage` leg
/// linked to its message (ADR-020). The flush writes the same rows later and
/// links the delivering execution; the conflict rule never clears a link. A
/// confirmed read sets `confirmed` from any state (ADR-025); an overlay read
/// never moves a `confirmed` row.
///
/// Key collision (two message hashes under one 64-bit key): the second
/// message's leg rows are written too, linked to the shared `message_id` with
/// their own `message_hash`, while the buffer keeps only the first message.
/// Readers of a message's rows select by `(bridge_id, message_id,
/// message_hash)`; no code handles it.
///
/// Likewise, a leg the buffer holds as a second candidate (a re-inclusion or a
/// re-relay) gets its linked row: the ledger keeps every observed leg.
async fn write_ledger_rows(
    ctx: &RunContext,
    planned: &[(B256, Vec<u64>, TxPlan)],
    mode: ReadMode,
) -> Result<()> {
    let state = mode.state();
    let mut rows = Vec::new();
    for (_, _, plan) in planned {
        for exec in &plan.executions {
            rows.push(
                consolidation::execution_row(ctx.bridge_id, exec, None, state).with_context(
                    || {
                        format!(
                            "OP interop execution (block {}, log_index {}) does not fit the storage types",
                            exec.log.block_number, exec.log.log_index
                        )
                    },
                )?,
            );
        }
        for action in &plan.actions {
            let (log, message_hash) = action_log_and_hash(action);
            let message_id = key_from_message_hash(&message_hash, ctx.bridge_id)
                .with_context(|| {
                    format!(
                        "OP interop message key (block {}, log_index {})",
                        log.block_number, log.log_index
                    )
                })?
                .message_id;
            let row = match action {
                TxAction::Send(leg) => {
                    consolidation::sent_row(ctx.bridge_id, message_id, leg, state)
                }
                TxAction::Relay(leg) => {
                    consolidation::relayed_row(ctx.bridge_id, message_id, leg, state)
                }
                // Their rows come from `plan.lifecycle`.
                TxAction::Expire(_) | TxAction::Refund(_) => continue,
            };
            rows.push(row.with_context(|| {
                format!(
                    "OP interop leg (block {}, log_index {}) does not fit the storage types",
                    log.block_number, log.log_index
                )
            })?);
        }
        for event in &plan.lifecycle {
            let log = event.log();
            let message_id = key_from_message_hash(&event.message_hash(), ctx.bridge_id)
                .with_context(|| {
                    format!(
                        "OP interop message key (block {}, log_index {})",
                        log.block_number, log.log_index
                    )
                })?
                .message_id;
            rows.push(
                consolidation::lifecycle_row(ctx.bridge_id, message_id, event, state)
                    .with_context(|| {
                        format!(
                            "OP interop lifecycle event (block {}, log_index {}) does not fit the storage types",
                            log.block_number, log.log_index
                        )
                    })?,
            );
        }
    }
    if rows.is_empty() {
        return Ok(());
    }
    let count = rows.len();
    let db = ctx.db.db.as_ref();
    crate::message_buffer::upsert_op_interop_events(db, rows)
        .await
        .with_context(|| format!("failed to write {count} OP interop ledger row(s)"))
}

/// Drops the legs of messages that are already settled: their entry is gone,
/// and a leg applied now would leave a one-sided entry. Their ledger rows are
/// written before this.
async fn drop_settled_legs(
    ctx: &RunContext,
    planned: &mut [(B256, Vec<u64>, TxPlan)],
) -> Result<()> {
    let message_id = |action: &TxAction| -> Result<Option<i64>> {
        let hash = match action {
            TxAction::Send(leg) => leg.message_hash,
            TxAction::Relay(leg) => leg.message_hash,
            // A fact reaches the stored row through `detached_evidence`.
            TxAction::Expire(_) | TxAction::Refund(_) => return Ok(None),
        };
        Ok(Some(
            key_from_message_hash(&hash, ctx.bridge_id)?.message_id,
        ))
    };

    let mut ids = BTreeSet::new();
    for (_, _, plan) in planned.iter() {
        for action in &plan.actions {
            ids.extend(message_id(action)?);
        }
    }
    let ids: Vec<i64> = ids.into_iter().collect();
    let settled =
        crate::message_buffer::settled_op_interop_messages(ctx.db.db.as_ref(), ctx.bridge_id, &ids)
            .await
            .context("failed to read the settled OP interop messages")?;
    if settled.is_empty() {
        return Ok(());
    }
    for (_, _, plan) in planned.iter_mut() {
        plan.actions
            .retain(|action| !matches!(message_id(action), Ok(Some(id)) if settled.contains(&id)));
    }
    Ok(())
}

impl RunContext {
    /// Takes `confirmed_writes` for read once the logs at or below the final
    /// frontier are shown to be on the final chain (ADR-025, I2).
    async fn confirmed_write_guard(
        &self,
        chain_id: i64,
        logs: &[Log],
    ) -> Result<tokio::sync::RwLockReadGuard<'_, ()>> {
        let chain = self
            .chains
            .iter()
            .find(|chain| chain.chain_id == chain_id)
            .with_context(|| format!("unknown OP interop chain {chain_id}"))?;
        let progress = self
            .progress
            .get(&chain_id)
            .with_context(|| format!("no progress for OP interop chain {chain_id}"))?;
        loop {
            let frontier = progress.final_frontier();
            finality::check_on_final_chain(&chain.provider, logs, frontier).await?;
            let guard = self.confirmed_writes.read().await;
            // The frontier can rise between the check and the lock.
            if progress.final_frontier() == frontier {
                return Ok(guard);
            }
        }
    }
}

#[async_trait]
impl RangeProcessor for RunContext {
    fn bridge_id(&self) -> i32 {
        self.bridge_id
    }

    fn chain_ids(&self) -> Vec<i64> {
        self.chains.iter().map(|c| c.chain_id).collect()
    }

    fn provider(&self, chain_id: i64) -> Option<DynProvider<Ethereum>> {
        self.chains
            .iter()
            .find(|c| c.chain_id == chain_id)
            .map(|c| c.provider.clone())
    }

    /// The forward filter, never a narrower one: a replay must see every log
    /// the scan saw.
    fn log_filter(&self, chain_id: i64) -> Result<Filter> {
        self.registry.filter_for_chain(chain_id)
    }

    fn batch_size(&self) -> u64 {
        self.settings.batch_size
    }

    async fn process(&self, chain_id: i64, batch: &LogBatch) -> Result<(), BatchError> {
        // Before the empty-batch return and before any write: the overlay
        // never writes at or below this block from now on.
        if batch.direction == ScanDirection::Realtime
            && let Some(progress) = self.progress.get(&chain_id)
        {
            progress.raise_reach(batch.to_block).await;
        }
        if batch.logs.is_empty() {
            return Ok(());
        }
        let _guard = self.confirmed_write_guard(chain_id, &batch.logs).await?;
        OpInteropIndexer::process_batch(self, chain_id, &batch.logs, ReadMode::Confirmed).await
    }

    async fn range_processed(
        &self,
        chain_id: i64,
        direction: ScanDirection,
        _from_block: u64,
        to_block: u64,
    ) {
        if direction != ScanDirection::Realtime {
            return;
        }
        if let Some(progress) = self.progress.get(&chain_id) {
            let frontier = progress.raise_frontier(to_block);
            OP_INTEROP_SWEEP_FRONTIER
                .with_label_values(&[&self.bridge_id.to_string(), &chain_id.to_string()])
                .set(i64::try_from(frontier).unwrap_or(i64::MAX));
        }
    }
}

#[async_trait]
impl CrosschainIndexer for OpInteropIndexer {
    fn name(&self) -> String {
        "OP Interop".into()
    }

    fn description(&self) -> String {
        "OP Stack native interop (L2ToL2CrossDomainMessenger) indexer".into()
    }

    async fn start(&self) -> Result<()> {
        let chain_ids: Vec<i64> = self.chains.iter().map(|chain| chain.chain_id).collect();
        seed_native_tokens_into(&self.db, self.bridge_id, &chain_ids).await;

        let stop = self.lifecycle.stop_token();
        self.lifecycle.start(InstanceTasks {
            indexing: Self::run(self.run_context()).boxed(),
            maintenance: self.buffer.clone().maintenance_loop(stop).boxed(),
            drain: {
                let buffer = self.buffer.clone();
                async move { buffer.drain().await }.boxed()
            },
        })
    }

    fn lifecycle(&self) -> &InstanceLifecycle {
        &self.lifecycle
    }

    fn get_status(&self) -> CrosschainIndexerStatus {
        let extra_info = HashMap::from([
            (
                "chains_count".to_string(),
                serde_json::json!(self.chains.len()),
            ),
            (
                "poll_interval_ms".to_string(),
                serde_json::json!(self.settings.pull_interval_ms.as_millis()),
            ),
            (
                "batch_size".to_string(),
                serde_json::json!(self.settings.batch_size),
            ),
            (
                "confirmation_block_tag".to_string(),
                serde_json::json!(CONFIRMATION_TAG.as_str()),
            ),
        ]);

        CrosschainIndexerStatus {
            state: self.lifecycle.state(),
            init_timestamp: self.init_timestamp,
            extra_info,
        }
    }
}

/// Seeds the `ETH` / 18 native token row of every chain of the bridge, so that
/// stats read decimals for the zero-address sentinel the ETH transfers use.
///
/// Idempotent, and non-fatal: a failure is logged and the next chain is still
/// seeded. The seed overwrites name, symbol and decimals of an existing native
/// row on every start and keeps an existing icon.
pub(super) async fn seed_native_tokens_into(
    db: &InterchainDatabase,
    bridge_id: i32,
    chain_ids: &[i64],
) {
    for &chain_id in chain_ids {
        let seed = tokens::ActiveModel {
            chain_id: ActiveValue::Set(chain_id),
            address: ActiveValue::Set(NATIVE_SENTINEL.as_slice().to_vec()),
            r#type: ActiveValue::Set(TokenType::Native),
            symbol: ActiveValue::Set(Some("ETH".to_string())),
            name: ActiveValue::Set(Some("Ether".to_string())),
            decimals: ActiveValue::Set(Some(18)),
            ..Default::default()
        };

        if let Err(err) = db.upsert_token_info(seed).await {
            tracing::warn!(
                err = ?err,
                bridge_id,
                chain_id,
                "failed to seed the native ETH token of an OP interop chain; the token row \
                 and its decimals will be missing until the next successful seed"
            );
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    //! DB-backed replay tests over the simulated devnet fixtures: log batches
    //! go through `process_batch`, one maintenance cycle (`buffer.run()`)
    //! flushes them, and the assertions read the resulting rows.

    use std::time::Duration;

    use alloy::{
        primitives::{B256, LogData, U256, b256},
        rpc::types::Log,
    };
    use interchain_indexer_entity::{
        bridges, chains, crosschain_messages, crosschain_transfers, op_interop_events,
        pending_messages,
        sea_orm_active_enums::{BridgeType, MessageStatus},
        stats_asset_edges, stats_asset_tokens, stats_messages,
    };
    use pretty_assertions::assert_eq;
    use sea_orm::{
        ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter,
        QueryOrder, TransactionTrait,
    };
    use serde_json::json;

    use super::{super::expiry_queue::QueueAdjust, *};
    use crate::{
        IndexedChains,
        indexer::{
            failure_ledger::settings::FailureRetrySettings,
            op_interop::test_fixtures::{
                DESTINATION_CHAIN_ID, SOURCE_CHAIN_ID, contracts, foreign_read, pull_read,
                relay_logs, send_calls, sent_message_logs,
            },
        },
        log_stream::{
            ScanDirection,
            test_support::{HeadMockService, ScriptedLogs, TaggedHead},
        },
        test_utils::init_db,
        write_api,
    };

    pub(in super::super) const BRIDGE_ID: i32 = 2004;
    pub(in super::super) const SOURCE: i64 = SOURCE_CHAIN_ID as i64;
    pub(in super::super) const DESTINATION: i64 = DESTINATION_CHAIN_ID as i64;
    const MESSAGE_0_ID_HASH: B256 =
        b256!("274fa1e522d77c94a725679b973bd3070ac910488a6a5cf023c1469f94655eaa");
    const SOURCE_TX: B256 =
        b256!("d7ff0cd43c35c6438f899a68526128c57b92995119a0900ea9493990ea8f5b9c");
    const DESTINATION_TX: B256 =
        b256!("7155e2226f4cc4ffbb8987e756fa5e450a9c40c9e2e0dcd7f1195ae8aa58d03d");
    const SOURCE_BLOCK: u64 = 498_922;
    /// The send block time (1794670098) plus the default seven-day window.
    const EXPIRY_DEADLINE: &str = "2026-11-21T15:28:18.000Z";

    async fn seed_bridge_and_chains(db: &InterchainDatabase) {
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(BRIDGE_ID),
            name: Set("OP Interop".to_string()),
            r#type: Set(Some(BridgeType::OpInterop)),
            ..Default::default()
        })
        .exec(db.db.as_ref())
        .await
        .unwrap();
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(SOURCE),
                name: Set("OP Sepolia Devnet 4".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(DESTINATION),
                name: Set("OP Sepolia Devnet 5".to_string()),
                ..Default::default()
            },
        ])
        .exec(db.db.as_ref())
        .await
        .unwrap();
    }

    fn buffer_settings(hot_ttl: Duration) -> MessageBufferSettings {
        MessageBufferSettings {
            hot_ttl,
            maintenance_interval: Duration::from_secs(60),
        }
    }

    /// A buffer wired to a `StatsService` that indexes both chains, so an
    /// `initiated` message is not countable but a `completed` one is.
    pub(in super::super) fn new_buffer(
        db: &InterchainDatabase,
        hot_ttl: Duration,
    ) -> Arc<MessageBuffer<Message>> {
        let stats = Arc::new(StatsService::new(
            Arc::new(db.clone()),
            None,
            Default::default(),
            IndexedChains::from_pairs([(BRIDGE_ID, SOURCE), (BRIDGE_ID, DESTINATION)]),
        ));
        MessageBuffer::new_with_stats(stats, buffer_settings(hot_ttl))
    }

    /// `process_batch` makes no RPC call, so the providers are never used.
    pub(in super::super) fn run_context(
        db: &InterchainDatabase,
        buffer: Arc<MessageBuffer<Message>>,
    ) -> RunContext {
        // The mock knows the fixture blocks as final: a confirmed batch at or
        // below the final frontier is checked against it.
        let mock = HeadMockService::new(0, vec![TaggedHead::Block(895_701)]);
        mock.set_blocks(498_922..=498_922, send_batch());
        mock.set_blocks(895_701..=895_701, relay_logs());
        let provider = mock.provider();
        let chains = vec![
            OpInteropChainConfig {
                chain_id: SOURCE,
                provider: provider.clone(),
                start_block: 0,
                contracts: contracts(0),
            },
            OpInteropChainConfig {
                chain_id: DESTINATION,
                provider,
                start_block: 0,
                contracts: contracts(0),
            },
        ];
        let progress: Arc<ProgressMap> = Arc::new(
            [SOURCE, DESTINATION]
                .into_iter()
                .map(|chain_id| (chain_id, ChainProgress::new(0, u64::MAX)))
                .collect(),
        );
        RunContext {
            db: Arc::new(db.clone()),
            bridge_id: BRIDGE_ID,
            registry: Arc::new(OpInteropRegistry::from_chains(&chains).unwrap()),
            configured_chains: Arc::new(HashSet::from([SOURCE_CHAIN_ID, DESTINATION_CHAIN_ID])),
            chains,
            stop: CancellationToken::new(),
            settings: OpInteropIndexerSettings::default(),
            buffer,
            expiry: Arc::new(
                ExpiryQueue::new(
                    BRIDGE_ID,
                    OpInteropIndexerSettings::default().expiry_window_secs,
                    progress.clone(),
                )
                .unwrap(),
            ),
            progress,
            confirmed_writes: Arc::default(),
        }
    }

    /// The logs of the first call of the send fixture (`sendETH` plus the
    /// message-0 `SentMessage`).
    pub(in super::super) fn send_batch() -> Vec<Log> {
        send_calls().remove(0)
    }

    pub(in super::super) async fn feed(ctx: &RunContext, chain_id: i64, logs: Vec<Log>) {
        OpInteropIndexer::process_batch(ctx, chain_id, &logs, ReadMode::Confirmed)
            .await
            .unwrap_or_else(|err| panic!("process_batch failed: {:#}", err.error));
    }

    pub(in super::super) async fn messages(
        db: &InterchainDatabase,
    ) -> Vec<crosschain_messages::Model> {
        crosschain_messages::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    async fn leg_kinds(db: &InterchainDatabase) -> Vec<String> {
        let mut kinds = op_interop_events::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|leg| leg.event_kind)
            .collect::<Vec<_>>();
        kinds.sort();
        kinds
    }

    async fn execution_rows(db: &InterchainDatabase) -> Vec<op_interop_events::Model> {
        op_interop_events::Entity::find()
            .filter(op_interop_events::Column::EventKind.eq("executing_message"))
            .order_by_asc(op_interop_events::Column::ChainId)
            .order_by_asc(op_interop_events::Column::BlockNumber)
            .order_by_asc(op_interop_events::Column::LogIndex)
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    /// The relay fixture with every log at `log_index >= at` shifted up by
    /// one, plus `extra` (already at `at`).
    fn relay_logs_with(extra: Log, at: u64) -> Vec<Log> {
        let mut logs: Vec<Log> = relay_logs()
            .into_iter()
            .map(|mut log| {
                let index = log.log_index.expect("fixture log has an index");
                if index >= at {
                    log.log_index = Some(index + 1);
                }
                log
            })
            .collect();
        logs.push(extra);
        logs
    }

    pub(in super::super) async fn pending_count(db: &InterchainDatabase) -> u64 {
        pending_messages::Entity::find()
            .count(db.db.as_ref())
            .await
            .unwrap()
    }

    pub(in super::super) fn op_interop(message: &crosschain_messages::Model) -> serde_json::Value {
        message.protocol_metadata.clone().expect("metadata is set")["op_interop"].clone()
    }

    fn source_metadata() -> serde_json::Value {
        json!({
            "block_number": SOURCE_BLOCK,
            "block_hash": "0x8580247817bcfdd8f258ebd2f9a73aeddb4b87953114a723da65206fa002c8b5",
            "log_index": 1,
            "safety": "confirmed",
        })
    }

    fn complete_metadata() -> serde_json::Value {
        json!({
            "nonce": "0",
            "expiry_deadline": EXPIRY_DEADLINE,
            "source": source_metadata(),
            "destination": {
                "block_number": 895_701,
                "block_hash": "0x7ea9e26557b70150ae7360da608f0f231e30397b4e5b4c98f4edd431d6630c73",
                "log_index": 3,
                "safety": "confirmed",
            },
            "final": true,
            "executing_message": {
                "msg_hash": "0xbb39b9f3ce34b43c1ae2bcc42aa7a2ceb451b20cdd22f2396d2ea6ce16bf31fb",
                "log_index": 0,
                "identifier": {
                    "origin": "0x4200000000000000000000000000000000000023",
                    "chain_id": "420130019",
                    "block_number": "498922",
                    "log_index": "1",
                    "timestamp": "1794670098",
                },
            },
        })
    }

    fn assert_completed(message: &crosschain_messages::Model) {
        assert_eq!(message.status, MessageStatus::Completed);
        assert_eq!(message.native_id, Some(MESSAGE_0_ID_HASH.to_vec()));
        assert_eq!(message.src_tx_hash, Some(SOURCE_TX.to_vec()));
        assert_eq!(message.dst_tx_hash, Some(DESTINATION_TX.to_vec()));
        assert!(message.last_update_timestamp.is_some());
        assert_eq!(op_interop(message), complete_metadata());
    }

    async fn assert_final_state(db: &InterchainDatabase) {
        let rows = messages(db).await;
        assert_eq!(rows.len(), 1, "one row per message hash");
        assert_completed(&rows[0]);
        assert_eq!(
            leg_kinds(db).await,
            vec!["executing_message", "relayed_message", "sent_message"]
        );
        assert_eq!(pending_count(db).await, 0, "a completed message is evicted");

        let executions = execution_rows(db).await;
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].message_id, Some(rows[0].id));
        assert_eq!(executions[0].message_hash, Some(MESSAGE_0_ID_HASH.to_vec()));
        assert_eq!(
            (
                executions[0].src_chain_id,
                executions[0].src_block_number,
                executions[0].src_log_index
            ),
            (Some(SOURCE), Some(498_922), Some(1))
        );
        assert_eq!(
            json!(executions[0].log_index),
            op_interop(&rows[0])["executing_message"]["log_index"]
        );
    }

    /// A clone of `log` with the topic at `index` replaced.
    fn with_topic(log: &Log, index: usize, topic: B256) -> Log {
        let mut topics = log.topics().to_vec();
        topics[index] = topic;
        let mut changed = log.clone();
        changed.inner.data = LogData::new_unchecked(topics, log.data().data.clone());
        changed
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_source_then_relay_completes_message() {
        let guard = init_db("op_interop_source_then_relay").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let rows = messages(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, MessageStatus::Initiated);
        assert_eq!(leg_kinds(&db).await, vec!["sent_message"]);
        assert_eq!(
            op_interop(&rows[0]),
            json!({
                "nonce": "0",
                "expiry_deadline": EXPIRY_DEADLINE,
                "source": source_metadata(),
                "final": true,
            })
        );

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_relay_then_source_completes_message() {
        let guard = init_db("op_interop_relay_then_source").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        assert!(
            messages(&db).await.is_empty(),
            "a destination-only entry writes no canonical row"
        );
        assert_eq!(
            leg_kinds(&db).await,
            vec!["executing_message", "relayed_message"]
        );
        assert_eq!(execution_rows(&db).await[0].message_id, None);

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
    }

    fn message_0_id() -> i64 {
        key_from_message_hash(&MESSAGE_0_ID_HASH, BRIDGE_ID)
            .unwrap()
            .message_id
    }

    pub(in super::super) async fn ledger_rows_of(
        db: &InterchainDatabase,
        kind: &str,
    ) -> Vec<op_interop_events::Model> {
        op_interop_events::Entity::find()
            .filter(op_interop_events::Column::EventKind.eq(kind))
            .order_by_asc(op_interop_events::Column::LogIndex)
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_relay_before_source_has_its_leg_row() {
        let guard = init_db("op_interop_relay_before_source_leg_row").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert!(messages(&db).await.is_empty());

        assert_eq!(
            leg_kinds(&db).await,
            vec!["executing_message", "relayed_message"]
        );
        let relay = ledger_rows_of(&db, "relayed_message").await;
        assert_eq!(relay.len(), 1);
        assert_eq!(relay[0].message_id, Some(message_0_id()));
        assert_eq!(relay[0].message_hash, Some(MESSAGE_0_ID_HASH.to_vec()));
        assert_eq!(relay[0].state, "confirmed");
        assert_eq!(relay[0].confirmed_seen_at, None);

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
        let after = ledger_rows_of(&db, "relayed_message").await;
        assert_eq!(after[0].created_at, relay[0].created_at);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_source_batch_writes_its_leg_row_before_the_flush() {
        let guard = init_db("op_interop_source_leg_row_before_flush").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;

        let sent = ledger_rows_of(&db, "sent_message").await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].message_id, Some(message_0_id()));
        assert_eq!(sent[0].message_hash, Some(MESSAGE_0_ID_HASH.to_vec()));
        assert!(messages(&db).await.is_empty(), "the flush has not run");
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_survives_restart_between_legs_source_first() {
        let guard = init_db("op_interop_restart_source_first").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;

        let first_buffer = new_buffer(&db, Duration::ZERO);
        feed(
            &run_context(&db, first_buffer.clone()),
            SOURCE,
            send_batch(),
        )
        .await;
        first_buffer.run().await.unwrap();
        assert_eq!(messages(&db).await.len(), 1);
        drop(first_buffer);

        let second_buffer = new_buffer(&db, Duration::from_secs(60));
        feed(
            &run_context(&db, second_buffer.clone()),
            DESTINATION,
            relay_logs(),
        )
        .await;
        second_buffer.run().await.unwrap();

        assert_final_state(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_survives_restart_between_legs_destination_first() {
        let guard = init_db("op_interop_restart_destination_first").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;

        let first_buffer = new_buffer(&db, Duration::ZERO);
        feed(
            &run_context(&db, first_buffer.clone()),
            DESTINATION,
            relay_logs(),
        )
        .await;
        first_buffer.run().await.unwrap();
        assert_eq!(
            pending_count(&db).await,
            1,
            "the destination-only entry is offloaded, not lost"
        );
        drop(first_buffer);

        let second_buffer = new_buffer(&db, Duration::from_secs(60));
        feed(
            &run_context(&db, second_buffer.clone()),
            SOURCE,
            send_batch(),
        )
        .await;
        second_buffer.run().await.unwrap();

        assert_final_state(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_both_legs_again_is_idempotent() {
        let guard = init_db("op_interop_idempotent_replay").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_final_state(&db).await;
        let stats_processed = messages(&db).await[0].stats_processed;
        let created_at = execution_rows(&db).await[0].created_at;

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
        assert_eq!(
            messages(&db).await[0].stats_processed,
            stats_processed,
            "a replay must not change the stats marker"
        );
        assert_eq!(execution_rows(&db).await.len(), 1);
        assert_eq!(execution_rows(&db).await[0].created_at, created_at);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_source_only_after_completion_keeps_destination() {
        let guard = init_db("op_interop_source_only_after_completion").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_final_state(&db).await;

        // A retry or rescan re-reads only the source block.
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let rows = messages(&db).await;
        assert_eq!(rows.len(), 1);
        assert_completed(&rows[0]);
        assert_eq!(
            leg_kinds(&db).await,
            vec!["executing_message", "relayed_message", "sent_message"]
        );
        // Known, accepted limitation: the source-only entry cannot finalize
        // again, so it stays in `pending_messages`. It is harmless to the
        // canonical row and is not a leak to chase.
        assert_eq!(pending_count(&db).await, 1);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_reversed_log_order_gives_same_result() {
        let guard = init_db("op_interop_reversed_log_order").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        // Catch-up batches arrive in descending order.
        let mut descending_relay = relay_logs();
        descending_relay.sort_by_key(|log| std::cmp::Reverse(log.log_index));
        assert!(
            descending_relay[0].log_index > descending_relay[1].log_index,
            "the fixture batch is really reversed"
        );
        let mut descending_send = send_batch();
        descending_send.sort_by_key(|log| std::cmp::Reverse(log.log_index));

        feed(&ctx, DESTINATION, descending_relay).await;
        feed(&ctx, SOURCE, descending_send).await;
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_send_to_unconfigured_destination_writes_nothing() {
        let guard = init_db("op_interop_unconfigured_destination").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        let [sent, _] = sent_message_logs();
        let unconfigured = B256::from(U256::from(999_999u64));
        let out_of_range = B256::from(U256::from(1u8) << 200);
        for destination in [unconfigured, out_of_range] {
            // topics: [topic0, destination, target, nonce]
            feed(&ctx, SOURCE, vec![with_topic(&sent, 1, destination)]).await;
        }
        buffer.run().await.unwrap();

        assert!(messages(&db).await.is_empty(), "no canonical row");
        assert!(leg_kinds(&db).await.is_empty(), "no leg row");
        assert_eq!(pending_count(&db).await, 0, "no buffer entry");
        assert!(
            db.open_indexer_failures(&[(BRIDGE_ID, SOURCE)])
                .await
                .unwrap()
                .is_empty(),
            "a skip is not a failure"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_process_batch_log_without_block_timestamp_records_failed_block() {
        let guard = init_db("op_interop_log_without_block_timestamp").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let arc_db = Arc::new(db.clone());
        let ledger = Arc::new(FailureLedger::new(arc_db.clone()));
        let ctx = run_context(&db, new_buffer(&db, Duration::from_secs(60)));

        // An RPC that does not return `blockTimestamp`.
        let mut log = sent_message_logs()[0].clone();
        log.block_timestamp = None;
        let block_number = log.block_number.expect("fixture log has a block");
        let batch = LogBatch {
            from_block: block_number,
            to_block: block_number,
            direction: ScanDirection::Realtime,
            logs: vec![log],
        };
        let settings = FailureRetrySettings {
            enabled: false,
            ..Default::default()
        };

        RangeDriver::new(ctx, ledger, settings)
            .run(vec![(SOURCE, futures::stream::iter(vec![(SOURCE, batch)]))])
            .await
            .expect("a recordable failure must not escalate the driver");

        let open = arc_db
            .open_indexer_failures(&[(BRIDGE_ID, SOURCE)])
            .await
            .unwrap();
        assert_eq!(open.len(), 1, "exactly one open interval: {open:?}");
        assert_eq!(
            open[0].2.range,
            BlockRange {
                from: block_number,
                to: block_number
            }
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_process_batch_invalid_log_dispatches_nothing_from_its_block() {
        let guard = init_db("op_interop_invalid_log_blocks_its_block").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        // The ExecutingMessage row lacks its block hash; the RelayedMessage
        // after it is valid and must not be dispatched on its own.
        let mut logs = relay_logs();
        let executing = logs
            .iter_mut()
            .find(|log| log.log_index == Some(0))
            .expect("fixture has the ExecutingMessage at log index 0");
        executing.block_hash = None;
        let block_number = executing.block_number.expect("fixture log has a block");

        let err = OpInteropIndexer::process_batch(&ctx, DESTINATION, &logs, ReadMode::Confirmed)
            .await
            .expect_err("an invalid log row is a processing error");
        assert_eq!(
            err.attributed,
            vec![BlockRange {
                from: block_number,
                to: block_number
            }]
        );

        buffer.run().await.unwrap();
        assert!(messages(&db).await.is_empty(), "no canonical row");
        assert!(leg_kinds(&db).await.is_empty(), "no leg row");
        assert_eq!(pending_count(&db).await, 0, "no buffer entry");
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_stats_count_message_once_after_completion() {
        let guard = init_db("op_interop_stats_once").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        async fn counted(db: &InterchainDatabase) -> Option<i64> {
            stats_messages::Entity::find()
                .filter(stats_messages::Column::BridgeId.eq(BRIDGE_ID))
                .filter(stats_messages::Column::SrcChainId.eq(SOURCE))
                .filter(stats_messages::Column::DstChainId.eq(DESTINATION))
                .one(db.db.as_ref())
                .await
                .unwrap()
                .map(|row| row.messages_count)
        }

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        assert_eq!(messages(&db).await[0].stats_processed, 0);
        assert_eq!(counted(&db).await, None, "initiated is not counted");

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert!(messages(&db).await[0].stats_processed > 0);
        assert_eq!(counted(&db).await, Some(1));

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(counted(&db).await, Some(1), "a replay does not recount");
    }

    pub(in super::super) async fn transfers(
        db: &InterchainDatabase,
    ) -> Vec<crosschain_transfers::Model> {
        crosschain_transfers::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    fn assert_eth_transfer(transfer: &crosschain_transfers::Model) {
        let amount: sea_orm::prelude::BigDecimal = "1000000000000000000".parse().unwrap();
        assert_eq!(transfer.bridge_id, BRIDGE_ID);
        assert_eq!(transfer.index, 0);
        assert_eq!(transfer.token_src_chain_id, SOURCE);
        assert_eq!(transfer.token_dst_chain_id, DESTINATION);
        assert_eq!(transfer.token_src_address, Some(vec![0; 20]));
        assert_eq!(transfer.token_dst_address, Some(vec![0; 20]));
        assert_eq!(transfer.src_amount, Some(amount.clone()));
        assert_eq!(transfer.dst_amount, Some(amount));
        assert_eq!(transfer.sender_address, Some(vec![0x11; 20]));
        assert_eq!(transfer.recipient_address, Some(vec![0x22; 20]));
        assert_eq!(
            transfer.asset_linkage,
            Some(interchain_indexer_entity::sea_orm_active_enums::TransferAssetLinkage::Mirror)
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_eth_transfer_source_then_relay_writes_one_transfer() {
        let guard = init_db("op_interop_eth_source_then_relay").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let rows = transfers(&db).await;
        assert_eq!(rows.len(), 1, "the transfer exists from the first flush");
        assert_eth_transfer(&rows[0]);
        assert_eq!(rows[0].stats_processed, 0);

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        let rows = transfers(&db).await;
        assert_eq!(rows.len(), 1, "the relay adds no second row");
        assert_eth_transfer(&rows[0]);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_eth_transfer_relay_then_source_writes_one_transfer() {
        let guard = init_db("op_interop_eth_relay_then_source").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert!(transfers(&db).await.is_empty(), "no row until the source");

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let rows = transfers(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eth_transfer(&rows[0]);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_eth_transfer_survives_restart_between_legs() {
        for source_first in [true, false] {
            let guard = init_db(if source_first {
                "op_interop_eth_restart_source_first"
            } else {
                "op_interop_eth_restart_destination_first"
            })
            .await;
            let db = InterchainDatabase::new(guard.client());
            seed_bridge_and_chains(&db).await;

            let first_buffer = new_buffer(&db, Duration::ZERO);
            let (first_chain, first_logs, second_chain, second_logs) = if source_first {
                (SOURCE, send_batch(), DESTINATION, relay_logs())
            } else {
                (DESTINATION, relay_logs(), SOURCE, send_batch())
            };
            feed(
                &run_context(&db, first_buffer.clone()),
                first_chain,
                first_logs,
            )
            .await;
            first_buffer.run().await.unwrap();
            drop(first_buffer);

            let second_buffer = new_buffer(&db, Duration::from_secs(60));
            feed(
                &run_context(&db, second_buffer.clone()),
                second_chain,
                second_logs,
            )
            .await;
            second_buffer.run().await.unwrap();

            let rows = transfers(&db).await;
            assert_eq!(rows.len(), 1, "source_first = {source_first}");
            assert_eth_transfer(&rows[0]);
        }
    }

    /// The edge of the transfer's asset and its linkage, as database state.
    pub(in super::super) async fn assert_counted_once(db: &InterchainDatabase) {
        let conn = db.db.as_ref();
        let rows = transfers(db).await;
        assert_eq!(rows.len(), 1);
        let transfer = &rows[0];
        assert_eq!(transfer.stats_processed, 1);
        let asset_id = transfer
            .src_stats_asset_id
            .expect("the source identity resolves");
        assert_eq!(
            transfer.dst_stats_asset_id,
            Some(asset_id),
            "a mirror transfer is one asset"
        );

        let mut linked: Vec<(i64, Vec<u8>)> = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(asset_id))
            .all(conn)
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.chain_id, row.token_address))
            .collect();
        linked.sort();
        assert_eq!(
            linked,
            vec![(SOURCE, vec![0; 20]), (DESTINATION, vec![0; 20])]
        );

        let edges = stats_asset_edges::Entity::find().all(conn).await.unwrap();
        assert_eq!(edges.len(), 1, "one edge: {edges:?}");
        assert_eq!(edges[0].transfers_count, 1);
        assert_eq!(edges[0].decimals, Some(18));
        assert_eq!(
            edges[0].cumulative_amount,
            "1000000000000000000"
                .parse::<sea_orm::prelude::BigDecimal>()
                .unwrap()
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_completed_above_the_final_frontier_is_kept_persisted_and_uncounted() {
        let (_guard, db) = setup("op_interop_completed_not_final").await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        ctx.progress[&SOURCE].set_final_frontier(SOURCE_BLOCK - 22);
        ctx.progress[&DESTINATION].set_final_frontier(895_690);

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        let uncounted = |phase: &'static str| {
            let db = db.clone();
            async move {
                let row = message_0(&db).await.unwrap();
                assert_eq!(row.status, MessageStatus::Completed, "{phase}");
                assert_eq!(op_interop(&row)["final"], false, "{phase}");
                assert_eq!(row.stats_processed, 0, "{phase}");
                assert_eq!(transfers(&db).await[0].stats_processed, 0, "{phase}");
                assert_eq!(pending_count(&db).await, 1, "{phase}");
            }
        };
        uncounted("live").await;
        db.backfill_stats_until_idle(&IndexedChains::from_pairs([
            (BRIDGE_ID, SOURCE),
            (BRIDGE_ID, DESTINATION),
        ]))
        .await
        .unwrap();
        uncounted("backfill").await;

        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        ctx.progress[&SOURCE].set_final_frontier(SOURCE_BLOCK);
        ctx.progress[&DESTINATION].set_final_frontier(895_701);
        ctx.expiry
            .alter_existing_durably(&ctx.buffer, &[message_0_key()], |_| {
                (false, QueueAdjust::Follow)
            })
            .await
            .unwrap();
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(op_interop(&row)["final"], true);
        assert_eq!(row.stats_processed, 1);
        assert_counted_once(&db).await;
        assert_eq!(pending_count(&db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_eth_transfer_stats_counted_once_after_completion() {
        let guard = init_db("op_interop_eth_stats_once").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        assert_eq!(transfers(&db).await[0].stats_processed, 0);
        assert!(
            stats_asset_edges::Entity::find()
                .all(db.db.as_ref())
                .await
                .unwrap()
                .is_empty(),
            "an initiated transfer is not counted"
        );

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_counted_once(&db).await;

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_counted_once(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_plain_message_writes_no_transfer() {
        let guard = init_db("op_interop_plain_message_no_transfer").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_calls().remove(1)).await;
        buffer.run().await.unwrap();

        let rows = messages(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, MessageStatus::Initiated);
        assert!(transfers(&db).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_source_block_adds_transfer_to_message_stored_without_one() {
        let guard = init_db("op_interop_source_block_adds_transfer").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_counted_once(&db).await;

        // What slice 2 left behind: a counted completed message with no
        // transfer and no edge.
        let conn = db.db.as_ref();
        crosschain_transfers::Entity::delete_many()
            .exec(conn)
            .await
            .unwrap();
        stats_asset_edges::Entity::delete_many()
            .exec(conn)
            .await
            .unwrap();
        let message_stats = messages(&db).await[0].stats_processed;

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        assert_counted_once(&db).await;
        assert_eq!(
            messages(&db).await[0].stats_processed,
            message_stats,
            "the message is not counted a second time"
        );
    }

    async fn native_token(db: &InterchainDatabase, chain_id: i64) -> Option<tokens::Model> {
        db.get_token_info(chain_id as u64, NATIVE_SENTINEL.as_slice().to_vec())
            .await
            .expect("token lookup succeeds")
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_seed_native_tokens_creates_rows_and_is_idempotent() {
        const ICON: &str = "https://example.com/eth.png";
        let guard = init_db("op_interop_seed_native_tokens").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;

        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        for chain_id in [SOURCE, DESTINATION] {
            let row = native_token(&db, chain_id)
                .await
                .expect("one native row per chain");
            assert_eq!(row.r#type, TokenType::Native);
            assert_eq!(row.symbol.as_deref(), Some("ETH"));
            assert_eq!(row.name.as_deref(), Some("Ether"));
            assert_eq!(row.decimals, Some(18));
        }

        let tx = db.db.begin().await.unwrap();
        write_api::set_token_icon_tx(&tx, SOURCE, NATIVE_SENTINEL.as_slice(), Some(ICON))
            .await
            .unwrap()
            .expect("the seeded native row exists");
        tx.commit().await.unwrap();

        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let row = native_token(&db, SOURCE).await.expect("row survives");
        assert_eq!(row.token_icon.as_deref(), Some(ICON), "the icon survives");
        assert_eq!(row.symbol.as_deref(), Some("ETH"));
        assert_eq!(row.decimals, Some(18));
        assert_eq!(
            tokens::Entity::find().count(db.db.as_ref()).await.unwrap(),
            2,
            "no duplicate rows"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_foreign_origin_execution_is_stored_unlinked() {
        let guard = init_db("op_interop_foreign_origin_execution").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, DESTINATION, vec![foreign_read(0)]).await;
        buffer.run().await.unwrap();

        let rows = execution_rows(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].chain_id, DESTINATION);
        assert_eq!(rows[0].log_index, 0);
        assert_eq!(
            (rows[0].message_id, rows[0].message_hash.clone()),
            (None, None)
        );
        assert_eq!(
            (
                rows[0].src_chain_id,
                rows[0].src_block_number,
                rows[0].src_log_index
            ),
            (Some(SOURCE), Some(498_922), Some(1))
        );
        assert_eq!(
            rows[0].event_data["identifier"]["origin"],
            "0x9999999999999999999999999999999999999999"
        );
        assert!(messages(&db).await.is_empty());
        assert_eq!(pending_count(&db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_unpaired_messenger_execution_is_stored_unlinked() {
        let guard = init_db("op_interop_unpaired_messenger_execution").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(
            &ctx,
            DESTINATION,
            vec![crate::indexer::op_interop::test_fixtures::executing_message_log()],
        )
        .await;
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let rows = messages(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, MessageStatus::Initiated);
        let executions = execution_rows(&db).await;
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].message_id, None);
        assert_eq!(
            leg_kinds(&db).await,
            vec!["executing_message", "sent_message"]
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_destination_only_after_completion_keeps_the_link() {
        let guard = init_db("op_interop_destination_only_after_completion").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_final_state(&db).await;
        let created_at = execution_rows(&db).await[0].created_at;

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        let executions = execution_rows(&db).await;
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].message_id, Some(messages(&db).await[0].id));
        assert_eq!(executions[0].created_at, created_at);
        let rows = messages(&db).await;
        assert_eq!(rows.len(), 1);
        assert_completed(&rows[0]);
        assert_eq!(pending_count(&db).await, 1);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_pull_read_does_not_steal_the_nesting() {
        let marker = B256::repeat_byte(0xA1);
        for (name, pull_before) in [
            ("op_interop_pull_read_inside_relay", false),
            ("op_interop_pull_read_before_relay", true),
        ] {
            let guard = init_db(name).await;
            let db = InterchainDatabase::new(guard.client());
            seed_bridge_and_chains(&db).await;
            let buffer = new_buffer(&db, Duration::from_secs(60));
            let ctx = run_context(&db, buffer.clone());

            let (logs, own_index, pull_index) = if pull_before {
                (relay_logs_with(pull_read(0, 7, marker), 0), 1, 0)
            } else {
                (relay_logs_with(pull_read(1, 7, marker), 1), 0, 1)
            };
            feed(&ctx, SOURCE, send_batch()).await;
            feed(&ctx, DESTINATION, logs).await;
            buffer.run().await.unwrap();

            let rows = messages(&db).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status, MessageStatus::Completed, "{name}");
            let executions = execution_rows(&db).await;
            assert_eq!(executions.len(), 2, "{name}");
            for exec in &executions {
                let linked = exec.log_index == own_index;
                assert_eq!(exec.message_id.is_some(), linked, "{name}: {exec:?}");
                assert!(linked || exec.log_index == pull_index, "{name}");
            }
            let nested = op_interop(&rows[0]);
            assert_eq!(nested["executing_message"]["log_index"], json!(own_index));
            assert_eq!(nested["destination"]["log_index"], json!(4));
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_slice_three_pending_payload_still_links() {
        let guard = init_db("op_interop_slice_three_pending_payload").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;

        let first_buffer = new_buffer(&db, Duration::ZERO);
        feed(
            &run_context(&db, first_buffer.clone()),
            DESTINATION,
            relay_logs(),
        )
        .await;
        first_buffer.run().await.unwrap();
        assert_eq!(pending_count(&db).await, 1);
        drop(first_buffer);

        // Rewrite the stored payload into the old shape: one `source` /
        // `destination` object, the destination with the legacy `executing`
        // slot and neither `executing_candidates` nor `state`.
        let result = db
            .db
            .execute_unprepared(
                "UPDATE pending_messages
                 SET payload = jsonb_set(
                         jsonb_set(
                             payload #- '{inner,sources}' #- '{inner,destinations}',
                             '{inner,source}', 'null'::jsonb),
                         '{inner,destination}',
                         jsonb_set(
                             (payload #> '{inner,destinations,0}')
                                 #- '{executing_candidates}' #- '{state}',
                             '{executing}',
                             payload #> '{inner,destinations,0,executing_candidates,0}'))
                 WHERE bridge_id = 2004;",
            )
            .await
            .unwrap();
        assert_eq!(result.rows_affected(), 1);
        let stored = pending_messages::Entity::find()
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("one pending row");
        let stored_destination = &stored.payload["inner"]["destination"];
        assert!(
            stored_destination.get("executing_candidates").is_none()
                && stored_destination.get("state").is_none(),
            "{}",
            stored.payload
        );

        let second_buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, second_buffer.clone());
        feed(&ctx, SOURCE, send_batch()).await;
        second_buffer.run().await.unwrap();

        assert_final_state(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replay_raw_rows_reach_neither_messages_nor_stats() {
        let guard = init_db("op_interop_raw_rows_reach_nothing_else").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        feed(&ctx, DESTINATION, vec![foreign_read(10)]).await;
        feed(
            &ctx,
            DESTINATION,
            vec![pull_read(11, 7, B256::repeat_byte(0xA1))],
        )
        .await;
        buffer.run().await.unwrap();

        assert_eq!(messages(&db).await.len(), 1);
        assert_eq!(transfers(&db).await.len(), 1);
        let stats = stats_messages::Entity::find()
            .filter(stats_messages::Column::BridgeId.eq(BRIDGE_ID))
            .filter(stats_messages::Column::SrcChainId.eq(SOURCE))
            .filter(stats_messages::Column::DstChainId.eq(DESTINATION))
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("the completed message is counted");
        assert_eq!(stats.messages_count, 1);
        let edges = stats_asset_edges::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].transfers_count, 1);
        let executions = execution_rows(&db).await;
        assert_eq!(executions.len(), 3);
        assert_eq!(
            executions
                .iter()
                .filter(|exec| exec.message_id.is_some())
                .count(),
            1
        );
        assert_eq!(pending_count(&db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_process_batch_ledger_write_failure_attributes_every_row_block() {
        let guard = init_db("op_interop_raw_write_failure").await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        // The source batch is accepted first: its ledger row is written.
        feed(&ctx, SOURCE, send_batch()).await;

        db.db
            .execute_unprepared(
                "CREATE FUNCTION test_refuse_op_interop_events() RETURNS trigger LANGUAGE plpgsql AS
                   $$ BEGIN RAISE EXCEPTION 'test: op_interop_events write refused'; END $$;
                 CREATE TRIGGER test_refuse_op_interop_events BEFORE INSERT ON op_interop_events
                   FOR EACH ROW EXECUTE FUNCTION test_refuse_op_interop_events();",
            )
            .await
            .unwrap();

        let err =
            OpInteropIndexer::process_batch(&ctx, DESTINATION, &relay_logs(), ReadMode::Confirmed)
                .await
                .expect_err("the ledger write is refused");
        assert_eq!(
            err.attributed,
            vec![BlockRange {
                from: 895_701,
                to: 895_701
            }]
        );
        // The source batch now writes its `sent_message` row, so it fails too.
        let err = OpInteropIndexer::process_batch(&ctx, SOURCE, &send_batch(), ReadMode::Confirmed)
            .await
            .expect_err("the source leg row is refused");
        assert_eq!(
            err.attributed,
            vec![BlockRange {
                from: 498_922,
                to: 498_922
            }]
        );

        db.db
            .execute_unprepared(
                "DROP TRIGGER test_refuse_op_interop_events ON op_interop_events;
                 DROP FUNCTION test_refuse_op_interop_events();",
            )
            .await
            .unwrap();
        buffer.run().await.unwrap();

        // The relay's block applied nothing to the buffer: the message waits
        // for the replay instead of completing ahead of it.
        let rows = messages(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, MessageStatus::Initiated);
        assert!(execution_rows(&db).await.is_empty());
        assert!(ledger_rows_of(&db, "relayed_message").await.is_empty());

        // The replay the failure ledger would run.
        OpInteropIndexer::process_batch(&ctx, DESTINATION, &relay_logs(), ReadMode::Confirmed)
            .await
            .unwrap_or_else(|err| panic!("the replay succeeds: {:#}", err.error));
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
        assert_eq!(pending_count(&db).await, 0, "no one-sided leftover entry");
    }

    // --- Optimistic overlay: provisional legs, status fold, sweep ---

    use super::super::{
        lifecycle,
        sweep::{self, SweepOutcome},
    };

    pub(in super::super) async fn feed_overlay(ctx: &RunContext, chain_id: i64, logs: Vec<Log>) {
        OpInteropIndexer::process_batch(ctx, chain_id, &logs, ReadMode::Overlay)
            .await
            .unwrap_or_else(|err| panic!("overlay process_batch failed: {:#}", err.error));
    }

    async fn sweep_at(ctx: &RunContext, chain_id: i64, frontier: u64) -> SweepOutcome {
        sweep::sweep(ctx, chain_id, frontier).await.unwrap()
    }

    /// The logs cloned into another block: a new hash and, when given, a new
    /// number and timestamp.
    pub(in super::super) fn in_block(
        logs: Vec<Log>,
        hash_byte: u8,
        number: Option<u64>,
        timestamp: Option<u64>,
    ) -> Vec<Log> {
        logs.into_iter()
            .map(|mut log| {
                log.block_hash = Some(B256::repeat_byte(hash_byte));
                if let Some(number) = number {
                    log.block_number = Some(number);
                }
                if let Some(timestamp) = timestamp {
                    log.block_timestamp = Some(timestamp);
                }
                log
            })
            .collect()
    }

    pub(in super::super) async fn ledger(db: &InterchainDatabase) -> Vec<op_interop_events::Model> {
        op_interop_events::Entity::find()
            .order_by_asc(op_interop_events::Column::ChainId)
            .order_by_asc(op_interop_events::Column::BlockNumber)
            .order_by_asc(op_interop_events::Column::LogIndex)
            .order_by_asc(op_interop_events::Column::BlockHash)
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    pub(in super::super) async fn row_of(
        db: &InterchainDatabase,
        chain_id: i64,
        block_hash: B256,
        log_index: i64,
    ) -> op_interop_events::Model {
        op_interop_events::Entity::find()
            .filter(op_interop_events::Column::BridgeId.eq(BRIDGE_ID))
            .filter(op_interop_events::Column::ChainId.eq(chain_id))
            .filter(op_interop_events::Column::BlockHash.eq(block_hash.to_vec()))
            .filter(op_interop_events::Column::LogIndex.eq(log_index))
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no ledger row at {block_hash} #{log_index}"))
    }

    pub(in super::super) async fn message_0(
        db: &InterchainDatabase,
    ) -> Option<crosschain_messages::Model> {
        let key = key_from_message_hash(&MESSAGE_0_ID_HASH, BRIDGE_ID).unwrap();
        crosschain_messages::Entity::find_by_id((key.message_id, BRIDGE_ID))
            .one(db.db.as_ref())
            .await
            .unwrap()
    }

    /// The stored status is the fold over the ledger rows of the message.
    pub(in super::super) async fn assert_status_matches_fold(db: &InterchainDatabase) {
        let key = key_from_message_hash(&MESSAGE_0_ID_HASH, BRIDGE_ID).unwrap();
        let rows = op_interop_events::Entity::find()
            .filter(op_interop_events::Column::MessageId.eq(key.message_id))
            .filter(op_interop_events::Column::MessageHash.eq(MESSAGE_0_ID_HASH.to_vec()))
            .all(db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(
            message_0(db).await.map(|row| row.status),
            lifecycle::status_of_ledger(&rows),
            "stored status vs the fold over {rows:?}"
        );
    }

    pub(in super::super) async fn setup(
        name: &str,
    ) -> (
        blockscout_service_launcher::test_database::TestDbGuard,
        InterchainDatabase,
    ) {
        let guard = init_db(name).await;
        let db = InterchainDatabase::new(guard.client());
        seed_bridge_and_chains(&db).await;
        (guard, db)
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_source_removed_invalidates_the_message() {
        let (_guard, db) = setup("op_overlay_source_removed").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let row = message_0(&db)
            .await
            .expect("the provisional source is shown");
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(op_interop(&row)["source"]["safety"], "provisional");
        assert_eq!(pending_count(&db).await, 1, "written through while hot");

        // The sweep's own flush already moved the leg rows to `retracted`, so
        // its ledger step has nothing left to change.
        let outcome = sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;
        assert_eq!(outcome.entries, 1);
        buffer.run().await.unwrap();

        let row = message_0(&db).await.expect("the message is kept");
        assert_eq!(row.status, MessageStatus::Invalidated);
        assert_eq!(op_interop(&row)["source"]["safety"], "retracted");
        let sent = ledger_rows_of(&db, "sent_message").await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].state, "retracted");
        assert!(sent[0].retracted_seen_at.is_some());
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_sweep_flushes_the_retracted_entry_before_the_ledger_step() {
        let (_guard, db) = setup("op_overlay_sweep_flushes").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(op_interop(&row)["source"]["safety"], "provisional");

        // No `buffer.run()` after the sweep: it flushed the entry itself.
        sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_relay_removed_returns_to_initiated() {
        let (_guard, db) = setup("op_overlay_relay_removed").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::PendingFinality);
        assert_eq!(row.dst_tx_hash, Some(DESTINATION_TX.to_vec()));

        let outcome = sweep_at(&ctx, DESTINATION, 895_701).await;
        assert_eq!(outcome.entries, 1);
        buffer.run().await.unwrap();
        for row in ledger_rows_of(&db, "relayed_message").await {
            assert_eq!(row.state, "retracted");
        }
        for row in execution_rows(&db).await {
            assert_eq!(
                row.state, "retracted",
                "the executing row follows its relay"
            );
        }

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(row.dst_tx_hash, None);
        assert_eq!(row.last_update_timestamp, None);
        let nested = op_interop(&row);
        assert_eq!(nested["destination"]["safety"], "retracted");
        assert_eq!(
            nested["destination"]["tx_hash"],
            json!(format!("{DESTINATION_TX:#x}"))
        );
        assert!(nested.get("executing_message").is_some());
        assert_eq!(row.stats_processed, 0, "not counted");
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_confirmed_batch_with_a_log_the_overlay_never_saw() {
        let (_guard, db) = setup("op_overlay_confirmed_unseen").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, DESTINATION, vec![foreign_read(5)]).await;
        let mut destination_logs = relay_logs();
        destination_logs.push(foreign_read(5));
        feed(&ctx, DESTINATION, destination_logs).await;
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let foreign = row_of(&db, DESTINATION, relay_logs()[0].block_hash.unwrap(), 5).await;
        assert_eq!(foreign.state, "confirmed");
        assert!(
            foreign.confirmed_seen_at.is_some(),
            "seen provisional first"
        );
        for row in ledger(&db).await {
            if row.log_index != 5 {
                assert_eq!(row.state, "confirmed");
                assert_eq!(row.confirmed_seen_at, None, "first seen confirmed: {row:?}");
            }
        }
        // `assert_final_state` would count the extra raw execution row.
        assert_completed(&message_0(&db).await.unwrap());
        assert_eq!(pending_count(&db).await, 0);
        assert_eq!(sweep_at(&ctx, DESTINATION, 895_701).await.retracted, 0);
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_two_hashes_at_one_height() {
        let (_guard, db) = setup("op_overlay_two_hashes").await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, in_block(relay_logs(), 0xA1, None, None)).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::PendingFinality
        );

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed, "the confirmed wins");
        assert_counted_once(&db).await;
        assert_eq!(pending_count(&db).await, 0);

        let outcome = sweep_at(&ctx, DESTINATION, 895_701).await;
        assert_eq!(outcome.retracted, 2, "the 0xA1 relayed and executing rows");
        assert_eq!(outcome.entries, 0, "no entry is created");
        assert_eq!(pending_count(&db).await, 0);
        assert_eq!(ledger_rows_of(&db, "relayed_message").await.len(), 2);
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_restart_between_optimistic_ingest_and_confirmation() {
        let (_guard, db) = setup("op_overlay_restart_confirm").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::PendingFinality
        );
        assert_eq!(pending_count(&db).await, 1);
        let before = ledger(&db).await;
        drop(ctx);
        drop(buffer);

        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        assert_final_state(&db).await;
        let after = ledger(&db).await;
        assert_eq!(before.len(), after.len());
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(new.state, "confirmed");
            assert!(new.confirmed_seen_at.is_some(), "{new:?}");
            assert_eq!(new.created_at, old.created_at);
        }
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_restart_between_optimistic_ingest_and_retraction() {
        let (_guard, db) = setup("op_overlay_restart_retract").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        drop(ctx);
        drop(buffer);

        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        let outcome = sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;
        assert_eq!(outcome.entries, 1, "restored from the cold tier");
        buffer.run().await.unwrap();

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_retracted_raw_row_with_no_message() {
        let (_guard, db) = setup("op_overlay_retracted_raw").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, DESTINATION, vec![foreign_read(0)]).await;
        let outcome = sweep_at(&ctx, DESTINATION, 895_701).await;
        buffer.run().await.unwrap();

        assert_eq!(outcome.retracted, 1);
        assert_eq!(outcome.entries, 0);
        let rows = ledger(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "retracted");
        assert!(messages(&db).await.is_empty());
        assert_eq!(pending_count(&db).await, 0);
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_revival_adds_a_second_source_row() {
        let (_guard, db) = setup("op_overlay_revival").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, in_block(send_batch(), 0xB1, None, None)).await;
        buffer.run().await.unwrap();
        sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );

        feed(
            &ctx,
            SOURCE,
            in_block(send_batch(), 0xC1, Some(498_930), Some(1_794_670_114)),
        )
        .await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(
            row.init_timestamp,
            chrono::DateTime::from_timestamp(1_794_670_114, 0)
                .unwrap()
                .naive_utc(),
            "the merge alone would have kept the old one"
        );
        let nested = op_interop(&row);
        assert_eq!(nested["source"]["block_number"], 498_930);
        assert_eq!(nested["source"]["safety"], "confirmed");
        let sent = ledger_rows_of(&db, "sent_message").await;
        let mut states: Vec<&str> = sent.iter().map(|row| row.state.as_str()).collect();
        states.sort();
        assert_eq!(states, vec!["confirmed", "retracted"]);
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_confirmed_leg_not_yet_flushed_is_not_swept() {
        let (_guard, db) = setup("op_overlay_confirmed_not_swept").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert!(message_0(&db).await.is_none());
        assert_eq!(sweep_at(&ctx, DESTINATION, 900_000).await.retracted, 0);

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        assert_final_state(&db).await;
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_relay_read_before_source_then_replaced_ends_initiated() {
        let (_guard, db) = setup("op_overlay_relay_before_source").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert!(message_0(&db).await.is_none());
        sweep_at(&ctx, DESTINATION, 895_701).await;
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert_eq!(row.dst_tx_hash, None);
        assert_eq!(op_interop(&row)["destination"]["safety"], "retracted");
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_height_inside_an_open_failed_range_waits_for_its_retry() {
        let (_guard, db) = setup("op_overlay_failed_range").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        let range = BlockRange {
            from: 498_900,
            to: 498_950,
        };

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        db.record_indexer_failures(BRIDGE_ID, SOURCE, &[(range, "test".to_string())])
            .await
            .unwrap();
        assert_eq!(sweep_at(&ctx, SOURCE, 499_000).await.retracted, 0);

        // The retry finds the log: it confirms, and nothing is retracted.
        feed(&ctx, SOURCE, send_batch()).await;
        db.resolve_indexer_failures(BRIDGE_ID, SOURCE, &[range])
            .await
            .unwrap();
        assert_eq!(sweep_at(&ctx, SOURCE, 499_000).await.retracted, 0);
        let sent = ledger_rows_of(&db, "sent_message").await;
        assert_eq!(sent[0].state, "confirmed");
        buffer.run().await.unwrap();
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_height_inside_an_open_failed_range_variant_retry_finds_nothing() {
        let (_guard, db) = setup("op_overlay_failed_range_nothing").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        let range = BlockRange {
            from: 498_900,
            to: 498_950,
        };

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        db.record_indexer_failures(BRIDGE_ID, SOURCE, &[(range, "test".to_string())])
            .await
            .unwrap();
        assert_eq!(sweep_at(&ctx, SOURCE, 499_000).await.retracted, 0);

        // The retry resolves without the confirmed feed: the log is gone.
        db.resolve_indexer_failures(BRIDGE_ID, SOURCE, &[range])
            .await
            .unwrap();
        assert_eq!(sweep_at(&ctx, SOURCE, 499_000).await.entries, 1);
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_sweep_stopped_before_the_ledger_step() {
        let (_guard, db) = setup("op_overlay_sweep_stopped").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let rows = sweep::select(&ctx, SOURCE, SOURCE_BLOCK).await.unwrap();
        assert_eq!(rows.len(), 1);
        sweep::retract_in_buffer(&ctx, &rows).await.unwrap();
        drop(ctx);
        drop(buffer);

        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        let outcome = sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;
        assert_eq!(outcome.entries, 1);
        buffer.run().await.unwrap();

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );
        assert_status_matches_fold(&db).await;
    }

    /// Ledger rows without `updated_at`, which every write moves.
    async fn ledger_snapshot(db: &InterchainDatabase) -> Vec<op_interop_events::Model> {
        ledger(db)
            .await
            .into_iter()
            .map(|mut row| {
                row.updated_at = Default::default();
                row
            })
            .collect()
    }

    async fn stats_snapshot(db: &InterchainDatabase) -> Vec<stats_messages::Model> {
        stats_messages::Entity::find()
            .all(db.db.as_ref())
            .await
            .unwrap()
    }

    async fn message_snapshot(db: &InterchainDatabase) -> Vec<crosschain_messages::Model> {
        messages(db)
            .await
            .into_iter()
            .map(|mut row| {
                row.updated_at = Default::default();
                row
            })
            .collect()
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_replays_change_nothing() {
        // A completed message replayed from both chains.
        let (_guard, db) = setup("op_overlay_replay_completed").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        feed_overlay(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_final_state(&db).await;
        let ledger_before = ledger_snapshot(&db).await;
        let messages_before = message_snapshot(&db).await;
        let stats_before = stats_snapshot(&db).await;

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(ledger_snapshot(&db).await, ledger_before);
        assert_eq!(message_snapshot(&db).await, messages_before);
        assert_eq!(stats_snapshot(&db).await, stats_before);
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_overlay_read_brings_a_retracted_message_back() {
        let (_guard, db) = setup("op_overlay_read_revives").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        feed_overlay(&ctx, SOURCE, send_batch()).await;
        sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Initiated
        );
        assert_eq!(
            ledger_rows_of(&db, "sent_message").await[0].state,
            "provisional"
        );
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_pending_finality_is_projected_once_after_completion() {
        async fn messages_count(db: &InterchainDatabase) -> Option<i64> {
            stats_messages::Entity::find()
                .filter(stats_messages::Column::BridgeId.eq(BRIDGE_ID))
                .one(db.db.as_ref())
                .await
                .unwrap()
                .map(|row| row.messages_count)
        }

        let (_guard, db) = setup("op_overlay_projected_once").await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::PendingFinality
        );
        assert_eq!(messages_count(&db).await, None);
        assert_eq!(transfers(&db).await[0].stats_processed, 0);

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::PendingFinality
        );
        assert_eq!(messages_count(&db).await, None, "still not counted");

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_counted_once(&db).await;
        assert_eq!(messages_count(&db).await, Some(1));

        feed(&ctx, SOURCE, send_batch()).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_counted_once(&db).await;
        assert_eq!(messages_count(&db).await, Some(1));
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_realtime_cursor_never_passes_a_provisional_block() {
        async fn realtime(db: &InterchainDatabase, chain_id: i64) -> Option<i64> {
            db.get_checkpoint(BRIDGE_ID as u64, chain_id as u64)
                .await
                .unwrap()
                .map(|checkpoint| checkpoint.realtime_cursor)
        }
        let message_1 = || {
            in_block(
                vec![sent_message_logs()[1].clone()],
                0xD1,
                Some(499_500),
                None,
            )
        };

        let (_guard, db) = setup("op_overlay_cursor").await;
        // Every entry is offloaded at once.
        let buffer = new_buffer(&db, Duration::ZERO);
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        feed_overlay(&ctx, SOURCE, message_1()).await;
        buffer.run().await.unwrap();
        assert!(
            realtime(&db, SOURCE)
                .await
                .is_none_or(|cursor| cursor <= 498_922)
        );
        assert!(
            realtime(&db, DESTINATION)
                .await
                .is_none_or(|cursor| cursor < 895_701)
        );

        // Restores message 1 from the cold tier.
        feed_overlay(&ctx, SOURCE, message_1()).await;
        buffer.run().await.unwrap();
        assert!(
            realtime(&db, SOURCE)
                .await
                .is_none_or(|cursor| cursor <= 498_922)
        );

        // The confirmed read of the relay records its block.
        let source_cursor = realtime(&db, SOURCE).await;
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(realtime(&db, SOURCE).await, source_cursor);
        assert_status_matches_fold(&db).await;
    }

    // --- Confirmed progress: reach and frontier ---

    /// Begins a transaction that blocks every write to `op_interop_events`
    /// until the test calls `rollback()`; reads do not wait.
    pub(in super::super) async fn lock_ledger(
        db: &InterchainDatabase,
    ) -> sea_orm::DatabaseTransaction {
        let txn = db.db.begin().await.unwrap();
        txn.execute_unprepared("LOCK TABLE op_interop_events IN EXCLUSIVE MODE")
            .await
            .unwrap();
        txn
    }

    /// Statements currently waiting for a lock while touching the ledger.
    pub(in super::super) async fn ledger_lock_waiters(db: &InterchainDatabase) -> i64 {
        db.db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT count(*) AS n FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND query ILIKE '%op_interop_events%'",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "n")
            .unwrap()
    }

    pub(in super::super) async fn wait_for_ledger_lock_waiters(
        db: &InterchainDatabase,
        expected: i64,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if ledger_lock_waiters(db).await == expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the ledger lock never had {expected} waiter(s)"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn reach_of(ctx: &RunContext, chain_id: i64) -> u64 {
        *ctx.progress[&chain_id].confirmed_reach.lock().await
    }

    fn realtime_batch(from_block: u64, to_block: u64, logs: Vec<Log>) -> LogBatch {
        LogBatch {
            from_block,
            to_block,
            direction: ScanDirection::Realtime,
            logs,
        }
    }

    /// Validation precedes everything that needs a database.
    fn new_rejects(settings: OpInteropIndexerSettings) -> anyhow::Error {
        let db = sea_orm::DatabaseConnection::Disconnected;
        let stats = Arc::new(StatsService::new(
            Arc::new(InterchainDatabase::new(Arc::new(db))),
            None,
            Default::default(),
            IndexedChains::from_pairs([(BRIDGE_ID, SOURCE)]),
        ));
        let provider = HeadMockService::new(0, vec![]).provider();
        let chains = vec![OpInteropChainConfig {
            chain_id: SOURCE,
            provider,
            start_block: 0,
            contracts: contracts(0),
        }];
        OpInteropIndexer::new(
            stats,
            BRIDGE_ID,
            chains,
            &settings,
            &buffer_settings(Duration::from_secs(60)),
        )
        .err()
        .expect("the settings are rejected")
    }

    #[test]
    fn test_new_rejects_a_zero_pull_interval() {
        let err = new_rejects(OpInteropIndexerSettings {
            pull_interval_ms: Duration::ZERO,
            ..Default::default()
        });
        assert!(err.to_string().contains("pull_interval_ms"), "{err:#}");
    }

    #[test]
    fn test_new_rejects_a_zero_expiry_window() {
        let err = new_rejects(OpInteropIndexerSettings {
            expiry_window_secs: Duration::ZERO,
            ..Default::default()
        });
        assert!(err.to_string().contains("expiry_window_secs"), "{err:#}");
    }

    #[test]
    fn test_new_rejects_a_zero_expiry_check_interval() {
        let err = new_rejects(OpInteropIndexerSettings {
            expiry_check_interval_secs: Duration::ZERO,
            ..Default::default()
        });
        assert!(
            err.to_string().contains("expiry_check_interval_secs"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_initial_progress_is_one_below_the_persisted_realtime_cursor() {
        let (_guard, db) = setup("op_progress_initial").await;
        interchain_indexer_entity::indexer_checkpoints::Entity::insert(
            interchain_indexer_entity::indexer_checkpoints::ActiveModel {
                bridge_id: Set(BRIDGE_ID),
                chain_id: Set(SOURCE),
                catchup_min_cursor: Set(0),
                catchup_max_cursor: Set(0),
                finality_cursor: Set(0),
                realtime_cursor: Set(1000),
                ..Default::default()
            },
        )
        .exec(db.db.as_ref())
        .await
        .unwrap();

        assert_eq!(initial_progress(&db, BRIDGE_ID, SOURCE).await.unwrap(), 999);
        assert_eq!(
            initial_progress(&db, BRIDGE_ID, DESTINATION).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_realtime_batches_raise_the_reach_even_when_empty_or_failed() {
        let (_guard, db) = setup("op_progress_reach_raised").await;
        let ctx = run_context(&db, new_buffer(&db, Duration::from_secs(60)));

        db.db
            .execute_unprepared(
                "CREATE FUNCTION test_refuse_op_interop_events() RETURNS trigger LANGUAGE plpgsql AS
                   $$ BEGIN RAISE EXCEPTION 'test: op_interop_events write refused'; END $$;
                 CREATE TRIGGER test_refuse_op_interop_events BEFORE INSERT ON op_interop_events
                   FOR EACH ROW EXECUTE FUNCTION test_refuse_op_interop_events();",
            )
            .await
            .unwrap();

        ctx.process(DESTINATION, &realtime_batch(895_700, 895_710, relay_logs()))
            .await
            .expect_err("the ledger write is refused");
        assert_eq!(reach_of(&ctx, DESTINATION).await, 895_710);

        ctx.process(DESTINATION, &realtime_batch(895_711, 895_720, vec![]))
            .await
            .unwrap_or_else(|err| panic!("{:#}", err.error));
        assert_eq!(reach_of(&ctx, DESTINATION).await, 895_720);

        for direction in [ScanDirection::Catchup, ScanDirection::Retry] {
            ctx.process(
                DESTINATION,
                &LogBatch {
                    from_block: 1,
                    to_block: 999_999,
                    direction,
                    logs: vec![],
                },
            )
            .await
            .unwrap_or_else(|err| panic!("{:#}", err.error));
        }
        assert_eq!(reach_of(&ctx, DESTINATION).await, 895_720);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_realtime_batch_reach_is_raised_while_its_ledger_write_waits() {
        let (_guard, db) = setup("op_progress_reach_before_write").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        ctx.progress[&DESTINATION].reset(895_600).await;

        let locker = lock_ledger(&db).await;
        let task_ctx = ctx.clone();
        let confirmed = tokio::spawn(async move {
            task_ctx
                .process(DESTINATION, &realtime_batch(895_700, 895_710, relay_logs()))
                .await
        });
        wait_for_ledger_lock_waiters(&db, 1).await;

        let reach = tokio::time::timeout(Duration::from_secs(5), reach_of(&ctx, DESTINATION))
            .await
            .expect("the confirmed path holds the reach lock across its write");
        assert_eq!(reach, 895_710);
        assert!(!confirmed.is_finished());

        locker.rollback().await.unwrap();
        confirmed
            .await
            .unwrap()
            .unwrap_or_else(|err| panic!("{:#}", err.error));
        for row in ledger_rows_of(&db, "relayed_message")
            .await
            .into_iter()
            .chain(execution_rows(&db).await)
        {
            assert_eq!(row.state, "confirmed");
        }
        assert!(!ledger(&db).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_range_processed_raises_the_frontier_for_realtime_only() {
        let (_guard, db) = setup("op_progress_frontier").await;
        let ctx = run_context(&db, new_buffer(&db, Duration::from_secs(60)));
        let frontier = || ctx.progress[&SOURCE].sweep_frontier.load(Ordering::SeqCst);

        ctx.range_processed(SOURCE, ScanDirection::Realtime, 10, 20)
            .await;
        assert_eq!(frontier(), 20);
        ctx.range_processed(SOURCE, ScanDirection::Realtime, 5, 8)
            .await;
        assert_eq!(frontier(), 20);
        ctx.range_processed(SOURCE, ScanDirection::Catchup, 100, 200)
            .await;
        assert_eq!(frontier(), 20);
    }

    // --- Late lifecycle events (slice 7b, ADR-023) ---

    use super::super::test_fixtures::{expiry_dest_logs, expiry_source_calls};

    /// The `sendETH` transaction of the expiry fixture: the same message 0,
    /// in another block (498953).
    pub(in super::super) fn late_send() -> Vec<Log> {
        expiry_source_calls().remove(0)
    }

    /// The `expireMessage` transaction: one `MessageExpired`.
    pub(in super::super) fn late_expire() -> Vec<Log> {
        expiry_source_calls().remove(1)
    }

    /// The `refundETH` transaction: one `RefundETH`.
    pub(in super::super) fn late_refund() -> Vec<Log> {
        expiry_source_calls().remove(2)
    }

    pub(in super::super) fn message_0_key() -> crate::message_buffer::Key {
        key_from_message_hash(&MESSAGE_0_ID_HASH, BRIDGE_ID).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_run_context_shares_the_indexers_queue() {
        let (_guard, db) = setup("op_run_context_shares_queue").await;
        let stats = Arc::new(StatsService::new(
            Arc::new(db.clone()),
            None,
            Default::default(),
            IndexedChains::from_pairs([(BRIDGE_ID, SOURCE), (BRIDGE_ID, DESTINATION)]),
        ));
        let provider = HeadMockService::new(0, vec![]).provider();
        let chains = vec![
            OpInteropChainConfig {
                chain_id: SOURCE,
                provider: provider.clone(),
                start_block: 0,
                contracts: contracts(0),
            },
            OpInteropChainConfig {
                chain_id: DESTINATION,
                provider,
                start_block: 0,
                contracts: contracts(0),
            },
        ];
        let indexer = OpInteropIndexer::new(
            stats,
            BRIDGE_ID,
            chains,
            &OpInteropIndexerSettings::default(),
            &buffer_settings(Duration::from_secs(60)),
        )
        .unwrap();

        assert!(Arc::ptr_eq(&indexer.expiry, &indexer.run_context().expiry));
        assert!(Arc::ptr_eq(&indexer.expiry, &indexer.run_context().expiry));
        assert!(Arc::ptr_eq(
            &indexer.progress,
            &indexer.run_context().progress
        ));
    }

    fn entry_is_buffered(buffer: &MessageBuffer<Message>) -> bool {
        buffer.contains_hot(&message_0_key())
    }

    /// The fixture's expiry block: its number and timestamp.
    const LATE_BLOCK: u64 = 498_953;

    /// The `extra.op_interop` parts both late events leave on the row.
    fn assert_late_facts(row: &crosschain_messages::Model, refund: bool) {
        let extra = op_interop(row);
        assert_eq!(extra["message_expired"]["block_number"], LATE_BLOCK);
        assert_eq!(extra["message_expired"]["log_index"], 3);
        assert_eq!(
            extra["message_expired"]["tx_hash"],
            "0xda4cece285eac56c192d25f332bebe9778d3ebdf3426149fb964fcddd1a7f927"
        );
        assert!(extra["message_expired"]["undelivered_at"].is_string());
        assert!(extra["message_expired"]["timestamp"].is_string());
        if refund {
            assert_eq!(extra["refund"]["block_number"], LATE_BLOCK);
            assert_eq!(extra["refund"]["log_index"], 5);
            assert_eq!(
                extra["refund"]["recipient"],
                "0x1111111111111111111111111111111111111111"
            );
            assert!(extra["refund"]["amount"].is_string());
        } else {
            assert!(extra.get("refund").is_none());
        }
        // The legs written before are still there.
        assert!(extra["source"].is_object());
        assert!(extra["nonce"].is_string());
    }

    /// The ledger rows of the message, linked by `(message_id, message_hash)`.
    async fn linked_kinds(db: &InterchainDatabase) -> Vec<String> {
        let mut kinds: Vec<String> = op_interop_events::Entity::find()
            .filter(op_interop_events::Column::MessageId.eq(message_0_id()))
            .filter(op_interop_events::Column::MessageHash.eq(MESSAGE_0_ID_HASH.to_vec()))
            .all(db.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.event_kind)
            .collect();
        kinds.sort();
        kinds
    }

    async fn assert_replay_changes_nothing(
        db: &InterchainDatabase,
        ctx: &RunContext,
        buffer: &MessageBuffer<Message>,
        batches: Vec<(i64, Vec<Log>)>,
    ) {
        let ledger_before = ledger_snapshot(db).await;
        let messages_before = message_snapshot(db).await;
        let stats_before = stats_snapshot(db).await;
        for (chain_id, logs) in batches {
            feed(ctx, chain_id, logs).await;
        }
        buffer.run().await.unwrap();
        assert_eq!(ledger_snapshot(db).await, ledger_before);
        assert_eq!(message_snapshot(db).await, messages_before);
        assert_eq!(stats_snapshot(db).await, stats_before);
        assert_status_matches_fold(db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_message_expired_without_clock_expires_the_message() {
        let (_guard, db) = setup("op_late_expired_no_clock").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, late_send()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Initiated
        );
        assert!(entry_is_buffered(&buffer));

        feed(&ctx, SOURCE, late_expire()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_eq!(row.stats_processed, 0);
        assert!(!entry_is_buffered(&buffer), "final, evicted from hot");
        assert_eq!(pending_count(&db).await, 0, "and from the cold tier");
        assert_late_facts(&row, false);
        assert_eq!(
            linked_kinds(&db).await,
            vec!["message_expired", "sent_message"]
        );
        let expired = ledger_rows_of(&db, "message_expired").await;
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].state, "confirmed");
        assert_eq!(expired[0].chain_id, SOURCE);
        assert_eq!(expired[0].src_chain_id, None, "no identifier columns");
        assert!(expired[0].event_data["undelivered_at"].is_string());
        assert_status_matches_fold(&db).await;
        assert_eq!(messages(&db).await.len(), 1);

        assert_replay_changes_nothing(
            &db,
            &ctx,
            &buffer,
            vec![(SOURCE, late_send()), (SOURCE, late_expire())],
        )
        .await;
        assert!(!entry_is_buffered(&buffer));
        assert_eq!(pending_count(&db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_backward_catch_up_order_refund_expire_send() {
        let (_guard, db) = setup("op_late_backward_order").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, late_refund()).await;
        buffer.run().await.unwrap();
        feed(&ctx, SOURCE, late_expire()).await;
        buffer.run().await.unwrap();
        assert!(
            messages(&db).await.is_empty(),
            "no canonical row before the send"
        );
        assert!(entry_is_buffered(&buffer), "the late entry waits");

        feed(&ctx, SOURCE, late_send()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_late_facts(&row, true);
        assert!(!entry_is_buffered(&buffer));
        assert_eq!(pending_count(&db).await, 0);
        assert_eq!(
            linked_kinds(&db).await,
            vec!["message_expired", "refund_eth", "sent_message"]
        );
        assert_status_matches_fold(&db).await;

        assert_replay_changes_nothing(
            &db,
            &ctx,
            &buffer,
            vec![
                (SOURCE, late_refund()),
                (SOURCE, late_expire()),
                (SOURCE, late_send()),
            ],
        )
        .await;
        assert!(!entry_is_buffered(&buffer));
        assert_eq!(pending_count(&db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_refund_without_a_source_never_makes_a_row() {
        let (_guard, db) = setup("op_late_refund_no_source").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, late_refund()).await;
        buffer.run().await.unwrap();
        feed(&ctx, SOURCE, late_refund()).await;
        buffer.run().await.unwrap();

        assert!(messages(&db).await.is_empty());
        assert!(entry_is_buffered(&buffer), "the entry stays in the buffer");
        assert_eq!(linked_kinds(&db).await, vec!["refund_eth"]);
        let refund = ledger_rows_of(&db, "refund_eth").await;
        assert_eq!(refund.len(), 1, "the replay upserts the same row");
        assert_eq!(
            refund[0].event_data["from"],
            "0x1111111111111111111111111111111111111111"
        );
        assert!(refund[0].event_data["amount"].is_string());
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_export_before_a_relay_is_ledger_only() {
        let (_guard, db) = setup("op_late_export_then_relay").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let before = message_snapshot(&db).await;

        feed(&ctx, DESTINATION, expiry_dest_logs()).await;
        buffer.run().await.unwrap();

        let exported = ledger_rows_of(&db, "undelivered_message_exported").await;
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].chain_id, DESTINATION);
        assert_eq!(exported[0].state, "confirmed");
        assert_eq!(exported[0].message_id, Some(message_0_id()));
        assert_eq!(exported[0].message_hash, Some(MESSAGE_0_ID_HASH.to_vec()));
        assert_eq!(exported[0].event_data["source"], SOURCE.to_string());
        assert!(exported[0].event_data["source_messenger"].is_string());
        assert!(exported[0].event_data["undelivered_at"].is_string());
        assert_eq!(message_snapshot(&db).await, before, "the row is untouched");
        assert_eq!(pending_count(&db).await, 0, "no entry was created");
        assert!(entry_is_buffered(&buffer));

        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_eq!(
            ledger_rows_of(&db, "undelivered_message_exported")
                .await
                .len(),
            1
        );
        assert!(!entry_is_buffered(&buffer));
        assert_status_matches_fold(&db).await;
        assert_replay_changes_nothing(
            &db,
            &ctx,
            &buffer,
            vec![
                (SOURCE, send_batch()),
                (DESTINATION, expiry_dest_logs()),
                (DESTINATION, relay_logs()),
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_overlay_facts_write_only_provisional_ledger_rows() {
        let (_guard, db) = setup("op_late_overlay_confirmed").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        feed(&ctx, SOURCE, late_send()).await;
        buffer.run().await.unwrap();

        feed_overlay(&ctx, SOURCE, late_expire()).await;
        feed_overlay(&ctx, SOURCE, late_refund()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated, "status unchanged");
        assert!(entry_is_buffered(&buffer), "the entry is not final");
        assert!(op_interop(&row).get("message_expired").is_none());
        assert!(op_interop(&row).get("refund").is_none());
        let expired = ledger_rows_of(&db, "message_expired").await;
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].state, "provisional");
        assert_eq!(
            ledger_rows_of(&db, "refund_eth").await[0].state,
            "provisional"
        );
        assert_status_matches_fold(&db).await;

        // The same logs read confirmed.
        feed(&ctx, SOURCE, late_expire()).await;
        feed(&ctx, SOURCE, late_refund()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_late_facts(&row, true);
        assert_eq!(
            ledger_rows_of(&db, "message_expired").await[0].state,
            "confirmed"
        );
        assert_eq!(
            ledger_rows_of(&db, "refund_eth").await[0].state,
            "confirmed"
        );
        assert_status_matches_fold(&db).await;
        assert_replay_changes_nothing(
            &db,
            &ctx,
            &buffer,
            vec![
                (SOURCE, late_send()),
                (SOURCE, late_expire()),
                (SOURCE, late_refund()),
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_overlay_fact_in_a_replaced_block_is_retracted_by_the_sweep() {
        let (_guard, db) = setup("op_late_overlay_replaced").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        feed(&ctx, SOURCE, late_send()).await;
        buffer.run().await.unwrap();

        // The overlay read the log in a block the canonical chain replaced.
        feed_overlay(&ctx, SOURCE, in_block(late_expire(), 0xAB, None, None)).await;
        buffer.run().await.unwrap();
        let expired = ledger_rows_of(&db, "message_expired").await;
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].state, "provisional");

        let outcome = sweep_at(&ctx, SOURCE, LATE_BLOCK).await;
        buffer.run().await.unwrap();

        assert_eq!(outcome.retracted, 1);
        assert_eq!(outcome.entries, 0, "no buffer entry is touched");
        assert_eq!(
            ledger_rows_of(&db, "message_expired").await[0].state,
            "retracted"
        );
        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Initiated);
        assert!(op_interop(&row).get("message_expired").is_none());
        assert_status_matches_fold(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_late_expired_message_and_its_transfer_are_never_counted() {
        let (_guard, db) = setup("op_late_stats").await;
        seed_native_tokens_into(&db, BRIDGE_ID, &[SOURCE, DESTINATION]).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, late_send()).await;
        feed(&ctx, SOURCE, late_expire()).await;
        feed(&ctx, SOURCE, late_refund()).await;
        buffer.run().await.unwrap();
        db.backfill_stats_until_idle(&IndexedChains::from_pairs([
            (BRIDGE_ID, SOURCE),
            (BRIDGE_ID, DESTINATION),
        ]))
        .await
        .unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_eq!(row.stats_processed, 0);
        assert_eq!(transfers(&db).await.len(), 1, "the transfer row exists");
        assert_eq!(transfers(&db).await[0].stats_processed, 0);
        assert!(
            stats_messages::Entity::find()
                .all(db.db.as_ref())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            stats_asset_edges::Entity::find()
                .all(db.db.as_ref())
                .await
                .unwrap()
                .is_empty()
        );
        assert_status_matches_fold(&db).await;
    }

    /// One chain's catch-up over `block` alone, with the OP completion hook,
    /// polled until the completion is written. Realtime has no safe head and
    /// waits. `maintenance_before_hook` runs one maintenance cycle between the
    /// batch and the hook, as the background task usually would; without it the
    /// hook is the first to see the batch.
    async fn catch_up_one_block(
        db: &InterchainDatabase,
        ctx: &RunContext,
        chain_id: i64,
        block: u64,
        logs: Vec<Log>,
        maintenance_before_hook: bool,
    ) {
        use futures::StreamExt;

        use crate::log_stream::{
            HeadBlockTag, LogStream,
            test_support::{ScriptedLogs, TaggedHead},
        };

        db.seed_catchup_floor(BRIDGE_ID, chain_id, block, block, block + 1)
            .await
            .unwrap();
        let mock = HeadMockService::new(block + 1, vec![TaggedHead::Null])
            .with_logs(vec![ScriptedLogs::Logs(logs)]);
        let mut stream = LogStream::builder(mock.provider())
            .filter(ctx.registry.filter_for_chain(chain_id).unwrap())
            .poll_interval(Duration::from_secs(3600))
            .batch_size(100)
            .genesis_block(block)
            .realtime_cursor(block + 1)
            .catchup_cursor(block)
            .bridge_id(BRIDGE_ID)
            .chain_id(chain_id)
            .head_tag(HeadBlockTag::Safe)
            .db(Arc::new(db.clone()))
            .before_catchup_complete(persist_hot_before_catchup_complete(&ctx.buffer))
            .catchup()
            .realtime()
            .build()
            .unwrap();
        let batch = stream.next().await.unwrap();
        assert_eq!(batch.direction, ScanDirection::Catchup);
        feed(ctx, chain_id, batch.logs).await;
        if maintenance_before_hook {
            ctx.buffer.run().await.unwrap();
        }
        // Past the last catch-up yield: the hook and the completion write run.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), stream.next())
                .await
                .is_err()
        );
        let checkpoint = db
            .get_checkpoint(BRIDGE_ID as u64, chain_id as u64)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            checkpoint.catchup_max_cursor,
            block as i64 - 1,
            "catch-up is complete"
        );
    }

    /// A restart right after the source chain's catch-up completed. A
    /// confirmed `initiated` entry is not written through, and the completion
    /// write took the cursor below its block, so only memory held it; the
    /// completion hook wrote it to `pending_messages`. The relay read after the
    /// restart completes the message.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_catchup_completion_keeps_a_hot_source_across_a_restart() {
        let (_guard, db) = setup("op_catchup_completion_hot_source").await;
        let buffer = new_buffer(&db, Duration::from_secs(3600));
        let ctx = run_context(&db, buffer.clone());
        catch_up_one_block(&db, &ctx, SOURCE, SOURCE_BLOCK, send_batch(), true).await;
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Initiated
        );
        assert_eq!(pending_count(&db).await, 1, "the hook persisted the source");
        drop(ctx);
        drop(buffer);

        let buffer = new_buffer(&db, Duration::from_secs(3600));
        let ctx = run_context(&db, buffer.clone());
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_eq!(pending_count(&db).await, 0);
    }

    /// The same on the destination: a relay read before its source is a
    /// not-ready entry, in memory only until `hot_ttl`. Lost, the message
    /// would stay `initiated` and the clock job would expire a delivered
    /// message.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_catchup_completion_keeps_a_hot_relay_across_a_restart() {
        let (_guard, db) = setup("op_catchup_completion_hot_relay").await;
        let buffer = new_buffer(&db, Duration::from_secs(3600));
        let ctx = run_context(&db, buffer.clone());
        let relay_block = relay_logs()[0].block_number.unwrap();
        catch_up_one_block(&db, &ctx, DESTINATION, relay_block, relay_logs(), true).await;
        assert!(message_0(&db).await.is_none(), "no source, no row");
        assert_eq!(pending_count(&db).await, 1, "the hook persisted the relay");
        drop(ctx);
        drop(buffer);

        let buffer = new_buffer(&db, Duration::from_secs(3600));
        let ctx = run_context(&db, buffer.clone());
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_eq!(pending_count(&db).await, 0);
    }

    /// The source chain's last catch-up batch completes a message whose relay
    /// was read earlier, and no maintenance runs before the completion hook.
    /// The process then stops: no later event comes for the key and startup
    /// does not load `pending_messages`, so the message must already be
    /// published when the completion write lands.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_catchup_completion_publishes_a_message_its_last_batch_made_ready() {
        let (_guard, db) = setup("op_catchup_completion_ready_message").await;
        let buffer = new_buffer(&db, Duration::from_secs(3600));
        let ctx = run_context(&db, buffer.clone());
        feed(&ctx, DESTINATION, relay_logs()).await;
        catch_up_one_block(&db, &ctx, SOURCE, SOURCE_BLOCK, send_batch(), false).await;
        drop(ctx);
        drop(buffer);

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_eq!(pending_count(&db).await, 0);
    }

    /// An entry with a retracted source candidate stays unsettled for good.
    /// Its `RefundETH` enters it while maintenance commits the `expired`
    /// snapshot, so the version check keeps the newer entry; the next flush
    /// goes through the overwrite, which refuses the now-terminal row whole.
    /// The merge that follows it must still put the refund into `extra`.
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_a_refund_kept_by_the_version_check_reaches_an_expired_row() {
        let (_guard, db) = setup("op_refund_during_terminal_flush").await;
        let buffer = new_buffer(&db, Duration::from_secs(3600));
        let ctx = run_context(&db, buffer.clone());
        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        sweep_at(&ctx, SOURCE, SOURCE_BLOCK).await;
        feed(&ctx, SOURCE, late_send()).await;
        feed(&ctx, SOURCE, late_expire()).await;

        // The refund's ledger rows are written; its buffer action waits until
        // maintenance has planned and written the terminal snapshot.
        let refund_logs = late_refund();
        let refs = refund_logs.iter().collect::<Vec<_>>();
        let plan =
            events::plan_transaction(&ctx.registry, &ctx.configured_chains, SOURCE as u64, &refs)
                .unwrap();
        let tx_hash = refund_logs[0].transaction_hash.unwrap();
        let blocks = vec![refund_logs[0].block_number.unwrap()];
        write_ledger_rows(
            &ctx,
            &[(tx_hash, blocks, plan.clone())],
            ReadMode::Confirmed,
        )
        .await
        .unwrap();
        let lock = lock_ledger(&db).await;
        let flushing = tokio::spawn({
            let buffer = buffer.clone();
            async move { buffer.run().await.unwrap() }
        });
        wait_for_ledger_lock_waiters(&db, 1).await;
        let event_ctx = EventContext {
            bridge_id: BRIDGE_ID,
            chain_id: SOURCE as u64,
            registry: &ctx.registry,
            configured_chains: &ctx.configured_chains,
            buffer: &buffer,
            expiry: &ctx.expiry,
            mode: ReadMode::Confirmed,
            final_frontier: u64::MAX,
        };
        events::apply_actions(
            &event_ctx,
            plan.actions,
            tx_hash,
            refund_logs[0].block_number,
        )
        .await
        .unwrap();
        lock.commit().await.unwrap();
        flushing.await.unwrap();
        assert!(
            entry_is_buffered(&buffer),
            "the version check keeps the entry with the refund"
        );

        buffer.run().await.unwrap();
        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert!(
            op_interop(&row).get("refund").is_some(),
            "the refund reaches the expired row"
        );
        assert!(!entry_is_buffered(&buffer), "evicted once written");
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_run_seeds_the_finality_cursor() {
        let (_guard, db) = setup("op_run_seeds_finality_cursor").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let mut ctx = run_context(&db, buffer);
        let head = SOURCE_BLOCK;
        for chain in &mut ctx.chains {
            chain.start_block = head;
            let mock = HeadMockService::new(head, vec![TaggedHead::Block(head)]);
            mock.set_blocks(head..=head, vec![]);
            chain.provider = mock.provider();
        }
        let stop = ctx.stop.clone();

        let run = tokio::spawn(OpInteropIndexer::run(ctx.clone()));
        tokio::time::timeout(Duration::from_secs(10), async {
            for chain_id in [SOURCE, DESTINATION] {
                while db
                    .get_checkpoint(BRIDGE_ID as u64, chain_id as u64)
                    .await
                    .unwrap()
                    .is_none_or(|checkpoint| checkpoint.finality_cursor == 0)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await
        .expect("the finality cursor is seeded");
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("run returns at the stop")
            .unwrap()
            .unwrap();

        for chain_id in [SOURCE, DESTINATION] {
            let checkpoint = db
                .get_checkpoint(BRIDGE_ID as u64, chain_id as u64)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(checkpoint.validated_finality_cursor(), head + 1);
            assert_eq!(ctx.progress[&chain_id].final_frontier(), head);
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_run_starts_the_finality_readers() {
        let (_guard, db) = setup("op_run_starts_finality").await;
        let mut ctx = run_context(&db, new_buffer(&db, Duration::from_secs(60)));
        let head = SOURCE_BLOCK;
        for chain in &mut ctx.chains {
            chain.start_block = head - 5;
            let mock = HeadMockService::new(head, vec![TaggedHead::Block(head)]);
            mock.set_blocks(head - 10..=head, vec![]);
            chain.provider = mock.provider();
            db.seed_catchup_floor(BRIDGE_ID, chain.chain_id, head - 5, head - 6, head - 5)
                .await
                .unwrap();
            db.raise_finality_cursor(BRIDGE_ID, chain.chain_id, head - 5)
                .await
                .unwrap();
        }
        let stop = ctx.stop.clone();
        let run = tokio::spawn(OpInteropIndexer::run(ctx));
        // The first tick can come before realtime raised the sweep frontier;
        // the next one is 12 s later.
        tokio::time::timeout(Duration::from_secs(30), async {
            for chain_id in [SOURCE, DESTINATION] {
                while db
                    .get_checkpoint(BRIDGE_ID as u64, chain_id as u64)
                    .await
                    .unwrap()
                    .unwrap()
                    .validated_finality_cursor()
                    != head + 1
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        })
        .await
        .expect("the readers move the cursors");
        stop.cancel();
        run.await.unwrap().unwrap();
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_stop_lets_a_batch_waiting_on_the_ledger_finish() {
        let (_guard, db) = setup("op_stop_during_a_batch").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let mut ctx = run_context(&db, buffer.clone());
        // One realtime range `[head, head]` per chain, and nothing to catch up
        // or for the overlay to read above the head.
        let head = SOURCE_BLOCK;
        for (chain, logs) in ctx.chains.iter_mut().zip([send_batch(), vec![]]) {
            chain.start_block = head;
            let mock = HeadMockService::new(head, vec![TaggedHead::Block(head)])
                .with_logs(vec![ScriptedLogs::Logs(logs.clone())]);
            mock.set_blocks(head..=head, logs);
            chain.provider = mock.provider();
        }
        let stop = ctx.stop.clone();

        let lock = lock_ledger(&db).await;
        let run = tokio::spawn(OpInteropIndexer::run(ctx.clone()));
        // The sweep waits for the same lock; wait for the batch's own insert.
        let batch_insert_waits = sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
             AND query ILIKE 'INSERT INTO \"op_interop_events\"%'",
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while db
                .db
                .query_one(batch_insert_waits.clone())
                .await
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the batch reaches the ledger lock");

        stop.cancel();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!run.is_finished(), "the batch in progress is not cut");
        lock.rollback().await.unwrap();

        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("run returns after the batch")
            .unwrap()
            .unwrap();
        assert!(!ledger_rows_of(&db, "sent_message").await.is_empty());
        assert!(
            buffer.contains_hot(&key_from_message_hash(&MESSAGE_0_ID_HASH, BRIDGE_ID).unwrap()),
            "the batch's actions were applied"
        );
    }
}
