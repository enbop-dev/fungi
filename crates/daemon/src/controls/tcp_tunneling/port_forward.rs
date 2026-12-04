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
    listener: tokio::net::TcpListener,
    target_peer: PeerId,
    target_protocol: StreamProtocol,
    cancellation_token: CancellationToken,
) -> Result<()> {
    log::info!(
        "Listening on {} for service access forwarding",
        listener.local_addr()?
    );

    let mut active_tasks = JoinSet::new();

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((tcp_stream, client_addr)) => {
                        log::debug!("Accepted connection from {client_addr}");

                        let swarm_control = swarm_control.clone();
                        let target_protocol = target_protocol.clone();

                        active_tasks.spawn(async move {
                            if let Err(e) = handle_tcp_connection(
                                swarm_control,
                                tcp_stream,
                                target_peer,
                                target_protocol,
                            ).await {
                                log::error!("Failed to handle connection from {client_addr}: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        log::error!("Failed to accept connection: {e}");
                        continue;
                    }
                }
            }
            _ = active_tasks.join_next(), if !active_tasks.is_empty() => {}
            _ = cancellation_token.cancelled() => {
                log::info!("Received cancellation signal, shutting down port forwarder");
                break;
            }
        }
    }

    active_tasks.shutdown().await;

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
