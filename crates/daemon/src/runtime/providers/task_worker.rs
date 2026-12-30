//! Keep the worker and its pins in the provider until it has been reaped.
//! Stopping a service and shutting down its daemon can race. Neither caller
//! owns the timeout or the child while it waits for the monitor.

use super::{ServiceProcess, WasmtimeRuntimeProvider, refresh_child_state};
use anyhow::{Context, Result};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::sync::Arc;
use tokio::{
    io::unix::AsyncFd,
    process::Child,
    sync::watch,
    time::{Duration, timeout},
};
use tokio_util::sync::CancellationToken;

// Bound the number of independent task hosts on an experimental node.
const MAX_TASK_WORKERS: usize = 4;

pub(super) struct Monitor {
    stop: CancellationToken,
    reaped: watch::Receiver<bool>,
}

impl ServiceProcess {
    pub(in crate::runtime) fn was_stopped(&self) -> bool {
        self.monitor.as_ref().is_some_and(|m| m.stop.is_cancelled())
    }

    fn request_stop(&mut self) -> Option<watch::Receiver<bool>> {
        let monitor = self.monitor.as_ref()?;
        self.tasks.as_mut()?.listeners.take();
        monitor.stop.cancel();
        Some(monitor.reaped.clone())
    }
}

impl WasmtimeRuntimeProvider {
    // The caller holds the service operation lock. Publish the worker and
    // its listeners together with respect to stop, inspect and the monitor.
    pub(in crate::runtime) fn start_task_worker(
        &self,
        manifest: &super::ServiceManifest,
        tcp: &crate::controls::TcpTunnelingControl,
    ) -> Result<()> {
        let roots = self.allowed_host_paths.lock();
        super::super::helpers::validate_allowed_host_paths(manifest, &roots)?;
        let mut services = self.services.lock();
        let mut occupied = 0;
        for state in services
            .values_mut()
            .filter(|s| s.child.as_ref().is_some_and(|p| p.tasks.is_some()))
        {
            refresh_child_state(state)?;
            occupied += usize::from(state.child.is_some());
        }
        let state = services
            .get_mut(&manifest.name)
            .context("task service not found")?;
        anyhow::ensure!(
            &state.manifest == manifest && manifest.permissions.tasks,
            "task service changed"
        );
        if let Some(process) = &state.child {
            anyhow::ensure!(
                process.tasks.is_some() && !process.was_stopped(),
                "worker is stopping"
            );
            return Ok(());
        }
        anyhow::ensure!(occupied < MAX_TASK_WORKERS, "task worker limit reached");
        let launch =
            super::task_launch::pin_launch(&state.staged_component_path, &manifest.mounts)?;
        self.spawn_process(state, Some(launch))?;
        let listeners = match crate::service_endpoints::bind_task_listeners(manifest, tcp) {
            Ok(listeners) => listeners,
            Err(error) => {
                // Kill-on-drop also covers a caller abandoning the failed start.
                state.child.take();
                return Err(error);
            }
        };
        state
            .child
            .as_mut()
            .and_then(|p| p.tasks.as_mut())
            .expect("started task worker")
            .listeners = Some(listeners);
        Ok(())
    }

    pub(in crate::runtime) fn discard_workers(&self, all: bool) {
        for state in self.services.lock().values_mut() {
            if all || state.child.as_ref().is_some_and(|p| p.tasks.is_some()) {
                state.child.take();
            }
        }
    }

    pub(in crate::runtime) async fn shutdown_workers(&self) -> Result<()> {
        let pending: Vec<_> = self
            .services
            .lock()
            .values_mut()
            .filter_map(|s| s.child.as_mut()?.request_stop())
            .collect();
        for mut reaped in pending {
            reaped
                .wait_for(|done| *done)
                .await
                .context("worker monitor failed during shutdown")?;
        }
        Ok(())
    }

    pub(in crate::runtime) async fn stop_task_worker(&self, name: &str) -> Result<bool> {
        let pending = self
            .services
            .lock()
            .get_mut(name)
            .and_then(|s| s.child.as_mut())
            .and_then(ServiceProcess::request_stop);
        let Some(mut reaped) = pending else {
            return Ok(false);
        };
        reaped
            .wait_for(|done| *done)
            .await
            .context("task worker monitor failed before reap")?;
        Ok(true)
    }

    // Arm supervision before publishing the worker. A failure here drops
    // the unregistered kill-on-drop child in spawn_process.
    pub(super) fn watch_task_exit(&self, name: String, child: &Child) -> Result<Monitor> {
        let pid = child
            .id()
            .and_then(|id| Pid::from_raw(id as i32))
            .context("missing worker PID")?;
        let exit = AsyncFd::new(pidfd_open(pid, PidfdFlags::empty())?)?;
        let weak = Arc::downgrade(&self.services);
        let (done, reaped) = watch::channel(false);
        let monitor = Monitor {
            stop: CancellationToken::new(),
            reaped,
        };
        let stop = monitor.stop.clone();
        // Inspect can reap this child and a new launch can reuse its name
        // before this watcher gets polled again.
        let identity = monitor.reaped.clone();
        let same_launch = move |p: &ServiceProcess| {
            p.monitor
                .as_ref()
                .is_some_and(|m| m.reaped.same_channel(&identity))
        };
        tokio::spawn(async move {
            let exited = tokio::select! {
                result = exit.readable() => result,
                () = stop.cancelled() => {
                    if pidfd_send_signal(exit.get_ref(), Signal::TERM).is_err()
                        || !matches!(timeout(Duration::from_secs(1), exit.readable()).await, Ok(Ok(_)))
                    {
                        // A synchronous compile or a non-yielding guest may ignore cancellation.
                        // Use the owned Child for escalation, including on systems
                        // that support pidfd_open but block pidfd_send_signal.
                        if let Some(services) = weak.upgrade()
                            && let Some(process) = services.lock().get_mut(&name).and_then(|s| s.child.as_mut())
                            && same_launch(process)
                            && let Err(error) = process.child.start_kill()
                        {
                            log::warn!("Failed to kill task service: {error}");
                            return;
                        }
                    }
                    exit.readable().await
                }
            };
            if let Err(error) = exited {
                log::warn!("Failed to monitor task service: {error}");
                return;
            }
            if let Some(services) = weak.upgrade()
                && let Some(state) = services.lock().get_mut(&name)
                && state.child.as_ref().is_some_and(same_launch)
                && let Err(error) = refresh_child_state(state)
            {
                log::warn!("Failed to reap task service: {error}");
                return;
            }
            let _ = done.send(true);
        });
        Ok(monitor)
    }
}
