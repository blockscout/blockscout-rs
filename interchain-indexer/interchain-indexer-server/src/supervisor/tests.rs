// SPDX-License-Identifier: LicenseRef-Blockscout

//! The supervisor over fake indexers whose work runs through a real
//! `InstanceLifecycle`, and over the real indexers on an offline provider.
//!
//! The test Postgres is shared: every session count and every fence here is
//! limited to the test's own database.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy::{
    network::Ethereum,
    providers::{DynProvider, Provider, ProviderBuilder},
};
use async_trait::async_trait;
use blockscout_service_launcher::{
    database::{DatabaseConnectSettings, DatabaseSettings},
    test_database::TestDbGuard,
};
use futures::{FutureExt, future::BoxFuture};
use interchain_indexer_entity::{bridges, chains, sea_orm_active_enums::BridgeType};
use interchain_indexer_logic::{
    CrosschainIndexer, CrosschainIndexerStatus, InstanceLifecycle, InstanceTasks,
    InterchainDatabase,
};
use sea_orm::{ActiveValue::Set, ConnectionTrait, Iterable, TransactionTrait};
use tokio::sync::Notify;
use tonic::Request;

use super::{instance_db::bridge_session_prefix, *};
use crate::{
    Settings,
    config::IndexerType,
    indexers::{IndexerDeps, build_indexer, plan_bridge},
    proto::{GetFullStatusRequest, GetStatusRequest, status_service_server::StatusService},
    services::StatusServiceImpl,
};

/// The indexing task of a fake instance.
pub(crate) type Work = Arc<
    dyn Fn(CancellationToken, InterchainDatabase) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

struct FakeIndexer {
    lifecycle: InstanceLifecycle,
    db: InterchainDatabase,
    work: Work,
    start: FakeStart,
}

#[async_trait]
impl CrosschainIndexer for FakeIndexer {
    fn name(&self) -> String {
        format!("fake-{}", self.lifecycle.bridge_id())
    }

    async fn start(&self) -> anyhow::Result<()> {
        match &self.start {
            FakeStart::Works => {}
            FakeStart::Fails(err) => bail!(*err),
            FakeStart::Hangs(entered) => {
                entered.notify_one();
                std::future::pending().await
            }
        }
        let stop = self.lifecycle.stop_token();
        self.lifecycle.start(InstanceTasks {
            indexing: (self.work)(stop.clone(), self.db.clone()),
            maintenance: async move { stop.cancelled().await }.boxed(),
            drain: async { Ok(()) }.boxed(),
        })
    }

    fn lifecycle(&self) -> &InstanceLifecycle {
        &self.lifecycle
    }

    fn get_status(&self) -> CrosschainIndexerStatus {
        CrosschainIndexerStatus {
            state: self.lifecycle.state(),
            init_timestamp: chrono::Utc::now().naive_utc(),
            extra_info: HashMap::new(),
        }
    }
}

async fn query(db: &InterchainDatabase, sql: &str) -> anyhow::Result<()> {
    db.db.execute_unprepared(sql).await?;
    Ok(())
}

/// Opens a session, then waits for the stop and takes `stop_time` to leave.
pub(crate) fn healthy_stopping_in(stop_time: Duration) -> Work {
    Arc::new(move |stop, db| {
        async move {
            query(&db, "SELECT 1").await?;
            stop.cancelled().await;
            tokio::time::sleep(stop_time).await;
            Ok(())
        }
        .boxed()
    })
}

pub(crate) fn healthy() -> Work {
    healthy_stopping_in(Duration::ZERO)
}

/// Ignores the stop signal.
pub(crate) fn stuck() -> Work {
    Arc::new(|_, db| {
        async move {
            query(&db, "SELECT 1").await?;
            std::future::pending().await
        }
        .boxed()
    })
}

/// Fails once `die` is notified, with a statement in flight.
pub(crate) fn dying(die: Arc<Notify>) -> Work {
    Arc::new(move |_, db| {
        let die = die.clone();
        async move {
            tokio::select! {
                _ = query(&db, "SELECT pg_sleep(30)") => {}
                () = die.notified() => {}
            }
            bail!("boom")
        }
        .boxed()
    })
}

fn ticking(ticks: Arc<AtomicUsize>) -> Work {
    Arc::new(move |stop, db| {
        let ticks = ticks.clone();
        async move {
            while !stop.is_cancelled() {
                query(&db, "SELECT 1").await?;
                ticks.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        }
        .boxed()
    })
}

#[derive(Clone)]
pub(crate) enum FakeStart {
    Works,
    Fails(&'static str),
    /// Never returns; notifies on entry.
    Hangs(Arc<Notify>),
}

pub(crate) struct Fake {
    pub(crate) work: Work,
    pub(crate) start: FakeStart,
}

impl From<Work> for Fake {
    fn from(work: Work) -> Self {
        Self {
            work,
            start: FakeStart::Works,
        }
    }
}

pub(crate) fn bridge(bridge_id: i32) -> BridgeConfig {
    BridgeConfig {
        bridge_id,
        name: format!("bridge-{bridge_id}"),
        bridge_type: BridgeType::AvalancheNative,
        indexer_type: IndexerType::Unknown,
        enabled: true,
        api_url: None,
        ui_url: None,
        docs_url: None,
        process_unknown_chains: false,
        home_chain_id: None,
        reconstruct_incoming_ictt_transfers: true,
        contracts: vec![],
    }
}

fn database_settings(db: &TestDbGuard) -> DatabaseSettings {
    DatabaseSettings {
        connect: DatabaseConnectSettings::Url(db.db_url()),
        connect_options: Default::default(),
        create_database: false,
        run_migrations: false,
    }
}

fn supervisor_deps(
    db: &TestDbGuard,
    lifecycle: IndexerLifecycleSettings,
    factory: IndexerFactory,
) -> SupervisorDeps {
    SupervisorDeps {
        database: database_settings(db),
        lifecycle,
        token_info: None,
        read_settings: StatsReadSettings::default(),
        indexed_chains: IndexedChains::from_bridges([]),
        factory,
        runtime: Handle::current(),
        stats_wakeup: Default::default(),
    }
}

/// A supervisor of no bridge, for tests of what sits above it. It opens no
/// connection.
pub(crate) fn without_bridges() -> Arc<BridgeSupervisor> {
    let database = DatabaseSettings {
        connect: DatabaseConnectSettings::Url("postgres://unused:unused@localhost/unused".into()),
        connect_options: Default::default(),
        create_database: false,
        run_migrations: false,
    };
    let factory: IndexerFactory = Arc::new(|_, _| Ok(None));
    BridgeSupervisor::launch(
        SupervisorDeps {
            database,
            lifecycle: Default::default(),
            token_info: None,
            read_settings: StatsReadSettings::default(),
            indexed_chains: IndexedChains::from_bridges([]),
            factory,
            runtime: Handle::current(),
            stats_wakeup: Default::default(),
        },
        &[],
        CancellationToken::new(),
    )
    .now_or_never()
    .expect("nothing to wait for")
    .unwrap()
}

pub(crate) struct Harness {
    pub(crate) db: TestDbGuard,
    pub(crate) supervisor: Arc<BridgeSupervisor>,
    builds: Arc<AtomicUsize>,
}

pub(crate) async fn harness_with(
    name: &str,
    lifecycle: IndexerLifecycleSettings,
    fakes: Vec<(i32, Fake)>,
) -> Harness {
    launch_fakes(name, lifecycle, fakes, CancellationToken::new()).await
}

async fn launch_fakes(
    name: &str,
    lifecycle: IndexerLifecycleSettings,
    fakes: Vec<(i32, Fake)>,
    closing: CancellationToken,
) -> Harness {
    let db = TestDbGuard::new::<migration::Migrator>(name).await;
    // Every start fences: a budget of 0 is for what comes after the launch.
    let launching = IndexerLifecycleSettings {
        fence_timeout_secs: IndexerLifecycleSettings::default().fence_timeout_secs,
        ..lifecycle.clone()
    };
    let mut harness = launch_on(db, launching, fakes, closing).await;
    harness.set_lifecycle(lifecycle);
    harness
}

async fn launch_on(
    db: TestDbGuard,
    lifecycle: IndexerLifecycleSettings,
    fakes: Vec<(i32, Fake)>,
    closing: CancellationToken,
) -> Harness {
    let builds = Arc::new(AtomicUsize::new(0));
    let bridges = fakes.iter().map(|(id, _)| bridge(*id)).collect::<Vec<_>>();
    let fakes = fakes.into_iter().collect::<HashMap<_, _>>();
    let factory: IndexerFactory = {
        let builds = builds.clone();
        Arc::new(move |bridge, stats| {
            builds.fetch_add(1, Ordering::SeqCst);
            let fake = &fakes[&bridge.bridge_id];
            Ok(Some(Arc::new(FakeIndexer {
                lifecycle: InstanceLifecycle::new(bridge.bridge_id),
                db: (*stats.interchain_db_arc()).clone(),
                work: fake.work.clone(),
                start: fake.start.clone(),
            }) as Arc<dyn CrosschainIndexer>))
        })
    };
    let supervisor =
        BridgeSupervisor::launch(supervisor_deps(&db, lifecycle, factory), &bridges, closing)
            .await
            .unwrap();
    Harness {
        db,
        supervisor,
        builds,
    }
}

pub(crate) async fn harness(name: &str, fakes: Vec<(i32, Work)>) -> Harness {
    harness_with(
        name,
        Default::default(),
        fakes
            .into_iter()
            .map(|(id, work)| (id, work.into()))
            .collect(),
    )
    .await
}

impl Harness {
    /// Replaces the supervisor with one of the same slots under other budgets.
    fn set_lifecycle(&mut self, lifecycle: IndexerLifecycleSettings) {
        let old = &self.supervisor;
        self.supervisor = Arc::new(BridgeSupervisor {
            slots: old.slots.clone(),
            deps: Arc::new(supervisor_deps(
                &self.db,
                lifecycle,
                old.deps.factory.clone(),
            )),
            tasks: Default::default(),
            closing: old.closing.clone(),
            on_locked: Default::default(),
        });
    }

    /// What a termination signal does first.
    pub(crate) fn begin_closing(&self) {
        self.supervisor.closing.cancel();
    }

    pub(crate) fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }

    /// Runs `operation` under the lock of one bridge.
    async fn on<F, Fut, T>(&self, bridge_id: i32, operation: F) -> T
    where
        F: FnOnce(Arc<BridgeSupervisor>, BridgeGuard) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let supervisor = self.supervisor.clone();
        self.supervisor
            .exclusive(&BTreeSet::from([bridge_id]), move |mut guards| {
                operation(supervisor, guards.remove(0))
            })
            .expect("the bridge is free")
            .await
            .unwrap()
    }

    async fn stop(&self, bridge_id: i32, mode: StopMode) -> Option<StopReport> {
        self.on(bridge_id, move |supervisor, guard| async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            supervisor.stop(&guard, mode, deadline, false).await
        })
        .await
        .unwrap()
    }

    async fn start(&self, bridge_id: i32) -> anyhow::Result<()> {
        self.on(bridge_id, |supervisor, guard| async move {
            supervisor.start(&guard).await
        })
        .await
    }

    pub(crate) fn phase(&self, bridge_id: i32) -> BridgePhase {
        self.supervisor.slots[&bridge_id].state().phase.clone()
    }

    pub(crate) fn pool_name(&self, bridge_id: i32) -> Option<String> {
        match &self.supervisor.slots[&bridge_id].state().occupant {
            Occupant::Live { db, .. } | Occupant::Unfenced(db) => Some(db.name().to_string()),
            Occupant::Empty => None,
        }
    }

    pub(crate) async fn sessions(&self, bridge_id: i32) -> i64 {
        sessions(&self.db, &bridge_session_prefix(bridge_id)).await
    }
}

/// Sessions of the test's database whose `application_name` starts with `prefix`.
async fn sessions(db: &TestDbGuard, prefix: &str) -> i64 {
    count(
        db,
        &format!(
            "SELECT count(*) AS n FROM pg_stat_activity \
             WHERE datname = current_database() AND starts_with(application_name, '{prefix}')"
        ),
    )
    .await
}

pub(crate) async fn count(db: &TestDbGuard, sql: &str) -> i64 {
    db.client()
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            sql,
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "n")
        .unwrap()
}

/// Waits until one session of the database is blocked on a lock.
pub(crate) async fn blocked_session(db: &TestDbGuard) {
    let sql = "SELECT count(*) AS n FROM pg_stat_activity \
               WHERE datname = current_database() AND wait_event_type = 'Lock'";
    eventually("a session blocked on a lock", async || {
        count(db, sql).await == 1
    })
    .await;
}

pub(crate) async fn eventually(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn instance_pool(db: &TestDbGuard, bridge_id: i32) -> InstanceDb {
    InstanceDb::connect(&database_settings(db), session_name(bridge_id), 2)
        .await
        .unwrap()
}

fn in_secs(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_fence_cancels_a_statement_in_flight() {
    let db = TestDbGuard::new::<migration::Migrator>("supervisor_fence_in_flight").await;
    let pool = instance_pool(&db, 1).await;
    let statement = tokio::spawn({
        let db = pool.database();
        async move { query(&db, "SELECT pg_sleep(30)").await }
    });
    let sleeping = format!(
        "SELECT count(*) AS n FROM pg_stat_activity WHERE datname = current_database() \
         AND application_name = '{}' AND state = 'active'",
        pool.name()
    );
    eventually("the statement", async || count(&db, &sleeping).await == 1).await;

    let started = Instant::now();
    let selector = SessionSelector::Exact(pool.name().to_string());
    fence(&database_settings(&db), &selector, Some(&pool), in_secs(10))
        .await
        .unwrap();

    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(sessions(&db, pool.name()).await, 0);
    let result = tokio::time::timeout(Duration::from_secs(5), statement)
        .await
        .expect("the statement ended")
        .unwrap();
    assert!(result.is_err(), "the statement was cancelled");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_fence_by_prefix_leaves_bridge_ten_alone() {
    let db = TestDbGuard::new::<migration::Migrator>("supervisor_fence_prefix").await;
    let one = instance_pool(&db, 1).await;
    let ten = instance_pool(&db, 10).await;
    query(&one.database(), "SELECT 1").await.unwrap();
    query(&ten.database(), "SELECT 1").await.unwrap();

    let selector = SessionSelector::Prefix(bridge_session_prefix(1));
    fence(&database_settings(&db), &selector, None, in_secs(10))
        .await
        .unwrap();

    assert_eq!(sessions(&db, one.name()).await, 0);
    assert_eq!(sessions(&db, ten.name()).await, 1);
}

/// The property everything rests on.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_fence_keeps_a_blocked_statement_from_ever_taking_effect() {
    let db = TestDbGuard::new::<migration::Migrator>("supervisor_fence_blocked").await;
    let client = db.client();
    client
        .execute_unprepared(
            "CREATE TABLE cursor_probe (v int); INSERT INTO cursor_probe VALUES (0)",
        )
        .await
        .unwrap();
    let lock = client.begin().await.unwrap();
    lock.execute_unprepared("SELECT v FROM cursor_probe FOR UPDATE")
        .await
        .unwrap();

    let pool = instance_pool(&db, 1).await;
    let statement = tokio::spawn({
        let db = pool.database();
        async move { query(&db, "UPDATE cursor_probe SET v = 1").await }
    });
    let blocked = format!(
        "SELECT count(*) AS n FROM pg_stat_activity WHERE datname = current_database() \
         AND application_name = '{}' AND wait_event_type = 'Lock'",
        pool.name()
    );
    eventually("the blocked statement", async || {
        count(&db, &blocked).await == 1
    })
    .await;
    statement.abort();
    assert!(statement.await.unwrap_err().is_cancelled());

    let selector = SessionSelector::Exact(pool.name().to_string());
    fence(&database_settings(&db), &selector, Some(&pool), in_secs(10))
        .await
        .unwrap();
    lock.commit().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        count(&db, "SELECT v::bigint AS n FROM cursor_probe").await,
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_start_after_stop_builds_a_new_instance_on_a_new_pool() {
    let h = harness("supervisor_restart", vec![(1, healthy())]).await;
    let first = h.pool_name(1).unwrap();
    eventually("a session", async || h.sessions(1).await > 0).await;
    h.start(1).await.unwrap();
    assert_eq!(h.builds(), 1, "a live instance is left alone");

    let report = h
        .stop(
            1,
            StopMode::Graceful {
                deadline: in_secs(5),
            },
        )
        .await
        .unwrap();
    assert!(report.graceful && report.drained);
    assert_eq!(h.phase(1), BridgePhase::Stopped);
    assert_eq!(h.pool_name(1), None);
    assert_eq!(h.sessions(1).await, 0);

    h.start(1).await.unwrap();
    assert_eq!(h.builds(), 2);
    assert_eq!(h.phase(1), BridgePhase::Running);
    assert_ne!(h.pool_name(1).unwrap(), first);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_one_operation_can_stop_and_start_a_bridge() {
    let h = harness("supervisor_stop_and_start", vec![(1, healthy())]).await;
    let stopped_flag = h
        .on(1, |supervisor, guard| async move {
            supervisor
                .stop(&guard, StopMode::Forced, in_secs(5), true)
                .await
                .unwrap();
            let stopped = supervisor.snapshot()[0].operator_stopped;
            supervisor.start(&guard).await.unwrap();
            stopped
        })
        .await;
    assert!(stopped_flag);

    // Time for the watcher of the first instance to meddle with the second.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.phase(1), BridgePhase::Running);
    assert_eq!(h.builds(), 2);
    assert!(!h.supervisor.snapshot()[0].operator_stopped);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_start_is_refused_once_the_service_is_closing() {
    let h = harness("supervisor_closing_start", vec![(1, healthy())]).await;
    h.stop(1, StopMode::Forced).await;

    let refused = h
        .on(1, |supervisor, guard| async move {
            supervisor.closing.cancel();
            supervisor.start(&guard).await
        })
        .await;

    assert!(refused.is_err());
    assert_eq!(h.builds(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_launch_does_not_wait_for_a_hanging_start_at_shutdown() {
    let closing = CancellationToken::new();
    let entered = Arc::new(Notify::new());
    let hanging = Fake {
        work: healthy(),
        start: FakeStart::Hangs(entered.clone()),
    };
    let fakes = vec![(1, healthy().into()), (2, hanging), (3, healthy().into())];
    let launch = launch_fakes(
        "supervisor_hanging_start",
        Default::default(),
        fakes,
        closing.clone(),
    );
    let launch = tokio::spawn(launch);
    entered.notified().await;
    closing.cancel();

    let h = tokio::time::timeout(Duration::from_secs(5), launch)
        .await
        .expect("launch returns")
        .unwrap();
    assert_eq!(h.builds(), 2, "bridge 3 is not started any more");
    h.supervisor.shutdown_all(in_secs(5), in_secs(10)).await;
    assert_eq!(h.phase(1), BridgePhase::Stopped);
    assert_eq!(h.sessions(1).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_instance_opens_no_more_connections_than_configured() {
    let greedy: Work = Arc::new(|_, db| {
        async move {
            let sleeps = (0..5).map(|_| query(&db, "SELECT pg_sleep(0.5)"));
            futures::future::try_join_all(sleeps).await?;
            std::future::pending().await
        }
        .boxed()
    });
    let lifecycle = IndexerLifecycleSettings {
        db_max_connections_per_bridge: 2,
        ..Default::default()
    };
    let h = harness_with("supervisor_pool_size", lifecycle, vec![(1, greedy.into())]).await;
    eventually("two sessions", async || h.sessions(1).await == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.sessions(1).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_failed_fence_forbids_a_start_until_it_completes() {
    // No time to fence: the fence that `start` runs first cannot complete.
    let lifecycle = IndexerLifecycleSettings {
        fence_timeout_secs: 0,
        ..Default::default()
    };
    let mut h = harness_with(
        "supervisor_unfenced",
        lifecycle,
        vec![(1, healthy().into())],
    )
    .await;
    let name = h.pool_name(1).unwrap();

    let stopped = h
        .on(1, |supervisor, guard| async move {
            supervisor
                .stop(&guard, StopMode::Forced, Instant::now(), false)
                .await
        })
        .await;
    assert!(stopped.is_err());
    assert!(matches!(h.phase(1), BridgePhase::Failed(_)));
    assert_eq!(h.pool_name(1).as_ref(), Some(&name));

    assert!(h.start(1).await.is_err());
    assert_eq!(h.builds(), 1, "no instance was built in between");

    h.set_lifecycle(Default::default());
    h.start(1).await.unwrap();
    assert_eq!(h.builds(), 2);
    assert_eq!(h.phase(1), BridgePhase::Running);
    assert_ne!(h.pool_name(1).unwrap(), name);
}

/// Such a session can hold the `COMMIT` of a wipe: it must be over before an
/// instance reads its cursors.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_launch_ends_the_sessions_of_an_earlier_process_first() {
    let db = TestDbGuard::new::<migration::Migrator>("supervisor_earlier_process").await;
    let earlier = instance_pool(&db, 1).await;
    let statement = tokio::spawn({
        let db = earlier.database();
        async move { query(&db, "SELECT pg_sleep(30)").await }
    });
    eventually("the statement", async || {
        sessions(&db, earlier.name()).await == 1
    })
    .await;
    let left_at_start = Arc::new(AtomicUsize::new(usize::MAX));
    let work: Work = {
        let left_at_start = left_at_start.clone();
        let sql = format!(
            "SELECT 1 FROM pg_stat_activity WHERE application_name = '{}'",
            earlier.name()
        );
        Arc::new(move |stop, db| {
            let (left_at_start, sql) = (left_at_start.clone(), sql.clone());
            async move {
                let left = db.db.execute_unprepared(&sql).await?.rows_affected();
                left_at_start.store(left as usize, Ordering::SeqCst);
                stop.cancelled().await;
                Ok(())
            }
            .boxed()
        })
    };

    let h = launch_on(
        db,
        Default::default(),
        vec![(1, work.into())],
        CancellationToken::new(),
    )
    .await;

    assert_eq!(h.phase(1), BridgePhase::Running);
    eventually("the instance", async || {
        left_at_start.load(Ordering::SeqCst) != usize::MAX
    })
    .await;
    assert_eq!(left_at_start.load(Ordering::SeqCst), 0);
    let ended = tokio::time::timeout(Duration::from_secs(5), statement);
    assert!(ended.await.expect("the statement ended").unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_launch_without_a_fence_leaves_the_bridge_failed_and_startable() {
    let db = TestDbGuard::new::<migration::Migrator>("supervisor_launch_unfenced").await;
    let no_time = IndexerLifecycleSettings {
        fence_timeout_secs: 0,
        ..Default::default()
    };
    let fakes = vec![(1, healthy().into())];
    let mut h = launch_on(db, no_time, fakes, CancellationToken::new()).await;

    assert_eq!(
        h.phase(1),
        BridgePhase::Failed("database sessions of the indexer are still open".to_string())
    );
    assert_eq!(h.builds(), 0);

    h.set_lifecycle(Default::default());
    h.start(1).await.unwrap();
    assert_eq!(h.phase(1), BridgePhase::Running);
    assert_eq!(h.builds(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_instance_that_ends_by_itself_is_fenced() {
    let die = Arc::new(Notify::new());
    let h = harness("supervisor_self_end", vec![(1, dying(die.clone()))]).await;
    eventually("a session", async || h.sessions(1).await > 0).await;

    die.notify_one();

    eventually("the fence", async || h.pool_name(1).is_none()).await;
    assert_eq!(h.phase(1), BridgePhase::Failed("boom".to_string()));
    assert_eq!(h.sessions(1).await, 0);
    assert_eq!(h.builds(), 1, "no automatic restart");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_operation_racing_the_watcher_fences_once_and_starts_nothing() {
    let die = Arc::new(Notify::new());
    let h = harness("supervisor_self_end_race", vec![(1, dying(die.clone()))]).await;

    h.on(1, |supervisor, guard| async move {
        let mut ended = match &guard.slot.state().occupant {
            Occupant::Live { indexer, .. } => indexer.lifecycle().ended(),
            _ => panic!("the instance is live"),
        };
        die.notify_one();
        ended.wait_for(Option::is_some).await.unwrap();
        // The watcher is now queued behind this operation: it must not touch
        // the slot.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(matches!(guard.slot.state().occupant, Occupant::Live { .. }));
        supervisor
            .stop(&guard, StopMode::Forced, in_secs(5), false)
            .await
            .unwrap();
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(h.phase(1), BridgePhase::Stopped, "the watcher did nothing");
    assert_eq!(h.pool_name(1), None);
    assert_eq!(h.builds(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_exclusive_refuses_a_busy_bridge_and_a_closing_service() {
    let h = harness("supervisor_exclusive", vec![(1, healthy()), (2, healthy())]).await;
    let both = BTreeSet::from([1, 2]);
    let (release, released) = oneshot::channel::<()>();
    let holder = h
        .supervisor
        .exclusive(&BTreeSet::from([2]), |_guards| async move {
            released.await.ok();
        })
        .unwrap();

    let refused = h.supervisor.exclusive(&both, |_| async {});
    assert_eq!(refused.err(), Some(ExclusiveError::Busy(2)));
    // The lock of bridge 1 taken on the way was released.
    let free = h.supervisor.exclusive(&BTreeSet::from([1]), |_| async {});
    free.unwrap().await.unwrap();

    release.send(()).unwrap();
    holder.await.unwrap();
    let ids = h
        .supervisor
        .exclusive(&BTreeSet::from([2, 7, 1]), |guards| async move {
            guards
                .iter()
                .map(BridgeGuard::bridge_id)
                .collect::<Vec<_>>()
        })
        .unwrap();
    assert_eq!(ids.await.unwrap(), vec![1, 2], "no slot, no guard");

    // The shutdown begins between the locks and the second check.
    let closing = h.supervisor.closing.clone();
    *h.supervisor.on_locked.lock().unwrap() = Some(Box::new(move || closing.cancel()));
    let refused = h.supervisor.exclusive(&both, |_| async {});
    assert_eq!(refused.err(), Some(ExclusiveError::ShuttingDown));
    let refused = h.supervisor.exclusive(&both, |_| async {});
    assert_eq!(refused.err(), Some(ExclusiveError::ShuttingDown));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_instance_started_from_a_worker_runtime_outlives_it() {
    let ticks = Arc::new(AtomicUsize::new(0));
    let h = harness("supervisor_runtime", vec![(1, ticking(ticks.clone()))]).await;
    h.stop(1, StopMode::Forced).await;

    // Stands for an actix HTTP worker.
    let supervisor = h.supervisor.clone();
    std::thread::spawn(move || {
        let worker = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        worker.block_on(async {
            let operations = supervisor.clone();
            supervisor
                .exclusive(&BTreeSet::from([1]), |guards| async move {
                    operations.start(&guards[0]).await
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
        });
    })
    .join()
    .unwrap();

    let after_drop = ticks.load(Ordering::SeqCst);
    eventually("more ticks", async || {
        ticks.load(Ordering::SeqCst) > after_drop + 5
    })
    .await;
    assert_eq!(h.phase(1), BridgePhase::Running);
}

async fn shutdown(h: &Harness, drain: Duration) -> Duration {
    let started = Instant::now();
    h.supervisor
        .shutdown_all(started + drain, started + drain + Duration::from_secs(5))
        .await;
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_shutdown_all_stops_bridges_in_parallel() {
    let slow = || healthy_stopping_in(Duration::from_secs(1));
    let h = harness(
        "supervisor_shutdown_parallel",
        vec![(1, slow()), (2, slow()), (3, slow())],
    )
    .await;

    let elapsed = shutdown(&h, Duration::from_secs(10)).await;

    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2500), "{elapsed:?}");
    for bridge_id in 1..=3 {
        assert_eq!(h.phase(bridge_id), BridgePhase::Stopped);
        assert_eq!(h.sessions(bridge_id).await, 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_shutdown_all_forces_a_stuck_instance_at_the_deadline() {
    let h = harness("supervisor_shutdown_stuck", vec![(1, stuck())]).await;

    let elapsed = shutdown(&h, Duration::from_secs(1)).await;

    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2500), "{elapsed:?}");
    assert_eq!(h.phase(1), BridgePhase::Stopped);
    assert_eq!(h.sessions(1).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_shutdown_all_spends_one_budget_on_a_busy_bridge() {
    let h = harness(
        "supervisor_shutdown_busy",
        vec![(1, stuck()), (2, healthy())],
    )
    .await;
    // Bridge 1 is released after 2 s of the 2.5 s budget, bridge 2 never. A
    // budget of its own would end bridge 1 after 4.5 s.
    let _released = h
        .supervisor
        .exclusive(&BTreeSet::from([1]), |_guards| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
        .unwrap();
    let _held = h
        .supervisor
        .exclusive(&BTreeSet::from([2]), |_guards| async {
            std::future::pending::<()>().await;
        })
        .unwrap();

    let elapsed = shutdown(&h, Duration::from_millis(2500)).await;

    assert!(elapsed >= Duration::from_millis(2500), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    assert_eq!(h.phase(1), BridgePhase::Stopped);
    assert_eq!(h.phase(2), BridgePhase::Running, "left as it is");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_shutdown_all_stops_an_instance_started_just_before_closing() {
    let h = harness("supervisor_shutdown_late_start", vec![(1, healthy())]).await;
    h.stop(1, StopMode::Forced).await;
    let (started, is_started) = oneshot::channel();
    let supervisor = h.supervisor.clone();
    let operation = h
        .supervisor
        .exclusive(&BTreeSet::from([1]), |guards| async move {
            supervisor.start(&guards[0]).await.unwrap();
            started.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
        .unwrap();
    is_started.await.unwrap();

    shutdown(&h, Duration::from_secs(5)).await;
    operation.await.unwrap();

    assert_eq!(h.builds(), 2);
    assert_eq!(h.phase(1), BridgePhase::Stopped);
    assert_eq!(h.sessions(1).await, 0);
}

#[rstest::rstest]
#[case::signal(true)]
#[case::launcher_ended(false)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_shutdown_task_drains_and_stops_the_launcher(#[case] by_signal: bool) {
    let h = harness(
        &format!("supervisor_shutdown_task_{by_signal}"),
        vec![(1, healthy())],
    )
    .await;
    // The signal itself is never sent to the test process.
    let (send_signal, signal) = oneshot::channel::<()>();
    let shutdown_token = CancellationToken::new();
    let closing = h.supervisor.closing.clone();
    let (supervisor_tx, supervisor_rx) = oneshot::channel();
    let task = tokio::spawn(run_shutdown(
        async move {
            if signal.await.is_err() {
                std::future::pending::<()>().await;
            }
        },
        shutdown_token.clone(),
        closing.clone(),
        supervisor_rx,
        Default::default(),
    ));
    assert!(supervisor_tx.send(h.supervisor.clone()).is_ok());

    if by_signal {
        send_signal.send(()).unwrap();
    } else {
        shutdown_token.cancel();
    }
    task.await.unwrap();

    assert!(shutdown_token.is_cancelled());
    assert!(closing.is_cancelled());
    assert_eq!(h.phase(1), BridgePhase::Stopped);
    let refused = h.supervisor.exclusive(&BTreeSet::from([1]), |_| async {});
    assert_eq!(refused.err(), Some(ExclusiveError::ShuttingDown));
}

fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(relative)
}

/// The shipped configuration that exercises a bridge type's indexer: bridges and
/// chains files. `None` for a type without an indexer. No `_` arm: a new type
/// breaks this test until it gets a fixture.
fn fixture(bridge_type: &BridgeType) -> Option<(&'static str, &'static str)> {
    match bridge_type {
        BridgeType::AvalancheNative => Some((
            "config/avalanche/bridges.json",
            "config/avalanche/chains.json",
        )),
        BridgeType::Amb => Some((
            "config/omnibridge/bridges.json",
            "config/omnibridge/chains.json",
        )),
        BridgeType::Xdai => Some(("config/xdai/bridges.json", "config/xdai/chains.json")),
        BridgeType::OpInterop => Some((
            "config/op-interop/bridges-devnet.json",
            "config/op-interop/chains-devnet.json",
        )),
        BridgeType::Lockmint => None,
    }
}

/// Never answers: nothing listens there.
fn offline_provider() -> DynProvider<Ethereum> {
    ProviderBuilder::new()
        .connect_http("http://127.0.0.1:1".parse().unwrap())
        .erased()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_every_bridge_type_stops_and_starts_without_leaving_sessions() {
    for bridge_type in BridgeType::iter() {
        let Some((bridges_file, chains_file)) = fixture(&bridge_type) else {
            let deps = IndexerDeps::new(&[], HashMap::new(), Settings::default(String::new()));
            let db = InterchainDatabase::new(Arc::new(sea_orm::DatabaseConnection::default()));
            let stats = Arc::new(StatsService::new(
                Arc::new(db),
                None,
                StatsReadSettings::default(),
                IndexedChains::from_bridges([]),
            ));
            let mut unimplemented = bridge(1);
            unimplemented.bridge_type = bridge_type;
            assert!(
                build_indexer(&unimplemented, &deps, stats)
                    .unwrap()
                    .is_none()
            );
            continue;
        };

        let mut config = crate::load_bridges_from_file(repo_path(bridges_file))
            .unwrap()
            .into_iter()
            .find(|bridge| bridge.bridge_type == bridge_type)
            .expect("the fixture has a bridge of its type");
        config.enabled = true;
        let chain_configs = crate::load_chains_from_file(repo_path(chains_file)).unwrap();
        let bridge_id = config.bridge_id;

        let name = format!("supervisor_type_{bridge_type:?}").to_lowercase();
        let db = TestDbGuard::new::<migration::Migrator>(&name).await;
        let storage = InterchainDatabase::new(db.client());
        storage
            .upsert_bridges(vec![bridges::ActiveModel {
                id: Set(bridge_id),
                name: Set(config.name.clone()),
                enabled: Set(true),
                ..Default::default()
            }])
            .await
            .unwrap();
        let mut providers = HashMap::new();
        // Without a checkpoint an indexer asks the RPC for the head and fails;
        // OP interop also asks it for the finalized head without a finality
        // cursor.
        for plan in plan_bridge(&config) {
            let floor = plan.start_block().expect("a scan floor");
            storage
                .upsert_chains(vec![chains::ActiveModel {
                    id: Set(plan.chain_id),
                    name: Set(format!("chain-{}", plan.chain_id)),
                    ..Default::default()
                }])
                .await
                .unwrap();
            storage
                .seed_catchup_floor(bridge_id, plan.chain_id, floor, floor + 1000, floor + 2000)
                .await
                .unwrap();
            storage
                .raise_finality_cursor(bridge_id, plan.chain_id, floor + 1)
                .await
                .unwrap();
            providers.insert(plan.chain_id, offline_provider());
        }

        let indexer_deps =
            IndexerDeps::new(&chain_configs, providers, Settings::default(db.db_url()));
        let factory: IndexerFactory =
            Arc::new(move |bridge, stats| build_indexer(bridge, &indexer_deps, stats));
        let supervisor = BridgeSupervisor::launch(
            supervisor_deps(&db, Default::default(), factory),
            &[config],
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let h = Harness {
            db,
            supervisor,
            builds: Default::default(),
        };

        for graceful in [true, false] {
            if !graceful {
                h.start(bridge_id).await.unwrap();
            }
            eventually("a session", async || h.sessions(bridge_id).await > 0).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(h.phase(bridge_id), BridgePhase::Running, "{bridge_type:?}");

            let mode = match graceful {
                true => StopMode::Graceful {
                    deadline: in_secs(10),
                },
                false => StopMode::Forced,
            };
            let report = h.stop(bridge_id, mode).await.expect("a live instance");

            assert_eq!(report.graceful, graceful, "{bridge_type:?}: {report:?}");
            assert_eq!(report.drained, graceful, "{bridge_type:?}: {report:?}");
            assert_eq!(h.sessions(bridge_id).await, 0, "{bridge_type:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs database"]
async fn test_status_lists_running_failed_and_stopped_bridges() {
    let h = harness_with(
        "supervisor_status",
        Default::default(),
        vec![
            (1, healthy().into()),
            (
                2,
                Fake {
                    work: healthy(),
                    start: FakeStart::Fails("cannot reach https://node.example/secret-key"),
                },
            ),
            (3, healthy().into()),
        ],
    )
    .await;
    h.on(3, |supervisor, guard| async move {
        supervisor
            .stop(&guard, StopMode::Forced, in_secs(5), true)
            .await
    })
    .await
    .unwrap();
    let status = StatusServiceImpl::new(
        h.supervisor.clone(),
        Arc::new(InterchainDatabase::new(h.db.client())),
        Arc::new(vec![]),
    );

    let indexers = status
        .get_full_status(Request::new(GetFullStatusRequest {}))
        .await
        .unwrap()
        .into_inner()
        .indexers;

    assert_eq!(
        indexers
            .iter()
            .map(|i| (i.bridge_id.unwrap(), i.operator_stopped.unwrap()))
            .collect::<Vec<_>>(),
        vec![(1, false), (2, false), (3, true)]
    );
    assert_eq!(indexers[0].state, "running");
    assert_eq!(indexers[1].state, "failed: the indexer did not start");
    assert_eq!(indexers[2].state, "stopped");
    for (index, indexer) in indexers.iter().enumerate() {
        assert_eq!(indexer.name, format!("fake-{}", index + 1));
        assert_eq!(
            indexer.bridge_name.as_deref(),
            Some(format!("bridge-{}", index + 1).as_str())
        );
        assert!(!indexer.state_since.as_deref().unwrap().is_empty());
        assert!(!indexer.init_timestamp.is_empty());
    }
    assert_eq!(h.pool_name(2), None, "the failed start was fenced");
    let err = h.start(2).await.unwrap_err();
    assert!(format!("{err:#}").contains("cannot reach"), "{err:#}");
    assert!(!format!("{err:#}").contains("secret-key"), "{err:#}");

    let by_name = status
        .get_status_by_indexer_name(Request::new(GetStatusRequest {
            indexer_name: "fake-3".to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(by_name.state, "stopped");
}
