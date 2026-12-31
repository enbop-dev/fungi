// CI-only example. Run against a Fungi executable in a fresh test home.
use anyhow::{Context, Result, bail, ensure};
use fungi_config::{FungiConfig, trusted_devices::TrustedDevicesConfig};
use libp2p::{
    Multiaddr, PeerId, SwarmBuilder, futures::StreamExt, multiaddr::Protocol, noise, ping, relay,
    swarm::{NetworkBehaviour, SwarmEvent},
    yamux,
};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

#[derive(NetworkBehaviour)]
struct Client {
    relay: relay::client::Behaviour,
    ping: ping::Behaviour,
}

async fn check(exe: &Path, root: &Path, path: &str, host: &str) -> Result<()> {
    let home = tempfile::tempdir_in(root)?;
    let cli = || {
        let mut cmd = Command::new(exe);
        cmd.kill_on_drop(true)
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .args(["--default-device-name", "test-device", "--fungi-dir"])
            .arg(home.path());
        cmd
    };
    let mut server = SwarmBuilder::with_new_identity()
        .with_tokio()
        .with_tcp(
            Default::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_quic()
        .with_behaviour(|k| relay::Behaviour::new(k.public().to_peer_id(), Default::default()))?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(45)))
        .build();
    let interface = if host.starts_with("dns6/") {
        "ip6/::1"
    } else {
        "ip4/127.0.0.1"
    };
    server.listen_on(format!("/{interface}/{path}").parse()?)?;
    let addr = loop {
        if let SwarmEvent::NewListenAddr { address, .. } = server.select_next_some().await {
            break address;
        }
    };
    server.add_external_address(addr.clone());
    // Only the independent inbound dialer needs an IP alternative in DNS cases.
    let ip = addr.clone().with(Protocol::P2p(*server.local_peer_id()));
    let configured: Multiaddr = if host == "ip" {
        ip.clone()
    } else {
        let suffix = addr.to_string();
        let path = suffix
            .strip_prefix(&format!("/{interface}/"))
            .context("listener")?;
        format!("/{host}/{path}/p2p/{}", server.local_peer_id()).parse()?
    };
    let (send, mut recv) = tokio::sync::mpsc::channel(4);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        while let Some(event) = server.next().await {
            if let SwarmEvent::Behaviour(relay::Event::ReservationReqAccepted {
                src_peer_id, ..
            }) = event
            {
                let _ = send.try_send(src_peer_id);
            }
        }
    });
    ensure!(
        cli().arg("init").output().await?.status.success(),
        "init failed"
    );
    let mut cfg = FungiConfig::apply_from_dir(home.path())?;
    cfg.network.use_community_relays = false;
    cfg.network.relay_enabled = true;
    cfg.network.custom_relay_addresses = vec![configured.clone()];
    cfg.rpc.listen_address = "127.0.0.1:0".into();
    cfg.runtime.disable_wasmtime = true;
    cfg.save_to_file()?;
    let saved = FungiConfig::apply_from_dir(home.path())?;
    ensure!(
        !saved.network.use_community_relays
            && saved.network.relay_enabled
            && saved.network.custom_relay_addresses == [configured.clone()],
        "unexpected relay alternatives"
    );
    // The daemon rejects untrusted inbound peers even after a Noise handshake.
    // Grant only this circuit dialer's ephemeral identity in this fresh home.
    let dialer_key = libp2p::identity::Keypair::generate_ed25519();
    let dialer_id = dialer_key.public().to_peer_id();
    let trust = TrustedDevicesConfig::apply_from_dir(home.path())?;
    ensure!(trust.trusted_devices.is_empty(), "unexpected initial trust");
    trust.add_trusted_device(&dialer_id)?;
    ensure!(
        TrustedDevicesConfig::apply_from_dir(home.path())?.trusted_devices == [dialer_id],
        "fixture trust mismatch"
    );
    let mut daemon = cli()
        .args(["daemon", "--exit-on-stdin-close"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;
    let peer: PeerId = loop {
        ensure!(daemon.try_wait()?.is_none(), "daemon exited before RPC");
        let id = cli().args(["info", "id"]).output().await?;
        if id.status.success() {
            break String::from_utf8(id.stdout)?.trim().parse()?;
        }
        sleep(Duration::from_millis(120)).await;
    };
    let version = cli().args(["info", "version"]).output().await?;
    ensure!(
        version.status.success() && !String::from_utf8(version.stdout)?.trim().is_empty(),
        "daemon version RPC failed"
    );
    println!("PASS {path} {host} peer-id and version gRPC");
    ensure!(
        recv.recv().await == Some(peer),
        "no reservation by expected daemon"
    );
    println!("PASS {path} {host} relay accepted reservation for daemon");
    loop {
        let result = cli()
            .args(["connection", "relay-status", "--verbose"])
            .output()
            .await?;
        let text = String::from_utf8(result.stdout)?;
        if result.status.success()
            && text.matches("peer_id=").count() == 1
            && text.lines().any(|line| {
                line.contains(&configured.to_string())
                    && line.split_whitespace().nth(1) == Some("yes")
            })
            && ["accepted_at=", "established_at=", "direct_conn="]
                .iter()
                .all(|prefix| {
                    text.split_whitespace().any(|part| {
                        part.strip_prefix(prefix)
                            .and_then(|s| s.parse::<u64>().ok())
                            .is_some_and(|v| v > 0)
                    })
                })
        {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    println!("PASS {path} {host} matching relay-status and live listener");
    let mut dialer = SwarmBuilder::with_existing_identity(dialer_key)
        .with_tokio()
        .with_tcp(
            Default::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_quic()
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(|_, relay| Client {
            relay,
            ping: ping::Behaviour::new(ping::Config::new().with_interval(Duration::from_secs(1))),
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(45)))
        .build();
    let circuit: Multiaddr = ip.with(Protocol::P2pCircuit).with(Protocol::P2p(peer));
    dialer.dial(circuit)?;
    let mut authenticated = None;
    loop {
        match dialer.select_next_some().await {
            SwarmEvent::ConnectionEstablished {
                peer_id, endpoint, connection_id, ..
            } if peer_id == peer && endpoint.is_relayed() => {
                println!("PASS {path} {host} authenticated relayed connection");
                authenticated = Some(connection_id);
            }
            SwarmEvent::Behaviour(ClientEvent::Ping(event))
                if event.peer == peer && authenticated == Some(event.connection) =>
            {
                ensure!(event.result.is_ok(), "relayed ping failed");
                break;
            }
            SwarmEvent::ConnectionClosed { connection_id, .. }
                if authenticated == Some(connection_id) =>
            {
                bail!("authenticated circuit closed before ping");
            }
            SwarmEvent::OutgoingConnectionError { error, .. } => bail!("circuit failed: {error}"),
            _ => {}
        }
    }
    println!("PASS {path} {host} ping on authenticated circuit");
    drop(daemon.stdin.take());
    ensure!(daemon.wait().await?.success(), "shutdown failed");
    println!("PASS {path} {host} reservation, authenticated circuit and ping");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    use std::net::ToSocketAddrs;
    let mut args = std::env::args_os().skip(1);
    let exe = args.next().context("expected Fungi executable")?;
    let root = args.next().context("expected private scratch directory")?;
    let context = args.next().context("expected mode")?;
    let context = context.to_str().context("mode")?;
    ensure!(matches!(context, "native" | "app"));
    let run = |path: &'static str, host: &'static str| {
        timeout(
            Duration::from_secs(40),
            check(Path::new(&exe), Path::new(&root), path, host),
        )
    };
    run("tcp/0", "ip").await.context("IP TCP timeout")??;
    run("udp/0/quic-v1", "ip").await.context("IP QUIC timeout")??;
    println!("FUNGI_NATIVE_IP_GRPC_OK");
    for (path, label, kind) in [
        ("tcp/0", "tcp", "dns4"),
        ("udp/0/quic-v1", "quic", "dns4"),
        ("tcp/0", "generic", "dns"),
    ] {
        let host = format!("{kind}/{label}.{context}.test");
        timeout(
            Duration::from_secs(40),
            check(Path::new(&exe), Path::new(&root), path, &host),
        )
        .await
        .with_context(|| format!("timeout: {host}"))??;
    }
    if ("localhost", 0)
        .to_socket_addrs()?
        .any(|a| a.ip().is_ipv6() && a.ip().is_loopback())
    {
        run("tcp/0", "dns6/localhost").await.context("DNS6 timeout")??;
    } else {
        println!("SKIP DNS6 loopback: system resolver has no IPv6 localhost answer");
    }
    println!("FUNGI_DNS_SMOKE_OK");
    Ok(())
}
