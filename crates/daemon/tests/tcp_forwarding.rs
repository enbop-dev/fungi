use std::{io::ErrorKind, time::Duration};

use anyhow::Result;
use fungi_daemon::test_support::spawn_connected_pair;
use libp2p::swarm::dial_opts::DialOpts;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

#[tokio::test]
async fn published_tcp_service_round_trips_binary_data() -> Result<()> {
    timeout(Duration::from_secs(20), round_trip()).await?
}

async fn round_trip() -> Result<()> {
    let (client, server) = spawn_connected_pair().await?;
    let target = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = target.local_addr()?.port();
    let manifest = format!(
        "fungi: service/v1\nid: tcp-test\npublish:\n  main:\n    tcp:\n      host: 127.0.0.1\n      port: {port}\n"
    );
    server
        .daemon()
        .pull_service_from_manifest_yaml(manifest, None)
        .await?;
    server
        .daemon()
        .start_service_by_name("tcp-test".into())
        .await?;

    let peer = server.peer_id();
    let addr = server.tcp_multiaddr();
    client
        .swarm_control()
        .invoke_swarm(move |swarm| {
            swarm.dial(DialOpts::peer_id(peer).addresses(vec![addr]).build())
        })
        .await??;
    client.wait_connected(peer, Duration::from_secs(5)).await?;
    server
        .wait_connected(client.peer_id(), Duration::from_secs(5))
        .await?;

    let access = client
        .daemon()
        .attach_service_access(peer, "tcp-test".into(), None, None)
        .await?;
    let local = &access.endpoints[0];
    assert_eq!(local.local_host, "127.0.0.1");
    assert_ne!(local.local_port, port);
    // The forwarder binds asynchronously after attach returns.
    let mut outgoing = loop {
        match TcpStream::connect(("127.0.0.1", local.local_port)).await {
            Ok(stream) => break stream,
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                sleep(Duration::from_millis(10)).await
            }
            Err(error) => return Err(error.into()),
        }
    };
    outgoing.write_all(b"hi\0\xff").await?;
    let (mut incoming, _) = target.accept().await?;
    let mut buf = [0; 4];
    incoming.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"hi\0\xff");
    incoming.write_all(b"ok\xff\0").await?;
    outgoing.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"ok\xff\0");

    client
        .daemon()
        .detach_service_access(peer, "tcp-test".into())?;
    server
        .daemon()
        .stop_service_by_name("tcp-test".into())
        .await?;
    Ok(())
}
