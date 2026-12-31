// SPDX-License-Identifier: LicenseRef-Blockscout

use alloy::{
    eips::BlockNumHash,
    network::Ethereum,
    primitives::{B256, U64},
    providers::{DynProvider, Provider},
    rpc::{
        client::BatchRequest,
        types::{Filter, Log},
    },
};
use alloy_json_rpc::{RpcRecv, RpcSend};
use anyhow::{Context, Error, Result, ensure};
use bon::Builder;
use futures::{StreamExt, stream};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    InterchainDatabase,
    indexer::{
        failure_ledger::interval::narrowed_width,
        metrics::{LOG_STREAM_HEAD_BLOCK, LOG_STREAM_HEAD_UNAVAILABLE_TOTAL},
    },
    log_stream::log_stream_builder::{IsSet, IsUnset, SetEnableCatchup, SetEnableRealtime, State},
    secret::sanitize_transport_error,
};

/// Which block the realtime stream treats as its head.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeadBlockTag {
    #[default]
    Latest,
    Safe,
    Finalized,
}

impl HeadBlockTag {
    /// The JSON-RPC block tag, also used as the `tag` metric label.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Safe => "safe",
            Self::Finalized => "finalized",
        }
    }
}

/// The two fields of a block this module needs. Deliberately not alloy's full
/// block type: resolving a tagged head must not depend on the header shape of
/// whatever fork the chain is on. Unknown fields are ignored.
#[derive(Debug, Deserialize)]
struct HeadBlock {
    number: U64,
    hash: B256,
}

/// The two fields of a block `block_timestamp` reads, decoded as minimally as
/// [`HeadBlock`] and for the same reason: a Lagoon block carries a transaction
/// type (`0x7D`) alloy's `Ethereum` types do not decode.
#[derive(Debug, Deserialize)]
struct TimestampedBlock {
    number: U64,
    timestamp: U64,
}

/// The timestamp (Unix seconds) of block `number`, or `None` when the node has
/// no such block (a JSON `null` result).
pub(crate) async fn block_timestamp(
    provider: &DynProvider<Ethereum>,
    number: u64,
) -> anyhow::Result<Option<u64>> {
    let block: Option<TimestampedBlock> = provider
        .raw_request(
            "eth_getBlockByNumber".into(),
            (format!("{number:#x}"), false),
        )
        .await
        .with_context(|| format!("failed to fetch block {number}"))?;
    block
        .map(|block| {
            anyhow::ensure!(
                block.number.to::<u64>() == number,
                "node answered block {} for a request of block {number}",
                block.number
            );
            Ok(block.timestamp.to::<u64>())
        })
        .transpose()
}

/// The node that answered does not have the expected block: it is behind, or on
/// another fork. Normal right after a reorg.
#[derive(Debug, thiserror::Error)]
#[error("the node that answered does not have block {} ({})", .0.number, .0.hash)]
struct BlockNotOnNode(BlockNumHash);

/// The answer to `method` from a node whose chain holds the block `head`; a
/// [`BlockNotOnNode`] error from any other node (ADR-026).
async fn answer_on_chain<Params: RpcSend, Answer: RpcRecv>(
    provider: &DynProvider<Ethereum>,
    method: &'static str,
    params: Params,
    head: BlockNumHash,
) -> Result<Answer> {
    let number = format!("{:#x}", head.number);
    let (block, answer) = answer_with_block(provider, &number, method, params).await?;
    ensure!(
        block.is_some_and(|block| block.hash == head.hash),
        BlockNotOnNode(head)
    );
    answer
}

/// The hash of block `number` on the chain of `head`. An error when the node has
/// no such block.
pub(crate) async fn block_hash(
    provider: &DynProvider<Ethereum>,
    number: u64,
    head: BlockNumHash,
) -> Result<B256> {
    let params = (format!("{number:#x}"), false);
    let block: Option<HeadBlock> = answer_on_chain(provider, "eth_getBlockByNumber", params, head)
        .await
        .with_context(|| format!("failed to fetch block {number}"))?;
    hash_of_block(block, number)
}

/// [`fetch_logs`] over a range of the chain of `head`.
pub(crate) async fn fetch_logs_on_chain(
    provider: &DynProvider<Ethereum>,
    filter: &Filter,
    from_block: u64,
    to_block: u64,
    head: BlockNumHash,
) -> Result<Vec<Log>> {
    let filter = filter.clone().from_block(from_block).to_block(to_block);
    answer_on_chain(provider, "eth_getLogs", (filter,), head).await
}

fn hash_of_block(block: Option<HeadBlock>, number: u64) -> Result<B256> {
    let block = block.with_context(|| format!("the node has no block {number}"))?;
    ensure!(
        block.number.to::<u64>() == number,
        "node answered block {} for a request of block {number}",
        block.number
    );
    Ok(block.hash)
}

/// The block `block` (a tag or a number) and the answer to `method`, both from
/// one node: they go in one JSON-RPC batch, and one node answers a batch.
async fn answer_with_block<Params: RpcSend, Answer: RpcRecv>(
    provider: &DynProvider<Ethereum>,
    block: &str,
    method: &'static str,
    params: Params,
) -> Result<(Option<HeadBlock>, Result<Answer>)> {
    let mut batch = BatchRequest::new(provider.client());
    // The block first: what the node answers after it is as new. JSON-RPC
    // does not promise that order, but op-geth and reth run the entries of a
    // batch one after another (ADR-025).
    let block = batch.add_call("eth_getBlockByNumber", &(block, false))?;
    let answer = batch.add_call(method, &params)?;
    batch.send().await?;
    Ok((block.await?, answer.await.map_err(Into::into)))
}

/// The answer to `method` from a node that has itself finalized block `up_to`;
/// an error from any other node.
///
/// A pool, or a balancer behind one URL, picks a node for every request. The
/// node that answers can be behind the one that named the `finalized` head, and
/// still be on a fork that head has left. So the question and the node's own
/// `finalized` head go in one JSON-RPC batch, which one node answers.
async fn final_answer<Params: RpcSend, Answer: RpcRecv>(
    provider: &DynProvider<Ethereum>,
    method: &'static str,
    params: Params,
    up_to: u64,
) -> Result<Answer> {
    let (head, answer) =
        answer_with_block(provider, HeadBlockTag::Finalized.as_str(), method, params).await?;
    let head = head
        .context("the node has no finalized block yet")?
        .number
        .to::<u64>();
    ensure!(
        head >= up_to,
        "the node that answered has finalized block {head} only, not {up_to}"
    );
    answer
}

/// The hash of block `number` on the final chain.
pub(crate) async fn final_block_hash(
    provider: &DynProvider<Ethereum>,
    number: u64,
) -> Result<B256> {
    let params = (format!("{number:#x}"), false);
    let block: Option<HeadBlock> = final_answer(provider, "eth_getBlockByNumber", params, number)
        .await
        .with_context(|| format!("failed to fetch final block {number}"))?;
    hash_of_block(block, number)
}

/// [`fetch_logs`] over a range of the final chain.
pub(crate) async fn fetch_final_logs(
    provider: &DynProvider<Ethereum>,
    filter: &Filter,
    from_block: u64,
    to_block: u64,
) -> Result<Vec<Log>> {
    let filter = filter.clone().from_block(from_block).to_block(to_block);
    final_answer(provider, "eth_getLogs", (filter,), to_block).await
}

/// Resolves the head block number for `tag`.
///
/// - `Latest` is `eth_blockNumber`, the call every stream made before tags
///   existed.
/// - `Safe` / `Finalized` is `eth_getBlockByNumber(<tag>, false)`. A node that
///   has no such block yet answers `null`, which is `Ok(None)`.
///
/// There is no fallback from a tagged head to `latest`: the caller waits.
pub(crate) async fn resolve_head_block(
    provider: &DynProvider<Ethereum>,
    tag: HeadBlockTag,
) -> anyhow::Result<Option<u64>> {
    if tag == HeadBlockTag::Latest {
        return Ok(Some(provider.get_block_number().await?));
    }

    let block: Option<HeadBlock> = provider
        .raw_request("eth_getBlockByNumber".into(), (tag.as_str(), false))
        .await
        .with_context(|| format!("failed to fetch the {} block", tag.as_str()))?;

    Ok(block.map(|block| {
        let number = block.number.to::<u64>();
        tracing::trace!(
            head_tag = tag.as_str(),
            number,
            hash = %block.hash,
            "resolved tagged head block"
        );
        number
    }))
}

/// Run before the catch-up stream persists its completion; see
/// `LogStream::before_catchup_complete`.
pub type CatchupCompleteHook =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Builder)]
#[builder(finish_fn(name = build_config))]
pub struct LogStream {
    #[builder(start_fn)]
    provider: DynProvider<Ethereum>,
    #[builder(default = Filter::default())]
    filter: Filter,
    #[builder(default = 0)]
    genesis_block: u64,
    #[builder(default = 0)]
    realtime_cursor: u64,
    #[builder(default = 0)]
    catchup_cursor: u64,
    #[builder(default = Duration::from_secs(10))]
    poll_interval: Duration,
    /// The widest `eth_getLogs` window of the catch-up and realtime streams.
    /// A failed request narrows the next one (`narrowed_width`, down to one
    /// block), because a node can refuse a window as too dense for its result
    /// or response cap; each success doubles it back up to this width.
    #[builder(default = 100)]
    batch_size: u64,
    bridge_id: Option<i32>,
    chain_id: Option<i64>,
    /// The block the realtime stream reads up to. `Latest` (the default) keeps
    /// the `eth_blockNumber` head; a confirmed tag bounds every realtime range
    /// by that tag's block and never falls back to `latest`.
    #[builder(default)]
    head_tag: HeadBlockTag,
    /// Yield a realtime range that returned no logs as an empty `LogBatch`,
    /// so a consumer learns that the range is done (the OP sweep frontier,
    /// ADR-022). Off by default: every other stream yields non-empty batches
    /// only, as before.
    #[builder(default)]
    yield_empty_realtime: bool,
    /// Database handle used to persist the `catchup_max_cursor` checkpoint
    /// when the catchup stream finishes scanning down to `genesis_block`.
    /// Required for catchup completion to survive restarts.
    db: Option<Arc<InterchainDatabase>>,
    /// Run before the completion write, and retried every `poll_interval`
    /// until it succeeds. The write lowers `catchup_max_cursor` below every
    /// block of the finished catch-up, past the buffer entries that still hold
    /// it there, so a restart re-reads none of them: a consumer whose entries
    /// can live only in memory makes them durable here. `None` (the default)
    /// writes the completion at once, as before.
    before_catchup_complete: Option<CatchupCompleteHook>,
    /// Ends both streams at their next safe point: RPC calls and sleeps are
    /// dropped, a database write that started runs to its end. A consumer may
    /// discard a batch it receives after cancelling: the stream ends as soon
    /// as it resumes and completes nothing. The default is never cancelled.
    #[builder(default)]
    stop: CancellationToken,
    #[builder(setters(vis = ""))]
    enable_catchup: bool,
    #[builder(setters(vis = ""))]
    enable_realtime: bool,
}

/// How a batch reached the consumer. Metrics/logging only — no behavioural
/// branch depends on this today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanDirection {
    Catchup,
    Realtime,
    Retry,
}

/// A batch of logs together with the block range that produced it, so a
/// consumer can attribute a downstream processing failure to a specific
/// range instead of only to the logs it happened to contain.
#[derive(Clone, Debug)]
pub struct LogBatch {
    pub from_block: u64,
    pub to_block: u64,
    pub direction: ScanDirection,
    pub logs: Vec<Log>,
}

impl<S: State> LogStreamBuilder<S> {
    /// Enable realtime mode, which will continuously poll for new logs starting
    /// from `realtime_cursor` until the stream is dropped.
    pub fn realtime(self) -> LogStreamBuilder<SetEnableRealtime<S>>
    where
        S::EnableRealtime: IsUnset,
    {
        self.enable_realtime(true)
    }

    /// Enable catchup mode, which will fetch historical logs starting from
    /// `catchup_cursor` down to `genesis_block`.
    pub fn catchup(self) -> LogStreamBuilder<SetEnableCatchup<S>>
    where
        S::EnableCatchup: IsUnset,
    {
        self.enable_catchup(true)
    }

    /// Finish the builder and immediately produce the merged log stream.
    pub fn build(self) -> anyhow::Result<stream::BoxStream<'static, LogBatch>>
    where
        S::EnableCatchup: IsSet,
        S::EnableRealtime: IsSet,
    {
        self.build_config().into_stream()
    }
}

impl LogStream {
    fn build_catchup_stream(&self) -> stream::BoxStream<'static, LogBatch> {
        let provider = self.provider.clone();
        let filter = self.filter.clone();
        let poll_interval = self.poll_interval;
        let batch_size = self.batch_size.max(1);
        let genesis_block = self.genesis_block;
        let backward_cursor = self.catchup_cursor;
        let realtime_cursor = self.realtime_cursor;
        let bridge_id = self.bridge_id;
        let chain_id = self.chain_id;
        let db = self.db.clone();
        let before_catchup_complete = self.before_catchup_complete.clone();
        let stop = self.stop.clone();

        tracing::info!(
            bridge_id,
            chain_id,
            genesis_block,
            backward_cursor,
            "Starting catchup stream"
        );

        async_stream::stream! {
            let mut to_block = backward_cursor;
            let mut observed_logs = false;
            let mut window = batch_size;
            while to_block >= genesis_block {
                let from_block = to_block.saturating_sub(window - 1).max(genesis_block);
                tracing::info!(bridge_id, chain_id, from_block, to_block, size =? (to_block - from_block + 1), "scanning CATCHUP  logs");

                let fetch = fetch_logs(provider.clone(), &filter, from_block, to_block);
                let Some(fetched) = stop.run_until_cancelled(fetch).await else {
                    return;
                };
                match fetched {
                    Ok(logs) => {
                        tracing::debug!(
                            bridge_id,
                            chain_id,
                            count = logs.len(),
                            from_block,
                            to_block,
                            "fetched catchup logs"
                        );
                        if !logs.is_empty() {
                            observed_logs = true;
                            yield LogBatch {
                                from_block,
                                to_block,
                                direction: ScanDirection::Catchup,
                                logs,
                            };
                            // The consumer discards a batch it got after the
                            // stop, so nothing below may complete the catch-up.
                            if stop.is_cancelled() {
                                return;
                            }
                        }
                        if from_block == genesis_block {
                            break;
                        }
                        to_block = from_block.saturating_sub(1);
                        window = widened_width(window, batch_size);
                    }
                    Err(e) => {
                        window = narrowed_width(window);
                        tracing::error!(
                            err = %sanitize_transport_error(&e),
                            bridge_id,
                            chain_id,
                            from_block,
                            to_block,
                            next_window = window,
                            "failed to fetch catchup logs batch, retrying"
                        );
                        if stop.run_until_cancelled(tokio::time::sleep(poll_interval)).await.is_none() {
                            return;
                        }
                        continue;
                    }
                }

                if stop.run_until_cancelled(tokio::time::sleep(poll_interval)).await.is_none() {
                    return;
                }
            }

            if stop.is_cancelled() {
                return;
            }

            let realtime_cursor_on_insert = safe_catchup_completion_realtime_cursor(
                genesis_block,
                backward_cursor,
                realtime_cursor,
                observed_logs,
            );
            // In a task of its own: the consumer does not poll this stream
            // while it processes a batch of the realtime half. A transaction
            // or a connection held here meanwhile could be what that batch
            // waits for, and neither would ever go on.
            let completion = AbortOnDropHandle::new(tokio::spawn(complete_catchup(
                before_catchup_complete,
                db,
                bridge_id,
                chain_id,
                genesis_block,
                realtime_cursor_on_insert,
                poll_interval,
                stop,
            )));
            if let Err(err) = completion.await
                && err.is_panic()
            {
                std::panic::resume_unwind(err.into_panic());
            }
        }
        .map(|mut batch| {
            batch.logs.sort_by_key(|log| (log.block_number, log.log_index));
            batch.logs.reverse();
            batch
        })
        .boxed()
    }

    fn build_realtime_stream(&self) -> stream::BoxStream<'static, LogBatch> {
        let provider = self.provider.clone();
        let filter = self.filter.clone();
        let poll_interval = self.poll_interval;
        let batch_size = self.batch_size.max(1);
        let realtime_cursor = self.realtime_cursor;
        let bridge_id = self.bridge_id;
        let chain_id = self.chain_id;
        let head_tag = self.head_tag;
        let yield_empty_realtime = self.yield_empty_realtime;
        let stop = self.stop.clone();
        // Only a tagged head is exported: the metric surface of every stream
        // that reads to `latest` stays exactly what it was.
        let head_metric_labels = (head_tag != HeadBlockTag::Latest).then(|| {
            [
                bridge_id.map(|id| id.to_string()).unwrap_or_default(),
                chain_id.map(|id| id.to_string()).unwrap_or_default(),
                head_tag.as_str().to_string(),
            ]
        });

        tracing::info!(
            bridge_id,
            chain_id,
            realtime_cursor,
            head_tag = head_tag.as_str(),
            "Starting realtime stream"
        );

        async_stream::stream! {
            let mut from_block = realtime_cursor;
            let mut window = batch_size;
            loop {
                // `Err` and "no such block yet" both mean: wait one interval and
                // ask again. A tagged head never falls back to `latest`.
                let resolve = resolve_head_block(&provider, head_tag);
                let Some(resolved) = stop.run_until_cancelled(resolve).await else {
                    return;
                };
                let head = match resolved {
                    Ok(Some(head)) => {
                        if let Some([bridge, chain, tag]) = &head_metric_labels {
                            LOG_STREAM_HEAD_BLOCK
                                .with_label_values(&[bridge.as_str(), chain.as_str(), tag.as_str()])
                                .set(head as f64);
                        }
                        Some(head)
                    }
                    Ok(None) => {
                        tracing::debug!(
                            bridge_id,
                            chain_id,
                            head_tag = head_tag.as_str(),
                            "head block is not available yet"
                        );
                        None
                    }
                    Err(e) => {
                        tracing::error!(
                            err = %sanitize_transport_error(&e),
                            bridge_id,
                            chain_id,
                            head_tag = head_tag.as_str(),
                            "failed to resolve head block"
                        );
                        None
                    }
                };
                if head.is_none()
                    && let Some([bridge, chain, tag]) = &head_metric_labels
                {
                    LOG_STREAM_HEAD_UNAVAILABLE_TOTAL
                        .with_label_values(&[bridge.as_str(), chain.as_str(), tag.as_str()])
                        .inc();
                }

                let to_block = head
                    .filter(|head| from_block <= *head)
                    .map(|head| from_block.saturating_add(window - 1).min(head));

                let Some(to_block) = to_block else {
                    tracing::debug!(bridge_id, chain_id, from_block, head_tag = head_tag.as_str(), "waiting for new blocks");
                    if stop.run_until_cancelled(tokio::time::sleep(poll_interval)).await.is_none() {
                        return;
                    }
                    continue;
                };

                tracing::info!(bridge_id, chain_id, from_block, to_block, size =? (to_block - from_block + 1), "scanning REALTIME logs");
                let fetch = fetch_logs(provider.clone(), &filter, from_block, to_block);
                let Some(fetched) = stop.run_until_cancelled(fetch).await else {
                    return;
                };
                match fetched {
                    Ok(logs) => {
                        if !logs.is_empty() || yield_empty_realtime {
                            tracing::debug!(
                                bridge_id,
                                chain_id,
                                count = logs.len(),
                                from_block,
                                to_block,
                                batch_size,
                                "fetched realtime logs"
                            );
                            yield LogBatch {
                                from_block,
                                to_block,
                                direction: ScanDirection::Realtime,
                                logs,
                            };
                            if stop.is_cancelled() {
                                return;
                            }
                        }
                        from_block = to_block + 1;
                        window = widened_width(window, batch_size);
                    }
                    Err(e) => {
                        // The tip error says the block is not served yet, not
                        // that the window is too dense: keep its width.
                        if is_get_logs_error_silent(&e) {
                            tracing::debug!(
                                err = %sanitize_transport_error(&e),
                                bridge_id,
                                chain_id,
                                from_block,
                                to_block,
                                "realtime logs are not available at the reported latest block yet, retrying"
                            );
                        } else {
                            window = narrowed_width(window);
                            tracing::error!(
                                err = %sanitize_transport_error(&e),
                                bridge_id,
                                chain_id,
                                from_block,
                                to_block,
                                next_window = window,
                                "failed to fetch realtime logs"
                            );
                        }
                        if stop.run_until_cancelled(tokio::time::sleep(poll_interval)).await.is_none() {
                            return;
                        }
                        continue;
                    }
                }

                if stop.run_until_cancelled(tokio::time::sleep(poll_interval)).await.is_none() {
                    return;
                }
            }
        }
        .map(|mut batch| {
            batch.logs.sort_by_key(|log| (log.block_number, log.log_index));
            batch
        })
        .boxed()
    }

    pub fn into_stream(self) -> Result<stream::BoxStream<'static, LogBatch>> {
        if self.realtime_cursor < self.catchup_cursor {
            Err(anyhow::anyhow!(
                "realtime_cursor ({}) must be >= catchup_cursor ({})",
                self.realtime_cursor,
                self.catchup_cursor
            ))?;
        };

        let mut combined = stream::empty().boxed();

        if self.enable_catchup {
            combined = stream::select(combined, self.build_catchup_stream()).boxed();
        }

        if self.enable_realtime {
            combined = stream::select(combined, self.build_realtime_stream()).boxed();
        }

        Ok(Box::pin(combined))
    }
}

/// TODO: This fetcher should also be able to continue it's operation if it hits
/// the rpc error (for instance if some eth_getLogs call wasn't successful), it
/// should also be able to dynamically configure block range that is included
/// into this eth_getLogs. for instance, if it fetches block range [0; 100] and
/// block #14 is bad, it should still be able to fetch all blocks that are okay,
/// so [0;13] and [14; 100] should be fetched though and #14 should be marked as
/// a bad block.
pub(crate) async fn fetch_logs(
    provider: DynProvider<Ethereum>,
    filter: &Filter,
    from_block: u64,
    to_block: u64,
) -> Result<Vec<Log>> {
    let filter = filter.clone().from_block(from_block).to_block(to_block);
    let logs = provider.get_logs(&filter).await?;
    Ok(logs)
}

/// The window after a successful request: double, up to `batch_size`. A
/// forward stream walks the whole chain and a dense patch ends, so it widens
/// again, unlike a retry session, whose range stays the failed one.
pub(crate) fn widened_width(window: u64, batch_size: u64) -> u64 {
    window.saturating_mul(2).min(batch_size)
}

/// The node that answered is not where the caller expects it to be yet. Not a
/// fault, and not a window that is too dense.
pub(crate) fn is_get_logs_error_silent(err: &Error) -> bool {
    err.is::<BlockNotOnNode>()
        || err.chain().any(|cause| {
            cause
                .to_string()
                .contains("from block is greater than latest block")
        })
}

/// The end of a catch-up: the hook, retried until it succeeds, then the
/// completion write. `stop` ends the retries and keeps the write from starting.
#[allow(clippy::too_many_arguments)]
async fn complete_catchup(
    hook: Option<CatchupCompleteHook>,
    db: Option<Arc<InterchainDatabase>>,
    bridge_id: Option<i32>,
    chain_id: Option<i64>,
    genesis_block: u64,
    realtime_cursor_on_insert: Option<u64>,
    poll_interval: Duration,
    stop: CancellationToken,
) {
    if let Some(hook) = hook {
        while let Err(err) = hook().await {
            tracing::error!(
                err = ?err,
                bridge_id,
                chain_id,
                "failed to prepare the catchup completion, retrying"
            );
            if stop
                .run_until_cancelled(tokio::time::sleep(poll_interval))
                .await
                .is_none()
            {
                return;
            }
        }
    }

    if stop.is_cancelled() {
        return;
    }

    let persisted = persist_catchup_complete(
        db.as_deref(),
        bridge_id,
        chain_id,
        genesis_block,
        realtime_cursor_on_insert,
        poll_interval,
        &stop,
    )
    .await;

    if persisted {
        tracing::info!(
            bridge_id,
            chain_id,
            genesis_block,
            "catchup complete, reached genesis block"
        );
    }
}

/// Persist that catchup has scanned down to `genesis_block`. Without this,
/// `catchup_max_cursor` would remain at the last observed message and a
/// restart would re-walk the empty range below it on every boot.
///
/// Retried every `poll_interval` until it succeeds: nothing else ever writes
/// the completion while the process runs, and a consumer can wait on it (the
/// OP expiry gate reads catch-up as incomplete until it lands).
///
/// `stop` ends the retries only; a write that started is never dropped.
/// Returns `false` when the completion was not written because of it.
async fn persist_catchup_complete(
    db: Option<&InterchainDatabase>,
    bridge_id: Option<i32>,
    chain_id: Option<i64>,
    genesis_block: u64,
    realtime_cursor_on_insert: Option<u64>,
    poll_interval: Duration,
    stop: &CancellationToken,
) -> bool {
    let (Some(db), Some(bridge_id), Some(chain_id)) = (db, bridge_id, chain_id) else {
        tracing::warn!(
            bridge_id,
            chain_id,
            "skipping catchup checkpoint persistence: db/bridge_id/chain_id missing"
        );
        return true;
    };

    while let Err(err) = db
        .mark_catchup_complete(
            bridge_id as u64,
            chain_id as u64,
            genesis_block.saturating_sub(1),
            realtime_cursor_on_insert,
        )
        .await
    {
        tracing::error!(
            err = ?err,
            bridge_id,
            chain_id,
            genesis_block,
            realtime_cursor_on_insert,
            "failed to persist catchup completion checkpoint, retrying"
        );
        if stop
            .run_until_cancelled(tokio::time::sleep(poll_interval))
            .await
            .is_none()
        {
            return false;
        }
    }

    true
}

fn safe_catchup_completion_realtime_cursor(
    genesis_block: u64,
    catchup_cursor: u64,
    realtime_cursor: u64,
    observed_catchup_logs: bool,
) -> Option<u64> {
    if observed_catchup_logs || realtime_cursor < genesis_block {
        return None;
    }

    // `realtime_cursor` is an inclusive realtime start block, not an
    // already-processed cursor. It is safe to persist on insert only when the
    // completed catchup pass covered every configured block below it and found
    // no logs; otherwise a restart should rescan instead of skipping forward.
    (catchup_cursor.saturating_add(1) >= realtime_cursor).then_some(realtime_cursor)
}

/// A mocked JSON-RPC transport for tests of the head tag: it records every
/// request and answers the three methods a `LogStream` can issue.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        future,
        ops::RangeInclusive,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        task::{Context as TaskContext, Poll},
    };

    use alloy::{
        network::Ethereum,
        primitives::{B256, U256},
        providers::{DynProvider, Provider, ProviderBuilder},
        rpc::{client::RpcClient, types::Log},
        transports::{TransportError, TransportErrorKind, TransportFut},
    };
    use alloy_json_rpc::{
        ErrorPayload, Id, RequestPacket, Response, ResponsePacket, ResponsePayload,
    };
    use serde_json::{Value, json};
    use tower::Service;

    /// One scripted answer to `eth_getBlockByNumber(<tag>, false)`.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum TaggedHead {
        Block(u64),
        /// The node has no such block yet: a JSON `null` result.
        Null,
        /// A transport error.
        Error,
    }

    /// One scripted answer to `eth_getLogs`.
    #[derive(Clone, Debug)]
    pub(crate) enum ScriptedLogs {
        Logs(Vec<Log>),
        Error,
        /// Answers like `Logs`, but only once the test opens the gate: the mock
        /// signals `entered`, then waits for `release`.
        Gated(Vec<Log>, LogsGate),
    }

    /// Holds one scripted `eth_getLogs` answer until the test releases it.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct LogsGate {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl LogsGate {
        /// Resolves once the mock has received the gated request.
        pub(crate) async fn entered(&self) {
            self.entered.notified().await;
        }

        /// Lets the gated answer go.
        pub(crate) fn release(&self) {
            self.release.notify_one();
        }
    }

    /// The hash of a height that holds no logs.
    pub(crate) fn filler_hash(number: u64) -> B256 {
        B256::from(U256::from(number))
    }

    /// The hash of a height that holds no logs on fork `fork`. Fork 0 is
    /// [`filler_hash`].
    pub(crate) fn fork_hash(fork: u8, number: u64) -> B256 {
        let mut hash = filler_hash(number);
        hash[0] = fork;
        hash
    }

    /// One block of the mock's canonical chain.
    #[derive(Clone, Debug)]
    struct MockBlock {
        hash: B256,
        logs: Vec<Log>,
    }

    /// `eth_blockNumber` always answers `latest`. `eth_getBlockByNumber("latest")`
    /// answers the `latest` block, with a scripted or default timestamp, and
    /// does not touch the tagged-head queue. Any other tagged
    /// `eth_getBlockByNumber` answers from the scripted queue, repeating the last entry once the
    /// queue is down to one. `eth_getLogs` answers from the scripted queue
    /// (`with_logs`), front first; once it is empty, one dummy log per call,
    /// because a `LogStream` yields only non-empty batches unless it is built with
    /// `yield_empty_realtime`.
    ///
    /// A canonical chain (`set_blocks`) answers by-number headers with its
    /// hashes, `eth_getLogs` by `blockHash` with the block's logs (never from
    /// the script; an unknown hash is an error), and `eth_getLogs` over a range
    /// with the range's logs once the script is empty.
    #[derive(Clone)]
    pub(crate) struct HeadMockService {
        latest: Arc<AtomicU64>,
        tagged_heads: Arc<Mutex<VecDeque<TaggedHead>>>,
        logs_script: Arc<Mutex<VecDeque<ScriptedLogs>>>,
        calls: Arc<Mutex<Vec<(String, Value)>>>,
        /// `eth_getBlockByNumber(<number>, false)`: the timestamp per block;
        /// a block not in the map is `null`.
        block_timestamps: Arc<Mutex<HashMap<u64, u64>>>,
        /// Every `eth_getBlockByNumber(<number>, false)` fails while set.
        block_error: Arc<AtomicBool>,
        /// `eth_getBlockByNumber("latest", false)` fails while set.
        latest_error: Arc<AtomicBool>,
        chain: Arc<Mutex<BTreeMap<u64, MockBlock>>>,
        dense_blocks: Option<DenseBlocks>,
        /// Who answers the next batches, front first: another node, or, for
        /// `None` and an empty queue, this one.
        batch_nodes: Arc<Mutex<VecDeque<Option<HeadMockService>>>>,
    }

    /// Blocks `from..=to` hold more logs than a node returns for a request
    /// wider than `max_width` blocks: such an `eth_getLogs` fails, like a
    /// node's result cap over dense blocks.
    #[derive(Clone, Copy)]
    struct DenseBlocks {
        from: u64,
        to: u64,
        max_width: u64,
    }

    impl HeadMockService {
        pub(crate) fn new(latest: u64, tagged_heads: Vec<TaggedHead>) -> Self {
            Self {
                latest: Arc::new(AtomicU64::new(latest)),
                tagged_heads: Arc::new(Mutex::new(tagged_heads.into())),
                logs_script: Arc::new(Mutex::new(VecDeque::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                block_timestamps: Arc::new(Mutex::new(HashMap::new())),
                block_error: Arc::new(AtomicBool::new(false)),
                latest_error: Arc::new(AtomicBool::new(false)),
                chain: Arc::new(Mutex::new(BTreeMap::new())),
                dense_blocks: None,
                batch_nodes: Arc::default(),
            }
        }

        /// Replaces the heights of `range` of the canonical chain. A log goes
        /// to the height it names and gives the block its hash; a height
        /// without logs gets `filler_hash`. A second call over the same range
        /// is a reorg.
        pub(crate) fn set_blocks(&self, range: RangeInclusive<u64>, logs: Vec<Log>) {
            self.set_fork(0, range, logs);
        }

        /// [`Self::set_blocks`] on a named fork: a height without logs has
        /// another hash on every fork.
        pub(crate) fn set_fork(&self, fork: u8, range: RangeInclusive<u64>, logs: Vec<Log>) {
            let mut chain = self.chain.lock().expect("lock poisoned");
            for number in range {
                let logs: Vec<Log> = logs
                    .iter()
                    .filter(|log| log.block_number == Some(number))
                    .cloned()
                    .collect();
                let hash = logs
                    .first()
                    .and_then(|log| log.block_hash)
                    .unwrap_or_else(|| fork_hash(fork, number));
                assert!(
                    logs.iter().all(|log| log.block_hash == Some(hash)),
                    "logs of one height disagree on the block hash at {number}"
                );
                chain.insert(number, MockBlock { hash, logs });
            }
        }

        /// Replaces the logs of one height and keeps its hash, whatever the logs
        /// are: a node that answers a block hash wrongly.
        pub(crate) fn set_answer_by_hash(&self, number: u64, logs: Vec<Log>) {
            let mut chain = self.chain.lock().expect("lock poisoned");
            chain.get_mut(&number).expect("the height is set").logs = logs;
        }

        /// Replaces the tagged-head queue.
        pub(crate) fn set_tagged_head(&self, head: TaggedHead) {
            *self.tagged_heads.lock().expect("lock poisoned") = vec![head].into();
        }

        /// `eth_getBlockByNumber("latest", false)` fails while `error` is set.
        pub(crate) fn set_latest_error(&self, error: bool) {
            self.latest_error.store(error, Ordering::SeqCst);
        }

        /// Blocks `from..=to` are too dense for a request wider than
        /// `max_width` blocks: such an `eth_getLogs` fails before the script
        /// is consulted.
        pub(crate) fn with_dense_blocks(self, from: u64, to: u64, max_width: u64) -> Self {
            Self {
                dense_blocks: Some(DenseBlocks {
                    from,
                    to,
                    max_width,
                }),
                ..self
            }
        }

        fn exceeds_dense_cap(&self, params: &Value) -> bool {
            self.dense_blocks
                .zip(requested_range(params))
                .is_some_and(|(dense, (from, to))| {
                    from <= dense.to && dense.from <= to && to - from + 1 > dense.max_width
                })
        }

        /// Scripts the answer to `eth_getBlockByNumber(<number>, false)`; the
        /// tagged-head script is not involved.
        pub(crate) fn set_block_timestamp(&self, number: u64, timestamp: u64) {
            self.block_timestamps
                .lock()
                .expect("lock poisoned")
                .insert(number, timestamp);
        }

        /// Makes every by-number block request fail (or stop failing).
        pub(crate) fn set_block_error(&self, error: bool) {
            self.block_error.store(error, Ordering::SeqCst);
        }

        /// `eth_getLogs` answers from this queue, front first; once it is
        /// empty, the default single dummy log at `fromBlock`.
        pub(crate) fn with_logs(self, script: Vec<ScriptedLogs>) -> Self {
            *self.logs_script.lock().expect("lock poisoned") = script.into();
            self
        }

        pub(crate) fn set_latest(&self, latest: u64) {
            self.latest.store(latest, Ordering::SeqCst);
        }

        pub(crate) fn latest(&self) -> u64 {
            self.latest.load(Ordering::SeqCst)
        }

        /// Every `(method, params)` received so far, in order.
        pub(crate) fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().expect("lock poisoned").clone()
        }

        pub(crate) fn provider(&self) -> DynProvider<Ethereum> {
            let client = RpcClient::builder().transport(self.clone(), false);
            ProviderBuilder::new().connect_client(client).erased()
        }

        /// Scripts who answers the next batches, as behind a balancer.
        pub(crate) fn set_batch_nodes(&self, nodes: Vec<Option<HeadMockService>>) {
            *self.batch_nodes.lock().expect("lock poisoned") = nodes.into();
        }

        /// The hash of a height, whether it is set or not.
        fn hash_at(&self, number: u64) -> B256 {
            let chain = self.chain.lock().expect("lock poisoned");
            chain
                .get(&number)
                .map_or_else(|| filler_hash(number), |block| block.hash)
        }

        fn next_tagged_head(&self) -> Option<TaggedHead> {
            let mut heads = self.tagged_heads.lock().expect("lock poisoned");
            if heads.len() > 1 {
                heads.pop_front()
            } else {
                heads.front().copied()
            }
        }
    }

    impl Service<RequestPacket> for HeadMockService {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            if let RequestPacket::Batch(requests) = req {
                let node = self.batch_nodes.lock().expect("lock poisoned").pop_front();
                if let Some(Some(mut node)) = node {
                    return node.call(RequestPacket::Batch(requests));
                }
                let answers: Vec<_> = requests
                    .into_iter()
                    .map(|request| {
                        let id = request.id().clone();
                        (id, self.call(RequestPacket::Single(request)))
                    })
                    .collect();
                return Box::pin(async move {
                    let mut responses = Vec::new();
                    for (id, answer) in answers {
                        match answer.await {
                            Ok(ResponsePacket::Single(response)) => responses.push(response),
                            Ok(ResponsePacket::Batch(_)) => unreachable!("a single request"),
                            // The other entries are answered, as by a node.
                            Err(err) => responses.push(Response {
                                id,
                                payload: ResponsePayload::Failure(ErrorPayload {
                                    code: -32000,
                                    message: err.to_string().into(),
                                    data: None,
                                }),
                            }),
                        }
                    }
                    Ok(ResponsePacket::Batch(responses))
                });
            }
            let mut gated: Option<(Id, Vec<Log>, LogsGate)> = None;
            let result = match req.as_single() {
                Some(request) => {
                    let method = request.method().to_string();
                    let params: Value = request
                        .params()
                        .and_then(|raw| serde_json::from_str(raw.get()).ok())
                        .unwrap_or(Value::Null);
                    self.calls
                        .lock()
                        .expect("lock poisoned")
                        .push((method.clone(), params.clone()));
                    let id = request.id().clone();
                    match method.as_str() {
                        "eth_blockNumber" => Ok(json_response(
                            id,
                            &json!(format!("{:#x}", self.latest.load(Ordering::SeqCst))),
                        )),
                        "eth_getBlockByNumber"
                            if params
                                .get(0)
                                .and_then(Value::as_str)
                                .is_some_and(|block| block.starts_with("0x")) =>
                        {
                            let number = params
                                .get(0)
                                .and_then(Value::as_str)
                                .and_then(|block| {
                                    u64::from_str_radix(block.trim_start_matches("0x"), 16).ok()
                                })
                                .unwrap_or_default();
                            let block = self
                                .chain
                                .lock()
                                .expect("lock poisoned")
                                .get(&number)
                                .cloned();
                            let scripted = self
                                .block_timestamps
                                .lock()
                                .expect("lock poisoned")
                                .get(&number)
                                .copied();
                            // The head the mock names always has a header.
                            let is_latest = number == self.latest.load(Ordering::SeqCst);
                            let header =
                                (block.is_some() || scripted.is_some() || is_latest).then(|| {
                                    let hash = block
                                        .as_ref()
                                        .map_or_else(|| filler_hash(number), |block| block.hash);
                                    let timestamp = scripted
                                        .or_else(|| {
                                            block
                                                .as_ref()
                                                .and_then(|block| block.logs.first())
                                                .and_then(|log| log.block_timestamp)
                                        })
                                        .unwrap_or(number);
                                    json!({
                                        "number": format!("{number:#x}"),
                                        "hash": hash,
                                        "timestamp": format!("{timestamp:#x}"),
                                    })
                                });
                            if self.block_error.load(Ordering::SeqCst) {
                                Err(TransportErrorKind::custom_str(
                                    "HeadMockService: scripted block error",
                                ))
                            } else {
                                Ok(json_response(id, &header))
                            }
                        }
                        "eth_getBlockByNumber"
                            if params.get(0).and_then(Value::as_str) == Some("latest") =>
                        {
                            if self.latest_error.load(Ordering::SeqCst) {
                                Err(TransportErrorKind::custom_str(
                                    "HeadMockService: scripted latest error",
                                ))
                            } else {
                                let number = self.latest.load(Ordering::SeqCst);
                                // Scripted time, else a deterministic default (the
                                // number itself), which keeps block times increasing
                                // with height.
                                let timestamp = self
                                    .block_timestamps
                                    .lock()
                                    .expect("lock poisoned")
                                    .get(&number)
                                    .copied()
                                    .unwrap_or(number);
                                Ok(json_response(
                                    id,
                                    &json!({
                                        "number": format!("{number:#x}"),
                                        "hash": self.hash_at(number),
                                        "parentHash": self.hash_at(number.saturating_sub(1)),
                                        "timestamp": format!("{timestamp:#x}"),
                                    }),
                                ))
                            }
                        }
                        "eth_getBlockByNumber" => match self.next_tagged_head() {
                            Some(TaggedHead::Block(number)) => Ok(json_response(
                                id,
                                // More fields than the minimal decode reads, to
                                // show that the rest of the block is ignored.
                                &json!({
                                    "number": format!("{number:#x}"),
                                    "hash": B256::with_last_byte(1),
                                    "timestamp": "0x1",
                                    "someFutureHeaderField": {"nested": true},
                                }),
                            )),
                            Some(TaggedHead::Null) => Ok(json_response(id, &Value::Null)),
                            Some(TaggedHead::Error) | None => Err(TransportErrorKind::custom_str(
                                "HeadMockService: scripted head error",
                            )),
                        },
                        "eth_getLogs"
                            if params.get(0).is_some_and(|f| f.get("blockHash").is_some()) =>
                        {
                            let hash: Option<B256> = params
                                .get(0)
                                .and_then(|filter| filter.get("blockHash"))
                                .and_then(|hash| serde_json::from_value(hash.clone()).ok());
                            let logs = self
                                .chain
                                .lock()
                                .expect("lock poisoned")
                                .values()
                                .find(|block| Some(block.hash) == hash)
                                .map(|block| block.logs.clone());
                            match logs {
                                Some(logs) => Ok(json_response(id, &logs)),
                                None => Err(TransportErrorKind::custom_str(
                                    "HeadMockService: unknown block hash",
                                )),
                            }
                        }
                        "eth_getLogs" if self.exceeds_dense_cap(&params) => {
                            Err(TransportErrorKind::custom_str(
                                "HeadMockService: query exceeds max results",
                            ))
                        }
                        "eth_getLogs" => {
                            let scripted =
                                self.logs_script.lock().expect("lock poisoned").pop_front();
                            match scripted {
                                Some(ScriptedLogs::Logs(logs)) => Ok(json_response(id, &logs)),
                                Some(ScriptedLogs::Error) => Err(TransportErrorKind::custom_str(
                                    "HeadMockService: scripted logs error",
                                )),
                                Some(ScriptedLogs::Gated(logs, gate)) => {
                                    gated = Some((id, logs, gate));
                                    Err(TransportErrorKind::custom_str("unreachable"))
                                }
                                None => {
                                    let chain = self.chain.lock().expect("lock poisoned");
                                    let range = requested_range(&params);
                                    let logs: Vec<Log> = match range {
                                        Some((from, to)) if !chain.is_empty() => chain
                                            .range(from..=to)
                                            .flat_map(|(_, block)| block.logs.clone())
                                            .collect(),
                                        _ => vec![Log {
                                            block_number: range.map(|(from, _)| from),
                                            log_index: Some(0),
                                            ..Default::default()
                                        }],
                                    };
                                    Ok(json_response(id, &logs))
                                }
                            }
                        }
                        other => Err(TransportErrorKind::custom_str(&format!(
                            "HeadMockService: unexpected method {other}"
                        ))),
                    }
                }
                None => Err(TransportErrorKind::custom_str(
                    "HeadMockService: expected a single request",
                )),
            };
            if let Some((id, logs, gate)) = gated {
                return Box::pin(async move {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                    Ok(json_response(id, &logs))
                });
            }
            Box::pin(future::ready(result))
        }
    }

    fn json_response<T: serde::Serialize>(id: Id, value: &T) -> ResponsePacket {
        let payload = serde_json::value::to_raw_value(value).expect("serialize mock response");
        ResponsePacket::Single(Response {
            id,
            payload: ResponsePayload::Success(payload),
        })
    }

    /// `(fromBlock, toBlock)` of an `eth_getLogs` request.
    pub(crate) fn requested_range(params: &Value) -> Option<(u64, u64)> {
        let block = |name: &str| {
            let hex = params.get(0)?.get(name)?.as_str()?;
            u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok()
        };
        Some((block("fromBlock")?, block("toBlock")?))
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::{
        test_support::{
            HeadMockService, LogsGate, ScriptedLogs, TaggedHead, filler_hash, requested_range,
        },
        *,
    };

    #[tokio::test]
    async fn test_head_mock_serves_its_canonical_chain() {
        let mock = HeadMockService::new(100, vec![TaggedHead::Block(100)]);
        let log = Log {
            block_number: Some(11),
            block_hash: Some(B256::repeat_byte(0xAB)),
            block_timestamp: Some(77),
            log_index: Some(0),
            ..Default::default()
        };
        mock.set_blocks(10..=12, vec![log.clone()]);
        let provider = mock.provider();

        assert_eq!(
            final_block_hash(&provider, 10).await.unwrap(),
            filler_hash(10)
        );
        assert_eq!(
            final_block_hash(&provider, 11).await.unwrap(),
            B256::repeat_byte(0xAB)
        );
        assert!(final_block_hash(&provider, 13).await.is_err());
        let head = BlockNumHash::new(12, filler_hash(12));
        assert_eq!(
            block_hash(&provider, 10, head).await.unwrap(),
            filler_hash(10)
        );
        let err = block_hash(&provider, 13, head).await.unwrap_err();
        assert!(!is_get_logs_error_silent(&err));
        let other_head = BlockNumHash::new(12, filler_hash(99));
        let err = block_hash(&provider, 10, other_head).await.unwrap_err();
        assert!(is_get_logs_error_silent(&err));
        assert_eq!(block_timestamp(&provider, 11).await.unwrap(), Some(77));
        assert_eq!(block_timestamp(&provider, 12).await.unwrap(), Some(12));

        let by_range = fetch_logs(provider.clone(), &Filter::new(), 10, 12)
            .await
            .unwrap();
        assert_eq!(by_range, vec![log.clone()]);
        let by_hash = provider
            .get_logs(&Filter::new().at_block_hash(B256::repeat_byte(0xAB)))
            .await
            .unwrap();
        assert_eq!(by_hash, vec![log]);
        assert!(
            provider
                .get_logs(&Filter::new().at_block_hash(B256::repeat_byte(0xCD)))
                .await
                .is_err()
        );

        // A second call over the same range is a reorg.
        mock.set_blocks(10..=12, vec![]);
        assert_eq!(
            final_block_hash(&provider, 11).await.unwrap(),
            filler_hash(11)
        );
    }

    #[tokio::test]
    async fn test_final_answers_need_a_node_that_has_finalized_the_block() {
        let mock = HeadMockService::new(100, vec![TaggedHead::Block(5)]);
        mock.set_block_timestamp(5, 1);
        mock.set_block_timestamp(6, 1);
        let provider = mock.provider();
        let filter = Filter::new();
        let logs = |to| fetch_final_logs(&provider, &filter, 4, to);

        assert_eq!(
            final_block_hash(&provider, 5).await.unwrap(),
            filler_hash(5)
        );
        assert!(final_block_hash(&provider, 6).await.is_err());
        assert_eq!(logs(5).await.unwrap().len(), 1);
        assert!(logs(6).await.is_err());

        mock.set_tagged_head(TaggedHead::Null);
        assert!(final_block_hash(&provider, 5).await.is_err());
        assert!(logs(5).await.is_err());
        mock.set_tagged_head(TaggedHead::Block(5));
        mock.set_block_error(true);
        assert!(final_block_hash(&provider, 5).await.is_err());
    }

    /// A stream that only does realtime work: catch-up starts below its own
    /// floor and finishes at once, without a database. The poll interval is a
    /// few milliseconds of real time; the mock answers at once, so the order
    /// of requests does not depend on it.
    fn realtime_only_stream(
        mock: &HeadMockService,
        cursor: u64,
        head_tag: Option<HeadBlockTag>,
    ) -> stream::BoxStream<'static, LogBatch> {
        realtime_only_stream_with(mock, cursor, head_tag, false)
    }

    fn realtime_only_stream_with(
        mock: &HeadMockService,
        cursor: u64,
        head_tag: Option<HeadBlockTag>,
        yield_empty_realtime: bool,
    ) -> stream::BoxStream<'static, LogBatch> {
        let builder = LogStream::builder(mock.provider())
            .genesis_block(cursor)
            .realtime_cursor(cursor)
            .catchup_cursor(cursor - 1)
            .poll_interval(Duration::from_millis(5))
            .batch_size(100)
            .yield_empty_realtime(yield_empty_realtime);
        match head_tag {
            Some(head_tag) => builder.head_tag(head_tag).catchup().realtime().build(),
            None => builder.catchup().realtime().build(),
        }
        .expect("stream builds")
    }

    fn methods(mock: &HeadMockService) -> Vec<String> {
        mock.calls().into_iter().map(|(method, _)| method).collect()
    }

    fn log_ranges(mock: &HeadMockService) -> Vec<(u64, u64)> {
        mock.calls()
            .iter()
            .filter(|(method, _)| method == "eth_getLogs")
            .map(|(_, params)| requested_range(params).expect("eth_getLogs carries a block range"))
            .collect()
    }

    #[tokio::test]
    async fn test_realtime_stream_finalized_tag_never_reads_above_head() {
        let heads = [105, 103, 110];
        let mock = HeadMockService::new(
            1_000,
            heads.iter().copied().map(TaggedHead::Block).collect(),
        );
        let mut stream = realtime_only_stream(&mock, 100, Some(HeadBlockTag::Finalized));

        let first = stream.next().await.expect("first batch");
        let second = stream.next().await.expect("second batch");

        assert_eq!((first.from_block, first.to_block), (100, 105));
        assert_eq!((second.from_block, second.to_block), (106, 110));
        assert_eq!(log_ranges(&mock), vec![(100, 105), (106, 110)]);
        // Nothing is requested while the head (103) is behind the cursor (106).
        assert_eq!(
            methods(&mock),
            vec![
                "eth_getBlockByNumber",
                "eth_getLogs",
                "eth_getBlockByNumber",
                "eth_getBlockByNumber",
                "eth_getLogs",
            ]
        );

        // Every range ends at or below the head it was derived from, i.e. the
        // last head answered before that `eth_getLogs`.
        let mut answered_heads = heads.iter();
        let mut current_head = None;
        for (method, params) in mock.calls() {
            match method.as_str() {
                "eth_getBlockByNumber" => {
                    assert_eq!(params, serde_json::json!(["finalized", false]));
                    current_head = answered_heads.next().copied();
                }
                "eth_getLogs" => {
                    let (_, to_block) = requested_range(&params).expect("block range");
                    let head = current_head.expect("a head precedes every eth_getLogs");
                    assert!(
                        to_block <= head,
                        "range end {to_block} is above head {head}"
                    );
                }
                other => panic!("unexpected RPC method {other}"),
            }
        }
    }

    #[tokio::test]
    async fn test_block_timestamp_reads_one_block_and_reports_absence_and_errors() {
        let mock = HeadMockService::new(0, vec![]);
        mock.set_block_timestamp(500, 1_700_000_000);
        let provider = mock.provider();

        assert_eq!(
            block_timestamp(&provider, 500).await.unwrap(),
            Some(1_700_000_000)
        );
        assert_eq!(block_timestamp(&provider, 501).await.unwrap(), None);
        assert_eq!(
            mock.calls()[0],
            (
                "eth_getBlockByNumber".to_string(),
                serde_json::json!(["0x1f4", false])
            )
        );

        mock.set_block_error(true);
        assert!(block_timestamp(&provider, 500).await.is_err());
    }

    #[tokio::test]
    async fn test_realtime_stream_tagged_head_unavailable_waits_and_recovers() {
        let mock = HeadMockService::new(
            1_000,
            vec![TaggedHead::Null, TaggedHead::Error, TaggedHead::Block(105)],
        );
        let mut stream = realtime_only_stream(&mock, 100, Some(HeadBlockTag::Safe));

        let batch = stream.next().await.expect("batch after the head recovers");

        assert_eq!((batch.from_block, batch.to_block), (100, 105));
        // No `eth_getLogs` before the third answer, and never `eth_blockNumber`:
        // an unavailable tagged head does not fall back to `latest`.
        assert_eq!(
            methods(&mock),
            vec![
                "eth_getBlockByNumber",
                "eth_getBlockByNumber",
                "eth_getBlockByNumber",
                "eth_getLogs",
            ]
        );
        assert!(
            mock.calls()
                .iter()
                .filter(|(method, _)| method == "eth_getBlockByNumber")
                .all(|(_, params)| *params == serde_json::json!(["safe", false]))
        );
        assert_eq!(log_ranges(&mock), vec![(100, 105)]);
    }

    #[tokio::test]
    async fn test_realtime_stream_latest_tag_uses_eth_block_number_only() {
        let mock = HeadMockService::new(105, vec![TaggedHead::Block(50)]);
        let mut stream = realtime_only_stream(&mock, 100, None);

        let batch = stream.next().await.expect("batch");

        assert_eq!((batch.from_block, batch.to_block), (100, 105));
        assert_eq!(methods(&mock), vec!["eth_blockNumber", "eth_getLogs"]);
    }

    #[tokio::test]
    async fn test_realtime_stream_yields_empty_ranges_when_asked() {
        let mock =
            HeadMockService::new(1_000, vec![TaggedHead::Block(105), TaggedHead::Block(110)])
                .with_logs(vec![ScriptedLogs::Logs(vec![]), ScriptedLogs::Logs(vec![])]);
        let mut stream = realtime_only_stream_with(&mock, 100, Some(HeadBlockTag::Finalized), true);

        let first = stream.next().await.expect("first batch");
        let second = stream.next().await.expect("second batch");

        assert_eq!((first.from_block, first.to_block), (100, 105));
        assert_eq!((second.from_block, second.to_block), (106, 110));
        assert!(first.logs.is_empty());
        assert!(second.logs.is_empty());
    }

    #[tokio::test]
    async fn test_realtime_stream_skips_empty_ranges_by_default() {
        let mock =
            HeadMockService::new(1_000, vec![TaggedHead::Block(105), TaggedHead::Block(110)])
                .with_logs(vec![ScriptedLogs::Logs(vec![]), ScriptedLogs::Logs(vec![])]);
        let mut stream = realtime_only_stream(&mock, 100, Some(HeadBlockTag::Finalized));

        let next = tokio::time::timeout(Duration::from_millis(100), stream.next()).await;

        assert!(next.is_err(), "an empty range must not be yielded");
        assert!(
            methods(&mock).iter().any(|method| method == "eth_getLogs"),
            "eth_getLogs was still called"
        );
    }

    /// A catch-up stream over the single range `[11, 20]`, with a realtime
    /// half that has nothing to read.
    fn catchup_over_one_range(
        mock: &HeadMockService,
        db: Option<Arc<InterchainDatabase>>,
        stop: &CancellationToken,
        hook: Option<CatchupCompleteHook>,
    ) -> stream::BoxStream<'static, LogBatch> {
        LogStream::builder(mock.provider())
            .genesis_block(11)
            .catchup_cursor(20)
            .realtime_cursor(21)
            .poll_interval(Duration::from_secs(3600))
            .bridge_id(1)
            .chain_id(1)
            .maybe_db(db)
            .maybe_before_catchup_complete(hook)
            .stop(stop.clone())
            .catchup()
            .realtime()
            .build()
            .expect("stream builds")
    }

    async fn ends_promptly(stream: &mut stream::BoxStream<'static, LogBatch>) {
        let next = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the stream ends promptly");
        assert!(
            next.is_none(),
            "nothing is yielded after the stop: {next:?}"
        );
    }

    /// Consumes realtime batches until a statement of the stream waits on a
    /// row lock.
    async fn batches_until_a_lock_wait(
        stream: &mut stream::BoxStream<'static, LogBatch>,
        client: &sea_orm::DatabaseConnection,
    ) {
        use sea_orm::{ConnectionTrait, Statement};

        let blocked = Statement::from_string(
            client.get_database_backend(),
            "SELECT 1 FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'"
                .to_string(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                stream.next().await.expect("a realtime batch");
                if client.query_one(blocked.clone()).await.unwrap().is_some() {
                    break;
                }
            }
        })
        .await
        .expect("the completion write reaches the lock");
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_stop_with_the_last_catchup_batch_out_writes_no_completion() {
        let guard = crate::test_utils::init_db("test_stop_with_the_last_catchup_batch_out").await;
        crate::test_utils::mock_db::fill_mock_interchain_database(&guard.client()).await;
        let db = InterchainDatabase::new(guard.client());
        db.mark_catchup_complete(1, 1, 500, Some(600))
            .await
            .unwrap();
        let mock = HeadMockService::new(1, vec![]);
        let stop = CancellationToken::new();
        let mut stream = catchup_over_one_range(&mock, Some(Arc::new(db.clone())), &stop, None);

        let batch = stream.next().await.expect("the catch-up batch");
        assert_eq!((batch.from_block, batch.to_block), (11, 20));
        // The consumer discards it.
        stop.cancel();
        ends_promptly(&mut stream).await;

        let checkpoint = db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_max_cursor, 500);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_stop_does_not_abandon_a_completion_write_in_progress() {
        use sea_orm::{ConnectionTrait, TransactionTrait};

        let guard = crate::test_utils::init_db("test_stop_does_not_abandon_a_completion").await;
        crate::test_utils::mock_db::fill_mock_interchain_database(&guard.client()).await;
        let db = InterchainDatabase::new(guard.client());
        db.mark_catchup_complete(1, 1, 500, Some(600))
            .await
            .unwrap();
        let client = guard.client();
        let lock = client.begin().await.unwrap();
        lock.execute_unprepared(
            "SELECT * FROM indexer_checkpoints WHERE bridge_id = 1 AND chain_id = 1 FOR UPDATE",
        )
        .await
        .unwrap();

        let mock = HeadMockService::new(1_000, vec![]);
        let stop = CancellationToken::new();
        // Nothing to catch up: the catch-up half goes straight to its write.
        let mut stream = LogStream::builder(mock.provider())
            .genesis_block(11)
            .catchup_cursor(10)
            .realtime_cursor(11)
            .poll_interval(Duration::from_millis(5))
            .bridge_id(1)
            .chain_id(1)
            .db(Arc::new(db.clone()))
            .stop(stop.clone())
            .catchup()
            .realtime()
            .build()
            .expect("stream builds");

        batches_until_a_lock_wait(&mut stream, &client).await;

        stop.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), stream.next())
                .await
                .is_err(),
            "the stream waits for its write"
        );
        lock.commit().await.unwrap();
        ends_promptly(&mut stream).await;

        let checkpoint = db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_max_cursor, 10);
    }

    /// The consumer does not poll the stream while it processes a batch, and
    /// that batch can need what the completion hook holds: the row locks of
    /// its transaction. So the hook has to go on without the stream.
    #[tokio::test]
    async fn test_completion_hook_goes_on_while_the_consumer_processes_a_batch() {
        let mock = HeadMockService::new(1_000, vec![]);
        let row = Arc::new(tokio::sync::Mutex::new(()));
        let entered = CancellationToken::new();
        let batch_out = CancellationToken::new();
        let hook: CatchupCompleteHook = {
            let (row, entered, batch_out) = (row.clone(), entered.clone(), batch_out.clone());
            Arc::new(move || {
                let (row, entered, batch_out) = (row.clone(), entered.clone(), batch_out.clone());
                Box::pin(async move {
                    let _locked = row.lock().await;
                    entered.cancel();
                    batch_out.cancelled().await;
                    Ok(())
                })
            })
        };
        let mut stream = LogStream::builder(mock.provider())
            .genesis_block(11)
            .catchup_cursor(10)
            .realtime_cursor(11)
            .batch_size(1)
            .poll_interval(Duration::from_millis(5))
            .before_catchup_complete(hook)
            .catchup()
            .realtime()
            .build()
            .expect("stream builds");
        while !entered.is_cancelled() {
            stream.next().await.expect("a realtime batch");
        }

        batch_out.cancel();

        let locked = tokio::time::timeout(Duration::from_secs(5), row.lock()).await;
        assert!(
            locked.is_ok(),
            "the hook releases the row without the stream being polled"
        );
    }

    /// The same for the completion write: it must not keep a connection of the
    /// instance's pool while the consumer processes a batch.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_completion_write_goes_on_while_the_consumer_processes_a_batch() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, TransactionTrait};

        let guard = crate::test_utils::init_db("test_completion_write_goes_on").await;
        crate::test_utils::mock_db::fill_mock_interchain_database(&guard.client()).await;
        let mut options = ConnectOptions::new(guard.db_url());
        options.max_connections(1);
        let db = InterchainDatabase::new(Arc::new(Database::connect(options).await.unwrap()));
        db.mark_catchup_complete(1, 1, 500, Some(600))
            .await
            .unwrap();
        let client = guard.client();
        let lock = client.begin().await.unwrap();
        lock.execute_unprepared(
            "SELECT * FROM indexer_checkpoints WHERE bridge_id = 1 AND chain_id = 1 FOR UPDATE",
        )
        .await
        .unwrap();
        let mock = HeadMockService::new(1_000, vec![]);
        let mut stream = LogStream::builder(mock.provider())
            .genesis_block(11)
            .catchup_cursor(10)
            .realtime_cursor(11)
            .batch_size(1)
            .poll_interval(Duration::from_millis(5))
            .bridge_id(1)
            .chain_id(1)
            .db(Arc::new(db.clone()))
            .catchup()
            .realtime()
            .build()
            .expect("stream builds");
        batches_until_a_lock_wait(&mut stream, &client).await;

        lock.commit().await.unwrap();

        let checkpoint = tokio::time::timeout(Duration::from_secs(5), db.get_checkpoint(1, 1))
            .await
            .expect("the write returns its connection without the stream being polled")
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.catchup_max_cursor, 10);
    }

    #[rstest::rstest]
    #[case::catchup(true)]
    #[case::realtime(false)]
    #[tokio::test]
    async fn test_stop_drops_a_parked_get_logs(#[case] catchup: bool) {
        let gate = LogsGate::default();
        let mock = HeadMockService::new(if catchup { 1 } else { 100 }, vec![])
            .with_logs(vec![ScriptedLogs::Gated(vec![], gate.clone())]);
        let stop = CancellationToken::new();
        let mut stream = if catchup {
            catchup_over_one_range(&mock, None, &stop, None)
        } else {
            LogStream::builder(mock.provider())
                .genesis_block(21)
                .catchup_cursor(20)
                .realtime_cursor(21)
                .poll_interval(Duration::from_secs(3600))
                .stop(stop.clone())
                .catchup()
                .realtime()
                .build()
                .expect("stream builds")
        };

        let cancel = async {
            gate.entered().await;
            stop.cancel();
        };
        tokio::join!(ends_promptly(&mut stream), cancel);
    }

    #[tokio::test]
    async fn test_stop_ends_a_poll_sleep() {
        // The catch-up half sleeps between its two ranges, the realtime half
        // because the head is below its cursor.
        let mock = HeadMockService::new(1, vec![]);
        let stop = CancellationToken::new();
        let mut stream = LogStream::builder(mock.provider())
            .genesis_block(1)
            .catchup_cursor(20)
            .realtime_cursor(21)
            .batch_size(10)
            .poll_interval(Duration::from_secs(3600))
            .stop(stop.clone())
            .catchup()
            .realtime()
            .build()
            .expect("stream builds");
        let batch = stream.next().await.expect("the first catch-up batch");
        assert_eq!((batch.from_block, batch.to_block), (11, 20));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), stream.next())
                .await
                .is_err(),
            "both halves wait"
        );

        stop.cancel();

        ends_promptly(&mut stream).await;
    }

    #[tokio::test]
    async fn test_stop_ends_the_completion_hook_retries() {
        let mock = HeadMockService::new(1, vec![]);
        let stop = CancellationToken::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let hook: CatchupCompleteHook = {
            let entered = entered.clone();
            Arc::new(move || {
                entered.notify_one();
                Box::pin(async { Err(anyhow::anyhow!("not ready")) })
            })
        };
        let mut stream = LogStream::builder(mock.provider())
            .genesis_block(11)
            .catchup_cursor(10)
            .realtime_cursor(11)
            .poll_interval(Duration::from_secs(3600))
            .before_catchup_complete(hook)
            .stop(stop.clone())
            .catchup()
            .realtime()
            .build()
            .expect("stream builds");

        let cancel = async {
            entered.notified().await;
            stop.cancel();
        };
        tokio::join!(ends_promptly(&mut stream), cancel);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_stop_ends_the_completion_write_retries() {
        use sea_orm::ConnectionTrait;

        let guard = crate::test_utils::init_db("test_stop_ends_the_completion_retries").await;
        let db = InterchainDatabase::new(guard.client());
        guard
            .client()
            .execute_unprepared("ALTER TABLE indexer_checkpoints RENAME TO checkpoints_away")
            .await
            .unwrap();
        let stop = CancellationToken::new();
        let write = persist_catchup_complete(
            Some(&db),
            Some(1),
            Some(1),
            11,
            Some(100),
            Duration::from_secs(3600),
            &stop,
        );
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.cancel();
        };

        let (persisted, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(write, cancel)
        })
        .await
        .expect("the retries end at the stop");

        assert!(!persisted);
    }

    /// A failed completion write is retried until it lands, not logged and
    /// dropped: nothing else writes it while the process runs, and the OP
    /// expiry gate waits on it.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_persist_catchup_complete_retries_a_failed_write() {
        use sea_orm::ConnectionTrait;

        let guard =
            crate::test_utils::init_db("test_persist_catchup_complete_retries_a_failed_write")
                .await;
        crate::test_utils::mock_db::fill_mock_interchain_database(&guard.client()).await;
        let db = InterchainDatabase::new(guard.client());
        let rename = |from: &str, to: &str| format!("ALTER TABLE {from} RENAME TO {to}");

        // Every write fails while the table is away.
        guard
            .client()
            .execute_unprepared(&rename("indexer_checkpoints", "indexer_checkpoints_away"))
            .await
            .unwrap();
        let write = tokio::spawn({
            let db = db.clone();
            async move {
                persist_catchup_complete(
                    Some(&db),
                    Some(1),
                    Some(1),
                    11,
                    Some(100),
                    Duration::from_millis(10),
                    &CancellationToken::new(),
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!write.is_finished(), "the failed write is retried");

        guard
            .client()
            .execute_unprepared(&rename("indexer_checkpoints_away", "indexer_checkpoints"))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), write)
            .await
            .expect("the write lands once the table is back")
            .unwrap();
        let checkpoint = db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_max_cursor, 10);
        assert_eq!(checkpoint.realtime_cursor, 100);
    }

    fn range_width((from, to): (u64, u64)) -> u64 {
        to - from + 1
    }

    /// Blocks 1400..=1449 are too dense for a request wider than 10 blocks.
    /// The catch-up stream halves its window there, covers every block once,
    /// and widens back to `batch_size` below the dense stretch.
    #[tokio::test]
    async fn test_catchup_stream_narrows_through_dense_blocks_and_widens_after() {
        let (dense_from, dense_to, cap) = (1_400, 1_449, 10);
        // `latest` 0 keeps the realtime half waiting below its cursor.
        let mock = HeadMockService::new(0, vec![]).with_dense_blocks(dense_from, dense_to, cap);
        let mut stream = LogStream::builder(mock.provider())
            .genesis_block(1_000)
            .catchup_cursor(1_999)
            .realtime_cursor(1_000_000)
            .poll_interval(Duration::from_millis(1))
            .batch_size(100)
            .catchup()
            .realtime()
            .build()
            .expect("stream builds");

        let mut ranges = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(batch) = stream.next().await {
                assert_eq!(batch.direction, ScanDirection::Catchup);
                ranges.push((batch.from_block, batch.to_block));
                if batch.from_block == 1_000 {
                    break;
                }
            }
        })
        .await
        .expect("catch-up reaches genesis");

        assert_eq!(ranges.first().map(|range| range.1), Some(1_999));
        assert_eq!(ranges.last().map(|range| range.0), Some(1_000));
        for pair in ranges.windows(2) {
            assert_eq!(pair[1].1 + 1, pair[0].0, "gap or overlap between {pair:?}");
        }
        for &range in &ranges {
            if range.0 <= dense_to && dense_from <= range.1 {
                assert!(
                    range_width(range) <= cap,
                    "{range:?} over the dense blocks is wider than {cap}"
                );
            }
        }
        assert_eq!(
            ranges[..6],
            [
                (1_900, 1_999),
                (1_800, 1_899),
                (1_700, 1_799),
                (1_600, 1_699),
                (1_500, 1_599),
                (1_450, 1_499),
            ]
        );
        assert_eq!(
            ranges[ranges.len() - 3..],
            [(1_196, 1_295), (1_096, 1_195), (1_000, 1_095)]
        );

        // A refused request is retried from the same top at half its width.
        let requests = log_ranges(&mock);
        for pair in requests.windows(2) {
            let (refused, retry) = (pair[0], pair[1]);
            if refused.0 <= dense_to && dense_from <= refused.1 && range_width(refused) > cap {
                assert_eq!(retry.1, refused.1, "{pair:?}");
                assert_eq!(
                    range_width(retry),
                    narrowed_width(range_width(refused)),
                    "{pair:?}"
                );
            }
        }
    }

    /// The realtime stream narrows the same way over dense blocks 150..=169
    /// (cap 5) and widens back towards `batch_size`, bounded by the head.
    #[tokio::test]
    async fn test_realtime_stream_narrows_through_dense_blocks_and_widens_after() {
        let mock = HeadMockService::new(399, vec![]).with_dense_blocks(150, 169, 5);
        let mut stream = realtime_only_stream(&mock, 100, None);

        let mut ranges = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(batch) = stream.next().await {
                assert_eq!(batch.direction, ScanDirection::Realtime);
                ranges.push((batch.from_block, batch.to_block));
                if batch.to_block == 399 {
                    break;
                }
            }
        })
        .await
        .expect("realtime reaches the head");

        assert_eq!(
            ranges,
            vec![
                (100, 149),
                (150, 153),
                (154, 157),
                (158, 161),
                (162, 165),
                (166, 169),
                (170, 177),
                (178, 193),
                (194, 225),
                (226, 289),
                (290, 389),
                (390, 399),
            ]
        );
    }

    #[test]
    fn recognizes_realtime_tip_ahead_error() {
        let err = anyhow::anyhow!(
            "server returned an error response: error code -32602: invalid params, data: \"from block is greater than latest block\""
        );

        assert!(is_get_logs_error_silent(&err));
    }

    #[test]
    fn recognizes_realtime_tip_ahead_error_in_source_chain() {
        let err = Err::<(), _>(anyhow::anyhow!(
            "server returned an error response: error code -32602: invalid params, data: \"from block is greater than latest block\""
        ))
        .context("failed to fetch logs")
        .unwrap_err();

        assert!(is_get_logs_error_silent(&err));
    }

    #[test]
    fn ignores_other_realtime_errors() {
        let err = anyhow::anyhow!(
            "server returned an error response: error code -32005: query returned more than 10000 results"
        );

        assert!(!is_get_logs_error_silent(&err));
    }

    #[test]
    fn safe_catchup_completion_realtime_cursor_allows_empty_contiguous_range() {
        let cursor = safe_catchup_completion_realtime_cursor(10, 99, 100, false);

        assert_eq!(cursor, Some(100));
    }

    #[test]
    fn safe_catchup_completion_realtime_cursor_rejects_observed_logs() {
        let cursor = safe_catchup_completion_realtime_cursor(10, 99, 100, true);

        assert_eq!(cursor, None);
    }

    #[test]
    fn safe_catchup_completion_realtime_cursor_rejects_gap_before_realtime() {
        let cursor = safe_catchup_completion_realtime_cursor(10, 90, 100, false);

        assert_eq!(cursor, None);
    }

    #[test]
    fn safe_catchup_completion_realtime_cursor_rejects_invalid_insert_state() {
        let cursor = safe_catchup_completion_realtime_cursor(100, 99, 50, false);

        assert_eq!(cursor, None);
    }
}
