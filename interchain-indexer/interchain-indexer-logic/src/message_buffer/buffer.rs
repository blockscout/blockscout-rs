// SPDX-License-Identifier: LicenseRef-Blockscout

use std::sync::Arc;

use alloy::primitives::{BlockNumber, ChainId};
use anyhow::Result;
use dashmap::{
    DashMap,
    mapref::{entry::Entry as DashEntry, one::RefMut},
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::{
    buffer_item::BufferItem,
    metrics,
    types::{Consolidate, Key},
};
use crate::{
    IndexedChains, InterchainDatabase, StatsService, TokenInfoService,
    settings::MessageBufferSettings,
};

/// Tiered message buffer with hot (memory) and cold (Postgres) storage.
///
/// This struct is safe to share across tasks; per-message updates are
/// synchronized by the underlying `DashMap`.
pub struct MessageBuffer<T: Consolidate + Default> {
    /// Hot tier: in-memory entries
    pub(super) inner: DashMap<Key, BufferItem<T>>,
    /// Configuration
    pub(super) config: MessageBufferSettings,
    /// Statistics orchestration (projection, enrichment kickoff) and DB access for cold tier.
    pub(super) stats: Arc<StatsService>,
    /// Lock for maintenance operations (offload/flush)
    pub(super) maintenance_lock: RwLock<()>,
}

impl<T: Consolidate + Default> MessageBuffer<T> {
    /// Create a new tiered message buffer.
    ///
    /// Note: no data is eagerly loaded from cold storage. Entries are restored
    /// on-demand via `get_mut_or_default` / `alter`.
    #[allow(dead_code)] // embedders/tests; production indexer uses [`Self::new_with_stats`]
    pub fn new(db: InterchainDatabase, config: MessageBufferSettings) -> Arc<Self> {
        Self::new_with_stats(
            Arc::new(StatsService::new(
                Arc::new(db),
                None,
                Default::default(),
                IndexedChains::AllIndexed,
            )),
            config,
        )
    }

    pub fn new_with_stats(stats: Arc<StatsService>, config: MessageBufferSettings) -> Arc<Self> {
        Arc::new(Self {
            inner: DashMap::new(),
            config,
            stats,
            maintenance_lock: RwLock::new(()),
        })
    }

    /// Convenience constructor for embedders that do not share an [`Arc<StatsService>`].
    #[allow(dead_code)]
    pub fn new_with_token_info(
        db: InterchainDatabase,
        config: MessageBufferSettings,
        token_info: Option<Arc<TokenInfoService>>,
    ) -> Arc<Self> {
        Self::new_with_stats(
            Arc::new(StatsService::new(
                Arc::new(db),
                token_info,
                Default::default(),
                IndexedChains::AllIndexed,
            )),
            config,
        )
    }

    async fn restore(&self, key: Key) -> Result<Option<BufferItem<T>>> {
        let row = self
            .stats
            .interchain_db()
            .get_pending_message(key.message_id, key.bridge_id as i32)
            .await?;

        let bridge = key.bridge_id.to_string();
        let entry = if let Some(row) = row {
            metrics::BUFFER_RESTORE_TOTAL
                .with_label_values(&[&bridge, "hit"])
                .inc();
            Some(serde_json::from_value(row.payload)?)
        } else {
            metrics::BUFFER_RESTORE_TOTAL
                .with_label_values(&[&bridge, "miss"])
                .inc();
            None
        };

        Ok(entry)
    }

    /// Get existing entry or insert a new default entry, returning a mutable reference.
    ///
    /// If the entry is restored from cold tier, its `hot_since` is reset to
    /// `Utc::now()` to ensure a full TTL in memory.
    pub async fn get_mut_or_default(&self, key: Key) -> Result<RefMut<'_, Key, BufferItem<T>>>
    where
        T: Default,
    {
        match self.inner.get_mut(&key) {
            Some(entry) => Ok(entry),
            None => {
                let value = self
                    .restore(key)
                    .await?
                    .unwrap_or_else(|| BufferItem::new(T::default()));

                let entry = match self.inner.entry(key) {
                    DashEntry::Occupied(entry) => entry.into_ref(),
                    DashEntry::Vacant(entry) => entry.insert(value),
                };

                Ok(entry)
            }
        }
    }

    /// Get-or-create the entry, mutate its inner message, and record cursors.
    ///
    /// This is the primary API used by indexers during log processing. It
    /// ensures that every mutation increments the entry `version` and records
    /// the chain/block that produced the update (for safe cursor advancement).
    pub async fn alter(
        &self,
        key: Key,
        chain_id: ChainId,
        block_number: BlockNumber,
        mutator: impl FnOnce(&mut T) -> Result<()>,
    ) -> Result<()>
    where
        T: Default,
    {
        let mut entry = self.get_mut_or_default(key).await?;
        mutator(&mut entry.inner)?;
        entry.record_block(chain_id, block_number);
        entry.touch()?;
        Ok(())
    }

    /// Like `alter`, but records no block. For a mutation that is not an
    /// observation of a block at or below the confirmation tag (ADR-022): an
    /// overlay leg. Never for confirmed data, unless the caller persists the
    /// entry itself before its own cursor moves (the OP finality reader,
    /// ADR-025): an unrecorded block cannot hold `realtime_cursor` back, so a
    /// lost hot entry would not be re-read.
    ///
    /// `mutator` returns whether it changed the entry; only a changed entry is
    /// touched (version bump). Such a caller can apply the same data on every
    /// tick, and the version is a persisted `u16` that never goes back.
    pub async fn alter_unrecorded(
        &self,
        key: Key,
        mutator: impl FnOnce(&mut T) -> Result<bool>,
    ) -> Result<()>
    where
        T: Default,
    {
        let mut entry = self.get_mut_or_default(key).await?;
        if mutator(&mut entry.inner)? {
            entry.touch()?;
        }
        Ok(())
    }

    /// Mutates the entries of `keys` that exist in the hot or the cold tier,
    /// never creating one, recording no block, and persists every existing entry
    /// it was given to `pending_messages` before returning (ADR-022: the sweep).
    /// Holds the maintenance lock, so no maintenance cycle plans or offloads an
    /// older snapshot in between. `mutator` returns whether it changed the entry;
    /// only changed entries are touched (version bump). Returns the keys that
    /// existed.
    ///
    /// Every existing entry is persisted, changed or not: a previous call may
    /// have changed a hot entry and then failed to persist it, and only an
    /// unconditional persist makes that state durable. An absent key is a
    /// message already evicted as completed or one that never reached the
    /// buffer; a default entry would become a `pending_messages` row that never
    /// finalizes.
    pub async fn alter_existing_durably(
        &self,
        keys: &[Key],
        mutator: impl Fn(&mut T) -> bool,
    ) -> Result<Vec<Key>> {
        let _maintenance = self.maintenance_lock.write().await;

        let mut seen = std::collections::HashSet::new();
        let mut existing = Vec::new();
        let mut snapshots: Vec<(Key, BufferItem<T>)> = Vec::new();
        for key in keys.iter().copied().filter(|key| seen.insert(*key)) {
            // The guard is dropped at the end of this block, before any await.
            let hot = {
                match self.inner.get_mut(&key) {
                    Some(mut entry) => {
                        if mutator(&mut entry.inner) {
                            entry.touch()?;
                        }
                        Some(entry.clone())
                    }
                    None => None,
                }
            };
            let snapshot = match hot {
                Some(snapshot) => snapshot,
                None => {
                    let Some(restored) = self.restore(key).await? else {
                        continue;
                    };
                    match self.inner.entry(key) {
                        DashEntry::Occupied(occupied) => {
                            // A concurrent `alter` won the race.
                            let mut entry = occupied.into_ref();
                            if mutator(&mut entry.inner) {
                                entry.touch()?;
                            }
                            entry.clone()
                        }
                        DashEntry::Vacant(vacant) => {
                            let mut entry = vacant.insert(restored);
                            if mutator(&mut entry.inner) {
                                entry.touch()?;
                            }
                            entry.clone()
                        }
                    }
                }
            };
            existing.push(key);
            snapshots.push((key, snapshot));
        }

        super::persistence::upsert_pending_entries(
            self.stats.interchain_db().db.as_ref(),
            &snapshots,
        )
        .await?;
        Ok(existing)
    }

    /// Writes every hot entry to `pending_messages` and keeps it hot, under the
    /// maintenance lock, so no cycle offloads or evicts an entry in between.
    /// Run before catch-up completion is persisted
    /// (`LogStream::before_catchup_complete`): that write moves the catch-up
    /// cursor past the blocks hot entries hold it at, so after a restart only
    /// the cold tier still has them. A snapshot keeps its version, so a dirty
    /// entry restored from it is flushed as it would have been.
    pub async fn persist_hot(&self) -> Result<()> {
        let _maintenance = self.maintenance_lock.write().await;
        let snapshots: Vec<(Key, BufferItem<T>)> = self
            .inner
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect();
        super::persistence::upsert_pending_entries(
            self.stats.interchain_db().db.as_ref(),
            &snapshots,
        )
        .await?;
        Ok(())
    }

    /// Test-only: whether `key` currently has a hot-tier entry. Lets tests outside
    /// `message_buffer` assert eviction/absence without widening `inner`.
    #[cfg(test)]
    pub(crate) fn contains_hot(&self, key: &Key) -> bool {
        self.inner.contains_key(key)
    }

    /// The background maintenance loop. Returns at `stop`; a cycle in progress
    /// runs to its end.
    pub async fn maintenance_loop(self: Arc<Self>, stop: CancellationToken) {
        let mut interval = tokio::time::interval(self.config.maintenance_interval);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                _ = interval.tick() => {
                    if let Err(e) = self.run().await {
                        metrics::BUFFER_MAINTENANCE_ERRORS_TOTAL.inc();
                        tracing::error!(error = ?e, "buffer maintenance failed");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use chrono::DateTime;
    use interchain_indexer_entity::{
        bridges, pending_messages, sea_orm_active_enums::MessageStatus,
    };
    use sea_orm::{ActiveValue, EntityTrait};
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::{message_buffer::ConsolidatedMessage, test_utils::init_db};

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    struct DummyMessage {
        consolidatable: bool,
        is_final: bool,
        counter: u64,
    }

    impl Consolidate for DummyMessage {
        fn consolidate(&self, key: &Key) -> anyhow::Result<Option<ConsolidatedMessage>> {
            if !self.consolidatable {
                return Ok(None);
            }

            Ok(Some(ConsolidatedMessage {
                is_final: self.is_final,
                replace_existing: false,
                message: interchain_indexer_entity::crosschain_messages::ActiveModel {
                    id: ActiveValue::Set(key.message_id),
                    bridge_id: ActiveValue::Set(key.bridge_id as i32),
                    status: ActiveValue::Set(MessageStatus::Initiated),
                    stats_processed: ActiveValue::Set(0),
                    ..Default::default()
                },
                transfers: vec![],
                amb_confirmations: vec![],
                amb_anomalies: vec![],
                op_interop_events: vec![],
                unsettled: false,
            }))
        }
    }

    fn test_buffer_settings() -> MessageBufferSettings {
        MessageBufferSettings {
            hot_ttl: Duration::from_secs(60),
            maintenance_interval: Duration::from_secs(60),
        }
    }

    async fn new_buffer(name: &str) -> Arc<MessageBuffer<DummyMessage>> {
        // These tests need a DB-backed InterchainDatabase because MessageBuffer
        // stores it. We don't *intend* to hit the DB when using alter (hot
        // tier), but constructing the buffer requires a DB handle.
        let db = init_db(name).await;
        let db = crate::InterchainDatabase::new(db.client());
        MessageBuffer::new(db, test_buffer_settings())
    }

    #[test]
    fn test_entry_needs_flush_tracks_last_flushed_version() {
        let mut entry = BufferItem::new(DummyMessage {
            consolidatable: true,
            is_final: false,
            counter: 0,
        });

        // Newly created entry: considered flushed at version=0.
        assert!(!entry.is_dirty());

        // After a change, version increments and needs_flush becomes true.
        entry.touch().unwrap();
        assert!(entry.is_dirty());

        // Simulate successful flush.
        entry.last_flushed_version = entry.version;
        assert!(!entry.is_dirty());

        // Another modification should require a flush again.
        entry.touch().unwrap();
        assert!(entry.is_dirty());
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_mutates_existing_hot_entry_and_updates_cursors_version() {
        let buffer = new_buffer("buffer_alter_hot").await;
        let key = Key::new(1, 1);

        buffer
            .inner
            .insert(key, BufferItem::new(DummyMessage::default()));

        buffer
            .alter(key, 100, 123, |m| {
                m.counter += 1;
                Ok(())
            })
            .await
            .unwrap();

        let entry = buffer.inner.get(&key).expect("entry must exist");
        assert_eq!(entry.inner.counter, 1);
        assert_eq!(entry.version, 1, "touch() must bump version");
        let blocks = entry
            .touched_blocks
            .get(&100)
            .expect("touched blocks missing");
        assert!(blocks.contains(&123));
        assert_eq!(blocks.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_inserts_default_when_missing() {
        let buffer = new_buffer("buffer_alter_default").await;
        let key = Key::new(2, 1);

        buffer
            .alter(key, 200, 7, |m| {
                // default counter is 0
                m.counter += 10;
                Ok(())
            })
            .await
            .unwrap();

        let entry = buffer.inner.get(&key).expect("entry must exist");
        assert_eq!(entry.inner.counter, 10);
        let blocks = entry
            .touched_blocks
            .get(&200)
            .expect("touched blocks missing");
        assert!(blocks.contains(&7));
        assert_eq!(blocks.len(), 1);
        assert_eq!(entry.version, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_concurrent_serializes_per_key_no_deadlock() {
        let buffer = new_buffer("buffer_alter_concurrent").await;
        let key = Key::new(3, 1);

        // Run several concurrent alterations on the same key.
        let tasks = (0..32u64).map(|i| {
            let buffer = buffer.clone();
            async move {
                buffer
                    .alter(key, 300, i, |m| {
                        m.counter += 1;
                        Ok(())
                    })
                    .await
            }
        });

        let results = futures::future::join_all(tasks).await;
        for r in results {
            r.unwrap();
        }

        let entry = buffer.inner.get(&key).expect("entry must exist");
        assert_eq!(entry.inner.counter, 32);
        assert_eq!(entry.version, 32);
        // Concurrent updates should serialize per key; cursor range should cover all blocks.
        let blocks = entry
            .touched_blocks
            .get(&300)
            .expect("touched blocks missing");
        let mut sorted: Vec<_> = blocks.iter().copied().collect();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..=31).collect::<Vec<_>>());
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_loads_from_cold_tier_then_mutates() {
        let test_db = init_db("buffer_alter_cold_then_mutate").await;
        let db = crate::InterchainDatabase::new(test_db.client());
        let buffer = MessageBuffer::new(db.clone(), test_buffer_settings());

        let key = Key::new(10, 1);
        let cold_entry = BufferItem::new(DummyMessage {
            consolidatable: false,
            is_final: false,
            counter: 5,
        });

        // Ensure FK prerequisites exist.
        // pending_messages.bridge_id references bridges table.
        db.upsert_bridges(vec![bridges::ActiveModel {
            id: ActiveValue::Set(key.bridge_id as i32),
            name: ActiveValue::Set("test_bridge".to_string()),
            enabled: ActiveValue::Set(true),
            ..Default::default()
        }])
        .await
        .unwrap();

        // Seed cold tier.
        db.upsert_pending_message(pending_messages::ActiveModel {
            message_id: ActiveValue::Set(key.message_id),
            bridge_id: ActiveValue::Set(key.bridge_id as i32),
            payload: ActiveValue::Set(serde_json::to_value(&cold_entry).unwrap()),
            created_at: ActiveValue::Set(Some(chrono::Utc::now().naive_utc())),
        })
        .await
        .unwrap();

        // Sanity: not in hot tier before access.
        assert!(buffer.inner.get(&key).is_none());

        // Mutate via alter: should load from cold tier (pending_messages), promote to hot tier,
        // then apply mutation and cursor/version updates.
        buffer
            .alter(key, 777, 42, |m: &mut DummyMessage| {
                m.counter += 1;
                Ok(())
            })
            .await
            .unwrap();

        let entry = buffer
            .inner
            .get(&key)
            .expect("entry must be promoted to hot tier");
        assert_eq!(entry.inner.counter, 6);
        assert_eq!(entry.version, 1);
        let blocks = entry
            .touched_blocks
            .get(&777)
            .expect("touched blocks missing");
        assert!(blocks.contains(&42));
        assert_eq!(blocks.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_restore_resets_created_at_for_hot_ttl() {
        let test_db = init_db("buffer_restore_created_at").await;
        let db = crate::InterchainDatabase::new(test_db.client());
        let buffer = MessageBuffer::new(db.clone(), test_buffer_settings());

        let key = Key::new(11, 1);

        // Ensure FK prerequisites exist.
        db.upsert_bridges(vec![bridges::ActiveModel {
            id: ActiveValue::Set(key.bridge_id as i32),
            name: ActiveValue::Set("test_bridge".to_string()),
            enabled: ActiveValue::Set(true),
            ..Default::default()
        }])
        .await
        .unwrap();

        let payload_created_at = DateTime::from_timestamp(1_000, 0).unwrap().naive_utc();
        let mut cold_entry = BufferItem::new(DummyMessage {
            consolidatable: false,
            is_final: false,
            counter: 0,
        });
        cold_entry.hot_since = payload_created_at;

        db.upsert_pending_message(pending_messages::ActiveModel {
            message_id: ActiveValue::Set(key.message_id),
            bridge_id: ActiveValue::Set(key.bridge_id as i32),
            payload: ActiveValue::Set(serde_json::to_value(&cold_entry).unwrap()),
            created_at: ActiveValue::NotSet,
        })
        .await
        .unwrap();

        // Trigger restore by mutating (which calls get_mut_or_default).
        buffer
            .alter(key, 1, 1, |_m: &mut DummyMessage| Ok(()))
            .await
            .unwrap();

        let entry = buffer.inner.get(&key).expect("entry must be restored");

        // created_at must not come from payload nor from the pending_messages row timestamp.
        assert_ne!(entry.hot_since, payload_created_at);

        // created_at should be set to "now" on restore (allow some slack).
        let now = chrono::Utc::now().naive_utc();
        let drift = now
            .signed_duration_since(entry.hot_since)
            .num_seconds()
            .abs();

        assert!(
            drift <= 2,
            "expected restored created_at to be set near now; drift={}s (entry={}, now={})",
            drift,
            entry.hot_since,
            now
        );
    }

    async fn seed_bridge(db: &crate::InterchainDatabase, bridge_id: i32) {
        db.upsert_bridges(vec![bridges::ActiveModel {
            id: ActiveValue::Set(bridge_id),
            name: ActiveValue::Set("test_bridge".to_string()),
            enabled: ActiveValue::Set(true),
            ..Default::default()
        }])
        .await
        .unwrap();
    }

    async fn pending_row(
        db: &crate::InterchainDatabase,
        key: Key,
    ) -> Option<pending_messages::Model> {
        db.get_pending_message(key.message_id, key.bridge_id as i32)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_unrecorded_records_no_block() {
        let buffer = new_buffer("buffer_alter_unrecorded").await;
        let key = Key::new(21, 1);

        buffer
            .alter_unrecorded(key, |m: &mut DummyMessage| {
                m.counter += 1;
                Ok(true)
            })
            .await
            .unwrap();
        buffer.alter_unrecorded(key, |_m| Ok(false)).await.unwrap();

        let entry = buffer.inner.get(&key).expect("entry must exist");
        assert_eq!(entry.inner.counter, 1);
        assert_eq!(entry.version, 1, "the version is bumped by the change only");
        assert!(entry.touched_blocks.is_empty(), "no block is recorded");
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_existing_durably_never_creates() {
        let test_db = init_db("buffer_durably_never_creates").await;
        let db = crate::InterchainDatabase::new(test_db.client());
        seed_bridge(&db, 1).await;
        let buffer = MessageBuffer::<DummyMessage>::new(db.clone(), test_buffer_settings());
        let key = Key::new(22, 1);

        let existing = buffer
            .alter_existing_durably(&[key], |_m| true)
            .await
            .unwrap();

        assert!(existing.is_empty());
        assert!(buffer.inner.get(&key).is_none(), "no hot entry");
        assert!(pending_row(&db, key).await.is_none(), "no pending row");
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_existing_durably_restores_and_persists() {
        let test_db = init_db("buffer_durably_restores").await;
        let db = crate::InterchainDatabase::new(test_db.client());
        seed_bridge(&db, 1).await;
        let buffer = MessageBuffer::<DummyMessage>::new(db.clone(), test_buffer_settings());

        // A key only in the cold tier.
        let cold_key = Key::new(23, 1);
        let cold_entry = BufferItem::new(DummyMessage {
            consolidatable: false,
            is_final: false,
            counter: 5,
        });
        db.upsert_pending_message(pending_messages::ActiveModel {
            message_id: ActiveValue::Set(cold_key.message_id),
            bridge_id: ActiveValue::Set(cold_key.bridge_id as i32),
            payload: ActiveValue::Set(serde_json::to_value(&cold_entry).unwrap()),
            created_at: ActiveValue::NotSet,
        })
        .await
        .unwrap();

        // A hot key whose mutator reports no change.
        let hot_key = Key::new(24, 1);
        buffer
            .inner
            .insert(hot_key, BufferItem::new(DummyMessage::default()));

        let existing = buffer
            .alter_existing_durably(&[cold_key, hot_key, cold_key], |m| {
                if m.counter == 5 {
                    m.counter = 6;
                    true
                } else {
                    false
                }
            })
            .await
            .unwrap();

        assert_eq!(existing, vec![cold_key, hot_key], "distinct keys, in order");
        let restored = buffer.inner.get(&cold_key).expect("restored into hot");
        assert_eq!(restored.inner.counter, 6);
        assert_eq!(restored.version, 1, "a changed entry is touched");
        assert!(restored.touched_blocks.is_empty(), "no block is recorded");
        drop(restored);
        let hot = buffer.inner.get(&hot_key).unwrap();
        assert_eq!(hot.version, 0, "an unchanged entry is not touched");
        drop(hot);

        let stored: BufferItem<DummyMessage> =
            serde_json::from_value(pending_row(&db, cold_key).await.unwrap().payload).unwrap();
        assert_eq!(stored.inner.counter, 6, "the change is durable");

        // The unchanged hot entry is persisted too: delete its row, call again.
        let hot_row = pending_row(&db, hot_key)
            .await
            .expect("hot entry persisted");
        pending_messages::Entity::delete_by_id((hot_row.message_id, hot_row.bridge_id))
            .exec(db.db.as_ref())
            .await
            .unwrap();
        assert!(pending_row(&db, hot_key).await.is_none());
        buffer
            .alter_existing_durably(&[hot_key], |_m| false)
            .await
            .unwrap();
        assert!(pending_row(&db, hot_key).await.is_some());
    }

    #[tokio::test]
    #[ignore = "needs database to construct InterchainDatabase"]
    async fn test_alter_existing_durably_waits_for_maintenance() {
        let test_db = init_db("buffer_durably_waits").await;
        let db = crate::InterchainDatabase::new(test_db.client());
        seed_bridge(&db, 1).await;
        let buffer = MessageBuffer::<DummyMessage>::new(db.clone(), test_buffer_settings());
        let key = Key::new(25, 1);
        buffer
            .inner
            .insert(key, BufferItem::new(DummyMessage::default()));

        let guard = buffer.maintenance_lock.write().await;
        let task = tokio::spawn({
            let buffer = buffer.clone();
            async move { buffer.alter_existing_durably(&[key], |_m| true).await }
        });
        let mut task = std::pin::pin!(task);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut task)
                .await
                .is_err(),
            "blocked while maintenance holds the lock"
        );

        drop(guard);
        let existing = task.await.unwrap().unwrap();
        assert_eq!(existing, vec![key]);
    }
}
