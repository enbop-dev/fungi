//! Local approval. No manifest, network RPC or peer can supply this grant.
use super::*;
use crate::runtime::providers::TaskLaunch;
use anyhow::{Context, ensure};
use fungi_config::paths::FungiPaths;
use rustix::fs::{
    CWD, MemfdFlags, Mode, OFlags, ResolveFlags, SealFlags, fcntl_add_seals, memfd_create, openat2,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::AsRawFd,
    path::Path,
};

impl TaskLaunch {
    pub(in crate::runtime) fn bind_to_daemon(&self, command: &mut tokio::process::Command) {
        use rustix::process::{Signal, getpid, getppid, set_parent_process_death_signal};
        let daemon = getpid();
        // SAFETY: only direct Linux syscalls and a constant error in the post-fork child.
        unsafe {
            command.pre_exec(move || {
                set_parent_process_death_signal(Some(Signal::KILL))?;
                if getppid() != Some(daemon) {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                Ok(())
            });
        }
    }
}

/// A pinned request consumed by one launch.
pub(crate) struct PendingTaskStart {
    service: PersistedService,
    launch: TaskLaunch,
}

impl RuntimeControl {
    /// At startup, capture before restore can re-stage a missing component.
    pub(crate) fn prepare_task_start(
        &self,
        request: &str,
        home: &Path,
        no_task_preopens: bool,
    ) -> Result<PendingTaskStart> {
        let mut parts = request.split(':');
        let id = parts.next().unwrap_or_default();
        let manifest_hash = parts.next().context("missing manifest SHA-256")?;
        let component_hash = parts.next().context("missing component SHA-256")?;
        ensure!(
            parts.next().is_none()
                && [manifest_hash, component_hash]
                    .iter()
                    .all(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit())),
            "expected LOCAL_ID:MANIFEST_SHA256:COMPONENT_SHA256"
        );
        let service = self
            .service_state
            .lock()
            .service_by_id(id)
            .context("unknown local service ID")?;
        ensure!(
            service.manifest.runtime == RuntimeKind::Wasmtime
                && service.desired_state == DesiredServiceState::Stopped,
            "expected a stopped Wasmtime service"
        );
        ensure!(
            service.manifest.permissions.tasks,
            "service must request run.permissions.tasks"
        );
        self.ensure_runtime_enabled(RuntimeKind::Wasmtime)?;
        let name = &service.manifest.name;
        self.ensure_service_configuration_loaded(name)?;

        let paths = FungiPaths::from_fungi_home(home);
        let saved = paths.services_root().join(id).join("service.yaml");
        let file = open_direct(&saved, OFlags::RDONLY)?;
        ensure!(
            file.metadata()?.is_file(),
            "expected a regular saved manifest"
        );
        let canonical = crate::runtime::service_manifest_to_yaml(&service.manifest)?;
        let mut yaml = Vec::new();
        file.take(canonical.len() as u64 + 1)
            .read_to_end(&mut yaml)?;
        ensure!(
            matches_hash(&yaml, manifest_hash) && yaml == canonical.as_bytes(),
            "saved service definition does not match the reviewed manifest"
        );
        let component = paths.service_artifacts_dir(id).join("component.wasm");
        let launch = pin_launch(
            &component,
            component_hash,
            &service.manifest.mounts,
            no_task_preopens,
        )?;
        Ok(PendingTaskStart { service, launch })
    }

    pub(crate) async fn start_approved_task(&self, request: PendingTaskStart) -> Result<String> {
        // Ordinary restore inspects all services under their operation locks.
        // Revalidate under the lock only after that pass has completed.
        let approved = request.service;
        let name = &approved.manifest.name;
        let _operation = self.lock_service_operation(name).await;
        let current = self
            .service_state
            .lock()
            .persisted_service(name)
            .context("approved service is missing")?;
        ensure!(
            current.local_service_id == approved.local_service_id
                && current.desired_state == DesiredServiceState::Stopped
                && current.manifest == approved.manifest
                && self.wasmtime.has_service(name),
            "approved service changed or failed to restore"
        );
        self.wasmtime
            .start_reviewed(&approved.manifest, request.launch)?;
        // Leave desired state stopped, including across daemon restarts.
        Ok(approved.manifest.name)
    }

    pub(crate) fn task_status(&self) -> Result<String> {
        Ok(self
            .wasmtime
            .task_status()?
            .unwrap_or_else(|| "inactive".into()))
    }

    pub(crate) async fn grant_task(
        &self,
        approval: &str,
        home: &Path,
        tcp: &crate::controls::TcpTunnelingControl,
    ) -> Result<()> {
        let id = approval.split(':').next().unwrap_or_default();
        let name = self
            .service_state
            .lock()
            .service_by_id(id)
            .context("unknown local service ID")?
            .manifest
            .name;
        // An unrelated remote apply may be waiting on a download. Do not
        // queue grants behind it or block revocation of another service.
        ensure!(
            self.wasmtime.task_status()?.is_none(),
            "revoke the active task service first"
        );
        let _operation = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            self.lock_service_operation(&name),
        )
        .await
        .context("task service is busy")?;
        let request = self.prepare_task_start(approval, home, true)?;
        ensure!(
            request.service.manifest.name == name
                && self.get_service_manifest(&name).as_ref() == Some(&request.service.manifest),
            "task service changed or failed to restore"
        );
        self.wasmtime
            .start_reviewed(&request.service.manifest, request.launch)?;
        if let Err(error) = crate::service_endpoints::bind_task_listeners(self, tcp, &name) {
            self.wasmtime.stop_task_worker(Some(&name)).await?;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) async fn shutdown_task_worker(&self) -> Result<()> {
        self.wasmtime.stop_task_worker(None).await.map(|_| ())
    }

    pub(crate) fn take_task_worker(&self) -> Option<crate::runtime::providers::ServiceProcess> {
        self.wasmtime.take_task_worker()
    }

    pub(crate) fn discard_unpublished_workers(&self) {
        self.wasmtime.discard_unpublished_workers();
    }

    pub(crate) fn on_task_exit(
        &self,
        name: &str,
        retire: impl FnOnce() + Send + Sync + 'static,
    ) -> Result<()> {
        self.wasmtime.on_task_exit(name, Box::new(retire))
    }

    pub(crate) fn desired_stopped(&self, name: &str) -> bool {
        self.service_state.lock().desired_state(name) == Some(DesiredServiceState::Stopped)
    }
}

impl Drop for TaskLaunch {
    fn drop(&mut self) {
        if let Some(retire) = self.retire.take() {
            retire();
        }
    }
}

fn matches_hash(bytes: &[u8], expected: &str) -> bool {
    format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(expected)
}

fn open_direct(path: &Path, flags: OFlags) -> Result<File> {
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|p| p == std::path::Component::ParentDir),
        "expected absolute service path without '..'"
    );
    Ok(openat2(
        CWD,
        path,
        flags | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

// The worker opens these while its provider owns the file descriptors. A
// path rename after approval cannot redirect either the component or a mount.
fn fd_path(file: &File) -> PathBuf {
    format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()).into()
}

fn pin_launch(
    path: &Path,
    digest: &str,
    mounts: &[ServiceMount],
    no_task_preopens: bool,
) -> Result<TaskLaunch> {
    let source = open_direct(path, OFlags::RDONLY).context("open staged task service")?;
    ensure!(
        source.metadata()?.is_file(),
        "expected a regular staged component"
    );
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut bytes = Vec::new();
    source.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= LIMIT && matches_hash(&bytes, digest),
        "staged component exceeds 64 MiB or SHA-256 does not match"
    );
    let mut snapshot = File::from(memfd_create(
        "fungi-service",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    snapshot.write_all(&bytes)?;
    fcntl_add_seals(
        &snapshot,
        SealFlags::SEAL | SealFlags::GROW | SealFlags::SHRINK | SealFlags::WRITE,
    )?;
    let component = fd_path(&snapshot);
    let mut pins = vec![snapshot];
    let mut mounts = mounts.to_vec();
    for mount in &mut mounts {
        let guest = mount.runtime_path.trim().trim_start_matches('/');
        ensure!(
            !guest.is_empty() && !guest.contains("::"),
            "task services require named guest mounts"
        );
        let dir = open_direct(&mount.host_path, OFlags::DIRECTORY | OFlags::RDONLY)
            .context("open task service mount")?;
        mount.host_path = fd_path(&dir);
        pins.push(dir);
    }
    Ok(TaskLaunch {
        component,
        mounts,
        _pins: pins,
        no_task_preopens,
        retire: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn launch_uses_the_reviewed_bytes_and_original_directory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("component.wasm");
        let directory = tmp.path().join("tools");
        fs::write(&source, "approved")?;
        fs::create_dir(&directory)?;
        fs::write(directory.join("name"), "original")?;
        let mounts = [ServiceMount {
            host_path: directory.clone(),
            runtime_path: "/demo".into(),
        }];
        let digest = format!("{:x}", Sha256::digest(b"approved"));
        let launch = pin_launch(&source, &digest, &mounts, true)?;
        fs::write(&source, "replacement")?;
        let moved = tmp.path().join("moved");
        fs::rename(&directory, &moved)?;
        fs::create_dir(&directory)?;
        fs::write(directory.join("name"), "replacement")?;
        assert_eq!(fs::read(&launch.component)?, b"approved");
        assert!(fs::write(&launch.component, "tampered").is_err());
        assert_eq!(
            fs::read(launch.mounts[0].host_path.join("name"))?,
            b"original"
        );
        assert!(pin_launch(&source, &digest, &mounts, true).is_err());
        fs::write(&source, "approved")?;
        let link = tmp.path().join("alias");
        symlink(&directory, &link)?;
        let alias = ServiceMount {
            host_path: link,
            runtime_path: "/demo".into(),
        };
        assert!(pin_launch(&source, &digest, &[alias], false).is_err());
        Ok(())
    }
}
