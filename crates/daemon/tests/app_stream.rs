use std::{io::ErrorKind, time::Duration};

use anyhow::Result;
use fungi_config::devices::DeviceInfo;
use fungi_daemon::{
    app_stream::{AppListener, AppStream, AppStreamError, Target},
    test_support::{TestDaemon, spawn_connected_pair},
};
use libp2p::{PeerId, StreamProtocol};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, split},
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(15);
const ECHO: StreamProtocol = StreamProtocol::new("/fungi/app-stream/0.1.0/echo");

async fn pair() -> Result<(TestDaemon, TestDaemon)> {
    let (client, server) = spawn_connected_pair().await?;
    let mut device = DeviceInfo::new_unknown(server.peer_id());
    device.name = Some("Desk".into());
    device.multiaddrs.push(server.tcp_multiaddr().to_string());
    client.daemon().devices().add_or_update(device)?;
    Ok((client, server))
}

fn active(node: &TestDaemon) -> usize {
    node.daemon().list_active_streams_by_protocol(ECHO).len()
}

async fn connect(
    client: &TestDaemon,
    listener: &mut AppListener,
    target: Target<'_>,
    endpoint: &str,
) -> Result<(AppStream, AppStream)> {
    Ok(timeout(LIMIT, async {
        tokio::try_join!(
            client.daemon().open_app_stream(target, endpoint),
            listener.accept()
        )
    })
    .await??)
}

async fn rejected(client: &TestDaemon, peer: PeerId, listener: &mut AppListener) -> Result<()> {
    let open = client.daemon().open_app_stream(Target::Peer(peer), "echo");
    tokio::select! {
        result = timeout(LIMIT, open) => {
            assert!(matches!(result?, Err(AppStreamError::NotAccepted)));
        }
        _ = listener.accept() => panic!("unauthorized dispatch"),
    }
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn name_and_peer_support_concurrent_duplex_and_half_close() -> Result<()> {
    let (client, server) = pair().await?;
    let mut listener = server.daemon().listen_app_streams("echo")?;
    listener.access().allow(client.peer_id());
    let (a, b) = connect(&client, &mut listener, Target::Name(" DESK "), "echo").await?;
    let (mut c, mut d) = connect(
        &client,
        &mut listener,
        Target::Peer(server.peer_id()),
        "echo",
    )
    .await?;
    assert_eq!(a.peer_id(), server.peer_id());
    assert_eq!(b.peer_id(), client.peer_id());
    assert_eq!((active(&client), active(&server)), (2, 2));

    // Exceed a single multiplexer's initial window in both directions.
    let bytes: Vec<u8> = (0..=255).cycle().take(1024 * 1024).collect();
    let text = "Fungi 🍄\n".repeat(100_000);
    let (mut ar, mut aw) = split(a);
    let (mut br, mut bw) = split(b);
    let mut received = vec![0; bytes.len()];
    let mut reply = vec![0; text.len()];
    timeout(LIMIT, async {
        tokio::try_join!(
            aw.write_all(&bytes),
            br.read_exact(&mut received),
            bw.write_all(text.as_bytes()),
            ar.read_exact(&mut reply),
            async {
                c.write_all(b"question").await?;
                c.shutdown().await?;
                let mut message = String::new();
                d.read_to_string(&mut message).await?;
                assert_eq!(message, "question");
                d.write_all(b"answer").await?;
                d.shutdown().await?;
                message.clear();
                c.read_to_string(&mut message).await?;
                assert_eq!(message, "answer");
                Ok(())
            }
        )
    })
    .await??;
    assert_eq!(received, bytes);
    assert_eq!(reply, text.as_bytes());
    drop((ar, aw, br, bw, c, d));
    assert_eq!((active(&client), active(&server)), (0, 0));
    Ok(())
}

#[tokio::test]
async fn resolution_fails_closed_before_dial() -> Result<()> {
    let (client, server) = pair().await?;
    let host = client.daemon();
    for invalid in [
        "",
        " ",
        "Echo",
        "a/b",
        "/fungi/service-control/0.1.0",
        &"a".repeat(65),
    ] {
        assert!(matches!(
            host.listen_app_streams(invalid),
            Err(AppStreamError::InvalidEndpoint)
        ));
        assert!(matches!(
            host.open_app_stream(Target::Peer(server.peer_id()), invalid)
                .await,
            Err(AppStreamError::InvalidEndpoint)
        ));
    }
    assert!(matches!(
        host.open_app_stream(Target::Name("unknown"), "echo").await,
        Err(AppStreamError::UnknownName)
    ));
    let other = PeerId::random();
    let mut device = DeviceInfo::new_unknown(other);
    device.name = Some("Lab".into());
    host.devices().add_or_update(device.clone())?;
    for target in [
        Target::Peer(other),
        Target::Name("lab"),
        Target::Peer(client.peer_id()),
    ] {
        assert!(matches!(
            host.open_app_stream(target, "echo").await,
            Err(AppStreamError::Denied)
        ));
    }
    // Model an ambiguous hand-edited directory. The second peer is untrusted.
    device.name = Some(" desk ".into());
    host.devices().lock().devices.push(device);
    assert!(matches!(
        host.open_app_stream(Target::Name("Desk"), "echo").await,
        Err(AppStreamError::AmbiguousName)
    ));
    assert!(host.list_connections(None).is_empty());
    let mut listener = server.daemon().listen_app_streams("echo")?;
    listener.access().allow(client.peer_id());
    connect(
        &client,
        &mut listener,
        Target::Peer(server.peer_id()),
        "echo",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn both_trust_and_endpoint_grant_are_required_on_a_live_connection() -> Result<()> {
    let (client, server) = pair().await?;
    let peer = server.peer_id();
    let caller = client.peer_id();
    let mut listener = server.daemon().listen_app_streams("echo")?;
    assert!(matches!(
        server.daemon().listen_app_streams("echo"),
        Err(AppStreamError::AlreadyListening)
    ));
    rejected(&client, peer, &mut listener).await?;
    let target = Target::Peer(peer);
    assert!(matches!(
        client.daemon().open_app_stream(target, "wrong").await,
        Err(AppStreamError::UnsupportedEndpoint)
    ));
    let grants = listener.access();
    grants.allow(caller);
    let (mut a, mut b) = connect(&client, &mut listener, target, "echo").await?;
    let mut other = server.daemon().listen_app_streams("other")?;
    other.access().allow(caller);
    let (mut c, mut d) = connect(&client, &mut other, target, "other").await?;

    grants.revoke(caller);
    assert_eq!(
        b.write_u8(1).await.unwrap_err().kind(),
        ErrorKind::ConnectionAborted
    );
    assert!(timeout(LIMIT, a.read_u8()).await?.is_err());
    assert_eq!(active(&server), 0);
    rejected(&client, peer, &mut listener).await?;
    c.write_u8(42).await?;
    assert_eq!(timeout(LIMIT, d.read_u8()).await??, 42);

    // Global revocation dominates an explicit endpoint grant even on a connection
    // previously admitted by the connection-level trust check.
    grants.allow(caller);
    server.daemon().untrust_device(caller)?;
    assert_eq!(
        d.read_u8().await.unwrap_err().kind(),
        ErrorKind::ConnectionAborted
    );
    assert!(!server.daemon().list_connections(Some(caller)).is_empty());
    rejected(&client, peer, &mut listener).await?;
    assert!(!server.daemon().list_connections(Some(caller)).is_empty());
    server.daemon().trust_device(caller)?;
    let (mut e, _f) = connect(&client, &mut listener, target, "echo").await?;
    client.daemon().untrust_device(peer)?;
    assert_eq!(
        e.write_u8(1).await.unwrap_err().kind(),
        ErrorKind::ConnectionAborted
    );
    assert!(matches!(
        client.daemon().open_app_stream(target, "echo").await,
        Err(AppStreamError::Denied)
    ));
    Ok(())
}

#[tokio::test]
async fn cancellation_disconnect_and_re_registration_release_resources() -> Result<()> {
    let (client, server) = pair().await?;
    let target = Target::Peer(server.peer_id());
    let mut listener = server.daemon().listen_app_streams("echo")?;
    let grants = listener.access();
    grants.allow(client.peer_id());

    // Cancel after negotiation but before accept. No application may receive it.
    {
        let open = client.daemon().open_app_stream(target, "echo");
        tokio::pin!(open);
        let negotiated = async {
            while active(&client) == 0 {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            _ = &mut open => panic!("opened without remote acceptance"),
            result = timeout(LIMIT, negotiated) => result?,
        }
        assert_eq!(active(&client), 1);
    }
    assert_eq!(active(&client), 0);
    assert!(
        timeout(Duration::from_millis(150), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(active(&server), 0);
    drop(listener);
    let mut listener = server.daemon().listen_app_streams("echo")?;
    rejected(&client, server.peer_id(), &mut listener).await?;
    listener.access().allow(client.peer_id());
    let (mut a, mut b) = connect(&client, &mut listener, target, "echo").await?;
    grants.revoke(client.peer_id());
    a.write_u8(7).await?;
    assert_eq!(timeout(LIMIT, b.read_u8()).await??, 7);
    drop(server);
    assert_eq!(
        b.read_u8().await.unwrap_err().kind(),
        ErrorKind::ConnectionAborted
    );
    assert!(matches!(
        timeout(LIMIT, listener.accept()).await?,
        Err(AppStreamError::Closed)
    ));
    assert!(timeout(LIMIT, a.read_u8()).await?.is_err());
    drop(a);
    assert_eq!(active(&client), 0);
    Ok(())
}

#[tokio::test]
async fn revocation_wakes_split_io_and_releases_capacity() -> Result<()> {
    let (client, server) = pair().await?;
    let target = Target::Peer(server.peer_id());
    let mut listener = server.daemon().listen_app_streams("echo")?;
    let grants = listener.access();
    grants.allow(client.peer_id());
    let mut held = Vec::new();
    for _ in 0..32 {
        held.push(connect(&client, &mut listener, target, "echo").await?);
    }
    assert!(matches!(
        client
            .daemon()
            .clone()
            .open_app_stream(target, "echo")
            .await,
        Err(AppStreamError::Busy)
    ));
    let (_unread, incoming) = held.pop().unwrap();
    let (mut reader, mut writer) = split(incoming);
    let read = tokio::spawn(async move { reader.read_u8().await });
    let write =
        tokio::spawn(async move { tokio::io::copy(&mut tokio::io::repeat(42), &mut writer).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!read.is_finished() && !write.is_finished());
    grants.revoke(client.peer_id());
    assert_eq!(active(&server), 0);
    let (read, write) = timeout(LIMIT, async { tokio::try_join!(read, write) }).await??;
    assert_eq!(read.unwrap_err().kind(), ErrorKind::ConnectionAborted);
    assert_eq!(write.unwrap_err().kind(), ErrorKind::ConnectionAborted);
    drop(held);
    grants.allow(client.peer_id());
    connect(&client, &mut listener, target, "echo").await?;
    Ok(())
}

#[tokio::test]
async fn unpolled_listener_cannot_report_a_successful_open() -> Result<()> {
    let (client, server) = pair().await?;
    let listener = server.daemon().listen_app_streams("echo")?;
    listener.access().allow(client.peer_id());
    let result = timeout(
        LIMIT,
        client
            .daemon()
            .open_app_stream(Target::Name("Desk"), "echo"),
    )
    .await?;
    assert!(matches!(result, Err(AppStreamError::Timeout)));
    assert_eq!(active(&client), 0);
    Ok(())
}

#[tokio::test]
async fn reentrant_revoke_cannot_observe_a_partially_closed_endpoint() -> Result<()> {
    use fungi_daemon::app_stream::EndpointAccess;
    use futures::FutureExt;
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Wake, Waker},
    };

    struct Check {
        grants: EndpointAccess,
        peer: PeerId,
        other: Mutex<AppStream>,
        notified: AtomicBool,
    }
    impl Wake for Check {
        fn wake(self: Arc<Self>) {
            self.grants.revoke(self.peer);
            let mut other = self.other.lock().unwrap();
            let result = other.read_u8().now_or_never();
            assert!(matches!(result, Some(Err(e)) if e.kind() == ErrorKind::ConnectionAborted));
            self.notified.store(true, Ordering::SeqCst);
        }
    }

    let (client, server) = pair().await?;
    let mut listener = server.daemon().listen_app_streams("echo")?;
    let grants = listener.access();
    let peer = client.peer_id();
    grants.allow(peer);
    let target = Target::Peer(server.peer_id());
    let (_a, mut first) = connect(&client, &mut listener, target, "echo").await?;
    let (_b, second) = connect(&client, &mut listener, target, "echo").await?;
    let check = Arc::new(Check {
        grants: grants.clone(),
        peer,
        other: Mutex::new(second),
        notified: AtomicBool::new(false),
    });
    let waker = Waker::from(check.clone());
    let mut read = std::pin::pin!(first.read_u8());
    assert!(
        read.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    grants.revoke(peer);
    assert!(check.notified.load(Ordering::SeqCst));
    Ok(())
}
