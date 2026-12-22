// SPDX-License-Identifier: LicenseRef-Blockscout

//! The database pool of one indexer instance, and the fence that proves that
//! nothing of a stopped instance can reach the database any more.

use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, anyhow};
use blockscout_service_launcher::database::DatabaseSettings;
use interchain_indexer_logic::InterchainDatabase;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};
use tokio::time::{Instant, sleep, timeout_at};

const FENCE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Distinguishes the sessions of this process from those of an earlier or a
/// concurrent one: process id and start time.
static PROCESS_TAG: LazyLock<String> = LazyLock::new(|| {
    let started = chrono::Utc::now().timestamp_micros();
    format!("{:x}-{started:x}", std::process::id())
});

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// The prefix of every session name of a bridge, of any process. The trailing
/// colon keeps bridge 1 from matching bridge 10.
pub(crate) fn bridge_session_prefix(bridge_id: i32) -> String {
    format!("iidx:b{bridge_id}:")
}

/// A new session name, at most 63 bytes (the Postgres limit).
pub(crate) fn session_name(bridge_id: i32) -> String {
    let n = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    format!("{}{}:{n}", bridge_session_prefix(bridge_id), *PROCESS_TAG)
}

/// The pool of one instance. Every connection carries `name` as its
/// `application_name`, which is what [`fence`] selects by.
///
/// The pool of a stopped instance is never used again. sqlx 0.8 sends no
/// rollback when a future is dropped while its `BEGIN` is in flight: the
/// connection returns to the pool with a transaction open on the server, and
/// the next autocommit write on it returns `Ok`, holds its locks and is rolled
/// back when the connection closes.
#[derive(Clone)]
pub(crate) struct InstanceDb {
    name: String,
    db: InterchainDatabase,
}

impl InstanceDb {
    /// Connects lazily: an unreachable database is reported by the first query.
    /// Runs no migrations.
    pub(crate) async fn connect(
        settings: &DatabaseSettings,
        name: String,
        max_connections: u32,
    ) -> anyhow::Result<Self> {
        let configured = &settings.connect_options;
        let mut options = ConnectOptions::new(settings.connect.clone().url());
        if let Some(value) = configured.connect_timeout {
            options.connect_timeout(value);
        }
        if let Some(value) = configured.idle_timeout {
            options.idle_timeout(value);
        }
        if let Some(value) = configured.acquire_timeout {
            options.acquire_timeout(value);
        }
        if let Some(value) = configured.max_lifetime {
            options.max_lifetime(value);
        }
        options
            .sqlx_logging(configured.sqlx_logging)
            .sqlx_logging_level(configured.sqlx_logging_level)
            .sqlx_slow_statements_logging_settings(
                configured.sqlx_slow_statements_logging_level,
                configured.sqlx_slow_statements_logging_threshold,
            )
            .max_connections(max_connections)
            .min_connections(0)
            .connect_lazy(true);
        let application_name = name.clone();
        options.map_sqlx_postgres_opts(move |o| o.application_name(&application_name));

        let connection = Database::connect(options)
            .await
            .with_context(|| format!("failed to set up the database pool {name}"))?;
        Ok(Self {
            name,
            db: InterchainDatabase::new(Arc::new(connection)),
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn database(&self) -> InterchainDatabase {
        self.db.clone()
    }

    fn connection(&self) -> &DatabaseConnection {
        &self.db.db
    }
}

/// Which database sessions [`fence`] ends.
#[derive(Debug)]
pub(crate) enum SessionSelector {
    /// The sessions of one instance.
    Exact(String),
    /// The sessions of one bridge, whichever instance or process opened them.
    // Only the bridge reset selects by prefix.
    #[allow(dead_code)]
    Prefix(String),
}

impl SessionSelector {
    fn condition(&self) -> (&'static str, &str) {
        match self {
            Self::Exact(name) => ("application_name = $1", name),
            Self::Prefix(prefix) => ("starts_with(application_name, $1)", prefix),
        }
    }
}

/// Ends every session of this database matching `selector` and closes `pool`.
/// `Err` when some are left, or may be left, at `deadline`.
///
/// After `Ok` no statement sent by the matched sessions can still take effect:
/// a terminated backend rolls its transaction back and never reads what is
/// still in its socket, and a completed `COMMIT` is already visible. Call it
/// only after the tasks using those sessions are gone.
///
/// Requires a direct connection to Postgres. Behind a transaction-mode pooler
/// (PgBouncer) server sessions are shared and `application_name` is not per
/// client, so the fence must never be used there.
pub(crate) async fn fence(
    settings: &DatabaseSettings,
    selector: &SessionSelector,
    pool: Option<&InstanceDb>,
    deadline: Instant,
) -> anyhow::Result<()> {
    // `close_by_ref` marks the pool closed on its first poll, so that no new
    // session can appear. It then waits for the checked-out connections, the
    // very ones to be ended: it is polled alongside, never waited for.
    let close = async {
        if let Some(pool) = pool {
            let _ = pool.connection().close_by_ref().await;
        }
    };
    let terminate = terminate_sessions(settings, selector, deadline);
    tokio::pin!(close, terminate);
    let mut closed = false;
    loop {
        tokio::select! {
            biased;
            () = &mut close, if !closed => closed = true,
            result = &mut terminate => return result,
        }
    }
}

async fn terminate_sessions(
    settings: &DatabaseSettings,
    selector: &SessionSelector,
    deadline: Instant,
) -> anyhow::Result<()> {
    // Its own connection: the main pool can be exhausted, and during a shutdown
    // it holds connections of dead HTTP workers.
    let control = InstanceDb::connect(settings, format!("iidx:ctl:{}", *PROCESS_TAG), 1).await?;
    let mut last_problem = None;
    let outcome = timeout_at(deadline, async {
        loop {
            match terminate_once(control.connection(), selector).await {
                Ok(0) => break,
                Ok(left) => last_problem = Some(anyhow!("{left} sessions are left")),
                Err(err) => last_problem = Some(err),
            }
            sleep(FENCE_POLL_INTERVAL).await;
        }
    })
    .await;
    let _ = timeout_at(deadline, control.connection().close_by_ref()).await;

    outcome.map_err(|_| {
        last_problem
            .unwrap_or_else(|| anyhow!("no answer from the database"))
            .context(format!(
                "fence of {selector:?} did not complete by its deadline"
            ))
    })
}

/// Terminates the matching sessions and returns how many are still there.
async fn terminate_once(
    db: &DatabaseConnection,
    selector: &SessionSelector,
) -> anyhow::Result<i64> {
    let (condition, value) = selector.condition();
    // `datname`: a Postgres server can host several deployments of the service,
    // and a prefix matches their bridges too.
    let filter =
        format!("datname = current_database() AND pid <> pg_backend_pid() AND {condition}");
    let statement = |sql: String| {
        Statement::from_sql_and_values(DatabaseBackend::Postgres, sql, [value.into()])
    };
    db.execute(statement(format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE {filter}"
    )))
    .await
    .context("failed to terminate database sessions")?;
    db.query_one(statement(format!(
        "SELECT count(*) AS left_sessions FROM pg_stat_activity WHERE {filter}"
    )))
    .await
    .context("failed to count database sessions")?
    .context("no row from count(*)")?
    .try_get("", "left_sessions")
    .context("failed to read the session count")
}
