//! Two ephemeral daemons, a host-selected target and an application that can
//! only exchange bytes on a single stream. Run in an isolated network for tests.
use std::time::Duration;

use anyhow::{Result, ensure};
use fungi_config::devices::DeviceInfo;
use fungi_daemon::{
    app_stream::{AppStream, Target},
    test_support::spawn_connected_pair,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), exchange()).await?
}

async fn exchange() -> Result<()> {
    let (client, server) = spawn_connected_pair().await?;
    let mut device = DeviceInfo::new_unknown(server.peer_id());
    device.name = Some("desk".into());
    device.multiaddrs.push(server.tcp_multiaddr().to_string());
    client.daemon().devices().add_or_update(device)?;

    let mut listener = server.daemon().listen_app_streams("echo")?;
    listener.access().allow(client.peer_id());
    let (mut stream, incoming) = tokio::try_join!(
        client
            .daemon()
            .open_app_stream(Target::Name("desk"), "echo"),
        listener.accept()
    )?;

    let request = async {
        let message = b"hello\0\xff";
        stream.write_all(message).await?;
        stream.shutdown().await?;
        let mut reply = [0; 7];
        stream.read_exact(&mut reply).await?;
        ensure!(&reply == message);
        Ok(())
    };
    tokio::try_join!(request, echo(incoming))?;
    println!("Received the binary reply after closing the request side.");
    Ok(())
}

async fn echo(mut stream: AppStream) -> Result<()> {
    let mut buf = [0; 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            stream.shutdown().await?;
            return Ok(());
        }
        stream.write_all(&buf[..n]).await?;
    }
}
