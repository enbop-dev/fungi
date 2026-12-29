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
        if let Some(retire) = self.tasks.as_mut()?.retire.take() {
            retire();
        }
        monitor.stop.cancel();
        Some(monitor.reaped.clone())
    }
}

impl WasmtimeRuntimeProvider {
    // None selects the daemon's only approved worker, never an ordinary service.
    pub(in crate::runtime) async fn stop_task_worker(&self, name: Option<&str>) -> Result<bool> {
        let pending = {
            let mut services = self.services.lock();
            match name {
                Some(name) => services
                    .get_mut(name)
                    .and_then(|s| s.child.as_mut())
                    .and_then(ServiceProcess::request_stop),
                None => services
                    .values_mut()
                    .find_map(|s| s.child.as_mut()?.request_stop()),
            }
        };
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
    // the unregistered kill-on-drop child in start_process.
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
        // Inspect can reap this child and a new grant can reuse its name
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
