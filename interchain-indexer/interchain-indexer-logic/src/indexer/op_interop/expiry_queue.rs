// SPDX-License-Identifier: LicenseRef-Blockscout

//! The in-memory expiry queue of one OP bridge: a hint for the expiry job,
//! never a decision (the fold decides). It holds every open message at its due
//! time (`init_timestamp + expiry_window`) and every provisional expiry at its
//! stored deadline, and follows the buffer entries: every mutation of an OP
//! entry goes through one of the three wrappers below, which call
//! [`ExpiryQueue::sync`] inside the buffer's mutator. The wrappers also apply
//! the final flag (`Message::mark_final`, ADR-025).
//!
//! The wall clock is never an expiry proof: the times here are block times
//! plus a window, and only schedule.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use alloy::primitives::ChainId;
use anyhow::{Context, Result};
use chrono::NaiveDateTime;
use interchain_indexer_entity::sea_orm_active_enums::MessageStatus;

use crate::message_buffer::{Key, MessageBuffer};

use super::{
    indexer::{ChainProgress, ProgressMap},
    types::Message,
};

/// Which ordered set an item is in: `Due` items are checked against the
/// destination's covered time; `Held` items (provisional expiries waiting for
/// confirmation) against the time of the confirmed and final frontier
/// (ADR-025).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    Due,
    Held,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Placement {
    pub(super) dst: i64,
    pub(super) at: NaiveDateTime,
    pub(super) slot: Slot,
}

/// What a mutator wants after `sync`. Hooks always pass `Follow`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueueAdjust {
    Follow,
    Reschedule(NaiveDateTime),
    Remove,
}

/// One per OP bridge, for the life of the indexer (it lives next to the
/// buffer). Holds every open message and every provisional expiry of the
/// bridge; a hint for the expiry job, never a decision: the fold decides.
pub(super) struct ExpiryQueue {
    bridge_id: i32,
    window: chrono::Duration,
    /// The final frontiers, read by the final flag rule.
    progress: Arc<ProgressMap>,
    /// A leaf lock: no other lock is taken and no `.await` happens while it
    /// is held (`sync` runs inside the buffer mutators, under the entry's
    /// `DashMap` guard).
    state: Mutex<QueueState>,
}

/// `by_id` exists for one item per id and `O(log n)` removal when a message is
/// relayed. Without it, every replay would add a duplicate, and relayed items
/// would linger until due. Memory would then grow with all messages of the
/// last window, not with the open ones. Correctness does not depend on it;
/// memory does.
#[derive(Default)]
struct QueueState {
    by_id: HashMap<i64, Placement>,
    /// `(dst, at, id)`.
    due: BTreeSet<(i64, NaiveDateTime, i64)>,
    /// `(dst, at, id)`.
    held: BTreeSet<(i64, NaiveDateTime, i64)>,
    counts: HashMap<(i64, Slot), usize>,
}

impl QueueState {
    fn set_mut(&mut self, slot: Slot) -> &mut BTreeSet<(i64, NaiveDateTime, i64)> {
        match slot {
            Slot::Due => &mut self.due,
            Slot::Held => &mut self.held,
        }
    }

    fn set(&self, slot: Slot) -> &BTreeSet<(i64, NaiveDateTime, i64)> {
        match slot {
            Slot::Due => &self.due,
            Slot::Held => &self.held,
        }
    }

    fn insert(&mut self, id: i64, placement: Placement) {
        self.set_mut(placement.slot)
            .insert((placement.dst, placement.at, id));
        *self
            .counts
            .entry((placement.dst, placement.slot))
            .or_default() += 1;
        self.by_id.insert(id, placement);
    }

    fn remove(&mut self, id: i64) {
        let Some(placement) = self.by_id.remove(&id) else {
            return;
        };
        self.set_mut(placement.slot)
            .remove(&(placement.dst, placement.at, id));
        if let Some(count) = self.counts.get_mut(&(placement.dst, placement.slot)) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.counts.remove(&(placement.dst, placement.slot));
            }
        }
    }
}

impl ExpiryQueue {
    pub(super) fn new(
        bridge_id: i32,
        window: std::time::Duration,
        progress: Arc<ProgressMap>,
    ) -> Result<Self> {
        let window = chrono::Duration::from_std(window)
            .context("expiry_window_secs does not fit a chrono duration")?;
        Ok(Self {
            bridge_id,
            window,
            progress,
            state: Mutex::new(QueueState::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The current item of `id`.
    pub(super) fn placement(&self, id: i64) -> Option<Placement> {
        self.lock().by_id.get(&id).copied()
    }

    /// Sets the item: inserts it, or moves the existing one to `placement`.
    pub(super) fn place(&self, id: i64, placement: Placement) {
        let mut state = self.lock();
        if state.by_id.get(&id) == Some(&placement) {
            return;
        }
        state.remove(id);
        state.insert(id, placement);
    }

    /// Inserts the item only if `id` has none.
    pub(super) fn place_if_absent(&self, id: i64, placement: Placement) {
        let mut state = self.lock();
        if !state.by_id.contains_key(&id) {
            state.insert(id, placement);
        }
    }

    /// Moves an existing item to `at`, keeping its `dst` and `slot`; a no-op
    /// if absent.
    pub(super) fn reschedule(&self, id: i64, at: NaiveDateTime) {
        let mut state = self.lock();
        if let Some(placement) = state.by_id.get(&id).copied() {
            state.remove(id);
            state.insert(id, Placement { at, ..placement });
        }
    }

    /// The due time of a message sent at `init`: `init + window`, the window
    /// being the queue's current one.
    pub(super) fn due_time(&self, init: NaiveDateTime) -> Option<NaiveDateTime> {
        init.checked_add_signed(self.window)
    }

    pub(super) fn remove(&self, id: i64) {
        self.lock().remove(id);
    }

    /// The ids of `slot` for `dst` with `at < before` (strict), in `(at, id)`
    /// order, at most `limit`. It copies: the items stay.
    pub(super) fn take(
        &self,
        dst: i64,
        slot: Slot,
        before: NaiveDateTime,
        limit: usize,
    ) -> Vec<i64> {
        let state = self.lock();
        state
            .set(slot)
            .range((dst, NaiveDateTime::MIN, i64::MIN)..(dst, before, i64::MIN))
            .take(limit)
            .map(|(_, _, id)| *id)
            .collect()
    }

    /// `(due, held)` item counts for `dst`.
    pub(super) fn counts(&self, dst: i64) -> (usize, usize) {
        let state = self.lock();
        let count = |slot| state.counts.get(&(dst, slot)).copied().unwrap_or(0);
        (count(Slot::Due), count(Slot::Held))
    }

    /// Whether any item of `slot` exists for `dst`.
    pub(super) fn has(&self, dst: i64, slot: Slot) -> bool {
        self.lock().counts.contains_key(&(dst, slot))
    }

    /// Where `message`'s item belongs after a mutation; `None`: no item.
    /// Reads the in-memory entry only.
    pub(super) fn placement_for(&self, message: &Message) -> Option<Placement> {
        let active = message.active_source()?;
        let dst = i64::try_from(active.destination_chain_id).ok()?;
        match message.status()? {
            // Due at `init_timestamp + window`: not the stored deadline.
            MessageStatus::Initiated if active.expiry_deadline.is_some() => Some(Placement {
                dst,
                at: active.log.block_timestamp.checked_add_signed(self.window)?,
                slot: Slot::Due,
            }),
            // A provisional expiry waits for confirmation at the stored deadline.
            MessageStatus::Expired if !message.expiry_is_final() => Some(Placement {
                dst,
                at: active.expiry_deadline?,
                slot: Slot::Held,
            }),
            _ => None,
        }
    }

    /// Places or removes `message`'s item. Called inside every buffer mutator,
    /// under the entry's `DashMap` guard, after the caller's change.
    pub(super) fn sync(&self, message: &Message) {
        let Some(id) = message.message_id(self.bridge_id) else {
            return;
        };
        match self.placement_for(message) {
            Some(placement) => self.place(id, placement),
            None => self.remove(id),
        }
    }

    /// Applies the final flag rule to `message` with the current frontiers.
    fn mark_final(&self, message: &mut Message) -> bool {
        message.mark_final(|chain_id| {
            i64::try_from(chain_id)
                .ok()
                .and_then(|chain_id| self.progress.get(&chain_id))
                .map_or(0, ChainProgress::final_frontier)
        })
    }

    /// `MessageBuffer::alter` with the queue kept in step and the final flag
    /// applied: before `f`, so it sees an up-to-date entry, and after it, so
    /// a leg it added at or below the frontier is final at once.
    ///
    /// Why the order is safe: `sync` runs under the entry's `DashMap` guard,
    /// so two mutations of one key are serialized together with their queue
    /// updates.
    pub(super) async fn alter(
        &self,
        buffer: &MessageBuffer<Message>,
        key: Key,
        chain_id: ChainId,
        block_number: u64,
        f: impl FnOnce(&mut Message),
    ) -> Result<()> {
        let mut before: Option<Option<Placement>> = None; // Some(_) once the mutator ran
        let result = buffer
            .alter(key, chain_id, block_number, |message| {
                before = Some(self.placement(key.message_id));
                self.mark_final(message);
                f(message);
                self.mark_final(message);
                self.sync(message);
                Ok(())
            })
            .await;
        self.restore_after_failure(key, before, &result);
        result
    }

    /// `MessageBuffer::alter_unrecorded` with the queue kept in step and the
    /// final flag applied (see [`Self::alter`]). A leg or a fact the entry
    /// already holds changes nothing.
    pub(super) async fn alter_unrecorded(
        &self,
        buffer: &MessageBuffer<Message>,
        key: Key,
        f: impl FnOnce(&mut Message),
    ) -> Result<()> {
        let mut before: Option<Option<Placement>> = None;
        let result = buffer
            .alter_unrecorded(key, |message| {
                before = Some(self.placement(key.message_id));
                let held = message.clone();
                self.mark_final(message);
                f(message);
                self.mark_final(message);
                self.sync(message);
                Ok(*message != held)
            })
            .await;
        self.restore_after_failure(key, before, &result);
        result
    }

    /// The mutator ran but the call failed (only `touch()`'s `u16` version
    /// overflow can fail after it): the mutation can still be discarded by an
    /// eviction that sees no version change, so put the pre-mutation item
    /// back. An extra item is harmless; a lost one is not.
    fn restore_after_failure(
        &self,
        key: Key,
        before: Option<Option<Placement>>,
        result: &Result<()>,
    ) {
        if result.is_err()
            && let Some(Some(placement)) = before
        {
            self.place_if_absent(key.message_id, placement);
        }
    }

    /// `MessageBuffer::alter_existing_durably` with the queue kept in step and
    /// the final flag applied (see [`Self::alter`]). A flag set by the rule
    /// alone counts as a change, so it bumps the version and is flushed.
    ///
    /// Why the order is safe: `sync` runs under the entry's `DashMap` guard
    /// (see `alter`); `alter_existing_durably` holds the maintenance lock, so
    /// no eviction can interleave, and a failed persist keeps the hot
    /// mutation; a restore race only replaces an entry on which no mutator
    /// ran, and the queue follows the entry that ends up in the map.
    pub(super) async fn alter_existing_durably(
        &self,
        buffer: &MessageBuffer<Message>,
        keys: &[Key],
        f: impl Fn(&mut Message) -> (bool, QueueAdjust),
    ) -> Result<Vec<Key>> {
        buffer
            .alter_existing_durably(keys, |message| {
                let flagged_before = self.mark_final(message);
                let (changed, adjust) = f(message);
                let flagged_after = self.mark_final(message);
                self.sync(message);
                if let Some(id) = message.message_id(self.bridge_id) {
                    match adjust {
                        QueueAdjust::Follow => {}
                        QueueAdjust::Reschedule(at) => self.reschedule(id, at),
                        QueueAdjust::Remove => self.remove(id),
                    }
                }
                changed || flagged_before || flagged_after
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use alloy::primitives::{B256, U256};
    use chrono::DateTime;
    use interchain_indexer_entity::{pending_messages, sea_orm_active_enums::MessageStatus};
    use pretty_assertions::assert_eq;
    use sea_orm::{ConnectionTrait, EntityTrait};

    use super::*;
    use crate::{
        InterchainDatabase,
        indexer::op_interop::{
            indexer::tests::{
                BRIDGE_ID, DESTINATION, SOURCE, feed, feed_overlay, in_block, late_expire,
                late_send, message_0, message_0_key, new_buffer, run_context, send_batch, setup,
            },
            settings::OpInteropIndexerSettings,
            sweep,
            test_fixtures::relay_logs,
            types::{ClockExpiry, DestinationLeg, ExpiryFact, LogRef, SourceLeg},
        },
        log_stream::{LogBatch, ScanDirection},
        message_buffer::MessageBuffer,
        protocol_metadata::OpInteropEventState,
    };

    const WINDOW_SECS: u64 = 604_800;

    fn utc(secs: i64) -> NaiveDateTime {
        DateTime::from_timestamp(secs, 0).unwrap().naive_utc()
    }

    fn queue() -> ExpiryQueue {
        ExpiryQueue::new(
            BRIDGE_ID,
            Duration::from_secs(WINDOW_SECS),
            Arc::new(ProgressMap::new()),
        )
        .unwrap()
    }

    fn log_ref(byte: u8, timestamp: NaiveDateTime) -> LogRef {
        LogRef {
            chain_id: 1,
            block_number: u64::from(byte),
            block_hash: B256::repeat_byte(byte),
            block_timestamp: timestamp,
            transaction_hash: B256::repeat_byte(byte),
            log_index: 0,
        }
    }

    fn source(byte: u8, init: i64, state: OpInteropEventState, with_deadline: bool) -> SourceLeg {
        let timestamp = utc(init);
        SourceLeg {
            log: log_ref(byte, timestamp),
            destination_chain_id: 7,
            nonce: U256::ZERO,
            sender: Default::default(),
            target: Default::default(),
            message: Default::default(),
            message_hash: B256::repeat_byte(0xAA),
            payload_hash: B256::repeat_byte(byte),
            state,
            expiry_deadline: with_deadline
                .then(|| timestamp + chrono::Duration::seconds(WINDOW_SECS as i64)),
            finalized: true,
        }
    }

    fn relay(byte: u8, state: OpInteropEventState) -> DestinationLeg {
        DestinationLeg {
            log: log_ref(byte, utc(2_000)),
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

    fn message(sources: Vec<SourceLeg>) -> Message {
        Message {
            sources,
            ..Default::default()
        }
    }

    fn at(init: i64) -> NaiveDateTime {
        utc(init) + chrono::Duration::seconds(WINDOW_SECS as i64)
    }

    #[test]
    fn test_placement_for_table() {
        let queue = queue();
        let confirmed = OpInteropEventState::Confirmed;
        let provisional = OpInteropEventState::Provisional;
        let due = |init| {
            Some(Placement {
                dst: 7,
                at: at(init),
                slot: Slot::Due,
            })
        };

        // initiated with a deadline: due at init + window
        let initiated = message(vec![source(1, 1_000, confirmed, true)]);
        assert_eq!(queue.placement_for(&initiated), due(1_000));

        // initiated without a deadline: never expires
        let no_deadline = message(vec![source(1, 1_000, confirmed, false)]);
        assert_eq!(queue.placement_for(&no_deadline), None);

        // a provisional source, initiated: due; the job decides later
        let provisional_source = message(vec![source(1, 1_000, provisional, true)]);
        assert_eq!(queue.placement_for(&provisional_source), due(1_000));

        // provisionally expired: held at the stored deadline
        let mut held = initiated.clone();
        held.clock_expiry = Some(ClockExpiry {
            frontier_block: 1,
            frontier_timestamp: at(1_000) + chrono::Duration::seconds(1),
            provisional: true,
        });
        assert_eq!(held.status(), Some(MessageStatus::Expired));
        assert_eq!(
            queue.placement_for(&held),
            Some(Placement {
                dst: 7,
                at: at(1_000),
                slot: Slot::Held,
            })
        );

        // expired by a confirmed fact: no item
        let mut confirmed_expiry = initiated.clone();
        confirmed_expiry.clock_expiry = Some(ClockExpiry {
            provisional: false,
            ..held.clock_expiry.unwrap()
        });
        assert_eq!(confirmed_expiry.status(), Some(MessageStatus::Expired));
        assert_eq!(queue.placement_for(&confirmed_expiry), None);

        // on-chain expired: no item
        let mut onchain = initiated.clone();
        onchain.expired_onchain = Some(ExpiryFact {
            log: log_ref(9, utc(1_000)),
            message_hash: B256::repeat_byte(0xAA),
            undelivered_at: U256::ZERO,
        });
        assert_eq!(onchain.status(), Some(MessageStatus::Expired));
        assert_eq!(queue.placement_for(&onchain), None);

        // a provisional relay: pending finality, no item
        let mut pending = initiated.clone();
        pending.destinations = vec![relay(2, provisional)];
        assert_eq!(pending.status(), Some(MessageStatus::PendingFinality));
        assert_eq!(queue.placement_for(&pending), None);

        // completed: no item
        let mut completed = initiated.clone();
        completed.destinations = vec![relay(2, confirmed)];
        assert_eq!(completed.status(), Some(MessageStatus::Completed));
        assert_eq!(queue.placement_for(&completed), None);

        // every source retracted: invalidated, no item
        let retracted = message(vec![source(1, 1_000, OpInteropEventState::Retracted, true)]);
        assert_eq!(retracted.status(), Some(MessageStatus::Invalidated));
        assert_eq!(queue.placement_for(&retracted), None);

        // no source: no item
        assert_eq!(queue.placement_for(&Message::default()), None);
    }

    fn placement(dst: i64, secs: i64, slot: Slot) -> Placement {
        Placement {
            dst,
            at: utc(secs),
            slot,
        }
    }

    #[test]
    fn test_place_sets_and_switches_slot() {
        let queue = queue();
        queue.place(1, placement(7, 100, Slot::Due));
        assert_eq!(queue.counts(7), (1, 0));
        queue.place(1, placement(7, 100, Slot::Held));
        assert_eq!(queue.counts(7), (0, 1));
        assert_eq!(queue.placement(1), Some(placement(7, 100, Slot::Held)));
        queue.place(1, placement(7, 200, Slot::Due));
        assert_eq!(queue.counts(7), (1, 0));
        assert_eq!(queue.placement(1), Some(placement(7, 200, Slot::Due)));
        assert!(queue.has(7, Slot::Due));
        assert!(!queue.has(7, Slot::Held));
        queue.place(1, placement(8, 200, Slot::Due));
        assert_eq!(queue.counts(7), (0, 0));
        assert_eq!(queue.counts(8), (1, 0));
        queue.remove(1);
        assert_eq!(queue.counts(8), (0, 0));
        assert_eq!(queue.placement(1), None);
    }

    #[test]
    fn test_place_if_absent_never_overrides() {
        let queue = queue();
        queue.place_if_absent(1, placement(7, 100, Slot::Due));
        queue.place_if_absent(1, placement(7, 200, Slot::Held));
        assert_eq!(queue.placement(1), Some(placement(7, 100, Slot::Due)));
        assert_eq!(queue.counts(7), (1, 0));
    }

    #[test]
    fn test_take_is_per_destination_strict_ordered_limited_and_copies() {
        let queue = queue();
        queue.place(5, placement(7, 100, Slot::Due));
        queue.place(3, placement(7, 100, Slot::Due));
        queue.place(4, placement(7, 50, Slot::Due));
        queue.place(6, placement(7, 200, Slot::Due)); // at == before: not taken
        queue.place(8, placement(9, 10, Slot::Due)); // another destination
        queue.place(9, placement(7, 10, Slot::Held)); // another slot

        assert_eq!(queue.take(7, Slot::Due, utc(200), 10), vec![4, 3, 5]);
        assert_eq!(queue.take(7, Slot::Due, utc(200), 2), vec![4, 3]);
        assert_eq!(queue.take(7, Slot::Held, utc(200), 10), vec![9]);
        assert_eq!(queue.take(9, Slot::Due, utc(200), 10), vec![8]);
        assert_eq!(queue.counts(7), (4, 1), "the items stay after take");
        assert_eq!(queue.take(7, Slot::Due, utc(200), 10), vec![4, 3, 5]);
    }

    #[test]
    fn test_reschedule_keeps_slot_and_is_a_noop_when_absent() {
        let queue = queue();
        queue.reschedule(1, utc(5));
        assert_eq!(queue.placement(1), None);
        assert_eq!(queue.counts(7), (0, 0));

        queue.place(1, placement(7, 100, Slot::Held));
        queue.reschedule(1, utc(300));
        assert_eq!(queue.placement(1), Some(placement(7, 300, Slot::Held)));
        assert_eq!(queue.counts(7), (0, 1));
        assert_eq!(queue.take(7, Slot::Held, utc(200), 10), Vec::<i64>::new());
        assert_eq!(queue.take(7, Slot::Held, utc(301), 10), vec![1]);
    }

    #[test]
    fn test_new_rejects_a_window_that_does_not_fit() {
        assert!(ExpiryQueue::new(BRIDGE_ID, Duration::MAX, Arc::new(ProgressMap::new())).is_err());
    }

    // --- DB tests ---

    fn expiry_of(ctx: &crate::indexer::op_interop::indexer::RunContext) -> &ExpiryQueue {
        &ctx.expiry
    }

    fn window() -> chrono::Duration {
        chrono::Duration::from_std(OpInteropIndexerSettings::default().expiry_window_secs).unwrap()
    }

    fn due_at(init: NaiveDateTime) -> Placement {
        Placement {
            dst: DESTINATION,
            at: init + window(),
            slot: Slot::Due,
        }
    }

    fn id0() -> i64 {
        message_0_key().message_id
    }

    /// The persisted payload of message 0: `(version, the source's flag)`.
    async fn stored_source(db: &InterchainDatabase) -> (u64, serde_json::Value) {
        let row = pending_messages::Entity::find_by_id((id0(), BRIDGE_ID))
            .one(db.db.as_ref())
            .await
            .unwrap()
            .expect("the entry is persisted");
        (
            row.payload["version"].as_u64().expect("a version"),
            row.payload["inner"]["sources"][0]["finalized"].clone(),
        )
    }

    async fn touch(ctx: &crate::indexer::op_interop::indexer::RunContext) {
        ctx.expiry
            .alter_existing_durably(&ctx.buffer, &[message_0_key()], |_| {
                (false, QueueAdjust::Follow)
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_wrappers_flag_final_legs() {
        let (_guard, db) = setup("op_queue_flag_final").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        ctx.progress[&SOURCE].set_final_frontier(498_900);

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let (version, flag) = stored_source(&db).await;
        assert_eq!(flag, false);

        ctx.progress[&SOURCE].set_final_frontier(498_922);
        touch(&ctx).await;
        let (flagged_version, flag) = stored_source(&db).await;
        assert_eq!(flag, true);
        assert!(flagged_version > version, "the rule alone is a change");

        touch(&ctx).await;
        assert_eq!(stored_source(&db).await.0, flagged_version);
    }

    #[rstest::rstest]
    #[case::below("op_queue_legacy_below", 498_922, true)]
    #[case::above("op_queue_legacy_above", 498_900, false)]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_a_legacy_payload_below_the_frontier_becomes_final_when_touched(
        #[case] name: &str,
        #[case] frontier: u64,
        #[case] expected: bool,
    ) {
        let (_guard, db) = setup(name).await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());
        ctx.progress[&SOURCE].set_final_frontier(498_900);
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        db.db
            .execute_unprepared(
                "UPDATE pending_messages SET payload = payload #- '{inner,sources,0,finalized}'",
            )
            .await
            .unwrap();
        assert_eq!(stored_source(&db).await.1, serde_json::Value::Null);

        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer);
        ctx.progress[&SOURCE].set_final_frontier(frontier);
        touch(&ctx).await;

        assert_eq!(stored_source(&db).await.1, expected);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_confirmed_send_is_due_at_init_plus_window() {
        let (_guard, db) = setup("op_queue_confirmed_send").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(
            expiry_of(&ctx).placement(id0()),
            Some(due_at(row.init_timestamp))
        );
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (1, 0));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_overlay_then_confirmed_send_keeps_one_item() {
        let (_guard, db) = setup("op_queue_overlay_then_confirmed").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (1, 0));
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        let row = message_0(&db).await.unwrap();
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (1, 0));
        assert_eq!(
            expiry_of(&ctx).placement(id0()),
            Some(due_at(row.init_timestamp))
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_retracted_source_has_no_item_and_reinclusion_is_due_later() {
        let (_guard, db) = setup("op_queue_retracted_source").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed_overlay(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let row = message_0(&db).await.unwrap();
        let send_ts = row.init_timestamp;
        assert_eq!(expiry_of(&ctx).placement(id0()), Some(due_at(send_ts)));

        sweep::sweep(&ctx, SOURCE, 498_922).await.unwrap();
        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Invalidated
        );
        assert_eq!(expiry_of(&ctx).placement(id0()), None);

        let later = send_ts + chrono::Duration::seconds(10);
        feed(
            &ctx,
            SOURCE,
            in_block(
                send_batch(),
                0xC1,
                Some(498_932),
                Some(u64::try_from(later.and_utc().timestamp()).unwrap()),
            ),
        )
        .await;
        assert_eq!(expiry_of(&ctx).placement(id0()), Some(due_at(later)));
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (1, 0));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_relay_removes_and_its_retraction_restores() {
        let (_guard, db) = setup("op_queue_relay_retraction").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let init = message_0(&db).await.unwrap().init_timestamp;
        assert_eq!(expiry_of(&ctx).placement(id0()), Some(due_at(init)));

        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        assert_eq!(expiry_of(&ctx).placement(id0()), None);
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (0, 0));

        sweep::sweep(&ctx, DESTINATION, 895_701).await.unwrap();
        assert_eq!(expiry_of(&ctx).placement(id0()), Some(due_at(init)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_confirmed_relay_removes_the_item() {
        let (_guard, db) = setup("op_queue_confirmed_relay").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (1, 0));
        feed(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_eq!(expiry_of(&ctx).placement(id0()), None);
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (0, 0));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_relay_first_then_source_never_has_an_item() {
        let (_guard, db) = setup("op_queue_relay_first").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, DESTINATION, relay_logs()).await;
        assert_eq!(expiry_of(&ctx).placement(id0()), None);
        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();

        assert_eq!(
            message_0(&db).await.unwrap().status,
            MessageStatus::Completed
        );
        assert_eq!(expiry_of(&ctx).placement(id0()), None);
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (0, 0));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_retry_batch_adds_the_item() {
        use crate::indexer::range_driver::RangeProcessor;

        let (_guard, db) = setup("op_queue_retry_batch").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        ctx.process(
            SOURCE,
            &LogBatch {
                from_block: 498_922,
                to_block: 498_922,
                direction: ScanDirection::Retry,
                logs: send_batch(),
            },
        )
        .await
        .unwrap_or_else(|err| panic!("{:#}", err.error));
        buffer.run().await.unwrap();

        let init = message_0(&db).await.unwrap().init_timestamp;
        assert_eq!(expiry_of(&ctx).placement(id0()), Some(due_at(init)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_catchup_with_a_past_deadline_is_due_at_once() {
        use crate::indexer::range_driver::RangeProcessor;

        let (_guard, db) = setup("op_queue_catchup_past_deadline").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        ctx.process(
            SOURCE,
            &LogBatch {
                from_block: 498_922,
                to_block: 498_922,
                direction: ScanDirection::Catchup,
                logs: send_batch(),
            },
        )
        .await
        .unwrap_or_else(|err| panic!("{:#}", err.error));
        buffer.run().await.unwrap();

        let far_future = utc(4_000_000_000);
        assert_eq!(
            expiry_of(&ctx).take(DESTINATION, Slot::Due, far_future, 10),
            vec![id0()]
        );
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_onchain_expiry_removes_the_item() {
        let (_guard, db) = setup("op_queue_onchain_expiry").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, late_send()).await;
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (1, 0));
        feed(&ctx, SOURCE, late_expire()).await;
        buffer.run().await.unwrap();

        assert_eq!(message_0(&db).await.unwrap().status, MessageStatus::Expired);
        assert_eq!(expiry_of(&ctx).placement(id0()), None);
        assert_eq!(expiry_of(&ctx).counts(DESTINATION), (0, 0));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_queue_late_overlay_relay_on_a_held_entry_keeps_the_row_expired() {
        let (_guard, db) = setup("op_queue_held_entry_relay").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        buffer.run().await.unwrap();
        let init = message_0(&db).await.unwrap().init_timestamp;
        let deadline = init + window();

        ctx.expiry
            .alter_existing_durably(&buffer, &[message_0_key()], |m: &mut Message| {
                (
                    m.prove_clock_expiry(ClockExpiry {
                        frontier_block: 1,
                        frontier_timestamp: deadline + chrono::Duration::seconds(1),
                        provisional: true,
                    }),
                    QueueAdjust::Follow,
                )
            })
            .await
            .unwrap();
        let held = Placement {
            dst: DESTINATION,
            at: deadline,
            slot: Slot::Held,
        };
        assert_eq!(ctx.expiry.placement(id0()), Some(held));
        buffer.run().await.unwrap();
        assert_eq!(message_0(&db).await.unwrap().status, MessageStatus::Expired);
        assert!(buffer.contains_hot(&message_0_key()));

        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        assert_eq!(ctx.expiry.placement(id0()), None);
        buffer.run().await.unwrap();
        let row = message_0(&db).await.unwrap();
        assert_eq!(row.status, MessageStatus::Expired);
        assert_eq!(row.dst_tx_hash, None);

        sweep::sweep(&ctx, DESTINATION, 895_701).await.unwrap();
        assert_eq!(ctx.expiry.placement(id0()), Some(held));
        buffer.run().await.unwrap();
        assert_eq!(message_0(&db).await.unwrap().status, MessageStatus::Expired);
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_sweep_repeat_with_nothing_to_retract_still_syncs() {
        let (_guard, db) = setup("op_queue_sweep_repeat").await;
        let buffer = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        feed_overlay(&ctx, DESTINATION, relay_logs()).await;
        buffer.run().await.unwrap();
        let init = message_0(&db).await.unwrap().init_timestamp;

        let rows = sweep::select(&ctx, DESTINATION, 895_701).await.unwrap();
        assert!(!rows.is_empty());
        sweep::retract_in_buffer(&ctx, &rows).await.unwrap();
        assert_eq!(ctx.expiry.placement(id0()), Some(due_at(init)));

        let mut ctx2 = ctx.clone();
        ctx2.expiry = Arc::new(
            ExpiryQueue::new(
                BRIDGE_ID,
                OpInteropIndexerSettings::default().expiry_window_secs,
                ctx.progress.clone(),
            )
            .unwrap(),
        );
        assert_eq!(ctx2.expiry.placement(id0()), None);
        // Everything is retracted already: `retract` returns `false`.
        sweep::retract_in_buffer(&ctx2, &rows).await.unwrap();
        assert_eq!(ctx2.expiry.placement(id0()), Some(due_at(init)));
    }

    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_expiry_queue_keeps_the_item_when_the_buffer_call_fails() {
        let (_guard, db) = setup("op_queue_buffer_call_fails").await;
        let buffer: Arc<MessageBuffer<Message>> = new_buffer(&db, Duration::from_secs(60));
        let ctx = run_context(&db, buffer.clone());

        feed(&ctx, SOURCE, send_batch()).await;
        let key = message_0_key();
        let item = ctx.expiry.placement(key.message_id);
        assert!(item.is_some());

        // The `u16` version is exhausted after at most 65 535 calls.
        let mut exhausted = false;
        for _ in 0..70_000 {
            if ctx
                .expiry
                .alter_unrecorded(&ctx.buffer, key, |m| {
                    m.sources[0].nonce += U256::from(1);
                })
                .await
                .is_err()
            {
                exhausted = true;
                break;
            }
        }
        assert!(exhausted, "the version counter overflows");
        assert_eq!(ctx.expiry.placement(key.message_id), item);

        ctx.expiry
            .alter_unrecorded(&ctx.buffer, key, |m| m.sources.clear())
            .await
            .expect_err("the call still fails");
        assert_eq!(
            ctx.expiry.placement(key.message_id),
            item,
            "the item is put back"
        );
    }
}
