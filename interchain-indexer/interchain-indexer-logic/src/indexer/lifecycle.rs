// SPDX-License-Identifier: LicenseRef-Blockscout

//! Start, stop and end of one indexer instance, shared by all indexers.
//!
//! A runner task owns the indexing task and the maintenance loop for the whole
//! life of the instance, so the end of either of them is noticed. A graceful
//! stop lets both finish the unit of work they started and then drains the
//! message buffer. The drain is reachable from that path only: after an abort,
//! an error or a panic a batch may be half applied, and draining it would move
//! the cursor past events that were never processed.

use std::future::Future;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use tokio::{
    sync::{oneshot, watch},
    task::JoinError,
    time::{Instant, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::CrosschainIndexerState;
use crate::secret::redact_urls;

#[derive(Clone, Copy, Debug)]
pub enum StopMode {
    /// Finish the units in progress, then drain the buffer, all by `deadline`.
    Graceful { deadline: Instant },
    /// Abort wherever the tasks are. No drain.
    Forced,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndReason {
    Stopped,
    Error(String),
    Panic,
    DeadlineExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopReport {
    /// Both tasks left on their own at the stop signal.
    pub graceful: bool,
    /// Every buffer entry was written to the database.
    pub drained: bool,
    pub ended: EndReason,
}

impl StopReport {
    fn cut(ended: EndReason) -> Self {
        Self {
            graceful: false,
            drained: false,
            ended,
        }
    }
}

/// The work of one instance.
pub struct InstanceTasks {
    /// Must return `Ok` only after the stop token was cancelled.
    pub indexing: BoxFuture<'static, anyhow::Result<()>>,
    /// Must return only after the stop token was cancelled.
    pub maintenance: BoxFuture<'static, ()>,
    /// Polled only after both tasks above ended normally at the token.
    pub drain: BoxFuture<'static, anyhow::Result<()>>,
}

enum Phase {
    /// Also a stopped instance that never started: the channel holds a report.
    NotStarted(watch::Sender<Option<StopReport>>),
    /// Holds the stop command channel until the first `stop` uses it.
    Started(Option<oneshot::Sender<StopMode>>),
}

pub struct InstanceLifecycle {
    bridge_id: i32,
    token: CancellationToken,
    state: std::sync::Arc<parking_lot::RwLock<CrosschainIndexerState>>,
    phase: Mutex<Phase>,
    ended: watch::Receiver<Option<StopReport>>,
}

impl InstanceLifecycle {
    pub fn new(bridge_id: i32) -> Self {
        let (ended_tx, ended) = watch::channel(None);
        Self {
            bridge_id,
            token: CancellationToken::new(),
            state: std::sync::Arc::new(parking_lot::RwLock::new(CrosschainIndexerState::Idle)),
            phase: Mutex::new(Phase::NotStarted(ended_tx)),
            ended,
        }
    }

    pub fn bridge_id(&self) -> i32 {
        self.bridge_id
    }

    /// Cancelled by a graceful stop: the signal to leave at the next boundary.
    pub fn stop_token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub fn state(&self) -> CrosschainIndexerState {
        self.state.read().clone()
    }

    /// One-shot. A second call is an error: build a new instance.
    pub fn start(&self, tasks: InstanceTasks) -> anyhow::Result<()> {
        let mut phase = self.phase.lock();
        let (stop_tx, stop_rx) = oneshot::channel();
        let ended_tx = match std::mem::replace(&mut *phase, Phase::Started(Some(stop_tx))) {
            Phase::NotStarted(ended_tx) if ended_tx.borrow().is_none() => ended_tx,
            previous => {
                *phase = previous;
                anyhow::bail!(
                    "indexer instance of bridge {} was already started or stopped",
                    self.bridge_id
                );
            }
        };

        // Set before the spawn, so that it cannot overwrite a fast failure.
        *self.state.write() = CrosschainIndexerState::Running;

        let runner = Runner {
            bridge_id: self.bridge_id,
            token: self.token.clone(),
            state: self.state.clone(),
        };
        tokio::spawn(async move {
            let report = runner.run(tasks, stop_rx).await;
            ended_tx.send_replace(Some(report));
        });

        Ok(())
    }

    /// Stops the instance and reports how it ended. An instance that already
    /// ended returns the report of that end. Dropping the returned future does
    /// not interrupt the stop.
    pub async fn stop(&self, mode: StopMode) -> StopReport {
        match &mut *self.phase.lock() {
            Phase::NotStarted(ended_tx) => {
                *self.state.write() = CrosschainIndexerState::Stopped;
                ended_tx.send_replace(Some(StopReport::cut(EndReason::Stopped)));
            }
            Phase::Started(stop_tx) => {
                if let Some(stop_tx) = stop_tx.take() {
                    // Fails only when the instance already ended.
                    let _ = stop_tx.send(mode);
                }
            }
        }

        let mut ended = self.ended.clone();
        match ended.wait_for(Option::is_some).await {
            Ok(report) => report.clone(),
            // The runner is gone without a report: the runtime is shutting down.
            Err(_) => None,
        }
        .unwrap_or_else(|| {
            StopReport::cut(EndReason::Error("the instance runner is gone".to_string()))
        })
    }

    /// `Some` once the instance ended, whatever the reason.
    pub fn ended(&self) -> watch::Receiver<Option<StopReport>> {
        self.ended.clone()
    }
}

struct Runner {
    bridge_id: i32,
    token: CancellationToken,
    state: std::sync::Arc<parking_lot::RwLock<CrosschainIndexerState>>,
}

/// Aborts the task and waits until its future is gone.
async fn abort_and_join<T>(handle: &mut AbortOnDropHandle<T>) {
    handle.abort();
    let _ = handle.await;
}

impl Runner {
    async fn run(self, tasks: InstanceTasks, stop: oneshot::Receiver<StopMode>) -> StopReport {
        let InstanceTasks {
            indexing,
            maintenance,
            drain,
        } = tasks;
        let mut indexing = AbortOnDropHandle::new(tokio::spawn(indexing));
        let mut maintenance = AbortOnDropHandle::new(tokio::spawn(maintenance));

        // A finished task wins over a pending command: it ended by itself.
        let mode = tokio::select! {
            biased;
            result = &mut indexing => {
                abort_and_join(&mut maintenance).await;
                return self.fail(match result {
                    Ok(Ok(())) => (
                        EndReason::Error("indexing task ended unexpectedly".to_string()),
                        "indexing task ended unexpectedly".to_string(),
                    ),
                    Ok(Err(err)) => {
                        let err = redact_urls(&format!("{err:#}"));
                        (EndReason::Error(err.clone()), err)
                    }
                    Err(err) => panicked("indexing", err),
                });
            }
            result = &mut maintenance => {
                abort_and_join(&mut indexing).await;
                return self.fail(match result {
                    Ok(()) => (
                        EndReason::Error("maintenance task ended unexpectedly".to_string()),
                        "maintenance task ended unexpectedly".to_string(),
                    ),
                    Err(err) => panicked("maintenance", err),
                });
            }
            // A dropped lifecycle leaves nobody who could stop the instance.
            mode = stop => mode.unwrap_or(StopMode::Forced),
        };

        let report = match mode {
            StopMode::Forced => {
                indexing.abort();
                maintenance.abort();
                abort_and_join(&mut indexing).await;
                abort_and_join(&mut maintenance).await;
                StopReport::cut(EndReason::Stopped)
            }
            StopMode::Graceful { deadline } => {
                self.stop_gracefully(deadline, indexing, maintenance, drain)
                    .await
            }
        };
        *self.state.write() = CrosschainIndexerState::Stopped;
        report
    }

    async fn stop_gracefully(
        &self,
        deadline: Instant,
        mut indexing: AbortOnDropHandle<anyhow::Result<()>>,
        mut maintenance: AbortOnDropHandle<()>,
        drain: BoxFuture<'static, anyhow::Result<()>>,
    ) -> StopReport {
        let bridge_id = self.bridge_id;
        *self.state.write() = CrosschainIndexerState::Stopping;
        self.token.cancel();

        let ended = match timeout_at(deadline, &mut indexing).await {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(err))) => {
                let err = redact_urls(&format!("{err:#}"));
                tracing::error!(err = %err, bridge_id, "indexing task failed while stopping");
                Some(EndReason::Error(err))
            }
            Ok(Err(err)) => {
                let (ended, err) = panicked("indexing", err);
                tracing::error!(err = %err, bridge_id, "indexing task panicked while stopping");
                Some(ended)
            }
            Err(_) => {
                tracing::warn!(bridge_id, "indexing task missed the stop deadline");
                abort_and_join(&mut indexing).await;
                Some(EndReason::DeadlineExceeded)
            }
        };
        if let Some(ended) = ended {
            abort_and_join(&mut maintenance).await;
            return StopReport::cut(ended);
        }

        match timeout_at(deadline, &mut maintenance).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let (ended, err) = panicked("maintenance", err);
                tracing::error!(err = %err, bridge_id, "maintenance task panicked while stopping");
                return StopReport::cut(ended);
            }
            Err(_) => {
                tracing::warn!(bridge_id, "maintenance task missed the stop deadline");
                abort_and_join(&mut maintenance).await;
                return StopReport::cut(EndReason::DeadlineExceeded);
            }
        }

        let mut drain = AbortOnDropHandle::new(tokio::spawn(drain));
        let drained = match timeout_at(deadline, &mut drain).await {
            Ok(Ok(Ok(()))) => true,
            Ok(Ok(Err(err))) => {
                let err = redact_urls(&format!("{err:#}"));
                tracing::error!(err = %err, bridge_id, "failed to drain the message buffer");
                false
            }
            Ok(Err(err)) => {
                let (_, err) = panicked("drain", err);
                tracing::error!(err = %err, bridge_id, "failed to drain the message buffer");
                false
            }
            Err(_) => {
                tracing::error!(bridge_id, "message buffer drain missed the stop deadline");
                abort_and_join(&mut drain).await;
                false
            }
        };

        StopReport {
            graceful: true,
            drained,
            ended: EndReason::Stopped,
        }
    }

    /// Publishes the end of an instance that nobody asked to stop.
    fn fail(&self, (ended, reason): (EndReason, String)) -> StopReport {
        tracing::error!(err = %reason, bridge_id = self.bridge_id, "indexer instance failed");
        *self.state.write() = CrosschainIndexerState::Failed(reason);
        StopReport::cut(ended)
    }
}

fn panicked(task: &str, err: JoinError) -> (EndReason, String) {
    (
        EndReason::Panic,
        redact_urls(&format!("{task} task panicked: {err}")),
    )
}

/// Polls `background` next to `main` and returns `main`'s result. When `main`
/// ended with `Ok` at the token, waits for `background` too, so that nothing is
/// cut in the middle of a unit. After `Err`, or without the token, `background`
/// is dropped: that is an abnormal end and no drain follows.
pub(crate) async fn run_alongside<M, B>(
    main: M,
    background: B,
    stop: &CancellationToken,
) -> anyhow::Result<()>
where
    M: Future<Output = anyhow::Result<()>>,
    B: Future<Output = ()>,
{
    tokio::pin!(main, background);
    let mut background_done = false;
    let result = loop {
        tokio::select! {
            result = &mut main => break result,
            () = &mut background, if !background_done => background_done = true,
        }
    };
    if result.is_ok() && stop.is_cancelled() && !background_done {
        background.await;
    }
    result
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use futures::FutureExt;

    use super::*;

    const LONG: Duration = Duration::from_secs(3600);

    /// Flags the drop of the future that holds it.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn drop_flag() -> (DropFlag, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (DropFlag(flag.clone()), flag)
    }

    fn graceful(timeout: Duration) -> StopMode {
        StopMode::Graceful {
            deadline: Instant::now() + timeout,
        }
    }

    /// A future that never ends and flags its drop.
    fn forever<T: Send + 'static>() -> (BoxFuture<'static, T>, Arc<AtomicBool>) {
        let (guard, dropped) = drop_flag();
        let future = async move {
            let _guard = guard;
            std::future::pending::<T>().await
        };
        (future.boxed(), dropped)
    }

    fn counting_drain(calls: &Arc<AtomicUsize>) -> BoxFuture<'static, anyhow::Result<()>> {
        let calls = calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        .boxed()
    }

    async fn wait_ended(lifecycle: &InstanceLifecycle) -> StopReport {
        let mut ended = lifecycle.ended();
        let report = tokio::time::timeout(LONG, ended.wait_for(Option::is_some))
            .await
            .expect("the instance ends")
            .expect("the runner reports");
        report.clone().expect("a report")
    }

    #[tokio::test]
    async fn test_graceful_stop_joins_both_tasks_then_drains_once() {
        let lifecycle = InstanceLifecycle::new(1);
        let token = lifecycle.stop_token();
        let finished = Arc::new(AtomicUsize::new(0));
        let drains = Arc::new(AtomicUsize::new(0));
        let finished_at_drain = Arc::new(AtomicUsize::new(0));

        let indexing = {
            let (token, finished) = (token.clone(), finished.clone());
            async move {
                token.cancelled().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        let maintenance = {
            let finished = finished.clone();
            async move {
                token.cancelled().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                finished.fetch_add(1, Ordering::SeqCst);
            }
        };
        let drain = {
            let (drains, finished, seen) =
                (drains.clone(), finished.clone(), finished_at_drain.clone());
            async move {
                drains.fetch_add(1, Ordering::SeqCst);
                seen.store(finished.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok(())
            }
        };
        lifecycle
            .start(InstanceTasks {
                indexing: indexing.boxed(),
                maintenance: maintenance.boxed(),
                drain: drain.boxed(),
            })
            .unwrap();
        assert_eq!(lifecycle.state(), CrosschainIndexerState::Running);

        let report = lifecycle.stop(graceful(LONG)).await;

        assert_eq!(
            report,
            StopReport {
                graceful: true,
                drained: true,
                ended: EndReason::Stopped,
            }
        );
        assert_eq!(drains.load(Ordering::SeqCst), 1);
        assert_eq!(finished_at_drain.load(Ordering::SeqCst), 2);
        assert_eq!(lifecycle.state(), CrosschainIndexerState::Stopped);
        // A second stop returns the published report.
        assert_eq!(lifecycle.stop(StopMode::Forced).await, report);
    }

    #[rstest::rstest]
    #[case::error(false)]
    #[case::panic(true)]
    #[tokio::test]
    async fn test_graceful_stop_with_failing_indexing_does_not_drain(#[case] panic: bool) {
        let lifecycle = InstanceLifecycle::new(1);
        let token = lifecycle.stop_token();
        let drains = Arc::new(AtomicUsize::new(0));
        let indexing = {
            let token = token.clone();
            async move {
                token.cancelled().await;
                assert!(!panic, "boom");
                anyhow::bail!("boom")
            }
        };
        lifecycle
            .start(InstanceTasks {
                indexing: indexing.boxed(),
                maintenance: async move { token.cancelled().await }.boxed(),
                drain: counting_drain(&drains),
            })
            .unwrap();

        let report = lifecycle.stop(graceful(LONG)).await;

        assert!(!report.graceful && !report.drained);
        if panic {
            assert_eq!(report.ended, EndReason::Panic);
        } else {
            assert_eq!(report.ended, EndReason::Error("boom".to_string()));
        }
        assert_eq!(drains.load(Ordering::SeqCst), 0);
        assert_eq!(lifecycle.state(), CrosschainIndexerState::Stopped);
    }

    #[rstest::rstest]
    #[case::indexing(true)]
    #[case::maintenance(false)]
    #[tokio::test(start_paused = true)]
    async fn test_graceful_stop_aborts_a_task_that_ignores_the_token(
        #[case] indexing_ignores: bool,
    ) {
        let lifecycle = InstanceLifecycle::new(1);
        let token = lifecycle.stop_token();
        let drains = Arc::new(AtomicUsize::new(0));
        let (stuck, dropped) = forever::<()>();
        let (indexing, maintenance) = if indexing_ignores {
            (
                async move {
                    stuck.await;
                    Ok(())
                }
                .boxed(),
                async move { token.cancelled().await }.boxed(),
            )
        } else {
            (
                async move {
                    token.cancelled().await;
                    Ok(())
                }
                .boxed(),
                stuck,
            )
        };
        lifecycle
            .start(InstanceTasks {
                indexing,
                maintenance,
                drain: counting_drain(&drains),
            })
            .unwrap();

        let started = Instant::now();
        let report = lifecycle.stop(graceful(Duration::from_secs(15))).await;

        assert_eq!(report, StopReport::cut(EndReason::DeadlineExceeded));
        assert!(dropped.load(Ordering::SeqCst), "the stuck task is gone");
        assert!(started.elapsed() >= Duration::from_secs(15));
        assert!(started.elapsed() < Duration::from_secs(16));
        assert_eq!(drains.load(Ordering::SeqCst), 0);
        assert_eq!(lifecycle.state(), CrosschainIndexerState::Stopped);
    }

    #[rstest::rstest]
    #[case::indexing_error("error")]
    #[case::indexing_panic("panic")]
    #[case::indexing_ok("ok")]
    #[case::maintenance_panic("maintenance_panic")]
    #[tokio::test]
    async fn test_unrequested_end_fails_the_instance_and_stops_the_other_task(
        #[case] how: &'static str,
    ) {
        let lifecycle = InstanceLifecycle::new(1);
        let drains = Arc::new(AtomicUsize::new(0));
        let (other, dropped) = forever::<()>();
        let (indexing, maintenance) = if how == "maintenance_panic" {
            (
                async move {
                    other.await;
                    Ok(())
                }
                .boxed(),
                async { panic!("boom") }.boxed(),
            )
        } else {
            (
                async move {
                    match how {
                        "error" => anyhow::bail!("boom"),
                        "panic" => panic!("boom"),
                        _ => Ok(()),
                    }
                }
                .boxed(),
                other,
            )
        };
        lifecycle
            .start(InstanceTasks {
                indexing,
                maintenance,
                drain: counting_drain(&drains),
            })
            .unwrap();

        let report = wait_ended(&lifecycle).await;

        assert!(!report.graceful && !report.drained);
        match how {
            "error" => assert_eq!(report.ended, EndReason::Error("boom".to_string())),
            "ok" => assert_eq!(
                report.ended,
                EndReason::Error("indexing task ended unexpectedly".to_string())
            ),
            _ => assert_eq!(report.ended, EndReason::Panic),
        }
        assert!(dropped.load(Ordering::SeqCst), "the other task is gone");
        assert!(matches!(
            lifecycle.state(),
            CrosschainIndexerState::Failed(_)
        ));
        assert_eq!(drains.load(Ordering::SeqCst), 0);
        assert_eq!(lifecycle.stop(graceful(LONG)).await, report);
    }

    #[tokio::test]
    async fn test_forced_stop_returns_after_both_tasks_are_dropped() {
        let lifecycle = InstanceLifecycle::new(1);
        let drains = Arc::new(AtomicUsize::new(0));
        let (indexing, indexing_dropped) = forever::<anyhow::Result<()>>();
        let (maintenance, maintenance_dropped) = forever::<()>();
        lifecycle
            .start(InstanceTasks {
                indexing,
                maintenance,
                drain: counting_drain(&drains),
            })
            .unwrap();

        let report = lifecycle.stop(StopMode::Forced).await;

        assert_eq!(report, StopReport::cut(EndReason::Stopped));
        assert!(indexing_dropped.load(Ordering::SeqCst));
        assert!(maintenance_dropped.load(Ordering::SeqCst));
        assert_eq!(drains.load(Ordering::SeqCst), 0);
        assert_eq!(lifecycle.state(), CrosschainIndexerState::Stopped);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn test_forced_stop_waits_for_a_task_inside_a_poll() {
        let lifecycle = InstanceLifecycle::new(1);
        let (flag, dropped) = drop_flag();
        let entered = Arc::new(tokio::sync::Notify::new());
        let indexing = {
            let entered = entered.clone();
            async move {
                let _flag = flag;
                entered.notify_one();
                // Busy inside one poll: the abort cannot drop the task before it ends.
                std::thread::sleep(Duration::from_millis(200));
                std::future::pending().await
            }
            .boxed()
        };
        lifecycle
            .start(InstanceTasks {
                indexing,
                ..idle_tasks()
            })
            .unwrap();
        entered.notified().await;

        lifecycle.stop(StopMode::Forced).await;

        assert!(dropped.load(Ordering::SeqCst));
    }

    fn idle_tasks() -> InstanceTasks {
        InstanceTasks {
            indexing: std::future::pending().boxed(),
            maintenance: std::future::pending().boxed(),
            drain: async { Ok(()) }.boxed(),
        }
    }

    #[tokio::test]
    async fn test_start_is_one_shot_and_refused_after_stop() {
        let started = InstanceLifecycle::new(1);
        started.start(idle_tasks()).unwrap();
        assert!(started.start(idle_tasks()).is_err());
        assert_eq!(started.state(), CrosschainIndexerState::Running);
        started.stop(StopMode::Forced).await;
        assert!(started.start(idle_tasks()).is_err());

        let unstarted = InstanceLifecycle::new(1);
        let report = unstarted.stop(StopMode::Forced).await;
        assert_eq!(report.ended, EndReason::Stopped);
        assert_eq!(unstarted.state(), CrosschainIndexerState::Stopped);
        assert_eq!(*unstarted.ended().borrow(), Some(report));
        assert!(unstarted.start(idle_tasks()).is_err());
    }

    #[rstest::rstest]
    #[case::ok_with_token(true, true)]
    #[case::ok_without_token(true, false)]
    #[case::err_with_token(false, true)]
    #[case::err_without_token(false, false)]
    #[tokio::test(start_paused = true)]
    async fn test_run_alongside_waits_for_background_only_after_ok_at_the_token(
        #[case] ok: bool,
        #[case] cancelled: bool,
    ) {
        let stop = CancellationToken::new();
        if cancelled {
            stop.cancel();
        }
        let finished = Arc::new(AtomicBool::new(false));
        let background = {
            let finished = finished.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                finished.store(true, Ordering::SeqCst);
            }
        };
        let main = async move {
            anyhow::ensure!(ok, "boom");
            Ok(())
        };

        let result = run_alongside(main, background, &stop).await;

        assert_eq!(result.is_ok(), ok);
        assert_eq!(finished.load(Ordering::SeqCst), ok && cancelled);
    }

    #[tokio::test(start_paused = true)]
    async fn test_run_alongside_keeps_waiting_for_main_after_background_ends() {
        let stop = CancellationToken::new();
        stop.cancel();
        let main = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(())
        };

        run_alongside(main, async {}, &stop).await.unwrap();
    }
}
