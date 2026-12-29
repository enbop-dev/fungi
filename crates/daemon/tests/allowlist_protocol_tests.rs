use std::time::Duration;

use anyhow::Result;
use fungi_daemon::test_support::{TestDaemon, TestDaemonBuilder};
use libp2p::{identity::Keypair, swarm::dial_opts::DialOpts};

async fn spawn_reverse_connected_pair() -> Result<(TestDaemon, TestDaemon)> {
    let victim_kp = Keypair::generate_ed25519();
    let victim_peer_id = victim_kp.public().to_peer_id();
    let attacker_kp = Keypair::generate_ed25519();

    let victim = TestDaemonBuilder::new()
        .with_keypair(victim_kp)
        .build()
        .await?;
    let attacker = TestDaemonBuilder::new()
        .with_keypair(attacker_kp)
        .with_trusted_device(victim_peer_id)
        .build()
        .await?;

    let attacker_peer_id = attacker.peer_id();
    let attacker_addr = attacker.tcp_multiaddr();
    victim
        .swarm_control()
        .invoke_swarm(move |swarm| {
            swarm.dial(
                DialOpts::peer_id(attacker_peer_id)
                    .addresses(vec![attacker_addr])
                    .build(),
            )
        })
        .await??;
    victim
        .wait_connected(attacker.peer_id(), Duration::from_secs(5))
        .await?;
    attacker
        .wait_connected(victim.peer_id(), Duration::from_secs(5))
        .await?;

    Ok((victim, attacker))
}

fn assert_only_inbound_connection(local: &TestDaemon, remote: &TestDaemon) {
    let connections = local
        .daemon()
        .get_peer_connections(remote.peer_id())
        .expect("expected at least one connection");

    assert!(
        !connections.is_empty(),
        "expected at least one connection to {}",
        remote.peer_id()
    );
    assert!(
        connections.iter().all(|connection| {
            matches!(
                connection.direction,
                fungi_swarm::ConnectionDirection::Inbound
            )
        }),
        "expected only inbound connections from {} to {}",
        remote.peer_id(),
        local.peer_id()
    );
}

#[tokio::test]
async fn untrusted_device_cannot_use_service_control_over_existing_inbound_connection() -> Result<()>
{
    let (victim, attacker) = spawn_reverse_connected_pair().await?;
    assert_only_inbound_connection(&attacker, &victim);

    let result = attacker
        .daemon()
        .services()
        .service_control()
        .list_peer_services(victim.peer_id())
        .await;

    assert!(
        result.is_err(),
        "untrusted device should not be able to use service control over an existing inbound connection"
    );
    Ok(())
}

#[tokio::test]
async fn untrusted_device_cannot_use_node_capabilities_over_existing_inbound_connection()
-> Result<()> {
    let (victim, attacker) = spawn_reverse_connected_pair().await?;
    assert_only_inbound_connection(&attacker, &victim);

    let result = attacker
        .daemon()
        .devices()
        .node_capabilities()
        .discover_peer_capabilities(victim.peer_id())
        .await;

    assert!(
        result.is_err(),
        "untrusted device should not be able to discover node capabilities over an existing inbound connection"
    );
    Ok(())
}

#[tokio::test]
async fn trusted_peer_cannot_grant_tasks_in_a_service_manifest() -> Result<()> {
    let (client, server) = fungi_daemon::test_support::spawn_connected_pair().await?;
    let peer = server.peer_id();
    let address = server.tcp_multiaddr();
    client
        .swarm_control()
        .invoke_swarm(move |swarm| {
            swarm.dial(DialOpts::peer_id(peer).addresses(vec![address]).build())
        })
        .await??;
    client.wait_connected(peer, Duration::from_secs(5)).await?;
    // Submit directly over service-control, without the CLI's YAML parser.
    let yaml = r#"fungi: service/v1
id: ungranted
run:
  provider: wasmtime
  permissions: { tasks: true, grant: true }
  source: { file: demo.wasm }
publish:
  main: { tcp: { port: 18080 } }
"#;
    let error = client
        .daemon()
        .remote_pull_service(peer, yaml.into())
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("grant"), "{error:#}");
    Ok(())
}

#[test]
fn remote_start_cannot_carry_a_launch_grant() -> Result<()> {
    use fungi_daemon::ServiceControlRequest;
    let request: ServiceControlRequest = serde_json::from_str(
        r#"{"action":"start_service","service":"echo","tasks":true,"start_with_tasks":"fake"}"#,
    )?;
    // Existing peers tolerate unknown fields, but the runtime gets only a name.
    assert!(matches!(request, ServiceControlRequest::StartService {
        request_id: None, service
    } if service == "echo"));
    Ok(())
}
