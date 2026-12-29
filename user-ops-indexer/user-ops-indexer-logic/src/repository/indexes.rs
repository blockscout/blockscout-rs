// SPDX-License-Identifier: LicenseRef-Blockscout

//! Indexes that take too long to build in a migration.
//!
//! Migrations run in a single transaction before the service starts, so they can't use
//! `CREATE INDEX CONCURRENTLY`, and on large tables they would keep both the API and the indexer
//! down until the build finishes.

use sea_orm::{
    sqlx::{self, Connection, Executor, PgConnection},
    DatabaseConnection,
};
use std::time::{Duration, Instant};
use tokio::time::sleep;

const SENDER_BLOCK_NUMBER_INDEX: &str = "user_operations_sender_block_number_index";

/// Arbitrary key of the Postgres advisory lock that is held while the index is being built.
const BUILD_LOCK_KEY: i64 = 7_305_118_264_490_213_577;

const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Builds the index that serves the newest operations of one sender, unless it already exists.
/// Meant to be spawned in background. A failed build is retried on the next start.
pub async fn create_sender_block_number_index(db: DatabaseConnection) {
    if let Err(err) = ensure_sender_block_number_index(&db, POLL_INTERVAL).await {
        tracing::error!(
            error = ?err,
            index = SENDER_BLOCK_NUMBER_INDEX,
            "failed to build index, will retry on the next start"
        );
    }
}

async fn ensure_sender_block_number_index(
    db: &DatabaseConnection,
    poll_interval: Duration,
) -> Result<(), sqlx::Error> {
    // Detached, so that neither the session settings nor the lock can get back into the pool.
    // Closing the connection releases the lock.
    let mut conn = db.get_postgres_connection_pool().acquire().await?.detach();
    conn.execute("SET statement_timeout = 0; SET lock_timeout = 0")
        .await?;

    // After a restart, Postgres may still be running the build of the previous process.
    // Poll, as a blocked `pg_advisory_lock` holds a snapshot, which `CREATE INDEX CONCURRENTLY`
    // waits for, and the two would deadlock.
    while !try_lock_build(&mut conn).await? {
        tracing::info!(
            index = SENDER_BLOCK_NUMBER_INDEX,
            "index is being built by another process, waiting"
        );
        sleep(poll_interval).await;
    }

    while let Some(is_valid) = find_index_validity(&mut conn).await? {
        if is_valid {
            return conn.close().await;
        }
        // An index is invalid both after an interrupted build and during a running one,
        // which may have been started manually.
        if is_table_under_maintenance(&mut conn).await? {
            tracing::info!(
                index = SENDER_BLOCK_NUMBER_INDEX,
                "index is invalid, but may still be being built, waiting"
            );
            sleep(poll_interval).await;
            continue;
        }
        tracing::warn!(
            index = SENDER_BLOCK_NUMBER_INDEX,
            "dropping invalid index left by an interrupted build"
        );
        conn.execute("DROP INDEX CONCURRENTLY IF EXISTS user_operations_sender_block_number_index")
            .await?;
    }

    tracing::info!(index = SENDER_BLOCK_NUMBER_INDEX, "building index");
    let started_at = Instant::now();
    conn.execute(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS user_operations_sender_block_number_index \
         ON user_operations (sender, block_number DESC)",
    )
    .await?;
    tracing::info!(
        index = SENDER_BLOCK_NUMBER_INDEX,
        elapsed = ?started_at.elapsed(),
        "index is built"
    );

    conn.close().await
}

async fn try_lock_build(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(BUILD_LOCK_KEY)
        .fetch_one(conn)
        .await
}

/// Returns `None` if the index doesn't exist.
async fn find_index_validity(conn: &mut PgConnection) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar("SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)")
        .bind(SENDER_BLOCK_NUMBER_INDEX)
        .fetch_optional(conn)
        .await
}

/// Checks for the lock that `CREATE INDEX CONCURRENTLY` holds on the table during the whole build.
/// Vacuum takes the same lock, in which case we just wait for longer than necessary.
async fn is_table_under_maintenance(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"
SELECT EXISTS (
    SELECT 1
    FROM pg_locks
    WHERE locktype = 'relation'
      AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
      AND relation = to_regclass('user_operations')
      AND mode = 'ShareUpdateExclusiveLock'
      AND granted
      AND pid <> pg_backend_pid()
)"#,
    )
    .fetch_one(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::tests::TestMigrator;
    use blockscout_service_launcher::test_database::TestDbGuard;
    use pretty_assertions::assert_eq;
    use sea_orm::sqlx::PgPool;
    use std::{future::Future, sync::Arc};
    use tokio::{task::JoinHandle, time::timeout};

    const TEST_POLL_INTERVAL: Duration = Duration::from_millis(50);

    async fn init_db(name: &str) -> Arc<DatabaseConnection> {
        TestDbGuard::new::<TestMigrator>(name).await.client()
    }

    async fn ensure_index(db: &DatabaseConnection) {
        within_timeout(ensure_sender_block_number_index(db, TEST_POLL_INTERVAL))
            .await
            .unwrap();
    }

    fn spawn_ensure_index(db: &Arc<DatabaseConnection>) -> JoinHandle<Result<(), sqlx::Error>> {
        let db = db.clone();
        tokio::spawn(async move { ensure_sender_block_number_index(&db, TEST_POLL_INTERVAL).await })
    }

    async fn within_timeout<T>(future: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(10), future)
            .await
            .expect("timed out")
    }

    async fn assert_keeps_waiting(task: &JoinHandle<Result<(), sqlx::Error>>) {
        sleep(TEST_POLL_INTERVAL * 6).await;
        assert!(!task.is_finished());
    }

    /// Returns (index oid, is valid, definition)
    async fn get_index(pool: &PgPool) -> Option<(i64, bool, String)> {
        sqlx::query_as(
            "SELECT indexrelid::bigint, indisvalid, pg_get_indexdef(indexrelid) \
             FROM pg_index WHERE indexrelid = to_regclass($1)",
        )
        .bind(SENDER_BLOCK_NUMBER_INDEX)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    async fn set_index_validity(conn: &mut PgConnection, is_valid: bool) {
        sqlx::query("UPDATE pg_index SET indisvalid = $1 WHERE indexrelid = to_regclass($2)")
            .bind(is_valid)
            .bind(SENDER_BLOCK_NUMBER_INDEX)
            .execute(conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn builds_index_once() {
        let db = init_db("indexes_builds_index_once").await;
        let pool = db.get_postgres_connection_pool();
        assert_eq!(get_index(pool).await, None);

        ensure_index(&db).await;
        let index = get_index(pool).await.unwrap();
        assert!(index.1);
        assert_eq!(
            index.2,
            "CREATE INDEX user_operations_sender_block_number_index ON public.user_operations \
             USING btree (sender, block_number DESC)"
        );

        ensure_index(&db).await;
        assert_eq!(get_index(pool).await.unwrap(), index);
    }

    #[tokio::test]
    async fn rebuilds_invalid_index() {
        let db = init_db("indexes_rebuilds_invalid_index").await;
        let pool = db.get_postgres_connection_pool();
        ensure_index(&db).await;
        let (old_oid, _, _) = get_index(pool).await.unwrap();
        set_index_validity(&mut pool.acquire().await.unwrap(), false).await;

        ensure_index(&db).await;
        let (oid, is_valid, _) = get_index(pool).await.unwrap();
        assert!(is_valid);
        assert_ne!(oid, old_oid);
    }

    #[tokio::test]
    async fn waits_for_build_of_another_process() {
        let db = init_db("indexes_waits_for_another_process").await;
        let pool = db.get_postgres_connection_pool();
        let mut other_process = pool.acquire().await.unwrap().detach();
        assert!(try_lock_build(&mut other_process).await.unwrap());

        let task = spawn_ensure_index(&db);
        assert_keeps_waiting(&task).await;
        assert_eq!(get_index(pool).await, None);

        other_process.close().await.unwrap();
        within_timeout(task).await.unwrap().unwrap();
        assert!(get_index(pool).await.unwrap().1);
    }

    #[tokio::test]
    async fn keeps_index_that_is_being_built_manually() {
        let db = init_db("indexes_keeps_manual_build").await;
        let pool = db.get_postgres_connection_pool();
        ensure_index(&db).await;
        let index = get_index(pool).await.unwrap();
        set_index_validity(&mut pool.acquire().await.unwrap(), false).await;
        let mut manual_build = pool.begin().await.unwrap();
        manual_build
            .execute("LOCK TABLE user_operations IN SHARE UPDATE EXCLUSIVE MODE")
            .await
            .unwrap();

        let task = spawn_ensure_index(&db);
        assert_keeps_waiting(&task).await;

        set_index_validity(&mut manual_build, true).await;
        manual_build.commit().await.unwrap();
        within_timeout(task).await.unwrap().unwrap();
        assert_eq!(get_index(pool).await.unwrap(), index);
    }
}
