use fungi_stream::IncomingStreams;
use futures::StreamExt;
use libp2p::Stream;
use std::net::SocketAddr;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

#[derive(Error, Debug)]
pub enum TcpTunnelingError {
    #[error("Failed to connect to target address {addr}: {source}")]
    TcpConnect {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, TcpTunnelingError>;

pub async fn listen_p2p_to_port(
    mut incomings: IncomingStreams,
    target_addr: SocketAddr,
    cancellation_token: CancellationToken,
) -> Result<()> {
    // Removing a rule can abort this loop. Dropping the set aborts its connections too.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            incoming = incomings.next() => {
                let Some(incoming) = incoming else { break };
                log::debug!("Received stream from {:?}", incoming.peer_id);
                let connection = handle_incoming_stream(incoming.stream, target_addr);
                connections.spawn(cancellation_token.clone().run_until_cancelled_owned(connection));
            }
        }
    }
    connections.shutdown().await;
    log::debug!("P2P to port listener stopped gracefully");
    Ok(())
}

async fn handle_incoming_stream(p2p_stream: Stream, target_addr: SocketAddr) {
    match handle_incoming_stream_inner(p2p_stream, target_addr).await {
        Ok(()) => log::debug!("Connection to {target_addr} closed successfully"),
        Err(e) => log::error!("Connection to {target_addr} failed: {e}"),
    }
}

async fn handle_incoming_stream_inner(p2p_stream: Stream, target_addr: SocketAddr) -> Result<()> {
    let mut target_stream =
        tokio::net::TcpStream::connect(target_addr)
            .await
            .map_err(|source| TcpTunnelingError::TcpConnect {
                addr: target_addr,
                source,
            })?;

    log::debug!("Established connection to {target_addr}");

    tokio::io::copy_bidirectional(&mut p2p_stream.compat(), &mut target_stream)
        .await
        .map_err(TcpTunnelingError::Io)?;

    log::debug!("Connection to {target_addr} closed");
    Ok(())
}
