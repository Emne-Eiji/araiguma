//! Desktop application state and lifecycle (document 01 §6).
//!
//! [`AppState`] owns the shared [`araiguma_engine::Engine`] behind a Tokio
//! mutex, the resolved XDG paths, monitoring status, the cooperative
//! shutdown signal, and the live driver's join handle. The engine is the
//! single owner of observation state; the shell only translates IPC to
//! engine calls and forwards envelopes verbatim (document 01 §7.3 — "the
//! shell is thin").

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use araiguma_engine::Engine;
use tauri::async_runtime::JoinHandle;
use tokio::sync::{watch, Mutex};

use crate::ipc_error::IpcError;
use crate::paths::XdgPaths;

/// A named delivery-pump owner: the subscription it serves and its task.
type SubscriptionTask = (String, JoinHandle<()>);

/// The state of the process-wide network change monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitoringStatus {
    /// The driver has not finished starting the monitor yet.
    Starting,
    /// The monitor is active and can deliver change signals.
    Running,
    /// The event stream is temporarily unreliable while the monitor
    /// reconnects. Observation commands remain available, but a new live
    /// subscription must wait until the stream is healthy again.
    Degraded(String),
    /// Monitoring could not start or ended unexpectedly.
    Unavailable(String),
}

/// The process-wide state managed by Tauri.
#[derive(Clone)]
pub struct AppState {
    /// The one observation engine shared by every IPC consumer.
    pub engine: Arc<Mutex<Engine>>,
    /// The XDG configuration and state locations resolved at startup.
    pub paths: XdgPaths,
    /// Cooperative shutdown signal. `true` means the application no longer
    /// accepts commands and the live driver should stop.
    shutdown: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
    /// Set only after the driver has been joined (or forcibly aborted after
    /// the bounded shutdown timeout). It permits the final Tauri exit.
    exit_allowed: Arc<AtomicBool>,
    /// The live monitor's startup/runtime state.
    monitoring: watch::Sender<MonitoringStatus>,
    /// Serializes the shutdown transition with monitoring-status updates.
    /// Without this lock, a startup completion could publish `Running`
    /// after shutdown had already made the application unavailable.
    lifecycle_guard: Arc<StdMutex<()>>,
    /// The named owner of the live-driver task. Keeping the handle makes
    /// shutdown completion observable and prevents an orphaned driver.
    driver_task: Arc<StdMutex<Option<JoinHandle<()>>>>,
    /// Serializes subscription admission with shutdown termination. A pump
    /// is registered before this gate is released, so shutdown cannot drain
    /// before an in-flight subscription's delivery task is owned.
    admission: Arc<Mutex<()>>,
    /// Named owners of the per-subscription delivery pumps. Shutdown drains
    /// and joins them after the engine has queued each terminal event.
    subscription_tasks: Arc<StdMutex<Vec<SubscriptionTask>>>,
}

impl AppState {
    pub fn new(paths: XdgPaths) -> Self {
        Self::with_engine(paths, Engine::default_providers())
    }

    /// Construct state with an explicit engine (tests and embedders).
    pub(crate) fn with_engine(paths: XdgPaths, engine: Engine) -> Self {
        let (shutdown, _receiver) = watch::channel(false);
        let (monitoring, _receiver) = watch::channel(MonitoringStatus::Starting);
        AppState {
            engine: Arc::new(Mutex::new(engine)),
            paths,
            shutdown,
            shutting_down: Arc::new(AtomicBool::new(false)),
            exit_allowed: Arc::new(AtomicBool::new(false)),
            monitoring,
            lifecycle_guard: Arc::new(StdMutex::new(())),
            driver_task: Arc::new(StdMutex::new(None)),
            admission: Arc::new(Mutex::new(())),
            subscription_tasks: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    /// A receiver for the cooperative shutdown signal.
    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Begin an ordered shutdown. This method never waits on the engine:
    /// it is called from Tauri's event-loop callback, where blocking is not
    /// allowed. The live driver observes the same signal and stops at its
    /// next boundary.
    pub fn request_shutdown(&self) {
        let _ = self.begin_shutdown();
    }

    /// Begin shutdown once and report whether this call initiated it.
    pub fn begin_shutdown(&self) -> bool {
        let _lifecycle = self
            .lifecycle_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.shutting_down.swap(true, Ordering::SeqCst) {
            self.shutdown.send_replace(true);
            self.monitoring.send_replace(MonitoringStatus::Unavailable(
                "the application is shutting down".to_string(),
            ));
            true
        } else {
            false
        }
    }

    /// Whether shutdown has begun.
    pub fn shutdown_requested(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Allow the final Tauri exit after shutdown cleanup has completed.
    pub fn allow_exit(&self) {
        self.exit_allowed.store(true, Ordering::SeqCst);
    }

    /// Whether shutdown cleanup has completed far enough to exit.
    pub fn exit_allowed(&self) -> bool {
        self.exit_allowed.load(Ordering::SeqCst)
    }

    /// Record the live monitor's current state.
    pub fn set_monitoring_status(&self, status: MonitoringStatus) {
        let _lifecycle = self
            .lifecycle_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.shutdown_requested()
            && matches!(
                status,
                MonitoringStatus::Running | MonitoringStatus::Degraded(_)
            )
        {
            // A driver startup/reconnect that raced application shutdown
            // must not make the session appear monitorable after shutdown
            // began.
            return;
        }
        self.monitoring.send_replace(status);
    }

    /// The live monitor's current readiness state.
    pub fn monitoring_status(&self) -> MonitoringStatus {
        self.monitoring.borrow().clone()
    }

    /// Wait until monitoring is ready to accept a live subscription.
    ///
    /// Only the short `Starting` window is awaited — it always resolves to
    /// `Running` or `Unavailable` as the driver starts (or fails to start)
    /// the feed. `Degraded` and `Unavailable` fail fast with a typed error so
    /// a subscription attempt can never hang behind an unbounded reconnect
    /// (WO-10 WP6). One-shot observation (`get_snapshot`/`get_topology`) is
    /// unaffected and remains answerable in every state.
    pub async fn wait_for_monitoring(&self) -> Result<(), IpcError> {
        let mut monitoring = self.monitoring.subscribe();
        let mut shutdown = self.shutdown_receiver();
        loop {
            if self.shutdown_requested() || *shutdown.borrow_and_update() {
                return Err(IpcError::shutdown_in_progress());
            }

            let status = monitoring.borrow_and_update().clone();
            match status {
                MonitoringStatus::Starting => {
                    tokio::select! {
                        biased;
                        _ = shutdown.changed() => continue,
                        changed = monitoring.changed() => {
                            if changed.is_err() {
                                return Err(IpcError::internal_error());
                            }
                        }
                    }
                }
                MonitoringStatus::Running => return Ok(()),
                MonitoringStatus::Degraded(_) => return Err(IpcError::monitoring_degraded()),
                MonitoringStatus::Unavailable(_) => return Err(IpcError::monitoring_unavailable()),
            }
        }
    }

    /// Give the live-driver task a named owner.
    pub fn set_driver_task(&self, task: JoinHandle<()>) {
        let mut slot = self
            .driver_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            task.abort();
        } else {
            *slot = Some(task);
        }
    }

    /// Wait for an in-flight subscription admission to finish registering its
    /// pump. Shutdown takes this gate before terminating the engine, so no
    /// delivery task can be created after the drain snapshot.
    pub async fn admission_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.admission.lock().await
    }

    /// Give a per-subscription delivery pump a named owner.
    pub fn set_subscription_task(&self, subscription_id: String, task: JoinHandle<()>) {
        self.subscription_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((subscription_id, task));
    }

    /// Number of delivery tasks currently owned for shutdown. Test-only: the
    /// production shutdown path takes and joins the whole registry instead.
    #[cfg(test)]
    pub(crate) fn subscription_task_count(&self) -> usize {
        self.subscription_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Drain and join every subscription delivery pump. The engine has
    /// already queued one terminal envelope per active subscription; pumps
    /// emit it while the transport is still available and then exit when the
    /// channel closes. No timeout or forced abort is used here.
    pub async fn drain_subscription_tasks(&self) -> Result<(), String> {
        let tasks = {
            let mut slot = self
                .subscription_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *slot)
        };

        let mut failure = None;
        for (subscription_id, task) in tasks {
            if let Err(error) = task.await {
                let message = format!(
                    "subscription delivery task {subscription_id} failed during shutdown: {error}"
                );
                eprintln!("araiguma: {message}");
                if failure.is_none() {
                    failure = Some(message);
                }
            }
        }
        match failure {
            Some(message) => Err(message),
            None => Ok(()),
        }
    }

    /// Signal the driver, terminate subscriptions while the transport is
    /// available, then join the driver and every delivery pump.
    pub async fn shutdown_driver(&self, timeout: Duration) -> Result<(), String> {
        self.request_shutdown();

        // Serialize with admission: every subscription created before this
        // gate is released has its pump registered and owned. New admission
        // is already rejected by `ensure_running`.
        let admission = self.admission.lock().await;
        {
            let mut engine = self.engine.lock().await;
            engine.request_shutdown();
        }
        drop(admission);

        let task = {
            let mut slot = self
                .driver_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.take()
        };

        let driver_result = match task {
            None => Ok(()),
            Some(mut task) => match tokio::time::timeout(timeout, &mut task).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(format!("live driver failed during shutdown: {error}")),
                Err(_) => {
                    task.abort();
                    Err(format!(
                        "live driver did not stop within the {timeout:?} shutdown timeout"
                    ))
                }
            },
        };

        let subscriptions_result = self.drain_subscription_tasks().await;
        driver_result.and(subscriptions_result)
    }

    /// Reject commands after shutdown has started (document 04 §9).
    pub fn ensure_running(&self) -> Result<(), IpcError> {
        if self.shutdown_requested() {
            Err(IpcError::shutdown_in_progress())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_error::IpcErrorCode;
    use crate::paths::XdgPaths;
    use araiguma_engine::EnvelopeKind;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    fn state() -> AppState {
        AppState::new(XdgPaths {
            config_dir: PathBuf::from("/tmp/config/araiguma"),
            state_dir: PathBuf::from("/tmp/state/araiguma"),
        })
    }

    fn state_with_empty_engine() -> AppState {
        AppState::with_engine(
            XdgPaths {
                config_dir: PathBuf::from("/tmp/config/araiguma"),
                state_dir: PathBuf::from("/tmp/state/araiguma"),
            },
            Engine::new(Vec::new()),
        )
    }

    #[test]
    fn shutdown_is_visible_to_new_commands() {
        let state = state();
        assert!(state.ensure_running().is_ok());
        assert!(state.begin_shutdown());
        assert!(!state.begin_shutdown());
        assert!(state.shutdown_requested());
        let error = state
            .ensure_running()
            .expect_err("shutdown rejects commands");
        assert_eq!(error.code, IpcErrorCode::ShutdownInProgress);
    }

    #[tokio::test]
    async fn monitoring_startup_failure_is_visible_to_subscribers() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Unavailable(
            "netlink monitor could not start".to_string(),
        ));
        let error = state
            .wait_for_monitoring()
            .await
            .expect_err("unavailable monitoring rejects a subscription");
        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert!(error.message.contains("unavailable"));
        assert!(error
            .message
            .contains("One-shot snapshot observation remains available"));
        // The raw monitor reason must not be surfaced to the user.
        assert!(!error.message.contains("netlink"));
    }

    #[tokio::test]
    async fn running_monitoring_accepts_a_subscription() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Running);
        assert!(state.wait_for_monitoring().await.is_ok());
    }

    #[tokio::test]
    async fn degraded_monitoring_fails_a_subscription_fast_without_waiting() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Degraded(
            "netlink event stream disconnected".to_string(),
        ));

        // WP6: a degraded monitor must reject immediately, not hang behind an
        // unbounded reconnect. A short timeout proves it does not block.
        let error = tokio::time::timeout(Duration::from_millis(100), state.wait_for_monitoring())
            .await
            .expect("a degraded monitor must not block the readiness check")
            .expect_err("degraded monitoring rejects a watch");

        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert!(error.message.contains("degraded"));
        assert!(error
            .message
            .contains("One-shot snapshot observation remains available"));
        // The raw monitor reason is never surfaced to the user.
        assert!(!error.message.contains("netlink"));
    }

    #[tokio::test]
    async fn shutdown_wakes_a_waiting_monitoring_readiness_check() {
        let state = state();
        let waiting = state.clone();
        let task = tokio::spawn(async move { waiting.wait_for_monitoring().await });

        tokio::time::sleep(Duration::from_millis(10)).await;
        state.begin_shutdown();

        let error = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("monitoring wait stopped")
            .expect("monitoring wait task completed")
            .expect_err("shutdown rejects the waiting subscription");
        assert_eq!(error.code, IpcErrorCode::ShutdownInProgress);
    }

    #[test]
    fn monitoring_cannot_report_running_after_shutdown_begins() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Running);
        state.begin_shutdown();
        state.set_monitoring_status(MonitoringStatus::Running);

        assert!(matches!(
            state.monitoring.borrow().clone(),
            MonitoringStatus::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn drain_waits_for_every_delivery_task() {
        let state = state_with_empty_engine();
        let completed = Arc::new(AtomicUsize::new(0));
        for index in 0u64..3 {
            let observed = Arc::clone(&completed);
            let task = tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10 * (index + 1))).await;
                observed.fetch_add(1, Ordering::SeqCst);
            });
            state.set_subscription_task(format!("task-{index}"), task);
        }
        assert_eq!(state.subscription_task_count(), 3);

        state
            .drain_subscription_tasks()
            .await
            .expect("all delivery tasks joined");
        assert_eq!(completed.load(Ordering::SeqCst), 3);
        assert_eq!(state.subscription_task_count(), 0);
    }

    #[tokio::test]
    async fn a_failed_delivery_task_is_reported_after_every_task_is_joined() {
        let state = state_with_empty_engine();
        let completed = Arc::new(AtomicUsize::new(0));

        let failing = tauri::async_runtime::spawn(async move {
            panic!("synthetic delivery pump failure");
        });
        state.set_subscription_task("failing-pump".to_string(), failing);

        let observed = Arc::clone(&completed);
        let healthy = tauri::async_runtime::spawn(async move {
            observed.fetch_add(1, Ordering::SeqCst);
        });
        state.set_subscription_task("healthy-pump".to_string(), healthy);

        let error = state
            .drain_subscription_tasks()
            .await
            .expect_err("the failed pump is reported");
        assert!(error.contains("failing-pump"));
        assert_eq!(
            completed.load(Ordering::SeqCst),
            1,
            "a failure must not skip the remaining joins"
        );
        assert_eq!(state.subscription_task_count(), 0);
    }

    #[tokio::test]
    async fn shutdown_queues_terminal_events_before_draining_delivery() {
        let state = state_with_empty_engine();
        let (id, mut rx) = state
            .engine
            .lock()
            .await
            .subscribe_and_snapshot()
            .await
            .expect("subscribe");
        let opening = rx.recv().await.expect("opening snapshot");
        assert_eq!(
            opening.subscription_id.as_deref(),
            Some(id.as_str()),
            "the delivery is stamped with this subscription's id"
        );

        let pumped = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&pumped);
        let task = tauri::async_runtime::spawn(async move {
            // Stand-in for the delivery pump: the engine has already queued
            // the terminal before this task is awaited.
            observed.fetch_add(1, Ordering::SeqCst);
        });
        state.set_subscription_task(id.clone(), task);

        state
            .shutdown_driver(Duration::from_secs(1))
            .await
            .expect("shutdown drains delivery");

        assert_eq!(pumped.load(Ordering::SeqCst), 1);
        assert_eq!(state.subscription_task_count(), 0);
        assert!(state.shutdown_requested());
        assert!(state.engine.lock().await.is_shutdown());
        assert_eq!(state.engine.lock().await.subscriber_count(), 0);
        let terminal = rx.recv().await.expect("queued terminal event");
        assert_eq!(terminal.event, EnvelopeKind::Ended);
        assert_eq!(terminal.subscription_id.as_deref(), Some(id.as_str()));
        assert!(rx.recv().await.is_err());
    }
}
