// SPDX-License-Identifier: LicenseRef-Blockscout

//! The clock expiry job (ADR-023): moves `initiated` messages to `expired`
//! once a destination clock is later than their relay deadline. Nothing
//! happens on chain at the deadline, so the clock is the destination's own
//! block time, never the wall clock. (`tokio::time::Instant` only paces RPC
//! calls and backoffs.)
//!
//! # Two clocks per destination `d`
//!
//! - **`F'`, confirmed**: the cached frontier `F =
//!   min(sweep_frontier, final_frontier)` (`ChainProgress::expiry_frontier`)
//!   and its block time `ts(F')`. A fact proven by it is final: the entry is
//!   flushed and evicted. It waits for `finalized`, because a block the
//!   confirmed stream read at `safe` can still be replaced (ADR-025).
//! - **`U`, provisional**: the optimistic overlay's coverage clock
//!   (`overlay::coverage_clock`). The overlay's contiguous run joins
//!   `sweep_frontier` (no block lies between it and the run), so every block at
//!   or below `U` was applied by one stream or the other, and a valid relay at
//!   or below `ts(U)` is already in its entry or in the database. If the run is
//!   cut, `expired` waits for `finalized`. A fact proven by `U` is
//!   provisional: the row shows `expired`, but the entry stays in the buffer
//!   (`expired` is terminal, not final), because the overlay reads unsafe
//!   blocks that can be replaced.
//!
//! A provisional expiry is **held** in the queue at its stored deadline. Once
//! `ts(F') > deadline` the job confirms it with a confirmed fact; the entry is
//! then flushed and evicted. A confirmed relay that arrives before that
//! completes the message (the fold decides, and `Completed` beats an earlier
//! `Expired`).
//!
//! # Why the gate is sound
//!
//! The job acts for a destination `d` only when `d`'s catch-up is complete
//! with no open failed block, and `F` is loaded before that check. Every
//! destination block at or below `F` was read by the confirmed stream:
//! realtime up to `F`, catch-up below the realtime start, no failure still
//! open; and it was read again by the finality reader, or checked against the
//! final chain before it was written (ADR-025), so it cannot be replaced. `F`
//! is raised only after the buffer actions of the batches up to it, so a valid
//! relay (execution time at or below `ts(F)`) is already in its
//! entry or in the database. A message whose deadline is strictly before
//! `ts(F)` and which has no relay is therefore past its deadline for good. The
//! gate is checked on every check that has work, and an open result is never
//! cached. `F` is loaded before the failure check because the driver records a
//! failed range before it raises the frontier.
//!
//! Catch-up covers only `[start_block(d), F]`, and a valid relay has
//! `exec_ts >= init_ts`. So candidates are bounded by `init_timestamp >=
//! floor_time(d)`, the block time of `start_block(d)`: a message sent earlier
//! could have been relayed below the scan floor, in a block never read, and
//! stays `initiated`.
//!
//! # The queue
//!
//! `ExpiryQueue` is loaded once at start (`load`: the open `initiated` rows,
//! and the `expired` rows that still have a `pending_messages` entry, as
//! held items) and then kept in step by the buffer-mutation wrappers; the job
//! runs no periodic `SELECT`. It is a hint about when to look, never a
//! decision: the fold over the entry decides every status. A stale item (of a
//! message that completed and was evicted after the load read it as
//! `initiated`) is expected after a start, and is dropped quietly.
//!
//! # Why the job writes through the buffer
//!
//! The status is a fold over the entry's legs (`lifecycle::status`), and the
//! fold sees a relay that was read but is not flushed yet; a direct `UPDATE`
//! of the canonical row would race it, leave the entry in `pending_messages`
//! forever and make the stored status differ from the fold. So the job puts a
//! clock fact into the entry (`alter_existing_durably`) and runs one
//! maintenance cycle: the fold decides. The terminal guard of the upsert keeps
//! `expired` against any later `initiated` flush (a rescan of the source
//! block), and keeps `completed` against an `expired` one.
//!
//! The fact goes in only where it proves expiry now
//! (`Message::prove_clock_expiry`), `F'` first so a row due by `F'` is never
//! made provisional. An entry that cannot expire yet is not versioned on every
//! tick: it is rescheduled in the queue instead.
//!
//! The one direct write is the missing-entry fallback, for an id the queue
//! gave that has no entry in either tier. It reads the stored row and either
//! drops the stale item, expires the row with `F'` and the stored deadline
//! (guarded `UPDATE`), or parks the item as held. It reads only the ids it was
//! given.

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime};
use interchain_indexer_entity::sea_orm_active_enums::MessageStatus;
use sea_orm::{ActiveEnum, ConnectionTrait, DbBackend, Statement};
use thiserror::Error;
use tokio::time::Instant;

use crate::{
    indexer::progress::{CatchupProgress, CheckpointCursors},
    log_stream::block_timestamp,
    message_buffer::Key,
    protocol_metadata::OpInteropEventState,
};

use super::{
    expiry_queue::{Placement, QueueAdjust, Slot},
    indexer::{ChainProgress, RunContext},
    metrics::{
        OP_INTEROP_EXPIRY_CHECKS_TOTAL, OP_INTEROP_EXPIRY_CLOCK_BLOCK,
        OP_INTEROP_EXPIRY_CONFIRMED_TOTAL, OP_INTEROP_EXPIRY_ERRORS_TOTAL,
        OP_INTEROP_EXPIRY_HELD_ITEMS, OP_INTEROP_EXPIRY_QUEUE_ITEMS,
        OP_INTEROP_MESSAGES_EXPIRED_TOTAL,
    },
    overlay::coverage_clock,
    settings::OpInteropIndexerSettings,
    types::{ClockExpiry, Message},
};

/// At most this many ids per destination, per slot, per tick: bounds the
/// maintenance-lock hold of `alter_existing_durably`.
pub(super) const EXPIRY_BATCH: usize = 1000;
/// A closed gate is re-checked after this many `pull_interval_ms` ticks.
pub(super) const GATE_BACKOFF_TICKS: u32 = 5;
/// Rows per page of the start-up load.
const LOAD_PAGE: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrontierTime {
    pub(super) block: u64,
    pub(super) time: NaiveDateTime,
}

/// Per destination, owned by the job's loop.
#[derive(Debug, Default)]
pub(super) struct DestinationState {
    /// `(F', ts(F'))`: the last confirmed and final frontier
    /// (`ChainProgress::expiry_frontier`) whose block time was fetched.
    pub(super) frontier: Option<FrontierTime>,
    /// When `ts(F)` was last requested (success or failure). Paces the RPC;
    /// never a proof.
    pub(super) last_frontier_attempt: Option<Instant>,
    /// No work for this destination before this instant.
    pub(super) backoff_until: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckOutcome {
    Expired,
    Rescheduled,
    Dropped,
    MissingEntry,
}

impl CheckOutcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Rescheduled => "rescheduled",
            Self::Dropped => "dropped",
            Self::MissingEntry => "missing_entry",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CheckReport {
    /// Rows `expired` after the flush, among the ids this check proved.
    pub(super) expired: u64,
    pub(super) confirmed: u64,
    pub(super) rescheduled: u64,
    pub(super) dropped: u64,
    pub(super) missing_entry: u64,
    /// Keys whose single-key alter failed (rescheduled by one interval).
    pub(super) failed_keys: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DestinationOutcome {
    /// A clock exists but nothing is due or held-due.
    Idle,
    /// `F == 0`, a backoff, no usable clock while items exist, a closed gate,
    /// or a missing floor block.
    Gated,
    Checked(CheckReport),
}

/// What one `tick` did, per destination chain.
#[derive(Debug, Default)]
pub(super) struct ExpiryReport {
    pub(super) outcomes: Vec<(i64, DestinationOutcome)>,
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

// --- Pure decisions ---

/// Whether `ts(F)` should be requested now: it is wanted (a held item waits
/// for `F'`, or a due item has no coverage clock), the frontier moved since
/// the cached value, and the last attempt is at least `interval` old.
pub(super) fn needs_frontier_time(
    state: &DestinationState,
    frontier: u64,
    now: Instant,
    interval: std::time::Duration,
    has_held: bool,
    coverage_usable: bool,
    has_due: bool,
) -> bool {
    let wanted = has_held || (!coverage_usable && has_due);
    let moved = state.frontier.is_none_or(|cached| cached.block != frontier);
    let attempt_due = state
        .last_frontier_attempt
        .is_none_or(|last| now.saturating_duration_since(last) >= interval);
    wanted && moved && attempt_due
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BackoffReason {
    GateClosed,
    StepFailed,
}

pub(super) fn backoff_for(
    reason: BackoffReason,
    settings: &OpInteropIndexerSettings,
) -> std::time::Duration {
    match reason {
        BackoffReason::GateClosed => settings.pull_interval_ms * GATE_BACKOFF_TICKS,
        BackoffReason::StepFailed => settings.expiry_check_interval_secs,
    }
}

/// What the fold and the active source say about a due entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DueView {
    pub(super) fold: Option<MessageStatus>,
    /// The active source is `Confirmed` and final.
    pub(super) source_final: bool,
    /// The active source's stored `expiry_deadline`.
    pub(super) deadline: Option<NaiveDateTime>,
    /// The active source's `log.block_timestamp`.
    pub(super) init: Option<NaiveDateTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DueDecision {
    Stale,
    NotFinal,
    NoDeadline,
    BeforeFloor,
    TryProve { deadline: NaiveDateTime },
}

/// The first matching row wins.
pub(super) fn decide_due(view: &DueView, floor: NaiveDateTime) -> DueDecision {
    match (&view.fold, view.source_final, view.deadline, view.init) {
        (fold, ..) if *fold != Some(MessageStatus::Initiated) => DueDecision::Stale,
        (_, false, ..) => DueDecision::NotFinal,
        (_, _, None, _) => DueDecision::NoDeadline,
        // No send time cannot be shown to be at or after the floor.
        (_, _, _, init) if init.is_none_or(|init| init < floor) => DueDecision::BeforeFloor,
        (_, _, Some(deadline), _) => DueDecision::TryProve { deadline },
    }
}

fn due_view(message: &Message) -> DueView {
    let active = message.active_source();
    DueView {
        fold: message.status(),
        source_final: active.is_some_and(|source| {
            source.state == OpInteropEventState::Confirmed && source.finalized
        }),
        deadline: active.and_then(|source| source.expiry_deadline),
        init: active.map(|source| source.log.block_timestamp),
    }
}

/// `time + interval`, saturating to `NaiveDateTime::MAX`.
fn later_by(time: NaiveDateTime, interval: chrono::Duration) -> NaiveDateTime {
    time.checked_add_signed(interval)
        .unwrap_or(NaiveDateTime::MAX)
}

/// The inputs of one due batch.
#[derive(Clone, Copy, Debug)]
pub(super) struct DueInputs {
    pub(super) floor: NaiveDateTime,
    pub(super) fact_f: Option<ClockExpiry>,
    pub(super) fact_u: Option<ClockExpiry>,
    /// The time of the clock the batch was taken against.
    pub(super) clock_time: NaiveDateTime,
    pub(super) interval: chrono::Duration,
}

/// The mutator of the due batch: `(changed, adjust, outcome)`. Every checked
/// id leaves the due prefix of this clock: it is removed, held, or moved to a
/// time that is not before `clock_time`.
pub(super) fn check_due(
    message: &mut Message,
    inputs: &DueInputs,
) -> (bool, QueueAdjust, CheckOutcome) {
    match decide_due(&due_view(message), inputs.floor) {
        DueDecision::Stale => (false, QueueAdjust::Follow, CheckOutcome::Dropped),
        DueDecision::NotFinal => (
            false,
            QueueAdjust::Reschedule(later_by(inputs.clock_time, inputs.interval)),
            CheckOutcome::Rescheduled,
        ),
        DueDecision::NoDeadline | DueDecision::BeforeFloor => {
            (false, QueueAdjust::Remove, CheckOutcome::Dropped)
        }
        DueDecision::TryProve { deadline } => {
            // `F'` first: a row due by `F'` is never made provisional.
            let proved = inputs
                .fact_f
                .is_some_and(|fact| message.prove_clock_expiry(fact))
                || inputs
                    .fact_u
                    .is_some_and(|fact| message.prove_clock_expiry(fact));
            if proved {
                (true, QueueAdjust::Follow, CheckOutcome::Expired)
            } else {
                (
                    false,
                    QueueAdjust::Reschedule(deadline.max(inputs.clock_time)),
                    CheckOutcome::Rescheduled,
                )
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeldOutcome {
    Confirmed,
    Rescheduled,
    Other,
}

/// The mutator of the held batch, with the confirmed fact only.
pub(super) fn check_held(
    message: &mut Message,
    fact_f: ClockExpiry,
) -> (bool, QueueAdjust, HeldOutcome) {
    // H1: already final and unflushed. `changed` forces the flush and the
    // eviction even when a restored snapshot was clean.
    if message.expiry_is_final() || message.prove_clock_expiry(fact_f) {
        // H1 / H2.
        return (true, QueueAdjust::Follow, HeldOutcome::Confirmed);
    }
    if message.status() == Some(MessageStatus::Expired) {
        // H3: provisional and not yet provable by `F'`.
        let adjust = message
            .active_source()
            .and_then(|source| source.expiry_deadline)
            .map_or(QueueAdjust::Follow, |deadline| {
                QueueAdjust::Reschedule(deadline.max(fact_f.frontier_timestamp))
            });
        return (false, adjust, HeldOutcome::Rescheduled);
    }
    // H4: a relay arrived, `Initiated`, `Invalidated`...: `sync` follows.
    (false, QueueAdjust::Follow, HeldOutcome::Other)
}

/// A stored row, as the missing-entry fallback reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StoredRow {
    /// `status::text`.
    pub(super) status: String,
    pub(super) stats_processed: i16,
    pub(super) dst_chain_id: Option<i64>,
    pub(super) init_timestamp: NaiveDateTime,
    pub(super) deadline: Option<NaiveDateTime>,
    /// `COALESCE(source.safety, 'confirmed')`.
    pub(super) safety: String,
    /// The source block is at or below the final frontier of its chain; a row
    /// without a source block counts as final.
    pub(super) source_final: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MissingDecision {
    Stale,
    Never,
    SourceNotFinal,
    Expire,
    ParkHeld { dst: i64, deadline: NaiveDateTime },
}

/// What to do with an id that has no entry in either tier.
pub(super) fn missing_entry_decision(
    row: Option<&StoredRow>,
    floor: NaiveDateTime,
    ts_f: Option<NaiveDateTime>,
) -> MissingDecision {
    let Some(row) = row.filter(|row| {
        row.status == MessageStatus::Initiated.to_value() && row.stats_processed == 0
    }) else {
        return MissingDecision::Stale;
    };
    let (Some(dst), Some(deadline)) = (row.dst_chain_id, row.deadline) else {
        return MissingDecision::Never;
    };
    match () {
        _ if row.init_timestamp < floor => MissingDecision::Never,
        _ if row.safety != OpInteropEventState::Confirmed.as_str() || !row.source_final => {
            MissingDecision::SourceNotFinal
        }
        _ if ts_f.is_some_and(|ts_f| deadline < ts_f) => MissingDecision::Expire,
        _ => MissingDecision::ParkHeld { dst, deadline },
    }
}

/// Records `value` for `id` only if there is none: a mutator may run twice for
/// a key (in a failed batch, then alone), and the first run decides.
pub(super) fn record_first<T>(map: &Mutex<HashMap<i64, T>>, id: i64, value: T) {
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(id)
        .or_insert(value);
}

fn take_recorded<T>(map: Mutex<HashMap<i64, T>>) -> HashMap<i64, T> {
    map.into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// --- The loop ---

/// What the start-up load placed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LoadReport {
    pub(super) items: u64,
    pub(super) held: u64,
    pub(super) skipped: u64,
}

/// The job of one bridge. Loads the queue until it succeeds, then ticks every
/// `pull_interval_ms` (`MissedTickBehavior::Delay`) until the stop, at which
/// it returns.
pub(super) async fn run(ctx: RunContext) {
    loop {
        if ctx.stop.is_cancelled() {
            return;
        }
        match load(&ctx).await {
            Ok(_) => break,
            Err(err) => {
                tracing::warn!(
                    err = ?err,
                    bridge_id = ctx.bridge_id,
                    "OP interop expiry queue load failed"
                );
                count_error(&ctx, None, "load");
                let wait = tokio::time::sleep(ctx.settings.expiry_check_interval_secs);
                if ctx.stop.run_until_cancelled(wait).await.is_none() {
                    return;
                }
            }
        }
    }
    let mut interval = tokio::time::interval(ctx.settings.pull_interval_ms);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut states: HashMap<i64, DestinationState> = HashMap::new();
    loop {
        if ctx
            .stop
            .run_until_cancelled(interval.tick())
            .await
            .is_none()
        {
            return;
        }
        tick(&ctx, &mut states, Instant::now()).await;
    }
}

/// One tick: every chain of the bridge as a destination. Never returns an
/// error: a failure is logged, counted by `stage`, and the next chain goes on.
pub(super) async fn tick(
    ctx: &RunContext,
    states: &mut HashMap<i64, DestinationState>,
    now: Instant,
) -> ExpiryReport {
    let mut report = ExpiryReport::default();
    for chain in &ctx.chains {
        if ctx.stop.is_cancelled() {
            break;
        }
        let chain_id = chain.chain_id;
        let state = states.entry(chain_id).or_default();
        match check_destination(ctx, state, chain_id, EXPIRY_BATCH, now).await {
            Ok(outcome) => report.outcomes.push((chain_id, outcome)),
            Err(err) => {
                tracing::warn!(
                    err = ?err.source,
                    bridge_id = ctx.bridge_id,
                    chain_id,
                    stage = err.stage,
                    "OP interop expiry failed"
                );
                count_error(ctx, Some(chain_id), err.stage);
                report.failures.push((chain_id, err.stage));
            }
        }
    }
    report
}

fn count_error(ctx: &RunContext, chain_id: Option<i64>, stage: &str) {
    let chain_id = chain_id.map(|id| id.to_string()).unwrap_or_default();
    OP_INTEROP_EXPIRY_ERRORS_TOTAL
        .with_label_values(&[&ctx.bridge_id.to_string(), &chain_id, stage])
        .inc();
}

fn set_backoff(
    ctx: &RunContext,
    state: &mut DestinationState,
    now: Instant,
    reason: BackoffReason,
) {
    let wait = backoff_for(reason, &ctx.settings);
    state.backoff_until = Some(now.checked_add(wait).unwrap_or(now));
}

fn label_pair(ctx: &RunContext, chain_id: i64) -> [String; 2] {
    [ctx.bridge_id.to_string(), chain_id.to_string()]
}

/// One check of destination `d`; see the module doc.
pub(super) async fn check_destination(
    ctx: &RunContext,
    state: &mut DestinationState,
    d: i64,
    batch: usize,
    now: Instant,
) -> Result<DestinationOutcome, ExpiryError> {
    let bridge_id = ctx.bridge_id;
    let interval_std = ctx.settings.expiry_check_interval_secs;
    let interval = chrono::Duration::from_std(interval_std).unwrap_or(chrono::Duration::MAX);

    // 1. Clocks. Both frontiers are loaded BEFORE the gate's failure check, and
    // the overlay run after them: the driver records a failed range first and
    // raises `sweep_frontier` only after that, and the run joins that
    // `sweep_frontier`. `F` is its minimum with the final frontier.
    let Some(progress) = ctx.progress.get(&d) else {
        return Ok(DestinationOutcome::Gated);
    };
    let sweep_frontier = progress
        .sweep_frontier
        .load(std::sync::atomic::Ordering::SeqCst);
    let frontier = progress.expiry_frontier();
    let coverage = coverage_clock(sweep_frontier, progress.overlay_run());
    let labels = label_pair(ctx, d);
    let label_refs = [labels[0].as_str(), labels[1].as_str()];
    let (due_count, held_count) = ctx.expiry.counts(d);
    OP_INTEROP_EXPIRY_QUEUE_ITEMS
        .with_label_values(&label_refs)
        .set(i64::try_from(due_count).unwrap_or(i64::MAX));
    OP_INTEROP_EXPIRY_HELD_ITEMS
        .with_label_values(&label_refs)
        .set(i64::try_from(held_count).unwrap_or(i64::MAX));
    if sweep_frontier == 0 || state.backoff_until.is_some_and(|until| until > now) {
        return Ok(DestinationOutcome::Gated);
    }

    // 2. `ts(F)`.
    if needs_frontier_time(
        state,
        frontier,
        now,
        interval_std,
        ctx.expiry.has(d, Slot::Held),
        coverage.is_some(),
        ctx.expiry.has(d, Slot::Due),
    ) {
        state.last_frontier_attempt = Some(now);
        let time = block_time(ctx, d, frontier);
        let Some(time) = ctx.stop.run_until_cancelled(time).await else {
            return Ok(DestinationOutcome::Gated);
        };
        match time {
            Ok(Some(time)) => {
                state.frontier = Some(FrontierTime {
                    block: frontier,
                    time,
                });
            }
            Ok(None) => {
                tracing::debug!(
                    bridge_id,
                    chain_id = d,
                    frontier_block = frontier,
                    "OP interop expiry: the destination node has no frontier block yet"
                );
            }
            Err(err) if coverage.is_none() && state.frontier.is_none() => {
                Err(at("head")(err))?;
            }
            Err(err) => {
                tracing::warn!(
                    err = ?err,
                    bridge_id,
                    chain_id = d,
                    frontier_block = frontier,
                    "OP interop expiry could not fetch the frontier time"
                );
                count_error(ctx, Some(d), "head");
            }
        }
    }

    // 3. What is due.
    let (clock_block, clock_time, provisional) = match (coverage, state.frontier) {
        (Some((block, time)), _) => (block, time, true),
        (None, Some(cached)) => (cached.block, cached.time, false),
        (None, None) => {
            return Ok(
                if ctx.expiry.has(d, Slot::Due) || ctx.expiry.has(d, Slot::Held) {
                    DestinationOutcome::Gated
                } else {
                    DestinationOutcome::Idle
                },
            );
        }
    };
    // The clock this check selects by, after the `F'` refresh: a tick skipped
    // by a backoff or with no clock keeps the last value.
    OP_INTEROP_EXPIRY_CLOCK_BLOCK
        .with_label_values(&label_refs)
        .set(i64::try_from(clock_block).unwrap_or(i64::MAX));
    let due = ctx.expiry.take(d, Slot::Due, clock_time, batch);
    let held = state.frontier.map_or_else(Vec::new, |cached| {
        ctx.expiry.take(d, Slot::Held, cached.time, batch)
    });
    if due.is_empty() && held.is_empty() {
        return Ok(DestinationOutcome::Idle);
    }

    // 4. Gate, after the load of `F`; an open result is never cached.
    match destination_is_complete(ctx, d).await {
        Err(err) => {
            set_backoff(ctx, state, now, BackoffReason::StepFailed);
            Err(at("gate")(err))?;
        }
        Ok(false) => {
            tracing::debug!(
                bridge_id,
                chain_id = d,
                "OP interop expiry waits for the destination catch-up"
            );
            set_backoff(ctx, state, now, BackoffReason::GateClosed);
            return Ok(DestinationOutcome::Gated);
        }
        Ok(true) => {}
    }

    // 5. The scan floor.
    let floor = floor_time(ctx, d, progress);
    let Some(floor) = ctx.stop.run_until_cancelled(floor).await else {
        return Ok(DestinationOutcome::Gated);
    };
    let floor = match floor {
        Err(err) => {
            set_backoff(ctx, state, now, BackoffReason::StepFailed);
            Err(at("head")(err))?
        }
        Ok(None) => {
            tracing::debug!(
                bridge_id,
                chain_id = d,
                "OP interop expiry: the destination node has no start block"
            );
            set_backoff(ctx, state, now, BackoffReason::StepFailed);
            return Ok(DestinationOutcome::Gated);
        }
        Ok(Some(floor)) => floor,
    };

    // 6. The facts.
    let fact_f = state.frontier.map(|cached| ClockExpiry {
        frontier_block: cached.block,
        frontier_timestamp: cached.time,
        provisional: false,
    });
    let fact_u = coverage.map(|(block, time)| ClockExpiry {
        frontier_block: block,
        frontier_timestamp: time,
        provisional: true,
    });
    let ts_f = state.frontier.map(|cached| cached.time);
    let mut report = CheckReport::default();
    let mut missing: Vec<i64> = Vec::new();
    let mut any_existing = false;

    // 7. The due batch.
    let inputs = DueInputs {
        floor,
        fact_f,
        fact_u,
        clock_time,
        interval,
    };
    let due_outcomes: Mutex<HashMap<i64, CheckOutcome>> = Mutex::default();
    let due_mutator = |message: &mut Message| {
        let (changed, adjust, outcome) = check_due(message, &inputs);
        if let Some(id) = message.message_id(bridge_id) {
            record_first(&due_outcomes, id, outcome);
        }
        (changed, adjust)
    };
    let (existing, failed) =
        alter_batch(ctx, d, Slot::Due, &due, &due_mutator, clock_time, interval)
            .await
            .map_err(|err| {
                set_backoff(ctx, state, now, BackoffReason::StepFailed);
                at("alter")(err)
            })?;
    any_existing |= !existing.is_empty();
    report.failed_keys += failed.len() as u64;
    missing.extend(
        due.iter()
            .filter(|id| !existing.contains(id) && !failed.contains(id)),
    );

    // 8. The held batch.
    let held_outcomes: Mutex<HashMap<i64, HeldOutcome>> = Mutex::default();
    if let (Some(fact_f), Some(cached)) = (fact_f, state.frontier) {
        let held_mutator = |message: &mut Message| {
            let (changed, adjust, outcome) = check_held(message, fact_f);
            if let Some(id) = message.message_id(bridge_id) {
                record_first(&held_outcomes, id, outcome);
            }
            (changed, adjust)
        };
        let (existing, failed) = alter_batch(
            ctx,
            d,
            Slot::Held,
            &held,
            &held_mutator,
            cached.time,
            interval,
        )
        .await
        .map_err(|err| {
            set_backoff(ctx, state, now, BackoffReason::StepFailed);
            at("alter")(err)
        })?;
        any_existing |= !existing.is_empty();
        report.failed_keys += failed.len() as u64;
        missing.extend(
            held.iter()
                .filter(|id| !existing.contains(id) && !failed.contains(id)),
        );
    }
    let due_outcomes = take_recorded(due_outcomes);
    let held_outcomes = take_recorded(held_outcomes);

    // 9. Ids with no entry.
    let mut updated: Vec<i64> = Vec::new();
    if !missing.is_empty() {
        let fallback = resolve_missing(ctx, d, &missing, floor, ts_f)
            .await
            .map_err(|err| {
                set_backoff(ctx, state, now, BackoffReason::StepFailed);
                at("missing_entry")(err)
            })?;
        report.dropped += fallback.stale;
        report.missing_entry += fallback.unexpected;
        updated = fallback.expired;
    }

    // 10. One maintenance cycle.
    let flushed = if any_existing || !updated.is_empty() {
        ctx.buffer
            .run()
            .await
            .context("failed to flush the expired OP interop entries")
    } else {
        Ok(())
    };
    if let Err(err) = flushed {
        set_backoff(ctx, state, now, BackoffReason::StepFailed);
        Err(at("flush")(err))?;
    }

    // 11. Count and report.
    let mut proved: Vec<i64> = due_outcomes
        .iter()
        .filter(|(_, outcome)| **outcome == CheckOutcome::Expired)
        .map(|(id, _)| *id)
        .collect();
    proved.extend(updated);
    if !proved.is_empty() {
        report.expired = count_expired(ctx, &proved).await.map_err(at("flush"))?;
    }
    for outcome in due_outcomes.values() {
        match outcome {
            CheckOutcome::Rescheduled => report.rescheduled += 1,
            CheckOutcome::Dropped => report.dropped += 1,
            CheckOutcome::Expired | CheckOutcome::MissingEntry => {}
        }
    }
    for outcome in held_outcomes.values() {
        match outcome {
            HeldOutcome::Confirmed => report.confirmed += 1,
            HeldOutcome::Rescheduled => report.rescheduled += 1,
            HeldOutcome::Other => {}
        }
    }
    let proved_count = due_outcomes
        .values()
        .filter(|outcome| **outcome == CheckOutcome::Expired)
        .count() as u64;
    for (outcome, count) in [
        (CheckOutcome::Expired, proved_count),
        (CheckOutcome::Rescheduled, report.rescheduled),
        (CheckOutcome::Dropped, report.dropped),
        (CheckOutcome::MissingEntry, report.missing_entry),
    ] {
        if count > 0 {
            OP_INTEROP_EXPIRY_CHECKS_TOTAL
                .with_label_values(&[&labels[0], &labels[1], outcome.as_str()])
                .inc_by(count);
        }
    }
    if report.confirmed > 0 {
        OP_INTEROP_EXPIRY_CONFIRMED_TOTAL
            .with_label_values(&label_refs)
            .inc_by(report.confirmed);
    }
    if report.expired > 0 {
        OP_INTEROP_MESSAGES_EXPIRED_TOTAL
            .with_label_values(&label_refs)
            .inc_by(report.expired);
        tracing::info!(
            bridge_id,
            chain_id = d,
            expired = report.expired,
            clock_block,
            clock_timestamp = %clock_time,
            provisional,
            "OP interop messages expired"
        );
    }
    Ok(DestinationOutcome::Checked(report))
}

/// Runs `mutator` over `ids` through the queue's wrapper. On a batch error (a
/// poisoned pending payload, a `u16` version overflow, a DB error), retries
/// the keys one at a time, so one bad entry never blocks its destination.
/// Returns `(existing ids, failed ids)`; a failed id is rescheduled to
/// `base + interval`.
async fn alter_batch<F>(
    ctx: &RunContext,
    d: i64,
    slot: Slot,
    ids: &[i64],
    mutator: &F,
    base: NaiveDateTime,
    interval: chrono::Duration,
) -> Result<(Vec<i64>, Vec<i64>)>
where
    F: Fn(&mut Message) -> (bool, QueueAdjust) + Sync,
{
    if ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let key_bridge_id = i16::try_from(ctx.bridge_id).context("bridge_id out of range")?;
    let keys: Vec<Key> = ids.iter().map(|id| Key::new(*id, key_bridge_id)).collect();
    let stage = match slot {
        Slot::Due => "alter",
        Slot::Held => "confirm",
    };
    let batch_err = match ctx
        .expiry
        .alter_existing_durably(&ctx.buffer, &keys, mutator)
        .await
    {
        Ok(existing) => {
            return Ok((existing.iter().map(|key| key.message_id).collect(), vec![]));
        }
        Err(err) => err,
    };
    tracing::warn!(
        err = ?batch_err,
        bridge_id = ctx.bridge_id,
        chain_id = d,
        keys = ?ids,
        "OP interop expiry batch failed; retrying the keys one at a time"
    );
    let mut existing = Vec::new();
    let mut failed = Vec::new();
    for key in &keys {
        match ctx
            .expiry
            .alter_existing_durably(&ctx.buffer, std::slice::from_ref(key), mutator)
            .await
        {
            Ok(found) => existing.extend(found.iter().map(|key| key.message_id)),
            Err(err) => {
                tracing::debug!(
                    err = ?err,
                    bridge_id = ctx.bridge_id,
                    chain_id = d,
                    message_id = key.message_id,
                    "OP interop expiry could not alter one entry"
                );
                failed.push(key.message_id);
            }
        }
    }
    // Every failed key moves one interval on, even when all of them failed:
    // the count cannot tell a shared cause from one bad entry alone in its
    // batch, and an item left in the due prefix would fail every pass and stop
    // the held batch. A database that cannot be read failed the gate earlier
    // in this pass and backed the destination off; one that cannot be written
    // retries each key once per interval, the cadence of a backoff.
    if !failed.is_empty() {
        tracing::warn!(
            bridge_id = ctx.bridge_id,
            chain_id = d,
            failed = failed.len(),
            message_ids = ?failed,
            "OP interop expiry could not alter some entries; rescheduling them"
        );
    }
    for id in &failed {
        count_error(ctx, Some(d), stage);
        ctx.expiry.reschedule(*id, later_by(base, interval));
    }
    Ok((existing, failed))
}

// --- The missing-entry fallback ---

#[derive(Debug, Default)]
struct FallbackReport {
    stale: u64,
    unexpected: u64,
    /// Ids the guarded `UPDATE` was run for.
    expired: Vec<i64>,
}

/// Decides and acts for the ids that have no entry in either tier. Reads only
/// the rows of the ids it was given.
async fn resolve_missing(
    ctx: &RunContext,
    d: i64,
    ids: &[i64],
    floor: NaiveDateTime,
    ts_f: Option<NaiveDateTime>,
) -> Result<FallbackReport> {
    let rows = select_stored(ctx, ids).await?;
    let mut report = FallbackReport::default();
    let mut to_expire: Vec<i64> = Vec::new();
    let mut warned: Vec<(i64, &'static str)> = Vec::new();
    for id in ids {
        match missing_entry_decision(rows.get(id), floor, ts_f) {
            MissingDecision::Stale => {
                // After every restart a few are expected: an evicted message.
                tracing::debug!(
                    bridge_id = ctx.bridge_id,
                    chain_id = d,
                    message_id = id,
                    "OP interop expiry dropped a stale queue item"
                );
                ctx.expiry.remove(*id);
                report.stale += 1;
            }
            MissingDecision::Never => {
                ctx.expiry.remove(*id);
                warned.push((*id, "never"));
            }
            MissingDecision::SourceNotFinal => {
                ctx.expiry.remove(*id);
                warned.push((*id, "source_not_final"));
            }
            MissingDecision::Expire => {
                to_expire.push(*id);
                warned.push((*id, "expire"));
            }
            MissingDecision::ParkHeld { dst, deadline } => {
                ctx.expiry.place(
                    *id,
                    Placement {
                        dst,
                        at: deadline,
                        slot: Slot::Held,
                    },
                );
                warned.push((*id, "park_held"));
            }
        }
    }
    if !to_expire.is_empty()
        && let Some(ts_f) = ts_f
    {
        expire_rows_directly(ctx, &to_expire, floor, ts_f).await?;
        for id in &to_expire {
            ctx.expiry.remove(*id);
        }
        report.expired = to_expire;
    }
    report.unexpected = warned.len() as u64;
    if !warned.is_empty() {
        tracing::warn!(
            bridge_id = ctx.bridge_id,
            chain_id = d,
            messages = ?warned,
            "OP interop messages due have no buffer entry"
        );
        for _ in &warned {
            count_error(ctx, Some(d), "missing_entry");
        }
    }
    Ok(report)
}

async fn select_stored(ctx: &RunContext, ids: &[i64]) -> Result<HashMap<i64, StoredRow>> {
    let sql = format!(
        r"SELECT id, status::text AS status, stats_processed, dst_chain_id, init_timestamp,
       ((protocol_metadata #>> '{{op_interop,expiry_deadline}}')::timestamptz AT TIME ZONE 'UTC') AS deadline,
       COALESCE(protocol_metadata #>> '{{op_interop,source,safety}}', '{confirmed}') AS safety,
       src_chain_id,
       (protocol_metadata #>> '{{op_interop,source,block_number}}')::bigint AS source_block
FROM crosschain_messages
WHERE bridge_id = $1 AND id = ANY($2)",
        confirmed = OpInteropEventState::Confirmed.as_str(),
    );
    let rows = ctx
        .db
        .db
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            [ctx.bridge_id.into(), ids.to_vec().into()],
        ))
        .await
        .with_context(|| {
            format!(
                "failed to read the OP interop rows without a buffer entry (bridge {})",
                ctx.bridge_id
            )
        })?;
    rows.iter()
        .map(|row| {
            let id: i64 = row
                .try_get("", "id")
                .context("failed to read a message id")?;
            let src_chain_id: i64 = row
                .try_get("", "src_chain_id")
                .context("failed to read a source chain")?;
            let source_block: Option<i64> = row
                .try_get("", "source_block")
                .context("failed to read a source block")?;
            let final_frontier = ctx
                .progress
                .get(&src_chain_id)
                .map_or(0, ChainProgress::final_frontier);
            let source_final = source_block.is_none_or(|block| {
                u64::try_from(block).is_ok_and(|block| block <= final_frontier)
            });
            Ok((
                id,
                StoredRow {
                    source_final,
                    status: row
                        .try_get("", "status")
                        .context("failed to read a message status")?,
                    stats_processed: row
                        .try_get("", "stats_processed")
                        .context("failed to read stats_processed")?,
                    dst_chain_id: row
                        .try_get("", "dst_chain_id")
                        .context("failed to read a destination chain")?,
                    init_timestamp: row
                        .try_get("", "init_timestamp")
                        .context("failed to read a message send time")?,
                    deadline: row
                        .try_get("", "deadline")
                        .context("failed to read a message deadline")?,
                    safety: row
                        .try_get("", "safety")
                        .context("failed to read a source safety")?,
                },
            ))
        })
        .collect()
}

/// The fallback's one direct write. The guards repeat the decision, so a row
/// that changed concurrently is not touched. The finality of the source is
/// decided before the call and cannot be lost: the frontier only rises.
async fn expire_rows_directly(
    ctx: &RunContext,
    ids: &[i64],
    floor: NaiveDateTime,
    ts_f: NaiveDateTime,
) -> Result<()> {
    let sql = format!(
        r"UPDATE crosschain_messages SET status = $3::message_status
WHERE bridge_id = $1 AND id = ANY($2)
  AND status::text = $4 AND stats_processed = 0
  AND init_timestamp >= $5
  AND (protocol_metadata #>> '{{op_interop,expiry_deadline}}')::timestamptz < $6
  AND COALESCE(protocol_metadata #>> '{{op_interop,source,safety}}', '{confirmed}') = '{confirmed}'
RETURNING id",
        confirmed = OpInteropEventState::Confirmed.as_str(),
    );
    ctx.db
        .db
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            [
                ctx.bridge_id.into(),
                ids.to_vec().into(),
                MessageStatus::Expired.to_value().into(),
                MessageStatus::Initiated.to_value().into(),
                floor.into(),
                ts_f.and_utc().into(),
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

// --- The start-up load ---

/// Loads the queue once: the open `initiated` rows as due items, and the
/// `expired` rows that still have a pending entry as held items. Places only
/// where there is no item yet, so a hook that already placed one wins.
pub(super) async fn load(ctx: &RunContext) -> Result<LoadReport> {
    load_paged(ctx, LOAD_PAGE).await
}

/// [`load`] with an explicit page size.
async fn load_paged(ctx: &RunContext, page: i64) -> Result<LoadReport> {
    let started = Instant::now();
    let mut report = LoadReport::default();
    let mut skipped_chains: HashSet<i64> = HashSet::new();
    let configured: HashSet<i64> = ctx.chains.iter().map(|chain| chain.chain_id).collect();

    // Query 1: paged keyset over `crosschain_messages_bridge_ts_idx`. The
    // first page has no keyset condition and the next ones a plain row
    // comparison: an OR-expanded keyset is a filter, not an index range.
    let select = format!(
        r"SELECT id, dst_chain_id, init_timestamp
FROM crosschain_messages
WHERE bridge_id = $1 AND status = '{initiated}' AND stats_processed = 0",
        initiated = MessageStatus::Initiated.to_value(),
    );
    let first_sql = format!("{select}\nORDER BY init_timestamp, id\nLIMIT $2");
    let next_sql = format!(
        "{select}\n  AND (init_timestamp, id) > ($2::timestamp, $3::bigint)\nORDER BY init_timestamp, id\nLIMIT $4"
    );
    let mut after: Option<(NaiveDateTime, i64)> = None;
    loop {
        let statement = match after {
            None => Statement::from_sql_and_values(
                DbBackend::Postgres,
                first_sql.clone(),
                [ctx.bridge_id.into(), page.into()],
            ),
            Some((init, id)) => Statement::from_sql_and_values(
                DbBackend::Postgres,
                next_sql.clone(),
                [ctx.bridge_id.into(), init.into(), id.into(), page.into()],
            ),
        };
        let rows = ctx
            .db
            .db
            .query_all(statement)
            .await
            .context("failed to load the open OP interop messages")?;
        for row in &rows {
            let (id, dst, init) = read_load_row(row)?;
            after = Some((init, id));
            match place_loaded(ctx, &configured, id, dst, init, Slot::Due) {
                Some(()) => report.items += 1,
                None => {
                    report.skipped += 1;
                    skipped_chains.extend(dst);
                }
            }
        }
        if (rows.len() as i64) < page {
            break;
        }
    }

    // Query 2: the held rebuild, driven from `pending_messages`.
    let sql = format!(
        r"SELECT m.id, m.dst_chain_id, m.init_timestamp
FROM pending_messages p
JOIN crosschain_messages m ON m.id = p.message_id AND m.bridge_id = p.bridge_id
WHERE p.bridge_id = $1 AND m.status = '{expired}'",
        expired = MessageStatus::Expired.to_value(),
    );
    let rows = ctx
        .db
        .db
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            [ctx.bridge_id.into()],
        ))
        .await
        .context("failed to load the provisionally expired OP interop messages")?;
    for row in &rows {
        let (id, dst, init) = read_load_row(row)?;
        match place_loaded(ctx, &configured, id, dst, init, Slot::Held) {
            Some(()) => report.held += 1,
            None => {
                report.skipped += 1;
                skipped_chains.extend(dst);
            }
        }
    }

    if report.skipped > 0 {
        let mut chain_ids: Vec<i64> = skipped_chains.into_iter().collect();
        chain_ids.sort_unstable();
        tracing::warn!(
            bridge_id = ctx.bridge_id,
            skipped = report.skipped,
            chain_ids = ?chain_ids,
            "OP interop expiry load skipped rows with no configured destination"
        );
    }
    tracing::info!(
        bridge_id = ctx.bridge_id,
        items = report.items,
        held = report.held,
        skipped = report.skipped,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "OP interop expiry queue loaded"
    );
    Ok(report)
}

fn read_load_row(row: &sea_orm::QueryResult) -> Result<(i64, Option<i64>, NaiveDateTime)> {
    Ok((
        row.try_get("", "id")
            .context("failed to read a message id")?,
        row.try_get("", "dst_chain_id")
            .context("failed to read a destination chain")?,
        row.try_get("", "init_timestamp")
            .context("failed to read a message send time")?,
    ))
}

/// `Some(())` when the row was placed (or already had an item); `None` when it
/// is skipped: no or an unconfigured destination, or a time out of range.
fn place_loaded(
    ctx: &RunContext,
    configured: &HashSet<i64>,
    id: i64,
    dst: Option<i64>,
    init: NaiveDateTime,
    slot: Slot,
) -> Option<()> {
    let dst = dst.filter(|dst| configured.contains(dst))?;
    let at = ctx.expiry.due_time(init)?;
    ctx.expiry.place_if_absent(id, Placement { dst, at, slot });
    Some(())
}

// --- Destination reads ---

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
    use std::{sync::Arc, time::Duration};

    use alloy::{
        primitives::{B256, U256},
        rpc::types::Log,
    };
    use interchain_indexer_entity::{
        bridges, chains, crosschain_messages, indexer_checkpoints, indexer_failures,
        pending_messages,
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
                expiry_queue::ExpiryQueue,
                indexer::{
                    OpInteropIndexer,
                    tests::{
                        BRIDGE_ID, DESTINATION, SOURCE, feed, feed_overlay, in_block, message_0,
                        messages, new_buffer, op_interop, pending_count, run_context, send_batch,
                        setup,
                    },
                },
                overlay::OverlayRun,
                test_fixtures::{relay_logs, send_calls},
                types::{DestinationLeg, LogRef, SourceLeg},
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
    /// The default `expiry_check_interval_secs`.
    const INTERVAL: i64 = 60;

    fn utc(secs: i64) -> NaiveDateTime {
        DateTime::from_timestamp(secs, 0).unwrap().naive_utc()
    }

    // --- Unit tests: pure decisions ---

    fn confirmed_fact(secs: i64) -> ClockExpiry {
        ClockExpiry {
            frontier_block: 10,
            frontier_timestamp: utc(secs),
            provisional: false,
        }
    }

    fn provisional_fact(secs: i64) -> ClockExpiry {
        ClockExpiry {
            provisional: true,
            ..confirmed_fact(secs)
        }
    }

    fn log_ref(byte: u8, secs: i64) -> LogRef {
        LogRef {
            chain_id: 1,
            block_number: u64::from(byte),
            block_hash: B256::repeat_byte(byte),
            block_timestamp: utc(secs),
            transaction_hash: B256::repeat_byte(byte),
            log_index: 0,
        }
    }

    fn source_leg(state: OpInteropEventState, deadline: Option<i64>) -> SourceLeg {
        SourceLeg {
            log: log_ref(1, 1_000),
            destination_chain_id: 7,
            nonce: U256::ZERO,
            sender: Default::default(),
            target: Default::default(),
            message: Default::default(),
            message_hash: B256::repeat_byte(0xAA),
            payload_hash: B256::repeat_byte(1),
            state,
            expiry_deadline: deadline.map(utc),
            finalized: true,
        }
    }

    fn relay_leg(state: OpInteropEventState) -> DestinationLeg {
        DestinationLeg {
            log: log_ref(2, 2_000),
            source_chain_id: 1,
            nonce: U256::ZERO,
            message_hash: B256::repeat_byte(0xAA),
            return_data_hash: B256::ZERO,
            executing: None,
            executing_candidates: vec![],
            relay_eth: None,
            state,
            finalized: true,
        }
    }

    fn message_with(source: SourceLeg) -> Message {
        Message {
            sources: vec![source],
            ..Default::default()
        }
    }

    fn view(deadline: Option<i64>, init: i64) -> DueView {
        DueView {
            fold: Some(MessageStatus::Initiated),
            source_final: true,
            deadline: deadline.map(utc),
            init: Some(utc(init)),
        }
    }

    #[test]
    fn test_decide_due_table() {
        let floor = utc(500);
        // 1: the fold is not `initiated`.
        for fold in [
            None,
            Some(MessageStatus::Completed),
            Some(MessageStatus::Expired),
            Some(MessageStatus::PendingFinality),
            Some(MessageStatus::Invalidated),
        ] {
            let stale = DueView {
                fold,
                ..view(Some(2_000), 1_000)
            };
            assert_eq!(decide_due(&stale, floor), DueDecision::Stale);
        }
        // 2: a provisional source.
        let unconfirmed = DueView {
            source_final: false,
            ..view(Some(2_000), 1_000)
        };
        assert_eq!(decide_due(&unconfirmed, floor), DueDecision::NotFinal);
        // 3: no deadline.
        assert_eq!(
            decide_due(&view(None, 1_000), floor),
            DueDecision::NoDeadline
        );
        // 4: sent before the floor; at the floor is bounded.
        assert_eq!(
            decide_due(&view(Some(2_000), 499), floor),
            DueDecision::BeforeFloor
        );
        assert_eq!(
            decide_due(&view(Some(2_000), 500), floor),
            DueDecision::TryProve {
                deadline: utc(2_000)
            }
        );
        // 1 beats 2, 2 beats 3, 3 beats 4.
        let all = DueView {
            fold: Some(MessageStatus::Completed),
            source_final: false,
            deadline: None,
            init: Some(utc(1)),
        };
        assert_eq!(decide_due(&all, floor), DueDecision::Stale);
        let unconfirmed_no_deadline = DueView {
            fold: Some(MessageStatus::Initiated),
            ..all.clone()
        };
        assert_eq!(
            decide_due(&unconfirmed_no_deadline, floor),
            DueDecision::NotFinal
        );
        let confirmed_no_deadline = DueView {
            source_final: true,
            ..unconfirmed_no_deadline
        };
        assert_eq!(
            decide_due(&confirmed_no_deadline, floor),
            DueDecision::NoDeadline
        );
    }

    /// Every checked id leaves the due prefix of its clock: removed, held, or
    /// moved to a time that is not before `clock_time`.
    #[test]
    fn test_decide_due_every_checked_id_leaves_the_prefix() {
        let clock = 10_000;
        let interval = chrono::Duration::seconds(INTERVAL);
        for deadline in [clock - 100, clock - 1, clock, clock + 1, clock + 100] {
            for (source_state, fact_secs) in [
                (OpInteropEventState::Confirmed, clock),
                (OpInteropEventState::Provisional, clock),
                (OpInteropEventState::Confirmed, clock - 200),
            ] {
                let mut message = message_with(source_leg(source_state, Some(deadline)));
                message.sources[0].log.block_timestamp = utc(100);
                let inputs = DueInputs {
                    floor: utc(0),
                    fact_f: Some(confirmed_fact(fact_secs)),
                    fact_u: None,
                    clock_time: utc(clock),
                    interval,
                };
                let (changed, adjust, outcome) = check_due(&mut message, &inputs);
                match adjust {
                    QueueAdjust::Reschedule(at) => {
                        assert!(
                            at >= utc(clock),
                            "deadline {deadline}, state {source_state:?}, fact {fact_secs}: rescheduled to {at}"
                        );
                        assert!(!changed);
                    }
                    QueueAdjust::Remove => assert_eq!(outcome, CheckOutcome::Dropped),
                    QueueAdjust::Follow => {
                        // Expired: `sync` removes it (confirmed) or holds it
                        // at the deadline (provisional).
                        assert_eq!(outcome, CheckOutcome::Expired);
                        assert!(changed);
                    }
                }
            }
        }
    }

    #[test]
    fn test_check_due_proves_with_the_confirmed_fact_first() {
        let mut message = message_with(source_leg(OpInteropEventState::Confirmed, Some(2_000)));
        message.sources[0].log.block_timestamp = utc(1_000);
        let inputs = DueInputs {
            floor: utc(0),
            fact_f: Some(confirmed_fact(3_000)),
            fact_u: Some(provisional_fact(4_000)),
            clock_time: utc(4_000),
            interval: chrono::Duration::seconds(INTERVAL),
        };
        let (changed, adjust, outcome) = check_due(&mut message, &inputs);
        assert_eq!(
            (changed, adjust, outcome),
            (true, QueueAdjust::Follow, CheckOutcome::Expired)
        );
        assert!(message.expiry_is_final(), "never made provisional");

        // A row only `U` proves is provisional.
        let mut message = message_with(source_leg(OpInteropEventState::Confirmed, Some(3_500)));
        message.sources[0].log.block_timestamp = utc(1_000);
        let (changed, _, outcome) = check_due(&mut message, &inputs);
        assert_eq!((changed, outcome), (true, CheckOutcome::Expired));
        assert_eq!(message.status(), Some(MessageStatus::Expired));
        assert!(!message.expiry_is_final());
    }

    #[test]
    fn test_check_held_table() {
        let deadline = 2_000;
        let held_message = |fact: Option<ClockExpiry>| {
            let mut message =
                message_with(source_leg(OpInteropEventState::Confirmed, Some(deadline)));
            message.clock_expiry = fact;
            message
        };

        // H1: already final (a confirmed fact), unflushed.
        let mut message = held_message(Some(confirmed_fact(deadline + 1)));
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline + 50)),
            (true, QueueAdjust::Follow, HeldOutcome::Confirmed)
        );

        // H2: the upgrade of a provisional fact.
        let mut message = held_message(Some(provisional_fact(deadline + 1)));
        assert!(!message.expiry_is_final());
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline + 50)),
            (true, QueueAdjust::Follow, HeldOutcome::Confirmed)
        );
        assert!(message.expiry_is_final());

        // H2: no fact at all (a stored `expired` row with a leftover entry).
        let mut message = held_message(None);
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline + 50)),
            (true, QueueAdjust::Follow, HeldOutcome::Confirmed)
        );
        assert_eq!(message.status(), Some(MessageStatus::Expired));

        // H3: provisional, not yet provable by `F'`.
        let mut message = held_message(Some(provisional_fact(deadline + 1)));
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline - 10)),
            (
                false,
                QueueAdjust::Reschedule(utc(deadline)),
                HeldOutcome::Rescheduled
            )
        );
        assert!(!message.expiry_is_final(), "unchanged");

        // H4: a relay arrived.
        let mut message = held_message(Some(provisional_fact(deadline + 1)));
        message
            .destinations
            .push(relay_leg(OpInteropEventState::Confirmed));
        assert_eq!(message.status(), Some(MessageStatus::Completed));
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline + 50)),
            (false, QueueAdjust::Follow, HeldOutcome::Other)
        );

        // H4: `initiated` again (the source is provisional now).
        let mut message = held_message(None);
        message.sources[0].state = OpInteropEventState::Provisional;
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline + 50)),
            (false, QueueAdjust::Follow, HeldOutcome::Other)
        );

        // H4: `invalidated` (the source was retracted).
        let mut message = held_message(Some(provisional_fact(deadline + 1)));
        message.sources[0].state = OpInteropEventState::Retracted;
        assert_eq!(
            check_held(&mut message, confirmed_fact(deadline + 50)),
            (false, QueueAdjust::Follow, HeldOutcome::Other)
        );
    }

    fn stored(status: &str) -> StoredRow {
        StoredRow {
            status: status.to_string(),
            stats_processed: 0,
            dst_chain_id: Some(7),
            init_timestamp: utc(1_000),
            deadline: Some(utc(2_000)),
            safety: "confirmed".to_string(),
            source_final: true,
        }
    }

    #[test]
    fn test_missing_entry_decision_table() {
        let floor = utc(500);
        let ts_f = Some(utc(3_000));
        let decide = |row: Option<&StoredRow>, ts_f| missing_entry_decision(row, floor, ts_f);

        // S: absent, not `initiated`, or counted.
        assert_eq!(decide(None, ts_f), MissingDecision::Stale);
        for status in ["completed", "expired", "pending_finality", "invalidated"] {
            assert_eq!(
                decide(Some(&stored(status)), ts_f),
                MissingDecision::Stale,
                "{status}"
            );
        }
        let counted = StoredRow {
            stats_processed: 1,
            ..stored("initiated")
        };
        assert_eq!(decide(Some(&counted), ts_f), MissingDecision::Stale);

        // U1.
        for row in [
            StoredRow {
                dst_chain_id: None,
                ..stored("initiated")
            },
            StoredRow {
                deadline: None,
                ..stored("initiated")
            },
            StoredRow {
                init_timestamp: utc(499),
                ..stored("initiated")
            },
        ] {
            assert_eq!(decide(Some(&row), ts_f), MissingDecision::Never);
        }

        // U2.
        let provisional = StoredRow {
            safety: "provisional".to_string(),
            ..stored("initiated")
        };
        assert_eq!(
            decide(Some(&provisional), ts_f),
            MissingDecision::SourceNotFinal
        );

        // U2: a confirmed source that is not final.
        let not_final = StoredRow {
            source_final: false,
            ..stored("initiated")
        };
        assert_eq!(
            decide(Some(&not_final), ts_f),
            MissingDecision::SourceNotFinal
        );

        // U3: strictly before `ts(F')`.
        assert_eq!(
            decide(Some(&stored("initiated")), ts_f),
            MissingDecision::Expire
        );

        // U4: at `ts(F')`, after it, or with no `F'`.
        let park = MissingDecision::ParkHeld {
            dst: 7,
            deadline: utc(2_000),
        };
        assert_eq!(decide(Some(&stored("initiated")), Some(utc(2_000))), park);
        assert_eq!(decide(Some(&stored("initiated")), Some(utc(1_500))), park);
        assert_eq!(decide(Some(&stored("initiated")), None), park);
    }

    #[test]
    fn test_needs_frontier_time() {
        let now = Instant::now();
        let interval = Duration::from_secs(60);
        let cached = |block| DestinationState {
            frontier: Some(FrontierTime {
                block,
                time: utc(1),
            }),
            ..Default::default()
        };
        let fresh = DestinationState::default();

        // Wanted: a held item, or a due item with no coverage clock.
        assert!(needs_frontier_time(
            &fresh, 5, now, interval, true, true, false
        ));
        assert!(needs_frontier_time(
            &fresh, 5, now, interval, false, false, true
        ));
        assert!(!needs_frontier_time(
            &fresh, 5, now, interval, false, true, true
        ));
        assert!(!needs_frontier_time(
            &fresh, 5, now, interval, false, false, false
        ));
        // Not moved: the cached block is `F`.
        assert!(!needs_frontier_time(
            &cached(5),
            5,
            now,
            interval,
            true,
            true,
            true
        ));
        assert!(needs_frontier_time(
            &cached(4),
            5,
            now,
            interval,
            true,
            true,
            true
        ));
        // Paced: the last attempt is younger than the interval.
        let tried = DestinationState {
            last_frontier_attempt: Some(now),
            ..Default::default()
        };
        assert!(!needs_frontier_time(
            &tried,
            5,
            now + Duration::from_secs(59),
            interval,
            true,
            true,
            true
        ));
        assert!(needs_frontier_time(
            &tried,
            5,
            now + Duration::from_secs(60),
            interval,
            true,
            true,
            true
        ));
    }

    #[test]
    fn test_backoff_for() {
        let settings = OpInteropIndexerSettings {
            pull_interval_ms: Duration::from_millis(250),
            expiry_check_interval_secs: Duration::from_secs(42),
            ..Default::default()
        };
        assert_eq!(
            backoff_for(BackoffReason::GateClosed, &settings),
            Duration::from_millis(1250)
        );
        assert_eq!(
            backoff_for(BackoffReason::StepFailed, &settings),
            Duration::from_secs(42)
        );
    }

    #[test]
    fn test_check_outcome_labels() {
        assert_eq!(CheckOutcome::Expired.as_str(), "expired");
        assert_eq!(CheckOutcome::Rescheduled.as_str(), "rescheduled");
        assert_eq!(CheckOutcome::Dropped.as_str(), "dropped");
        assert_eq!(CheckOutcome::MissingEntry.as_str(), "missing_entry");
    }

    #[test]
    fn test_first_wins_outcome_recording() {
        let map: Mutex<HashMap<i64, CheckOutcome>> = Mutex::default();
        record_first(&map, 1, CheckOutcome::Expired);
        // The mutator ran again on the already-mutated entry.
        record_first(&map, 1, CheckOutcome::Dropped);
        record_first(&map, 2, CheckOutcome::Rescheduled);
        let map = take_recorded(map);
        assert_eq!(map[&1], CheckOutcome::Expired);
        assert_eq!(map[&2], CheckOutcome::Rescheduled);
    }

    // --- The DB stand ---

    struct Stand {
        db: InterchainDatabase,
        buffer: Arc<MessageBuffer<Message>>,
        ctx: RunContext,
        mock: HeadMockService,
        _guard: blockscout_service_launcher::test_database::TestDbGuard,
    }

    /// Destination `DESTINATION` with a completed catch-up, no failure, its
    /// frontier at `FRONTIER` and `ts(FRONTIER)` = `frontier_ts`.
    async fn stand(name: &str, frontier_ts: i64) -> Stand {
        stand_ttl(name, frontier_ts, Duration::from_secs(60)).await
    }

    async fn stand_ttl(name: &str, frontier_ts: i64, hot_ttl: Duration) -> Stand {
        let (guard, db) = setup(name).await;
        let buffer = new_buffer(&db, hot_ttl);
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

    /// A restart over the same database: a new buffer and a new run context
    /// with an empty queue (the queue window may differ), the same providers.
    fn restart_with(stand: &mut Stand, hot_ttl: Duration, queue_window: Option<Duration>) {
        let buffer = new_buffer(&stand.db, hot_ttl);
        let mut ctx = run_context(&stand.db, buffer.clone());
        ctx.chains = stand.ctx.chains.clone();
        ctx.settings = stand.ctx.settings.clone();
        if let Some(window) = queue_window {
            ctx.expiry =
                Arc::new(ExpiryQueue::new(BRIDGE_ID, window, ctx.progress.clone()).unwrap());
        }
        ctx.progress[&DESTINATION]
            .sweep_frontier
            .store(FRONTIER, std::sync::atomic::Ordering::SeqCst);
        stand.buffer = buffer;
        stand.ctx = ctx;
    }

    fn restart(stand: &mut Stand) {
        restart_with(stand, Duration::from_secs(60), None);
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

    fn set_run(ctx: &RunContext, start: u64, end: u64, end_time: Option<i64>) {
        ctx.progress[&DESTINATION].update_overlay_run(|_| {
            Some(OverlayRun {
                start,
                end,
                end_time: end_time.map(utc),
            })
        });
    }

    /// A coverage run that joins `FRONTIER` and ends at `ts`.
    fn set_joined_run(ctx: &RunContext, ts: i64) {
        set_run(ctx, FRONTIER - 5, FRONTIER + 10, Some(ts));
    }

    async fn check_with(
        stand: &Stand,
        state: &mut DestinationState,
        batch: usize,
        now: Instant,
    ) -> DestinationOutcome {
        check_destination(&stand.ctx, state, DESTINATION, batch, now)
            .await
            .unwrap()
    }

    /// One check with a fresh state.
    async fn check(stand: &Stand) -> DestinationOutcome {
        check_with(
            stand,
            &mut DestinationState::default(),
            EXPIRY_BATCH,
            Instant::now(),
        )
        .await
    }

    async fn check_batch(stand: &Stand, batch: usize) -> DestinationOutcome {
        check_with(
            stand,
            &mut DestinationState::default(),
            batch,
            Instant::now(),
        )
        .await
    }

    fn report_of(outcome: DestinationOutcome) -> CheckReport {
        match outcome {
            DestinationOutcome::Checked(report) => report,
            other => panic!("expected a check, got {other:?}"),
        }
    }

    fn expired_of(outcome: DestinationOutcome) -> u64 {
        match outcome {
            DestinationOutcome::Checked(report) => report.expired,
            _ => 0,
        }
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
    struct Row {
        id: i64,
        bridge_id: i32,
        dst_chain_id: i64,
        status: MessageStatus,
        deadline_ms: i64,
        stats_processed: i16,
        safety: Option<&'static str>,
    }

    impl Row {
        fn new(id: i64, deadline_ms: i64) -> Self {
            Self {
                id,
                bridge_id: BRIDGE_ID,
                dst_chain_id: DESTINATION,
                status: MessageStatus::Initiated,
                deadline_ms,
                stats_processed: 0,
                safety: None,
            }
        }

        fn bridge(mut self, bridge_id: i32) -> Self {
            self.bridge_id = bridge_id;
            self
        }

        fn to(mut self, chain_id: i64) -> Self {
            self.dst_chain_id = chain_id;
            self
        }

        fn status(mut self, status: MessageStatus) -> Self {
            self.status = status;
            self
        }

        fn counted(mut self) -> Self {
            self.stats_processed = 1;
            self
        }

        fn safety(mut self, safety: &'static str) -> Self {
            self.safety = Some(safety);
            self
        }

        async fn insert(self, db: &InterchainDatabase) {
            let deadline = DateTime::from_timestamp_millis(self.deadline_ms).unwrap();
            let mut op = serde_json::json!({
                "nonce": "0",
                "expiry_deadline": deadline.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            });
            if let Some(safety) = self.safety {
                op["source"] = serde_json::json!({ "safety": safety });
            }
            crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
                id: Set(self.id),
                bridge_id: Set(self.bridge_id),
                status: Set(self.status),
                init_timestamp: Set(utc(SEND_TS)),
                src_chain_id: Set(SOURCE),
                dst_chain_id: Set(Some(self.dst_chain_id)),
                stats_processed: Set(self.stats_processed),
                protocol_metadata: Set(Some(serde_json::json!({ "op_interop": op }))),
                ..Default::default()
            })
            .exec(db.db.as_ref())
            .await
            .unwrap();
        }
    }

    async fn feed_send(stand: &Stand) {
        feed(&stand.ctx, SOURCE, send_batch()).await;
        stand.buffer.run().await.unwrap();
    }

    fn key_of(id: i64) -> Key {
        Key::new(id, BRIDGE_ID as i16)
    }

    /// Whether the buffer still holds message 0 hot.
    async fn entry_is_hot(stand: &Stand) -> bool {
        let id = message_0(&stand.db).await.expect("the row exists").id;
        stand.buffer.contains_hot(&key_of(id))
    }

    async fn message_0_id(stand: &Stand) -> i64 {
        message_0(&stand.db).await.expect("the row exists").id
    }

    async fn assert_untouched(stand: &Stand) {
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Initiated
        );
        assert!(entry_is_hot(stand).await, "the entry stays");
    }

    fn placement_of(stand: &Stand, id: i64) -> Option<Placement> {
        stand.ctx.expiry.placement(id)
    }

    fn due_at(secs: i64) -> Placement {
        Placement {
            dst: DESTINATION,
            at: utc(secs),
            slot: Slot::Due,
        }
    }

    fn held_at(secs: i64) -> Placement {
        Placement {
            slot: Slot::Held,
            ..due_at(secs)
        }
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

    /// Message 0 provisionally expired by `U`, flushed: a held entry.
    async fn provisionally_expired(name: &str, hot_ttl: Duration) -> Stand {
        let stand = stand_ttl(name, DEADLINE + 1, hot_ttl).await;
        feed_send(&stand).await;
        set_joined_run(&stand.ctx, DEADLINE + 1);
        assert_eq!(expired_of(check(&stand).await), 1);
        stand
    }

    // --- DB tests: the critical ones ---

    /// A block below `FRONTIER` that is final but before the deadline.
    const FINAL_BELOW: u64 = FRONTIER - 10;

    /// The sweep frontier at `FRONTIER` (block time past the deadline), the
    /// final one at `FINAL_BELOW`.
    async fn unfinalized_stand(name: &str) -> Stand {
        let stand = stand(name, DEADLINE + 1).await;
        stand
            .mock
            .set_block_timestamp(FINAL_BELOW, (DEADLINE - 100) as u64);
        stand.ctx.progress[&DESTINATION].set_final_frontier(FINAL_BELOW);
        feed_send(&stand).await;
        stand
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_between_the_final_and_the_sweep_frontier_is_provisional() {
        let stand = unfinalized_stand("op_expiry_between_frontiers").await;
        let id = message_0_id(&stand).await;
        set_joined_run(&stand.ctx, DEADLINE + 1);

        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
        assert!(entry_is_hot(&stand).await, "kept: not final yet");
        assert_eq!(placement_of(&stand, id), Some(held_at(DEADLINE)));

        stand.ctx.progress[&DESTINATION].set_final_frontier(FRONTIER);
        let report = report_of(check(&stand).await);
        assert_eq!(report.confirmed, 1);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
        assert!(!entry_is_hot(&stand).await, "confirmed and evicted");
        assert_eq!(placement_of(&stand, id), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_without_coverage_waits_for_finalized() {
        let stand = unfinalized_stand("op_expiry_waits_for_finalized").await;
        let id = message_0_id(&stand).await;

        assert_eq!(expired_of(check(&stand).await), 0);
        assert_untouched(&stand).await;

        stand.ctx.progress[&DESTINATION].set_final_frontier(FRONTIER);
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_non_final_source_is_rescheduled_and_not_versioned() {
        let stand = stand("op_expiry_non_final_source", DEADLINE + 1).await;
        let send_block = send_batch()[0].block_number.unwrap();
        stand.ctx.progress[&SOURCE].set_final_frontier(send_block - 1);
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;
        let version = pending_version(&stand.db, id).await;
        let interval =
            i64::try_from(stand.ctx.settings.expiry_check_interval_secs.as_secs()).unwrap();

        let mut clock = DEADLINE + 1;
        for _ in 0..3 {
            stand.mock.set_block_timestamp(FRONTIER, clock as u64);
            assert_eq!(expired_of(check(&stand).await), 0);
            assert_eq!(placement_of(&stand, id), Some(due_at(clock + interval)));
            assert_eq!(pending_version(&stand.db, id).await, version);
            assert_eq!(status_of(&stand.db, id).await, MessageStatus::Initiated);
            clock += interval + 1;
        }

        stand.ctx.progress[&SOURCE].set_final_frontier(send_block);
        stand.mock.set_block_timestamp(FRONTIER, clock as u64);
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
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
        let id = row.id;
        assert_eq!(placement_of(&stand, id), Some(due_at(DEADLINE)));

        // No checkpoint: the catch-up is unknown.
        indexer_checkpoints::Entity::delete_many()
            .exec(stand.db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
        assert_untouched(&stand).await;

        // Catch-up not complete.
        set_checkpoint(&stand.db, 0, 500, 1000).await;
        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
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
        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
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
        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
        // The node has no block at the frontier: no clock while items exist.
        progress
            .sweep_frontier
            .store(FRONTIER + 1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
        progress
            .sweep_frontier
            .store(FRONTIER, std::sync::atomic::Ordering::SeqCst);
        assert_untouched(&stand).await;

        // `ts(F)` equal to the deadline: a relay at the deadline is valid.
        stand.mock.set_block_timestamp(FRONTIER, DEADLINE as u64);
        assert_eq!(check(&stand).await, DestinationOutcome::Idle);
        assert_untouched(&stand).await;

        // One second after: expired, the entry is gone from both tiers.
        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 1);
        assert_eq!(expired_of(check(&stand).await), 1);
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
        assert_eq!(placement_of(&stand, id), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_coverage_clock_variant_is_provisional_and_the_gate_backs_off() {
        let stand = stand("op_expiry_gate_u", DEADLINE - 100).await;
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;
        set_run(&stand.ctx, FRONTIER - 5, FRONTIER + 10, Some(DEADLINE + 1));

        // Closed gate: the backoff is 5 pull intervals, measured on an
        // injected `now`.
        set_checkpoint(&stand.db, 0, 500, 1000).await;
        let mut state = DestinationState::default();
        let now = Instant::now();
        assert_eq!(
            check_with(&stand, &mut state, EXPIRY_BATCH, now).await,
            DestinationOutcome::Gated
        );
        let pull = stand.ctx.settings.pull_interval_ms;
        assert_eq!(state.backoff_until, Some(now + pull * GATE_BACKOFF_TICKS));
        set_checkpoint(&stand.db, 0, 0, 1000).await;
        assert_eq!(
            check_with(&stand, &mut state, EXPIRY_BATCH, now + pull).await,
            DestinationOutcome::Gated,
            "still backing off"
        );
        assert_untouched(&stand).await;

        // After the backoff the check runs, on the coverage clock: the row is
        // `expired` but the entry stays, held at the stored deadline.
        let later = now + pull * GATE_BACKOFF_TICKS + Duration::from_millis(1);
        assert_eq!(
            expired_of(check_with(&stand, &mut state, EXPIRY_BATCH, later).await),
            1
        );
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
        assert!(entry_is_hot(&stand).await, "provisional: the entry stays");
        assert_eq!(pending_count(&stand.db).await, 1);
        assert_eq!(placement_of(&stand, id), Some(held_at(DEADLINE)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_provisional_at_the_coverage_clock_then_held_confirmed_and_evicted() {
        let stand =
            provisionally_expired("op_expiry_provisional_confirmed", Duration::from_secs(60)).await;
        let id = message_0_id(&stand).await;
        assert_eq!(placement_of(&stand, id), Some(held_at(DEADLINE)));
        assert!(entry_is_hot(&stand).await);

        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 1);
        let report = report_of(check(&stand).await);

        assert_eq!(report.confirmed, 1);
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(pending_count(&stand.db).await, 0);
        assert_eq!(placement_of(&stand, id), None);
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_confirmed_relay_after_a_provisional_expiry_completes_the_message() {
        let stand = provisionally_expired("op_expiry_relay_after_u", Duration::from_secs(60)).await;
        let id = message_0_id(&stand).await;

        feed(&stand.ctx, DESTINATION, relay_logs()).await;
        stand.buffer.run().await.unwrap();

        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed);
        assert!(row.stats_processed > 0);
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(placement_of(&stand, id), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_coverage_gap_falls_back_to_the_frontier() {
        let stand = stand("op_expiry_coverage_gap", DEADLINE - 100).await;
        feed_send(&stand).await;

        // A hole between `F` and the run.
        set_run(&stand.ctx, FRONTIER + 2, FRONTIER + 10, Some(DEADLINE + 1));
        assert_eq!(check(&stand).await, DestinationOutcome::Idle);
        assert_untouched(&stand).await;

        // A run that ends at `F`.
        set_run(&stand.ctx, FRONTIER - 10, FRONTIER, Some(DEADLINE + 1));
        assert_eq!(check(&stand).await, DestinationOutcome::Idle);
        assert_untouched(&stand).await;

        // The frontier alone expires it once it passes the deadline.
        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 1);
        assert_eq!(expired_of(check(&stand).await), 1);
        assert!(!entry_is_hot(&stand).await, "confirmed: final");
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_restart_loads_items_and_rebuilds_held() {
        let mut stand = stand("op_expiry_restart_load", DEADLINE - 100).await;
        feed_send(&stand).await;
        feed(&stand.ctx, SOURCE, later_send()).await;
        stand.buffer.run().await.unwrap();
        let first = message_0_id(&stand).await;
        let second = id_sent_at(&stand.db, SEND_TS + 1).await;
        // `U` reaches the first deadline only.
        set_joined_run(&stand.ctx, DEADLINE + 1);
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(status_of(&stand.db, first).await, MessageStatus::Expired);
        assert_eq!(status_of(&stand.db, second).await, MessageStatus::Initiated);

        stand.buffer.persist_hot().await.unwrap();
        restart(&mut stand);
        let loaded = load(&stand.ctx).await.unwrap();

        assert_eq!(
            loaded,
            LoadReport {
                items: 1,
                held: 1,
                skipped: 0
            }
        );
        assert_eq!(placement_of(&stand, first), Some(held_at(DEADLINE)));
        assert_eq!(placement_of(&stand, second), Some(due_at(DEADLINE + 1)));

        // `F` passes both deadlines.
        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 10);
        let report = report_of(check(&stand).await);
        assert_eq!(report.expired, 1);
        assert_eq!(report.confirmed, 1);
        assert_eq!(status_of(&stand.db, first).await, MessageStatus::Expired);
        assert_eq!(status_of(&stand.db, second).await, MessageStatus::Expired);
        assert_eq!(pending_count(&stand.db).await, 0);
    }

    /// The confirming alter, through the wrapper, without a maintenance cycle.
    async fn confirm_without_flush(stand: &Stand, id: i64) {
        let fact = ClockExpiry {
            frontier_block: FRONTIER,
            frontier_timestamp: utc(DEADLINE + 1),
            provisional: false,
        };
        let existing = stand
            .ctx
            .expiry
            .alter_existing_durably(&stand.buffer, &[key_of(id)], |message: &mut Message| {
                (message.prove_clock_expiry(fact), QueueAdjust::Follow)
            })
            .await
            .unwrap();
        assert_eq!(existing.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_stop_between_confirm_and_flush_is_flushed() {
        let mut stand =
            provisionally_expired("op_expiry_stop_before_flush", Duration::from_secs(60)).await;
        let id = message_0_id(&stand).await;
        confirm_without_flush(&stand, id).await;

        restart(&mut stand);
        assert_eq!(load(&stand.ctx).await.unwrap().held, 1);
        let report = report_of(check(&stand).await);

        assert_eq!(report.confirmed, 1, "H1");
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_held_final_entry_with_a_clean_snapshot_is_flushed_and_evicted() {
        let mut stand =
            provisionally_expired("op_expiry_clean_snapshot", Duration::from_secs(60)).await;
        let id = message_0_id(&stand).await;
        confirm_without_flush(&stand, id).await;
        stand
            .db
            .db
            .execute_unprepared(
                "UPDATE pending_messages \
                 SET payload = jsonb_set(payload, '{last_flushed_version}', payload->'version')",
            )
            .await
            .unwrap();

        restart(&mut stand);
        assert_eq!(load(&stand.ctx).await.unwrap().held, 1);
        let report = report_of(check(&stand).await);

        assert_eq!(report.confirmed, 1);
        assert_eq!(
            pending_count(&stand.db).await,
            0,
            "H1 changes, so it flushes"
        );
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(placement_of(&stand, id), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_held_row_without_a_fact_is_confirmed_after_a_restart() {
        let mut stand = stand("op_expiry_held_no_fact", DEADLINE + 1).await;
        feed_send(&stand).await;
        stand.buffer.persist_hot().await.unwrap();
        stand
            .db
            .db
            .execute_unprepared("UPDATE crosschain_messages SET status = 'expired'")
            .await
            .unwrap();
        let id = message_0_id(&stand).await;

        restart(&mut stand);
        let loaded = load(&stand.ctx).await.unwrap();
        assert_eq!((loaded.items, loaded.held), (0, 1));
        assert_eq!(placement_of(&stand, id), Some(held_at(DEADLINE)));

        let report = report_of(check(&stand).await);

        assert_eq!(report.confirmed, 1, "H2");
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!entry_is_hot(&stand).await);
    }

    /// Send plus a confirmed relay: `completed` and evicted; then the send is
    /// read again, which leaves a source-only entry whose deadline is past.
    async fn completed_with_a_leftover(name: &str, frontier_ts: i64) -> (Stand, i64, i16, bool) {
        let stand = stand(name, frontier_ts).await;
        feed_send(&stand).await;
        feed(&stand.ctx, DESTINATION, relay_logs()).await;
        stand.buffer.run().await.unwrap();
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed);
        let (id, stats) = (row.id, row.stats_processed);
        let had_hash = row.dst_tx_hash.is_some();
        assert!(!entry_is_hot(&stand).await);
        feed_send(&stand).await;
        assert_eq!(placement_of(&stand, id), Some(due_at(DEADLINE)));
        (stand, id, stats, had_hash)
    }

    async fn assert_completed_unchanged(stand: &Stand, stats: i16, had_hash: bool) {
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed);
        assert_eq!(row.stats_processed, stats);
        assert_eq!(row.dst_tx_hash.is_some(), had_hash, "the destination stays");
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_source_only_leftover_never_turns_completed_into_expired_and_is_evicted()
    {
        // `U` variant: provisional, then held, then confirmed.
        let (stand, id, stats, had_hash) =
            completed_with_a_leftover("op_expiry_leftover_u", DEADLINE - 100).await;
        set_joined_run(&stand.ctx, DEADLINE + 1);
        check(&stand).await;
        assert_completed_unchanged(&stand, stats, had_hash).await;
        assert_eq!(placement_of(&stand, id), Some(held_at(DEADLINE)));
        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 1);
        let report = report_of(check(&stand).await);
        assert_eq!(report.confirmed, 1);
        assert_completed_unchanged(&stand, stats, had_hash).await;
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(placement_of(&stand, id), None);

        // `F` variant: final at once.
        let (stand, id, stats, had_hash) =
            completed_with_a_leftover("op_expiry_leftover_f", DEADLINE + 1).await;
        check(&stand).await;
        assert_completed_unchanged(&stand, stats, had_hash).await;
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(placement_of(&stand, id), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_stale_item_of_an_evicted_message_is_dropped_quietly() {
        let stand = stand("op_expiry_stale_item", DEADLINE + 1).await;
        feed_send(&stand).await;
        feed(&stand.ctx, DESTINATION, relay_logs()).await;
        stand.buffer.run().await.unwrap();
        let row = message_0(&stand.db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Completed);
        let id = row.id;
        assert!(!entry_is_hot(&stand).await);
        stand.ctx.expiry.place(id, due_at(DEADLINE));

        let report = report_of(check(&stand).await);

        assert_eq!((report.dropped, report.missing_entry), (1, 0));
        assert_eq!(placement_of(&stand, id), None);
        let after = message_0(&stand.db).await.unwrap();
        assert_eq!(after.status, MessageStatus::Completed);
        assert_eq!(after.protocol_metadata, row.protocol_metadata);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_the_no_entry_fallback_checks_the_stored_deadline_and_needs_f() {
        let ms = |secs: i64| secs * 1000;
        let t = ms(DEADLINE + 1); // `ts(F)` in ms

        // `F'` known.
        let stand_f = stand("op_expiry_no_entry_f", DEADLINE + 1).await;
        let far = t + 30 * 86_400_000;
        Row::new(1, t - 1).insert(&stand_f.db).await;
        Row::new(2, t).insert(&stand_f.db).await;
        Row::new(3, far).insert(&stand_f.db).await;
        Row::new(4, t - 1)
            .safety("provisional")
            .insert(&stand_f.db)
            .await;
        assert_eq!(load(&stand_f.ctx).await.unwrap().items, 4);

        let report = report_of(check(&stand_f).await);

        assert_eq!(report.expired, 1);
        assert_eq!(report.missing_entry, 4);
        assert_eq!(
            status_of(&stand_f.db, 1).await,
            MessageStatus::Expired,
            "U3"
        );
        assert_eq!(placement_of(&stand_f, 1), None);
        assert_eq!(status_of(&stand_f.db, 2).await, MessageStatus::Initiated);
        let at = |ms: i64| DateTime::from_timestamp_millis(ms).unwrap().naive_utc();
        let held = |ms: i64| Placement {
            dst: DESTINATION,
            at: at(ms),
            slot: Slot::Held,
        };
        assert_eq!(
            placement_of(&stand_f, 2),
            Some(held(t)),
            "U4: deadline == ts(F)"
        );
        assert_eq!(status_of(&stand_f.db, 3).await, MessageStatus::Initiated);
        assert_eq!(
            placement_of(&stand_f, 3),
            Some(held(far)),
            "a lowered window: the stored deadline is far beyond"
        );
        assert_eq!(status_of(&stand_f.db, 4).await, MessageStatus::Initiated);
        assert_eq!(placement_of(&stand_f, 4), None, "U2");

        // A `U`-only clock with no `F'` cached: nothing is written.
        let stand_u = stand("op_expiry_no_entry_u", DEADLINE - 100).await;
        Row::new(1, t - 1).insert(&stand_u.db).await;
        assert_eq!(load(&stand_u.ctx).await.unwrap().items, 1);
        set_joined_run(&stand_u.ctx, DEADLINE + 1);
        let report = report_of(check(&stand_u).await);
        assert_eq!((report.expired, report.missing_entry), (0, 1));
        assert_eq!(status_of(&stand_u.db, 1).await, MessageStatus::Initiated);
        assert_eq!(placement_of(&stand_u, 1), Some(held(t - 1)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_load_scope() {
        let stand = stand("op_expiry_load_scope", DEADLINE + 1).await;
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(BRIDGE_ID + 1),
            name: Set("Other".to_string()),
            r#type: Set(Some(BridgeType::OpInterop)),
            ..Default::default()
        })
        .exec(stand.db.db.as_ref())
        .await
        .unwrap();
        chains::Entity::insert(chains::ActiveModel {
            id: Set(9_999),
            name: Set("Unconfigured".to_string()),
            ..Default::default()
        })
        .exec(stand.db.db.as_ref())
        .await
        .unwrap();
        let db = &stand.db;
        Row::new(1, 0).insert(db).await;
        Row::new(2, 0).bridge(BRIDGE_ID + 1).insert(db).await;
        Row::new(3, 0).to(SOURCE).insert(db).await;
        Row::new(4, 0).to(9_999).insert(db).await;
        Row::new(5, 0)
            .status(MessageStatus::PendingFinality)
            .insert(db)
            .await;
        Row::new(6, 0)
            .status(MessageStatus::Completed)
            .insert(db)
            .await;
        Row::new(7, 0)
            .status(MessageStatus::Invalidated)
            .insert(db)
            .await;
        Row::new(8, 0).counted().insert(db).await;
        Row::new(9, 0)
            .status(MessageStatus::Expired)
            .insert(db)
            .await;
        Row::new(10, 0)
            .status(MessageStatus::Expired)
            .insert(db)
            .await;
        pending_messages::Entity::insert(pending_messages::ActiveModel {
            message_id: Set(9),
            bridge_id: Set(BRIDGE_ID),
            payload: Set(serde_json::json!({})),
            ..Default::default()
        })
        .exec(db.db.as_ref())
        .await
        .unwrap();

        let loaded = load(&stand.ctx).await.unwrap();

        assert_eq!(
            loaded,
            LoadReport {
                items: 2,
                held: 1,
                skipped: 1
            }
        );
        let init_due = utc(SEND_TS + WINDOW);
        assert_eq!(placement_of(&stand, 1), Some(due_at(DEADLINE)));
        assert_eq!(
            placement_of(&stand, 3),
            Some(Placement {
                dst: SOURCE,
                at: init_due,
                slot: Slot::Due
            })
        );
        assert_eq!(placement_of(&stand, 9), Some(held_at(DEADLINE)));
        for id in [2, 4, 5, 6, 7, 8, 10] {
            assert_eq!(placement_of(&stand, id), None, "row {id}");
        }
        assert_eq!(stand.ctx.expiry.counts(DESTINATION), (1, 1));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_failing_entry_does_not_block_its_destination() {
        let stand = stand_ttl("op_expiry_failing_entry", DEADLINE + 1, Duration::ZERO).await;
        for call in send_calls() {
            feed(&stand.ctx, SOURCE, call).await;
        }
        stand.buffer.run().await.unwrap();
        let rows = messages(&stand.db).await;
        assert_eq!(rows.len(), 2);
        let poisoned = message_0_id(&stand).await;
        let healthy = rows.iter().find(|row| row.id != poisoned).unwrap().id;
        stand
            .db
            .db
            .execute_unprepared(&format!(
                "UPDATE pending_messages SET payload = '{{\"inner\": 5}}' \
                 WHERE message_id = {poisoned}"
            ))
            .await
            .unwrap();

        let report = report_of(check(&stand).await);

        assert_eq!(report.failed_keys, 1);
        assert_eq!(report.expired, 1);
        assert_eq!(status_of(&stand.db, healthy).await, MessageStatus::Expired);
        assert_eq!(
            status_of(&stand.db, poisoned).await,
            MessageStatus::Initiated
        );
        assert_eq!(
            placement_of(&stand, poisoned),
            Some(due_at(DEADLINE + 1 + INTERVAL)),
            "pushed back by one interval"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_lone_failing_due_key_neither_backs_off_nor_blocks_the_held_batch() {
        // Message 0 is provisionally expired and held, in the cold tier.
        let stand = provisionally_expired("op_expiry_lone_failing_key", Duration::ZERO).await;
        let held = message_0_id(&stand).await;
        assert_eq!(placement_of(&stand, held), Some(held_at(DEADLINE)));
        // A second message, due at `DEADLINE + 1`, with a poisoned payload.
        feed(&stand.ctx, SOURCE, later_send()).await;
        stand.buffer.run().await.unwrap();
        let poisoned = id_sent_at(&stand.db, SEND_TS + 1).await;
        assert_eq!(placement_of(&stand, poisoned), Some(due_at(DEADLINE + 1)));
        stand
            .db
            .db
            .execute_unprepared(&format!(
                "UPDATE pending_messages SET payload = '{{\"inner\": 5}}' \
                 WHERE message_id = {poisoned}"
            ))
            .await
            .unwrap();
        // Both clocks past both deadlines: the poisoned key is alone in the
        // due batch, and every key of that batch fails.
        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 2);
        set_joined_run(&stand.ctx, DEADLINE + 2);
        let mut state = DestinationState::default();

        let report = report_of(check_with(&stand, &mut state, EXPIRY_BATCH, Instant::now()).await);

        assert_eq!(report.failed_keys, 1);
        assert_eq!(
            state.backoff_until, None,
            "one bad entry is not a step failure"
        );
        assert_eq!(
            placement_of(&stand, poisoned),
            Some(due_at(DEADLINE + 2 + INTERVAL)),
            "pushed back by one interval, out of the due prefix"
        );
        assert_eq!(
            status_of(&stand.db, poisoned).await,
            MessageStatus::Initiated
        );
        // The held batch ran in the same pass: confirmed and evicted.
        assert_eq!(report.confirmed, 1);
        assert_eq!(placement_of(&stand, held), None);
        assert!(
            pending_messages::Entity::find_by_id((held, BRIDGE_ID))
                .one(stand.db.db.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(status_of(&stand.db, held).await, MessageStatus::Expired);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_load_pages_with_a_plain_keyset() {
        let stand = stand("op_expiry_load_pages", DEADLINE + 1).await;
        // One send time: the keyset must page on `id`.
        for id in 1..=5 {
            Row::new(id, 0).insert(&stand.db).await;
        }

        let loaded = load_paged(&stand.ctx, 2).await.unwrap();

        assert_eq!(loaded.items, 5);
        for id in 1..=5 {
            assert_eq!(placement_of(&stand, id), Some(due_at(DEADLINE)), "row {id}");
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_after_downtime_waits_for_the_frontier() {
        let mut stand = stand("op_expiry_downtime", DEADLINE).await;
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;

        stand.buffer.persist_hot().await.unwrap();
        restart(&mut stand);
        assert_eq!(load(&stand.ctx).await.unwrap().items, 1);
        assert_eq!(check(&stand).await, DestinationOutcome::Idle);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Initiated);

        stand
            .mock
            .set_block_timestamp(FRONTIER, DEADLINE as u64 + 1);
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
        assert_eq!(pending_count(&stand.db).await, 0, "final");
        assert!(!entry_is_hot(&stand).await);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_window_change_reschedules_exactly_or_expires_late() {
        // Lowered: the queue window is 1 h, the stored deadline is 7 d.
        let mut stand = stand("op_expiry_window_lowered", SEND_TS + 3600 + 1).await;
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;
        stand.buffer.persist_hot().await.unwrap();
        restart_with(
            &mut stand,
            Duration::from_secs(60),
            Some(Duration::from_secs(3600)),
        );
        assert_eq!(load(&stand.ctx).await.unwrap().items, 1);
        assert_eq!(placement_of(&stand, id), Some(due_at(SEND_TS + 3600)));

        let report = report_of(check(&stand).await);
        assert_eq!(report.rescheduled, 1);
        assert_eq!(report.expired, 0);
        assert_eq!(placement_of(&stand, id), Some(due_at(DEADLINE)));
        let version = pending_version(&stand.db, id).await;
        for _ in 0..3 {
            assert_eq!(check(&stand).await, DestinationOutcome::Idle);
        }
        assert_eq!(pending_version(&stand.db, id).await, version);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Initiated);

        // Raised: the stored deadline is 1 h, the queue window is 7 d.
        let mut stand = stand_ttl_window("op_expiry_window_raised", SEND_TS + 3600 + 1).await;
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;
        stand.buffer.persist_hot().await.unwrap();
        restart_with(
            &mut stand,
            Duration::from_secs(60),
            Some(Duration::from_secs(WINDOW as u64)),
        );
        assert_eq!(load(&stand.ctx).await.unwrap().items, 1);
        assert_eq!(check(&stand).await, DestinationOutcome::Idle);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Initiated);
        stand
            .mock
            .set_block_timestamp(FRONTIER, (SEND_TS + WINDOW + 1) as u64);
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(status_of(&stand.db, id).await, MessageStatus::Expired);
    }

    /// A stand whose ingestion window is one hour.
    async fn stand_ttl_window(name: &str, frontier_ts: i64) -> Stand {
        let mut stand = stand(name, frontier_ts).await;
        stand.ctx.settings.expiry_window_secs = Duration::from_secs(3600);
        stand
    }

    // --- DB tests: the rest ---

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_provisional_source_is_rescheduled_and_blocks_nothing() {
        let stand = stand("op_expiry_provisional_source", DEADLINE + 100).await;
        feed_overlay(&stand.ctx, SOURCE, send_batch()).await;
        feed(&stand.ctx, SOURCE, later_send()).await;
        stand.buffer.run().await.unwrap();
        let provisional = message_0_id(&stand).await;
        let later = id_sent_at(&stand.db, SEND_TS + 1).await;
        let version = pending_version(&stand.db, provisional).await;

        let report = report_of(check_batch(&stand, 1).await);
        assert_eq!((report.rescheduled, report.expired), (1, 0));
        assert_eq!(
            placement_of(&stand, provisional),
            Some(due_at(DEADLINE + 100 + INTERVAL))
        );

        let report = report_of(check_batch(&stand, 1).await);
        assert_eq!(report.expired, 1);
        assert_eq!(status_of(&stand.db, later).await, MessageStatus::Expired);
        assert_eq!(
            status_of(&stand.db, provisional).await,
            MessageStatus::Initiated
        );

        for _ in 0..3 {
            assert_eq!(check_batch(&stand, 1).await, DestinationOutcome::Idle);
        }
        assert_eq!(
            pending_version(&stand.db, provisional).await,
            version,
            "an entry the fact cannot expire is not touched"
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_at_most_a_batch_per_tick() {
        let stand = stand("op_expiry_batches", DEADLINE + 1).await;
        for call in send_calls() {
            feed(&stand.ctx, SOURCE, call).await;
        }
        stand.buffer.run().await.unwrap();
        assert_eq!(messages(&stand.db).await.len(), 2);

        assert_eq!(expired_of(check_batch(&stand, 1).await), 1);
        assert_eq!(
            messages(&stand.db)
                .await
                .iter()
                .filter(|row| row.status == MessageStatus::Expired)
                .count(),
            1
        );
        assert_eq!(expired_of(check_batch(&stand, 1).await), 1);
        for row in messages(&stand.db).await {
            assert_eq!(row.status, MessageStatus::Expired);
        }
        assert_eq!(pending_count(&stand.db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_terminal_non_final_entry_is_flushed_kept_and_offloaded() {
        let stand = provisionally_expired("op_expiry_offloaded", Duration::ZERO).await;
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(pending_count(&stand.db).await, 1);
        // The held entry is still confirmable from the cold tier.
        let id = message_0_id(&stand).await;
        assert_eq!(placement_of(&stand, id), Some(held_at(DEADLINE)));
        assert_eq!(report_of(check(&stand).await).confirmed, 1);
        assert_eq!(pending_count(&stand.db).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_rescan_keeps_expired_and_cleans_the_leftover() {
        let stand = stand("op_expiry_rescan", DEADLINE + 1).await;
        feed_send(&stand).await;
        assert_eq!(expired_of(check(&stand).await), 1);

        // A rescan of the source block builds a fresh source-only entry.
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired,
            "the terminal guard keeps expired against an initiated flush"
        );
        assert!(entry_is_hot(&stand).await, "a fresh source-only entry");
        assert_eq!(placement_of(&stand, id), Some(due_at(DEADLINE)));

        check(&stand).await;

        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
        assert_eq!(pending_count(&stand.db).await, 0);
        assert!(!entry_is_hot(&stand).await);
        assert_eq!(placement_of(&stand, id), None);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_relay_retracted_after_the_deadline_expires() {
        let stand = stand("op_expiry_relay_retracted", DEADLINE + 1).await;
        feed_send(&stand).await;
        let id = message_0_id(&stand).await;
        feed_overlay(&stand.ctx, DESTINATION, relay_logs()).await;
        assert_eq!(placement_of(&stand, id), None, "relayed: not due");

        let relay_block = relay_logs()[0].block_number.unwrap();
        super::super::sweep::sweep(&stand.ctx, DESTINATION, relay_block)
            .await
            .unwrap();
        stand.buffer.run().await.unwrap();
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Initiated
        );
        assert_eq!(placement_of(&stand, id), Some(due_at(DEADLINE)));

        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_catchup_with_a_past_deadline_waits_for_the_gate() {
        let stand = stand("op_expiry_catchup_gate", DEADLINE + 1).await;
        feed_send(&stand).await;
        set_checkpoint(&stand.db, 0, 500, 1000).await;

        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
        assert_untouched(&stand).await;

        set_checkpoint(&stand.db, 0, 0, 1000).await;
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
    }

    // --- DB tests: adapted ---

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_messages_sent_before_the_scan_floor_stay_initiated() {
        // Sent one second before the start block's time: a relay below the
        // scan floor could not have been read, so it never expires.
        let before = stand("op_expiry_floor_before", DEADLINE + 1).await;
        feed_send(&before).await;
        let id = message_0_id(&before).await;
        before.mock.set_block_timestamp(1, SEND_TS as u64 + 1);
        assert_eq!(expired_of(check(&before).await), 0);
        assert_untouched(&before).await;
        assert_eq!(placement_of(&before, id), None, "the item is dropped");

        // Sent exactly at the start block's time: bounded, expires.
        let at = stand("op_expiry_floor_at", DEADLINE + 1).await;
        feed_send(&at).await;
        at.mock.set_block_timestamp(1, SEND_TS as u64);
        assert_eq!(expired_of(check(&at).await), 1);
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
        assert_eq!(check(&stand).await, DestinationOutcome::Gated);
        assert_untouched(&stand).await;
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_relay_already_in_the_entry_wins() {
        for (overlay, coverage) in [(false, false), (true, false), (false, true), (true, true)] {
            let stand = stand(
                &format!("op_expiry_relay_{}_{}", overlay as u8, coverage as u8),
                if coverage {
                    DEADLINE - 100
                } else {
                    DEADLINE + 1
                },
            )
            .await;
            feed_send(&stand).await;
            let id = message_0_id(&stand).await;
            // Read, not flushed.
            if overlay {
                feed_overlay(&stand.ctx, DESTINATION, relay_logs()).await;
            } else {
                feed(&stand.ctx, DESTINATION, relay_logs()).await;
            }
            if coverage {
                set_joined_run(&stand.ctx, DEADLINE + 1);
            }
            // The relay removed the item; a stale one is put back.
            assert_eq!(placement_of(&stand, id), None);
            stand.ctx.expiry.place(id, due_at(DEADLINE));

            let report = report_of(check(&stand).await);

            let row = message_0(&stand.db).await.unwrap();
            if overlay {
                assert_eq!(row.status, MessageStatus::PendingFinality);
            } else {
                assert_eq!(row.status, MessageStatus::Completed);
                assert_eq!(pending_count(&stand.db).await, 0);
            }
            assert_eq!((report.dropped, report.expired), (1, 0));
            assert_eq!(placement_of(&stand, id), None);
        }
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_a_head_error_changes_nothing_and_recovers() {
        let stand = stand("op_expiry_head_error", DEADLINE + 1).await;
        feed_send(&stand).await;

        stand.mock.set_block_error(true);
        let err = check_destination(
            &stand.ctx,
            &mut DestinationState::default(),
            DESTINATION,
            EXPIRY_BATCH,
            Instant::now(),
        )
        .await
        .expect_err("the head request fails");
        assert_eq!(err.stage, "head");
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Initiated
        );

        // `tick` reports it and goes on.
        let mut states = HashMap::new();
        let report = tick(&stand.ctx, &mut states, Instant::now()).await;
        assert!(report.failures.contains(&(DESTINATION, "head")));

        stand.mock.set_block_error(false);
        assert_eq!(expired_of(check(&stand).await), 1);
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
        assert_eq!(expired_of(check(&stand).await), 1);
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
            expired_of(check(&stand).await),
            0,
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
            .alter_existing_durably(&stand.buffer, &[key_of(id)], |message: &mut Message| {
                message.clock_expiry = Some(held);
                (true, QueueAdjust::Follow)
            })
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
        assert_eq!(expired_of(check(&stand).await), 1);
        assert_eq!(
            message_0(&stand.db).await.unwrap().status,
            MessageStatus::Expired
        );
    }
}
