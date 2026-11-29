// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::{
    coin_type::Coin,
    entity::subgraph::domain::{DetailedDomain, Domain},
    protocols::DomainNameOnProtocol,
    subgraph::sql,
};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{OwnedMutexGuard, Semaphore};
use tracing::instrument;

use super::offchain::offchain_resolve;

const MAX_LEVEL: usize = 5;

/// Offchain resolutions that may run at the same time.
const MAX_CONCURRENT_OFFCHAIN_RESOLUTIONS: usize = 8;
/// How long a request waits for its turn before it skips offchain resolution
/// and is served from the database.
const OFFCHAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct SubgraphPatcher {
    offchain_permits: Semaphore,
    offchain_in_flight: KeyedLocks,
}

impl Default for SubgraphPatcher {
    fn default() -> Self {
        Self {
            offchain_permits: Semaphore::new(MAX_CONCURRENT_OFFCHAIN_RESOLUTIONS),
            offchain_in_flight: KeyedLocks::default(),
        }
    }
}

impl SubgraphPatcher {
    pub fn new() -> Self {
        Default::default()
    }

    #[instrument(skip_all, fields(name = %from_user.inner.name()))]
    pub async fn handle_user_domain_names(
        &self,
        db: &PgPool,
        from_user: &DomainNameOnProtocol<'_>,
    ) -> Result<(), anyhow::Error> {
        let protocol = from_user.deployed_protocol.protocol;
        let level = from_user.inner.level();
        let range = 2..=MAX_LEVEL;
        let level_is_fine = range.contains(&level);
        if protocol.info.protocol_specific.try_offchain_resolve() && level_is_fine {
            // Same name: wait for the running resolution and reuse its cached
            // result. Other names: run in parallel up to the permit limit.
            let key = format!("{}-{}", protocol.info.slug, from_user.inner.id());
            let turn = async {
                let name_guard = self.offchain_in_flight.lock(key).await;
                let permit = self.offchain_permits.acquire().await;
                (name_guard, permit)
            };
            match tokio::time::timeout(OFFCHAIN_QUEUE_TIMEOUT, turn).await {
                Ok((_name_guard, Ok(_permit))) => offchain_resolve(db, from_user).await?,
                Ok((_, Err(_closed))) => {
                    tracing::error!("offchain resolution semaphore is closed");
                }
                Err(_) => {
                    tracing::warn!(
                        timeout =? OFFCHAIN_QUEUE_TIMEOUT,
                        "offchain resolution queue is full, skipping it"
                    );
                }
            }
        };

        Ok(())
    }

    pub fn patched_domain(
        &self,
        pool: Arc<PgPool>,
        mut from_db: Domain,
        from_user: &DomainNameOnProtocol<'_>,
    ) -> Domain {
        if from_db.name.as_deref() != Some(from_user.inner.name())
            && from_db.id == from_user.inner.id()
        {
            tracing::warn!(
                domain_id = from_db.id,
                input_name = from_user.inner.name(),
                domain_name = from_db.name,
                "domain has invalid name, creating task to fix to"
            );
            from_db.name = Some(from_user.inner.name().to_string());
            update_domain_name_in_background(pool, from_user.clone());
        };
        from_db
    }

    pub fn patched_detailed_domain(
        &self,
        pool: Arc<PgPool>,
        mut from_db: DetailedDomain,
        from_user: &DomainNameOnProtocol<'_>,
    ) -> DetailedDomain {
        if from_db.name.as_deref() != Some(from_user.inner.name())
            && from_db.id == from_user.inner.id()
        {
            tracing::warn!(
                domain_id = from_db.id,
                input_name = from_user.inner.name(),
                domain_name = from_db.name,
                "domain has invalid name, creating task to fix to"
            );
            from_db.name = Some(from_user.inner.name().to_string());
            from_db.label_name = Some(from_user.inner.label_name().to_string());
            update_domain_name_in_background(pool, from_user.clone());
        };
        from_db.other_addresses = sqlx::types::Json(
            from_db
                .other_addresses
                .0
                .into_iter()
                .map(|(coin_type, address)| {
                    let coin = Coin::find_or_unknown(&coin_type);
                    let address = if let Some(encoding) = coin.encoding {
                        encoding.encode(&address).unwrap_or(address)
                    } else {
                        address
                    };
                    (coin.name, address)
                })
                .collect(),
        );
        from_db
    }
}

fn update_domain_name_in_background(pool: Arc<PgPool>, domain_name: DomainNameOnProtocol) {
    let schema = domain_name
        .deployed_protocol
        .protocol
        .subgraph_schema
        .clone();
    let domain_name = domain_name.inner.clone();
    tokio::spawn(async move {
        let name = domain_name.name().to_string();
        match sql::update_domain_name(pool.as_ref(), &schema, domain_name).await {
            Ok(r) => {
                tracing::info!(
                    rows_affected = r.rows_affected(),
                    name =? name,
                    "successfully updated domain name"
                );
            }
            Err(err) => {
                tracing::error!(name =? name, "cannot update domain name: {err}")
            }
        }
    });
}

/// One async lock per key, removed once nobody holds or waits for it.
///
/// Every holder or waiter is counted in `users`; the count only changes under
/// the map mutex, so the last one out always removes the entry.
#[derive(Debug, Default)]
struct KeyedLocks {
    locks: Mutex<HashMap<String, KeyedLock>>,
}

#[derive(Debug, Default)]
struct KeyedLock {
    lock: Arc<tokio::sync::Mutex<()>>,
    users: usize,
}

impl KeyedLocks {
    async fn lock(&self, key: String) -> KeyedGuard<'_> {
        let lock = {
            let mut map = self.map();
            let entry = map.entry(key.clone()).or_default();
            entry.users += 1;
            entry.lock.clone()
        };
        // created before waiting so that a cancelled wait is counted out too
        let user = KeyedUser { owner: self, key };
        let guard = lock.lock_owned().await;
        KeyedGuard {
            _guard: guard,
            _user: user,
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, KeyedLock>> {
        self.locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct KeyedGuard<'a> {
    _guard: OwnedMutexGuard<()>,
    _user: KeyedUser<'a>,
}

struct KeyedUser<'a> {
    owner: &'a KeyedLocks,
    key: String,
}

impl Drop for KeyedUser<'_> {
    fn drop(&mut self) {
        let mut map = self.owner.map();
        if let Some(entry) = map.get_mut(&self.key) {
            entry.users -= 1;
            if entry.users == 0 {
                map.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keyed_locks_serialize_same_key_only() {
        let locks = Arc::new(KeyedLocks::default());
        let a = locks.lock("a".to_string()).await;
        // other key is not blocked
        let _b = tokio::time::timeout(Duration::from_millis(100), locks.lock("b".to_string()))
            .await
            .expect("other key must not wait");
        // same key waits
        assert!(
            tokio::time::timeout(Duration::from_millis(100), locks.lock("a".to_string()))
                .await
                .is_err()
        );
        drop(a);
        let _a = tokio::time::timeout(Duration::from_millis(100), locks.lock("a".to_string()))
            .await
            .expect("released key must be free");
    }

    #[tokio::test]
    async fn keyed_locks_are_removed_after_use() {
        let locks = Arc::new(KeyedLocks::default());
        {
            let held = locks.lock("a".to_string()).await;
            // a waiter that gives up must not leak the entry
            let _ =
                tokio::time::timeout(Duration::from_millis(50), locks.lock("a".to_string())).await;
            let waiter = {
                let locks = locks.clone();
                tokio::spawn(async move {
                    let _guard = locks.lock("a".to_string()).await;
                })
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(held);
            waiter.await.unwrap();
        }
        assert!(locks.map().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn keyed_locks_concurrent_release_leaves_no_entries() {
        let locks = Arc::new(KeyedLocks::default());
        for round in 0..200 {
            let tasks: Vec<_> = (0..16)
                .map(|i| {
                    let locks = locks.clone();
                    tokio::spawn(async move {
                        let key = format!("{round}-{}", i % 2);
                        // some waiters give up, some get the lock
                        let _ =
                            tokio::time::timeout(Duration::from_micros(50), locks.lock(key)).await;
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
        }
        assert!(locks.map().is_empty());
    }
}
