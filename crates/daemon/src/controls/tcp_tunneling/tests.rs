use std::{io::ErrorKind, time::Duration};

use anyhow::{Context, Result};
use fungi_config::tcp_tunneling::{ForwardingRule, ListeningRule};
use libp2p::swarm::dial_opts::DialOpts;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

use crate::test_support::{reserve_ephemeral_port, spawn_connected_pair};

const LIMIT: Duration = Duration::from_secs(5);

async fn expect_closed(socket: &mut TcpStream) -> Result<()> {
    let read = timeout(LIMIT, socket.read(&mut [0]))
        .await
        .context("tunnel still open")?;
    match read {
        Ok(0) => Ok(()),
        Err(e) if e.kind() == ErrorKind::ConnectionReset => Ok(()),
        result => anyhow::bail!("expected tunnel closure, received {result:?}"),
    }
}

enum Action {
    RemoveListener,
    RemoveForward,
    HalfClose,
}

async fn check_tunnel(action: Action) -> Result<()> {
    let (client, server) = spawn_connected_pair().await?;
    let peer = server.peer_id();
    let addr = server.tcp_multiaddr();
    client
        .swarm_control()
        .invoke_swarm(move |swarm| {
            swarm.dial(DialOpts::peer_id(peer).addresses(vec![addr]).build())
        })
        .await??;
    client.wait_connected(peer, LIMIT).await?;

    let backend = TcpListener::bind("127.0.0.1:0").await?;
    let port = backend.local_addr()?.port();
    let local_port = reserve_ephemeral_port();
    let server_rules = server.daemon().services().tcp_tunneling();
    let client_rules = client.daemon().services().tcp_tunneling();
    let listener = server_rules
        .add_listening_rule(ListeningRule {
            host: "127.0.0.1".into(),
            port,
            protocol: None,
        })
        .await?;
    let forward = client_rules
        .add_forwarding_rule(ForwardingRule {
            local_host: "127.0.0.1".into(),
            local_port,
            remote_peer_id: peer.to_string(),
            remote_port: Some(port),
            ..Default::default()
        })
        .await?;

    let mut local = timeout(LIMIT, async {
        loop {
            match TcpStream::connect(("127.0.0.1", local_port)).await {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                    sleep(Duration::from_millis(10)).await
                }
                result => break result,
            }
        }
    })
    .await??;
    local.write_u8(1).await?;
    let (mut remote, _) = timeout(LIMIT, backend.accept()).await??;
    assert_eq!(timeout(LIMIT, remote.read_u8()).await??, 1);
    remote.write_u8(2).await?;
    assert_eq!(timeout(LIMIT, local.read_u8()).await??, 2);

    // Neither endpoint is dropped, even while waiting for the rule to close both sockets.
    match action {
        Action::RemoveListener => server_rules.remove_listening_rule(&listener)?,
        Action::RemoveForward => client_rules.remove_forwarding_rule(&forward)?,
        Action::HalfClose => {
            local.shutdown().await?;
            assert_eq!(timeout(LIMIT, remote.read(&mut [0])).await??, 0);
            remote.write_u8(3).await?;
            assert_eq!(timeout(LIMIT, local.read_u8()).await??, 3);
            return Ok(());
        }
    }
    tokio::try_join!(expect_closed(&mut local), expect_closed(&mut remote))?;
    Ok(())
}

#[tokio::test]
async fn removing_listener_closes_established_tunnel() -> Result<()> {
    check_tunnel(Action::RemoveListener).await
}

#[tokio::test]
async fn removing_forward_closes_established_tunnel() -> Result<()> {
    check_tunnel(Action::RemoveForward).await
}

#[tokio::test]
async fn tcp_half_close_still_allows_a_reply() -> Result<()> {
    check_tunnel(Action::HalfClose).await
}
