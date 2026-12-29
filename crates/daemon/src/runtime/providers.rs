use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use fungi_config::paths::FungiPaths;
use parking_lot::Mutex;
use tokio::process::Child;

use super::{
    helpers::{
        build_wasmtime_command, build_wasmtime_state, map_wasmtime_instance, refresh_child_state,
        tail_lines,
    },
    model::*,
};

pub const fn wasmtime_runtime_supported() -> bool {
    true
}

#[derive(Clone)]
pub struct WasmtimeRuntimeProvider {
    runtime_root: PathBuf,
    launcher_path: PathBuf,
    fungi_home: PathBuf,
    allowed_host_paths: Arc<Mutex<Vec<PathBuf>>>,
    services: Arc<Mutex<HashMap<String, WasmtimeServiceState>>>,
}

/// Holds the verified component and preopens for this process only.
pub(super) struct TaskLaunch {
    pub(super) component: PathBuf,
    pub(super) mounts: Vec<ServiceMount>,
    pub(super) _pins: Vec<fs::File>,
    #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
    pub(super) retire: Option<Box<dyn FnOnce() + Send + Sync>>,
}

pub(crate) struct ServiceProcess {
    // Drop the kill-on-drop worker before releasing its pinned descriptors.
    pub(super) child: Child,
    tasks: Option<TaskLaunch>,
}

#[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
impl ServiceProcess {
    pub(crate) async fn terminate(mut self) -> std::io::Result<()> {
        self.child.kill().await
    }
}

pub(crate) struct WasmtimeServiceState {
    pub(crate) manifest: ServiceManifest,
    pub(crate) source_display: String,
    pub(crate) staged_component_path: PathBuf,
    pub(crate) service_dir: PathBuf,
    pub(crate) runtime_dir: PathBuf,
    pub(crate) log_file_path: PathBuf,
    pub(crate) child: Option<ServiceProcess>,
    pub(crate) last_exit_code: Option<i32>,
}

fn remove_dir_all_with_retry(path: &Path) -> std::io::Result<()> {
    let attempts = if cfg!(windows) { 10 } else { 1 };
    let mut last_error = None;

    for attempt in 1..=attempts {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt < attempts && matches!(error.raw_os_error(), Some(32) | Some(5)) =>
            {
                last_error = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }

    Err(last_error.unwrap_or_else(|| std::io::Error::other("remove_dir_all failed")))
}

impl WasmtimeRuntimeProvider {
    pub(crate) fn logs_text_bounded(
        &self,
        handle: &str,
        tail: usize,
        max_bytes: usize,
    ) -> Result<BoundedLogText> {
        let log_file_path = {
            let services = self.services.lock();
            services
                .get(handle)
                .ok_or_else(|| anyhow::anyhow!("wasmtime service not found: {handle}"))?
                .log_file_path
                .clone()
        };

        let mut file = match fs::File::open(&log_file_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BoundedLogText {
                    text: String::new(),
                    truncated: false,
                });
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to read log file: {}", log_file_path.display())
                });
            }
        };
        read_tail_text_bounded(&mut file, tail, max_bytes)
            .with_context(|| format!("Failed to read log file: {}", log_file_path.display()))
    }

    pub fn new(
        runtime_root: PathBuf,
        launcher_path: PathBuf,
        fungi_home: PathBuf,
        allowed_host_paths: Vec<PathBuf>,
    ) -> Self {
        let allowed_host_paths = with_default_mount_roots(&fungi_home, allowed_host_paths);
        Self {
            runtime_root,
            launcher_path,
            fungi_home,
            allowed_host_paths: Arc::new(Mutex::new(allowed_host_paths)),
            services: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn update_allowed_host_paths(&self, allowed_host_paths: Vec<PathBuf>) {
        *self.allowed_host_paths.lock() =
            with_default_mount_roots(&self.fungi_home, allowed_host_paths);
    }

    pub fn has_service(&self, handle: &str) -> bool {
        self.services.lock().contains_key(handle)
    }

    pub(crate) async fn restore(
        &self,
        manifest: &ServiceManifest,
        local_service_id: &str,
    ) -> Result<()> {
        let allowed_host_paths = self.allowed_host_paths.lock().clone();
        let state = build_wasmtime_state(
            &self.runtime_root,
            &self.service_artifacts_dir(local_service_id),
            &allowed_host_paths,
            manifest,
            false,
        )
        .await?;
        let mut services = self.services.lock();
        services.entry(manifest.name.clone()).or_insert(state);
        Ok(())
    }

    pub(crate) async fn pull_with_local_service_id(
        &self,
        manifest: &ServiceManifest,
        local_service_id: &str,
    ) -> Result<ServiceInstance> {
        self.apply_with_local_service_id(manifest, local_service_id, false)
            .await
    }

    pub(crate) async fn replace_with_local_service_id(
        &self,
        manifest: &ServiceManifest,
        local_service_id: &str,
    ) -> Result<ServiceInstance> {
        self.apply_with_local_service_id(manifest, local_service_id, true)
            .await
    }

    async fn apply_with_local_service_id(
        &self,
        manifest: &ServiceManifest,
        local_service_id: &str,
        replace_existing: bool,
    ) -> Result<ServiceInstance> {
        if replace_existing {
            self.remove_with_local_service_id(&manifest.name, local_service_id)
                .await?;
        }

        let allowed_host_paths = self.allowed_host_paths.lock().clone();
        let state = build_wasmtime_state(
            &self.runtime_root,
            &self.service_artifacts_dir(local_service_id),
            &allowed_host_paths,
            manifest,
            true,
        )
        .await?;

        {
            let mut services = self.services.lock();
            if services.contains_key(&manifest.name) {
                bail!("service already exists: {}", manifest.name);
            }
            services.insert(manifest.name.clone(), state);
        }

        self.inspect(&manifest.name).await
    }

    pub(crate) async fn remove_with_local_service_id(
        &self,
        handle: &str,
        local_service_id: &str,
    ) -> Result<()> {
        self.remove_artifacts_and_runtime(handle, Some(local_service_id))
            .await
    }

    fn service_artifacts_dir(&self, local_service_id: &str) -> PathBuf {
        FungiPaths::from_fungi_home(&self.fungi_home).service_artifacts_dir(local_service_id)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Seek, SeekFrom};

    use super::*;

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        bytes_read: usize,
    }

    impl CountingReader {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                inner: Cursor::new(bytes),
                bytes_read: 0,
            }
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    impl Seek for CountingReader {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(position)
        }
    }

    #[test]
    fn bounded_tail_reads_only_the_file_suffix() {
        let mut bytes = vec![b'x'; 2 * 1024 * 1024];
        bytes.extend_from_slice(b"\nkeep one\nkeep two\n");
        let mut reader = CountingReader::new(bytes);

        let logs = read_tail_text_bounded(&mut reader, 2, 64).unwrap();

        assert_eq!(logs.text, "keep one\nkeep two\n");
        assert!(!logs.truncated);
        assert_eq!(reader.bytes_read, 65);
    }

    #[test]
    fn bounded_tail_limits_a_single_oversized_line() {
        let mut reader = CountingReader::new(vec![b'x'; 1024]);

        let logs = read_tail_text_bounded(&mut reader, 1, 32).unwrap();

        assert_eq!(logs.text, "x".repeat(32));
        assert!(logs.truncated);
        assert_eq!(reader.bytes_read, 33);
    }

    #[test]
    fn bounded_tail_preserves_utf8_and_trailing_newline_semantics() {
        let mut bytes = vec![b'x'; 1024];
        bytes.extend_from_slice("\n前一行\n最后一行\n".as_bytes());
        let mut reader = CountingReader::new(bytes);

        let logs = read_tail_text_bounded(&mut reader, 1, 64).unwrap();

        assert_eq!(logs.text, "最后一行\n");
        assert!(!logs.truncated);
        assert!(logs.text.is_char_boundary(logs.text.len()));
    }

    #[test]
    fn bounded_tail_handles_invalid_utf8_without_exceeding_budget() {
        let mut bytes = vec![b'x'; 128];
        bytes.extend_from_slice(b"\n\xfftail\n");
        let mut reader = CountingReader::new(bytes);

        let logs = read_tail_text_bounded(&mut reader, 1, 16).unwrap();

        assert_eq!(logs.text, "�tail\n");
        assert!(logs.text.len() <= 16);
        assert!(!logs.truncated);
    }
}

pub(crate) fn limit_text_bytes_from_end(text: String, max_bytes: usize) -> BoundedLogText {
    if text.len() <= max_bytes {
        return BoundedLogText {
            text,
            truncated: false,
        };
    }

    if max_bytes == 0 {
        return BoundedLogText {
            text: String::new(),
            truncated: !text.is_empty(),
        };
    }

    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    BoundedLogText {
        text: text[start..].to_string(),
        truncated: true,
    }
}

fn read_tail_text_bounded<R: Read + Seek>(
    reader: &mut R,
    tail: usize,
    max_bytes: usize,
) -> Result<BoundedLogText> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len == 0 || tail == 0 || max_bytes == 0 {
        return Ok(BoundedLogText {
            text: String::new(),
            truncated: file_len > 0,
        });
    }

    let read_budget = max_bytes.saturating_add(1);
    let read_len = usize::try_from(file_len.min(read_budget as u64))?;
    let read_start = file_len - read_len as u64;
    reader.seek(SeekFrom::Start(read_start))?;

    let mut raw = vec![0_u8; read_len];
    reader.read_exact(&mut raw)?;

    let scan_end = raw.len() - usize::from(raw.ends_with(b"\n"));
    let mut remaining_lines = tail;
    let mut selected_start = raw.len().saturating_sub(max_bytes);
    for index in (0..scan_end).rev() {
        if raw[index] != b'\n' {
            continue;
        }
        remaining_lines -= 1;
        if remaining_lines == 0 {
            selected_start = index + 1;
            break;
        }
    }

    let source_exceeded_budget = file_len > max_bytes as u64;
    let incomplete_requested_lines = source_exceeded_budget && remaining_lines > 0;
    let text = String::from_utf8_lossy(&raw[selected_start..]).into_owned();
    let mut bounded = limit_text_bytes_from_end(text, max_bytes);
    bounded.truncated |= incomplete_requested_lines;
    Ok(bounded)
}

fn with_default_mount_roots(fungi_home: &Path, mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.extend(fungi_config::runtime::Runtime::default_allowed_host_paths(
        fungi_home,
    ));
    paths.sort();
    paths.dedup();
    paths
}

impl WasmtimeRuntimeProvider {
    pub async fn pull(&self, manifest: &ServiceManifest) -> Result<ServiceInstance> {
        self.pull_with_local_service_id(manifest, &manifest.name)
            .await
    }

    pub async fn start(&self, handle: &str) -> Result<()> {
        self.start_process(handle, None).map(|_| ())
    }

    #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
    pub(super) fn discard_unpublished_workers(&self) {
        for state in self.services.lock().values_mut() {
            state.child.take();
        }
    }

    // A single daemon invocation can approve at most one launch. Identify it
    // by the live grant, never by a name that a replacement might reuse.
    #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
    pub(super) fn take_task_worker(&self) -> Option<ServiceProcess> {
        let mut services = self.services.lock();
        let state = services.values_mut().find(|state| {
            state
                .child
                .as_ref()
                .is_some_and(|process| process.tasks.is_some())
        })?;
        state.child.take()
    }

    // Keep cleanup attached to this launch, even when stop or inspect reaps it
    // before the exit notification. Never keep the provider alive just to wait.
    #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
    pub(super) fn on_task_exit(
        &self,
        name: &str,
        retire: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<()> {
        let mut services = self.services.lock();
        let Some(process) = services
            .get_mut(name)
            .and_then(|state| state.child.as_mut())
        else {
            bail!("task service exited before endpoint registration");
        };
        process
            .tasks
            .as_mut()
            .context("missing one-shot launch")?
            .retire = Some(retire);
        Ok(())
    }

    // Arm the notification before publishing the worker. If pidfd_open fails,
    // the unregistered kill-on-drop child is dropped by start_process.
    #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
    fn watch_task_exit(&self, name: String, child: &Child) -> Result<()> {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        use tokio::io::unix::AsyncFd;

        let pid = child
            .id()
            .and_then(|id| Pid::from_raw(id as i32))
            .context("missing worker PID")?;
        let exit = AsyncFd::new(pidfd_open(pid, PidfdFlags::empty())?)?;
        let weak = Arc::downgrade(&self.services);
        tokio::spawn(async move {
            if let Err(error) = exit.readable().await {
                log::warn!("Failed to monitor task service: {error}");
                return;
            }
            if let Some(services) = weak.upgrade()
                && let Some(state) = services.lock().get_mut(&name)
                && state.child.as_ref().is_some_and(|p| p.tasks.is_some())
                && let Err(error) = refresh_child_state(state)
            {
                log::warn!("Failed to reap task service: {error}");
            }
        });
        Ok(())
    }

    /// Returns true for a one-shot process whose desired state must stay stopped.
    pub(super) fn start_process(&self, handle: &str, tasks: Option<TaskLaunch>) -> Result<bool> {
        let mut services = self.services.lock();
        let state = services
            .get_mut(handle)
            .ok_or_else(|| anyhow::anyhow!("wasmtime service not found: {handle}"))?;

        refresh_child_state(state)?;
        if let Some(process) = &state.child {
            if tasks.is_some() {
                bail!("task grant requires a stopped service");
            }
            return Ok(process.tasks.is_some());
        }

        if state.manifest.permissions.tasks != tasks.is_some() {
            bail!("service requires explicit local authorization for tasks");
        }

        let mut command =
            build_wasmtime_command(&self.launcher_path, &self.fungi_home, state, tasks.as_ref())?;
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state.log_file_path)
            .with_context(|| {
                format!(
                    "Failed to open stdout log: {}",
                    state.log_file_path.display()
                )
            })?;
        let stderr = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state.log_file_path)
            .with_context(|| {
                format!(
                    "Failed to open stderr log: {}",
                    state.log_file_path.display()
                )
            })?;

        command.stdout(Stdio::from(stdout));
        command.stderr(Stdio::from(stderr));

        let child = command
            .spawn()
            .context("Failed to spawn fungi WASI process")?;
        let once = tasks.is_some();
        #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
        if once {
            self.watch_task_exit(handle.to_owned(), &child)?;
        }
        state.child = Some(ServiceProcess { child, tasks });
        state.last_exit_code = None;
        Ok(once)
    }

    pub async fn stop(&self, handle: &str) -> Result<()> {
        let mut child = {
            let mut services = self.services.lock();
            let state = services
                .get_mut(handle)
                .ok_or_else(|| anyhow::anyhow!("wasmtime service not found: {handle}"))?;
            refresh_child_state(state)?;
            state.child.take()
        };

        let Some(mut process) = child.take() else {
            return Ok(());
        };

        process
            .child
            .kill()
            .await
            .context("Failed to kill fungi WASI process")?;
        let status = process
            .child
            .wait()
            .await
            .context("Failed to wait for fungi WASI process")?;

        let mut services = self.services.lock();
        let state = services
            .get_mut(handle)
            .ok_or_else(|| anyhow::anyhow!("wasmtime service not found after stop: {handle}"))?;
        state.last_exit_code = status.code();
        state.child = None;
        Ok(())
    }

    pub async fn remove(&self, handle: &str) -> Result<()> {
        self.remove_artifacts_and_runtime(handle, None).await
    }

    pub async fn inspect(&self, handle: &str) -> Result<ServiceInstance> {
        let mut services = self.services.lock();
        let state = services
            .get_mut(handle)
            .ok_or_else(|| anyhow::anyhow!("wasmtime service not found: {handle}"))?;
        refresh_child_state(state)?;
        Ok(map_wasmtime_instance(handle, state))
    }

    pub async fn logs(&self, handle: &str, options: &ServiceLogsOptions) -> Result<ServiceLogs> {
        let log_file_path = {
            let services = self.services.lock();
            services
                .get(handle)
                .ok_or_else(|| anyhow::anyhow!("wasmtime service not found: {handle}"))?
                .log_file_path
                .clone()
        };

        let mut raw = Vec::new();
        if log_file_path.exists() {
            fs::File::open(&log_file_path)
                .and_then(|mut file| file.read_to_end(&mut raw))
                .with_context(|| format!("Failed to read log file: {}", log_file_path.display()))?;
        }

        let text = String::from_utf8_lossy(&raw).to_string();
        Ok(ServiceLogs {
            raw,
            text: tail_lines(&text, options.tail.as_deref()),
        })
    }
}

impl WasmtimeRuntimeProvider {
    async fn remove_artifacts_and_runtime(
        &self,
        handle: &str,
        local_service_id: Option<&str>,
    ) -> Result<()> {
        self.stop(handle).await.ok();

        let state = {
            let mut services = self.services.lock();
            services.remove(handle)
        };

        let (service_dir, runtime_dir) = state
            .map(|state| (state.service_dir, state.runtime_dir))
            .unwrap_or_else(|| {
                let service_dir = local_service_id
                    .map(|local_service_id| self.service_artifacts_dir(local_service_id))
                    .unwrap_or_else(|| self.service_artifacts_dir(handle));
                let runtime_dir = self.runtime_root.join("wasmtime").join(handle);
                (service_dir, runtime_dir)
            });

        if service_dir.exists() {
            remove_dir_all_with_retry(&service_dir).with_context(|| {
                format!(
                    "Failed to remove service artifacts directory: {}",
                    service_dir.display()
                )
            })?;
        }
        if runtime_dir.exists() {
            remove_dir_all_with_retry(&runtime_dir).with_context(|| {
                format!(
                    "Failed to remove runtime directory: {}",
                    runtime_dir.display()
                )
            })?;
        }
        Ok(())
    }
}
