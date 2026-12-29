//! Optional, same-account control of a single ephemeral launch. No RPC handler
//! owns the listener or can enqueue a grant.
use crate::Services;
use anyhow::{Context, Result, ensure};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

#[derive(Debug, Clone, clap::Subcommand, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum TaskCommand {
    /// Authorize and start one reviewed service. Children get no preopened directories.
    Grant {
        #[arg(value_name = "LOCAL_ID:MANIFEST_SHA256:COMPONENT_SHA256")]
        approval: String,
    },
    /// Show the current task worker, independent of the persisted stopped state.
    Status,
    /// Stop the current task worker and retire its grant.
    Revoke,
}

// Linux abstract addresses are automatically released on close. The name is
// public. Authenticate both ends independently of who bound the name first.
fn address(home: &Path) -> Result<String> {
    let home = home.canonicalize()?;
    let meta = home.metadata()?;
    let uid = geteuid().as_raw();
    // Unmapped credentials in a user namespace can appear as overflowuid.
    let overflow = std::fs::read_to_string("/proc/sys/kernel/overflowuid")?;
    ensure!(
        uid != overflow.trim().parse::<u32>()? && meta.uid() == uid && meta.mode() & 0o022 == 0,
        "task control requires an owner-controlled node directory and a dedicated account"
    );
    let hash = Sha256::digest(home.as_os_str().as_bytes());
    Ok(format!("\0fungi-tasks-{}-{hash:x}", geteuid().as_raw()))
}

fn check_peer(stream: &UnixStream, owner: u32) -> Result<()> {
    let peer = stream.peer_cred()?;
    ensure!(
        peer.uid() == owner && peer.pid().is_some_and(|p| p > 0),
        "task control requires the daemon's local account"
    );
    Ok(())
}

const LIMIT: u64 = 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);

// One JSON value per connection, delimited by write shutdown, in each direction.
async fn receive(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.take(LIMIT + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= LIMIT, "oversized task control frame");
    Ok(bytes)
}

impl TaskCommand {
    pub async fn send(&self, home: &Path) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() as u64 <= LIMIT, "oversized task control frame");
        let mut stream = timeout(IO_TIMEOUT, UnixStream::connect(address(home)?))
            .await?
            .context("cannot reach local daemon with --task-control")?;
        check_peer(&stream, geteuid().as_raw())?;
        // Do not leave a grant in the accept queue during slow restore.
        ensure!(
            timeout(IO_TIMEOUT, stream.read_u8()).await?? == 1,
            "task control unavailable"
        );
        timeout(IO_TIMEOUT, stream.write_all(&bytes)).await??;
        stream.shutdown().await?;
        let reply = timeout(Duration::from_secs(30), receive(&mut stream))
            .await
            .context("task control timed out, check status before retrying")??;
        serde_json::from_slice::<Result<String, String>>(&reply)?.map_err(anyhow::Error::msg)
    }
}

pub(crate) struct TaskControl {
    listener: UnixListener,
    home: PathBuf,
}

impl TaskControl {
    pub(crate) fn bind(home: &Path) -> Result<Self> {
        Ok(Self {
            listener: UnixListener::bind(address(home)?)?,
            home: home.into(),
        })
    }

    // Poll only while the daemon owner is waiting. Serialize commands, and
    // limit transport waits separately from the launch/rollback transaction.
    pub(crate) async fn serve(&self, services: &Services) -> Result<()> {
        loop {
            let (mut stream, _) = match self.listener.accept().await {
                Ok(connection) => connection,
                Err(error) => {
                    log::warn!("Task control accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            if check_peer(&stream, geteuid().as_raw()).is_err() {
                continue;
            }
            if !matches!(timeout(IO_TIMEOUT, stream.write_u8(1)).await, Ok(Ok(()))) {
                continue;
            }
            let Ok(Ok(bytes)) = timeout(IO_TIMEOUT, receive(&mut stream)).await else {
                continue;
            };
            let Ok(command) = serde_json::from_slice::<TaskCommand>(&bytes) else {
                continue;
            };
            let runtime = services.runtime();
            let result = match command {
                TaskCommand::Grant { approval } => {
                    runtime
                        .grant_task(&approval, &self.home, services.tcp_tunneling())
                        .await
                }
                TaskCommand::Status => Ok(()),
                TaskCommand::Revoke => runtime.shutdown_task_worker().await,
            };
            let reply = result
                .and_then(|()| runtime.task_status())
                .map_err(|e| e.to_string());
            let mut bytes = serde_json::to_vec(&reply)?;
            if bytes.len() as u64 > LIMIT {
                bytes =
                    serde_json::to_vec(&Err::<(), _>("task control reply too long, check status"))?;
            }
            let _ = timeout(IO_TIMEOUT, stream.write_all(&bytes)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn check_both_peer_credentials_and_bound_the_frame() -> Result<()> {
        let (mut client, mut server) = UnixStream::pair()?;
        let uid = geteuid().as_raw();
        for end in [&client, &server] {
            check_peer(end, uid)?;
            assert!(check_peer(end, uid ^ 1).is_err());
        }
        client.write_all(&[0; LIMIT as usize + 1]).await?;
        assert!(receive(&mut server).await.is_err());
        assert!(
            serde_json::from_str::<TaskCommand>(r#"{"Grant":{"approval":"bad","preopens":true}}"#)
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_waits_for_server_readiness_before_submitting() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let control = TaskControl::bind(dir.path())?;
        let command = TaskCommand::Grant {
            approval: "reviewed".into(),
        };
        let (sender, observer) = tokio::join!(command.send(dir.path()), async {
            let (mut stream, _) = control.listener.accept().await.unwrap();
            stream.shutdown().await.unwrap();
            receive(&mut stream).await.unwrap()
        });
        assert!(sender.is_err());
        assert!(observer.is_empty());
        Ok(())
    }
}
