// SPDX-License-Identifier: LicenseRef-Blockscout

//! Owns the indexer instance of every enabled bridge: starts it, stops it,
//! proves that nothing of a stopped instance can reach the database any more,
//! and builds a fresh instance on the next start.
//!
//! Instances and their connections live on the main runtime: use
//! [`BridgeSupervisor::exclusive`], never `tokio::spawn`, from a request
//! handler, whose runtime belongs to one HTTP worker.

mod instance_db;
mod slot;
#[cfg(test)]
pub(crate) mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::Arc,
};

use anyhow::{Context, anyhow, bail, ensure};
use blockscout_service_launcher::database::DatabaseSettings;
use interchain_indexer_logic::{
    CrosschainIndexer, CrosschainIndexerState, IndexedChains, StatsReadSettings, StatsService,
    StopMode, StopReport, TokenInfoService, redact_urls,
};
use tokio::{
    runtime::Handle,
    sync::{Notify, oneshot, watch},
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::Instrument;

pub(crate) use self::{
    instance_db::InstanceDb,
    slot::{BridgeGuard, BridgePhase, BridgeSnapshot, WipePhase, WipeRecord},
};
use self::{
    instance_db::{SessionSelector, bridge_session_prefix, fence, session_name},
    slot::{BridgeSlot, IndexerInfo, Occupant},
};
use crate::{BridgeConfig, settings::IndexerLifecycleSettings};

/// Builds the indexer of a bridge over the given database, without starting it.
pub(crate) type IndexerFactory = Arc<
    dyn Fn(&BridgeConfig, Arc<StatsService>) -> anyhow::Result<Option<Arc<dyn CrosschainIndexer>>>
        + Send
        + Sync,
>;

pub(crate) struct SupervisorDeps {
    pub database: DatabaseSettings,
    pub lifecycle: IndexerLifecycleSettings,
    pub token_info: Option<Arc<TokenInfoService>>,
    pub read_settings: StatsReadSettings,
    pub indexed_chains: IndexedChains,
    pub factory: IndexerFactory,
    /// The main runtime.
    pub runtime: Handle,
    /// Asks the `stats_chains` worker to recompute now.
    pub stats_wakeup: Arc<Notify>,
}

impl SupervisorDeps {
    fn fence_deadline(&self) -> Instant {
        Instant::now() + self.lifecycle.fence_timeout()
    }

    /// The error is redacted.
    async fn fence(
        &self,
        selector: SessionSelector,
        pool: Option<&InstanceDb>,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        fence(&self.database, &selector, pool, deadline)
            .await
            .map_err(|err| anyhow!(redact_urls(&format!("{err:#}"))).context(SessionsOpen))
    }

    /// Ends every session of the bridge, whichever instance or process opened
    /// it.
    async fn fence_bridge(&self, bridge_id: i32) -> anyhow::Result<()> {
        let selector = SessionSelector::Prefix(bridge_session_prefix(bridge_id));
        self.fence(selector, None, self.fence_deadline()).await
    }
}

/// A fence did not complete. Another attempt can.
#[derive(Debug, thiserror::Error)]
#[error("database sessions of the indexer are still open")]
pub(crate) struct SessionsOpen;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ExclusiveError {
    #[error("the service is shutting down")]
    ShuttingDown,
    #[error("another operation is in progress on bridge {0}")]
    Busy(i32),
}

pub(crate) struct BridgeSupervisor {
    slots: BTreeMap<i32, Arc<BridgeSlot>>,
    deps: Arc<SupervisorDeps>,
    /// The operations in progress.
    tasks: TaskTracker,
    /// Cancelled once the shutdown began: no instance is started after that.
    closing: CancellationToken,
    /// Runs between taking the locks and the second shutdown check.
    #[cfg(test)]
    on_locked: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// The result of an attempt to build and start an instance.
enum Spawned {
    Started,
    /// This bridge cannot have an indexer.
    NotBuildable,
    StartFailed(anyhow::Error),
}

impl BridgeSupervisor {
    /// Creates a slot for every enabled bridge that can have an indexer and
    /// starts it. An indexer that cannot be built is fatal; one that fails to
    /// start leaves its slot `Failed`.
    pub(crate) async fn launch(
        deps: SupervisorDeps,
        bridges: &[BridgeConfig],
        closing: CancellationToken,
    ) -> anyhow::Result<Arc<Self>> {
        let deps = Arc::new(deps);
        let mut slots = BTreeMap::new();
        for bridge in bridges {
            let bridge_id = bridge.bridge_id;
            if !bridge.enabled {
                tracing::info!(bridge_id, "Skipping disabled bridge");
                continue;
            }
            let slot = Arc::new(BridgeSlot::new(bridge.clone()));
            // A start can wait on the database for long; the shutdown and the
            // bridges already running do not wait for it.
            tokio::select! {
                biased;
                () = closing.cancelled() => {}
                spawned = spawn_instance(&deps, &slot) => match spawned? {
                    Spawned::NotBuildable => continue,
                    Spawned::Started | Spawned::StartFailed(_) => {}
                },
            }
            slots.insert(bridge_id, slot);
        }

        Ok(Arc::new(Self {
            slots,
            deps,
            tasks: TaskTracker::new(),
            closing,
            #[cfg(test)]
            on_locked: Default::default(),
        }))
    }

    /// Runs `operation` on the main runtime while holding the operation lock of
    /// every bridge of `bridge_ids` that has a slot. Never waits for a lock.
    /// The locks are held until the operation ends, also when it drops its
    /// guards early or never takes them into its future.
    pub(crate) fn exclusive<F, Fut, T>(
        self: &Arc<Self>,
        bridge_ids: &BTreeSet<i32>,
        operation: F,
    ) -> Result<JoinHandle<T>, ExclusiveError>
    where
        F: FnOnce(Vec<BridgeGuard>) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.ensure_open()?;
        // Ascending: `BTreeSet` iterates in order.
        let guards = bridge_ids
            .iter()
            .filter_map(|bridge_id| self.slots.get(bridge_id).map(|slot| (*bridge_id, slot)))
            .map(|(bridge_id, slot)| {
                slot.op_lock
                    .clone()
                    .try_lock_owned()
                    .map(|lock| BridgeGuard::new(slot.clone(), lock))
                    .map_err(|_| ExclusiveError::Busy(bridge_id))
            })
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        if let Some(hook) = self.on_locked.lock().expect("hook lock").take() {
            hook();
        }
        self.ensure_open()?;
        let locks = guards.iter().map(BridgeGuard::lock).collect::<Vec<_>>();
        let task = async move {
            let _locks = locks;
            operation(guards).await
        };
        // The span carries the id of the request into the log of the operation.
        let task = task.in_current_span();
        Ok(self.tasks.spawn_on(task, &self.deps.runtime))
    }

    /// Whether the bridge is one the supervisor runs operations on.
    pub(crate) fn has_slot(&self, bridge_id: i32) -> bool {
        self.slots.contains_key(&bridge_id)
    }

    /// The bridge as status reports it, if it has a slot.
    pub(crate) fn bridge(&self, bridge_id: i32) -> Option<BridgeSnapshot> {
        self.slots.get(&bridge_id).map(|slot| slot.snapshot())
    }

    /// Cancelled once the shutdown began.
    pub(crate) fn closing(&self) -> &CancellationToken {
        &self.closing
    }

    /// Ends every database session of the bridge, whichever instance or process
    /// opened it. Call it only when the bridge has no live instance here.
    pub(crate) async fn fence_bridge(&self, guard: &BridgeGuard) -> anyhow::Result<()> {
        ensure!(
            !matches!(guard.slot.state().occupant, Occupant::Live { .. }),
            "the indexer of the bridge is live"
        );
        self.deps.fence_bridge(guard.bridge_id()).await
    }

    /// One connection of its own under a session name of the bridge, for a
    /// change that must be fenced when it is abandoned.
    pub(crate) async fn bridge_session(&self, guard: &BridgeGuard) -> anyhow::Result<InstanceDb> {
        InstanceDb::connect(&self.deps.database, session_name(guard.bridge_id()), 1).await
    }

    /// Ends the session opened by [`Self::bridge_session`].
    pub(crate) async fn fence_session(&self, session: &InstanceDb) -> anyhow::Result<()> {
        let selector = SessionSelector::Exact(session.name().to_string());
        self.deps
            .fence(selector, Some(session), self.deps.fence_deadline())
            .await
    }

    /// Has the `stats_chains` worker recompute. The wake-up is kept when the
    /// worker is busy.
    pub(crate) fn wake_stats_recalculation(&self) {
        self.deps.stats_wakeup.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn stats_wakeup(&self) -> Arc<Notify> {
        self.deps.stats_wakeup.clone()
    }

    /// The budgets of a stop and of a fence.
    pub(crate) fn lifecycle_settings(&self) -> &IndexerLifecycleSettings {
        &self.deps.lifecycle
    }

    fn ensure_open(&self) -> Result<(), ExclusiveError> {
        match self.closing.is_cancelled() {
            true => Err(ExclusiveError::ShuttingDown),
            false => Ok(()),
        }
    }

    /// Completes the fence of an instance whose fence failed earlier. Every
    /// operation starts with it.
    async fn settle(&self, guard: &BridgeGuard, deadline: Instant) -> anyhow::Result<()> {
        let db = match &guard.slot.state().occupant {
            Occupant::Unfenced(db) => db.clone(),
            Occupant::Empty | Occupant::Live { .. } => return Ok(()),
        };
        fence_and_empty(&self.deps, &guard.slot, &db, deadline).await
    }

    /// Builds and starts a fresh instance. Nothing to do when one is live. The
    /// error is redacted; it is [`SessionsOpen`] when a fence did not complete.
    pub(crate) async fn start(&self, guard: &BridgeGuard) -> anyhow::Result<()> {
        // Before anything can fail: the bridge is meant to run from now on.
        guard.slot.state().operator_stopped = false;
        self.settle(guard, self.deps.fence_deadline()).await?;
        if matches!(guard.slot.state().occupant, Occupant::Live { .. }) {
            return Ok(());
        }
        ensure!(!self.closing.is_cancelled(), ExclusiveError::ShuttingDown);
        match spawn_instance(&self.deps, &guard.slot).await {
            Ok(Spawned::Started) => Ok(()),
            Ok(Spawned::StartFailed(err)) if err.is::<SessionsOpen>() => Err(err),
            Ok(Spawned::StartFailed(err)) | Err(err) => {
                Err(anyhow!(redact_urls(&format!("{err:#}"))))
            }
            Ok(Spawned::NotBuildable) => {
                let reason = "no indexer can be built for this bridge";
                guard
                    .slot
                    .state()
                    .set_phase(BridgePhase::Failed(reason.to_string()));
                bail!(reason)
            }
        }
    }

    /// Stops the live instance, if any, and ends its database sessions.
    /// Returns how the instance ended. `by_operator` marks the bridge as stopped
    /// on request.
    pub(crate) async fn stop(
        &self,
        guard: &BridgeGuard,
        mode: StopMode,
        fence_deadline: Instant,
        by_operator: bool,
    ) -> anyhow::Result<Option<StopReport>> {
        self.settle(guard, fence_deadline).await?;
        let slot = &guard.slot;
        let bridge_id = slot.bridge.bridge_id;

        let live = {
            let mut state = slot.state();
            state.operator_stopped |= by_operator;
            match &state.occupant {
                Occupant::Live { indexer, db } => {
                    let live = (indexer.clone(), db.clone());
                    state.set_phase(BridgePhase::Stopping);
                    Some(live)
                }
                Occupant::Empty | Occupant::Unfenced(_) => {
                    state.set_phase(BridgePhase::Stopped);
                    None
                }
            }
        };
        let Some((indexer, db)) = live else {
            return Ok(None);
        };

        let report = indexer.lifecycle().stop(mode).await;
        tracing::info!(
            bridge_id,
            graceful = report.graceful,
            drained = report.drained,
            reason = ?report.ended,
            "indexer stopped"
        );
        retire(slot, indexer, db.clone());

        match fence_and_empty(&self.deps, slot, &db, fence_deadline).await {
            Ok(()) => {
                slot.state().set_phase(BridgePhase::Stopped);
                Ok(Some(report))
            }
            Err(err) => {
                slot.state()
                    .set_phase(BridgePhase::Failed(SessionsOpen.to_string()));
                Err(err)
            }
        }
    }

    /// Stops every bridge in parallel. Graceful until `drain_deadline`, which
    /// also bounds the wait for an operation in progress; fenced until
    /// `final_deadline`.
    pub(crate) async fn shutdown_all(&self, drain_deadline: Instant, final_deadline: Instant) {
        self.closing.cancel();
        futures::future::join_all(self.slots.values().map(|slot| async move {
            let bridge_id = slot.bridge.bridge_id;
            let Ok(lock) = timeout_at(drain_deadline, slot.op_lock.clone().lock_owned()).await
            else {
                tracing::error!(
                    bridge_id,
                    "an operation on the bridge did not finish by the shutdown deadline; \
                     leaving its indexer as it is"
                );
                return;
            };
            let guard = BridgeGuard::new(slot.clone(), lock);
            let mode = StopMode::Graceful {
                deadline: drain_deadline,
            };
            match self.stop(&guard, mode, final_deadline, false).await {
                // `stop` logged how it ended.
                Ok(Some(_)) => {}
                Ok(None) => tracing::info!(bridge_id, "no running indexer to stop"),
                Err(err) => {
                    let err = redact_urls(&format!("{err:#}"));
                    tracing::error!(bridge_id, err = %err, "failed to stop the indexer cleanly");
                }
            }
        }))
        .await;
    }

    /// Every bridge with a slot, sorted by bridge.
    pub(crate) fn snapshot(&self) -> Vec<BridgeSnapshot> {
        self.slots.values().map(|slot| slot.snapshot()).collect()
    }
}

/// Builds and starts an instance in an `Empty` slot. The only place where
/// `Occupant::Live` is created. `Err` when no instance could be built.
async fn spawn_instance(
    deps: &Arc<SupervisorDeps>,
    slot: &Arc<BridgeSlot>,
) -> anyhow::Result<Spawned> {
    let bridge_id = slot.bridge.bridge_id;
    ensure!(
        matches!(slot.state().occupant, Occupant::Empty),
        "bridge {bridge_id} is not empty"
    );

    // An earlier process can have left a session behind, at worst with the
    // `COMMIT` of a wipe in it: an instance started now would read cursors that
    // are about to be deleted, and write them again afterwards.
    if let Err(err) = deps.fence_bridge(bridge_id).await {
        tracing::error!(bridge_id, err = %format!("{err:#}"), "indexer not started");
        slot.state()
            .set_phase(BridgePhase::Failed(SessionsOpen.to_string()));
        return Ok(Spawned::StartFailed(err));
    }

    let db = InstanceDb::connect(
        &deps.database,
        session_name(bridge_id),
        deps.lifecycle.db_max_connections_per_bridge,
    )
    .await?;
    let stats = Arc::new(StatsService::new(
        Arc::new(db.database()),
        deps.token_info.clone(),
        deps.read_settings,
        deps.indexed_chains.clone(),
    ));

    let indexer = match (deps.factory)(&slot.bridge, stats) {
        Ok(Some(indexer)) => indexer,
        Ok(None) => return Ok(Spawned::NotBuildable),
        Err(err) => {
            abandon(deps, slot, db, None).await;
            return Err(err);
        }
    };

    if let Err(err) = indexer.start().await {
        let err = err.context(format!("failed to start the indexer of bridge {bridge_id}"));
        tracing::error!(
            bridge_id,
            err = %redact_urls(&format!("{err:#}")),
            "failed to start indexer"
        );
        abandon(deps, slot, db, Some(indexer)).await;
        return Ok(Spawned::StartFailed(err));
    }

    let ended = indexer.lifecycle().ended();
    let name = db.name().to_string();
    {
        let mut state = slot.state();
        state.info = IndexerInfo::of(indexer.as_ref());
        state.occupant = Occupant::Live { indexer, db };
        state.set_phase(BridgePhase::Running);
    }
    watch_instance(deps.clone(), slot.clone(), name, ended);
    tracing::info!(bridge_id, "started indexer");

    Ok(Spawned::Started)
}

/// Fences an instance that ends without anybody stopping it.
fn watch_instance(
    deps: Arc<SupervisorDeps>,
    slot: Arc<BridgeSlot>,
    name: String,
    mut ended: watch::Receiver<Option<StopReport>>,
) {
    let runtime = deps.runtime.clone();
    runtime.spawn(async move {
        let report = match ended.wait_for(Option::is_some).await {
            Ok(report) => report.clone(),
            // The runtime is shutting down.
            Err(_) => return,
        };
        // `None`: an operation is stopping the instance or has replaced it.
        let unattended = || {
            let state = slot.state();
            match &state.occupant {
                Occupant::Live { indexer, db }
                    if db.name() == name && state.phase != BridgePhase::Stopping =>
                {
                    Some((indexer.clone(), db.clone()))
                }
                _ => None,
            }
        };
        // Checked before the lock too: queueing for it after every stop would
        // make the next operation see a busy bridge.
        if unattended().is_none() {
            return;
        }
        let _lock = slot.op_lock.clone().lock_owned().await;
        let Some((indexer, db)) = unattended() else {
            return;
        };
        let reason = match indexer.get_state() {
            CrosschainIndexerState::Failed(reason) => reason,
            _ => format!("indexer ended: {:?}", report.map(|report| report.ended)),
        };
        retire(&slot, indexer, db.clone());
        slot.state()
            .set_phase(BridgePhase::Failed(redact_urls(&reason)));

        if let Err(err) = fence_and_empty(&deps, &slot, &db, deps.fence_deadline()).await {
            tracing::error!(
                bridge_id = slot.bridge.bridge_id,
                err = %redact_urls(&format!("{err:#}")),
                "failed to fence an indexer that ended by itself"
            );
        }
    });
}

/// Takes an instance whose tasks are gone out of the slot: from here on it is
/// `Unfenced` until a fence completes.
fn retire(slot: &BridgeSlot, indexer: Arc<dyn CrosschainIndexer>, db: InstanceDb) {
    let info = IndexerInfo::of(indexer.as_ref());
    let mut state = slot.state();
    state.info = info;
    state.occupant = Occupant::Unfenced(db);
}

/// Disposes of the pool of an instance that did not start.
async fn abandon(
    deps: &SupervisorDeps,
    slot: &BridgeSlot,
    db: InstanceDb,
    indexer: Option<Arc<dyn CrosschainIndexer>>,
) {
    {
        let mut state = slot.state();
        if let Some(indexer) = indexer {
            state.info = IndexerInfo::of(indexer.as_ref());
        }
        state.occupant = Occupant::Unfenced(db.clone());
        // The phase is public: the cause goes to the caller and into the log.
        state.set_phase(BridgePhase::Failed("the indexer did not start".to_string()));
    }
    if let Err(err) = fence_and_empty(deps, slot, &db, deps.fence_deadline()).await {
        tracing::error!(
            bridge_id = slot.bridge.bridge_id,
            err = %redact_urls(&format!("{err:#}")),
            "failed to fence an indexer that did not start"
        );
    }
}

/// Fences the `Unfenced` instance of the slot and, on success, empties the slot.
async fn fence_and_empty(
    deps: &SupervisorDeps,
    slot: &BridgeSlot,
    db: &InstanceDb,
    deadline: Instant,
) -> anyhow::Result<()> {
    let selector = SessionSelector::Exact(db.name().to_string());
    deps.fence(selector, Some(db), deadline).await?;
    slot.state().occupant = Occupant::Empty;
    Ok(())
}

/// Registers the SIGTERM and SIGINT listeners. From this call on neither signal
/// ends the process by itself.
pub(crate) fn termination_signal() -> anyhow::Result<impl Future<Output = ()> + Send> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// Waits for `signal`, or for the launcher to end for another reason, and then
/// drains every bridge. One budget, counted from that moment.
pub(crate) async fn run_shutdown(
    signal: impl Future<Output = ()>,
    shutdown_token: CancellationToken,
    closing: CancellationToken,
    supervisor: oneshot::Receiver<Arc<BridgeSupervisor>>,
    settings: IndexerLifecycleSettings,
) {
    tokio::select! {
        () = signal => tracing::info!("received a termination signal"),
        () = shutdown_token.cancelled() => {}
    }
    let drain_deadline = Instant::now() + settings.drain_timeout();
    closing.cancel();
    // With HTTP disabled nobody else stops the launcher, and the listener above
    // has already taken the signal.
    shutdown_token.cancel();
    // Not sent when the launch of the supervisor failed.
    let Ok(supervisor) = supervisor.await else {
        return;
    };
    supervisor
        .shutdown_all(drain_deadline, drain_deadline + settings.fence_timeout())
        .await;
}
