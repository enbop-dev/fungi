use fungi_swarm::SwarmControl;
use libp2p::{PeerId, StreamProtocol};
use std::net::SocketAddr;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

#[derive(Error, Debug)]
pub enum PortForwardError {
    #[error("Failed to bind to local address {addr}: {source}")]
    BindLocal {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to accept TCP connection: {0}")]
    AcceptTcp(#[from] std::io::Error),
    #[error("Failed to connect to peer {peer}: {source}")]
    ConnectPeer {
        peer: PeerId,
        #[source]
        source: anyhow::Error,
    },
}

type Result<T> = std::result::Result<T, PortForwardError>;

pub async fn forward_port_to_peer(
    swarm_control: SwarmControl,
    local_addr: SocketAddr,
    target_peer: PeerId,
    target_protocol: StreamProtocol,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(local_addr)
        .await
        .map_err(|source| PortForwardError::BindLocal {
            addr: local_addr,
            source,
        })?;

    let actual_addr = listener
        .local_addr()
        .map_err(|source| PortForwardError::BindLocal {
            addr: local_addr,
            source,
        })?;

    log::info!("Listening on {actual_addr} for service access forwarding");

    // Removing a rule can abort this loop. Dropping the set aborts its connections too.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => {
                let (tcp_stream, client_addr) = match accepted {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        log::error!("Failed to accept connection: {e}");
                        continue;
                    }
                };
                log::debug!("Accepted connection from {client_addr}");
                let connection = handle_tcp_connection(
                    swarm_control.clone(),
                    tcp_stream,
                    target_peer,
                    target_protocol.clone(),
                );
                let token = cancellation_token.clone();
                connections.spawn(async move {
                    if let Some(Err(e)) = token.run_until_cancelled(connection).await {
                        log::error!("Failed to handle connection from {client_addr}: {e}");
                    }
                });
            }
        }
    }
    connections.shutdown().await;
    log::debug!("Port forwarder stopped gracefully");
    Ok(())
}

async fn handle_tcp_connection(
    swarm_control: SwarmControl,
    mut tcp_stream: tokio::net::TcpStream,
    target_peer: PeerId,
    target_protocol: StreamProtocol,
) -> Result<()> {
    let (p2p_stream, _stream_observation_handle, _connection_id) = swarm_control
        .open_stream(target_peer, target_protocol)
        .await
        .map_err(|source| PortForwardError::ConnectPeer {
            peer: target_peer,
            source,
        })?;

    let tcp_peer_addr = tcp_stream
        .peer_addr()
        .map_err(PortForwardError::AcceptTcp)?;
    log::debug!("Established service access stream from {tcp_peer_addr} to peer {target_peer}");

    // Bidirectional copy
    tokio::io::copy_bidirectional(&mut p2p_stream.compat(), &mut tcp_stream)
        .await
        .map_err(PortForwardError::AcceptTcp)?;

    log::debug!("Tunnel from {tcp_peer_addr} to peer {target_peer} closed");
    Ok(())
}
