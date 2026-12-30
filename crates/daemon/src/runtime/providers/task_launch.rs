//! Pin service inputs before handing them to the isolated worker.
use super::{ServiceMount, TaskLaunch};
use anyhow::{Context, Result, ensure};
use rustix::fs::{
    CWD, MemfdFlags, Mode, OFlags, ResolveFlags, SealFlags, fcntl_add_seals, memfd_create, openat2,
};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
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
// path rename after staging cannot redirect either the component or a mount.
fn fd_path(file: &File) -> PathBuf {
    format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()).into()
}

pub(super) fn pin_launch(path: &Path, mounts: &[ServiceMount]) -> Result<TaskLaunch> {
    let source = open_direct(path, OFlags::RDONLY).context("open staged task service")?;
    ensure!(
        source.metadata()?.is_file(),
        "expected a regular staged component"
    );
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut bytes = Vec::new();
    source.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= LIMIT,
        "staged component exceeds 64 MiB"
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
        listeners: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn launch_pins_the_component_and_original_directory() -> Result<()> {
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
        let launch = pin_launch(&source, &mounts)?;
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

        let link = tmp.path().join("alias");
        symlink(&directory, &link)?;
        let alias = ServiceMount {
            host_path: link,
            runtime_path: "/demo".into(),
        };
        assert!(pin_launch(&source, &[alias]).is_err());
        Ok(())
    }
}
