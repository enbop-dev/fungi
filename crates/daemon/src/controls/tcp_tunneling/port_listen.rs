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
    let mut active_tasks = JoinSet::new();

    loop {
        tokio::select! {
            stream_result = incomings.next() => {
                match stream_result {
                    Some(incoming_stream) => {
                        let peer_id = incoming_stream.peer_id;
                        let stream = incoming_stream.stream;
                        log::debug!("Received stream from {peer_id:?}");

                        active_tasks.spawn(handle_incoming_stream(stream, target_addr));
                    }
                    None => {
                        log::debug!("Stream listener closed");
                        break;
                    }
                }
            }
            _ = active_tasks.join_next(), if !active_tasks.is_empty() => {}
            _ = cancellation_token.cancelled() => {
                log::info!("Received cancellation signal, shutting down P2P to port listener");
                break;
            }
        }
    }

    active_tasks.shutdown().await;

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
