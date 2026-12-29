//! Host-managed application streams over the daemon's existing libp2p connections.
//!
//! Register an endpoint with [FungiControl::listen_app_streams], grant a specific
//! peer via [EndpointAccess::allow], then drive [AppListener::accept] while the
//! other host calls [FungiControl::open_app_stream]. Only [AppStream] should cross
//! the host/application boundary. It exposes Tokio byte I/O and the remote identity.
//!
//! # Trust and lifetime
//!
//! Both hosts must already trust the peer. Trust can also grant broader daemon
//! capabilities such as service management. Never grant it implicitly for a stream.
//! The client resolves a unique saved name (trimmed, case-insensitive) or supplies
//! a peer ID directly. The server grants that authenticated device access to one
//! listener. This identifies a device, not a process on it. Each host is responsible
//! for deciding which local application gets a handle. [EndpointAccess::revoke]
//! aborts matching inbound streams. Removing device trust through the daemon
//! aborts application streams in both directions and leaves the connection alone.
//! Endpoint grants remain configured until revoked or the listener is dropped.
//! Revocation cannot recall already delivered or buffered bytes.
//!
//! # Wire format and limits
//!
//! The protocol is `/fungi/app-stream/0.1.0/<endpoint>`. Endpoint names contain
//! 1–64 lowercase ASCII letters, digits, hyphens or underscores. Protocol names
//! can be advertised to other peers. Keep secrets out of names. The client sends
//! byte 1, the server replies with 2 after admission, and the client confirms
//! with 3. Then both sides use the unframed libp2p stream with native backpressure.
//! A missing acknowledgment can mean denial, queue pressure or a disconnect.
//!
//! Opening has a ten-second total deadline. Each daemon has 32 slots shared by
//! outbound opens, inbound handshakes and live handles. Each protocol also has a
//! bounded pre-admission queue in `fungi-stream`. Poll accept continuously to
//! drive up to eight concurrent handshakes per listener (three seconds each).
//! Pausing accept retains pending work until the next poll or listener drop.
//! Submitted swarm dials or negotiations may complete after a cancelled open.
//! There is no application idle timeout or automatic replay.
//! Drive reads and writes concurrently for large exchanges. Shutdown sends a
//! write-side EOF and still allows replies. Drop both halves to cancel. A remote
//! disconnect can surface as EOF or an I/O error, so verify application lengths.
//! Local revocation wakes pending I/O with [std::io::ErrorKind::ConnectionAborted].

mod session;

use std::time::Duration;

use fungi_config::devices::DevicesConfig;
use fungi_stream::{IncomingStream, OpenStreamError, ProtocolAllowList, SharedPeerAllowList};
use fungi_swarm::SwarmControl;
use fungi_util::protocols::FUNGI_APP_STREAM_PREFIX;
use futures::{StreamExt, future, stream::BoxStream};
use libp2p::{PeerId, StreamProtocol};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

use crate::{FungiControl, InboundAccessPolicy};
pub use session::AppStream;
pub(crate) use session::Sessions;

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const PENDING_HANDSHAKES: usize = 8;

/// Device-directory names and explicit identities are deliberately distinct.
/// A name is resolved once, before dialing. Discovery metadata is never used.
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    Name(&'a str),
    Peer(PeerId),
}

#[derive(Debug, Error)]
pub enum AppStreamError {
    #[error("invalid application endpoint")]
    InvalidEndpoint,
    #[error("unknown or invalid device name")]
    UnknownName,
    #[error("ambiguous device name")]
    AmbiguousName,
    #[error("peer is not authorized")]
    Denied,
    #[error("endpoint is already listening")]
    AlreadyListening,
    #[error("peer does not support this endpoint")]
    UnsupportedEndpoint,
    #[error("remote admission was not confirmed")]
    NotAccepted,
    #[error("application stream limit reached")]
    Busy,
    #[error("application stream open timed out")]
    Timeout,
    #[error("application stream listener or daemon closed")]
    Closed,
    #[error("failed to open libp2p stream: {0}")]
    Transport(#[source] anyhow::Error),
}

fn protocol(endpoint: &str) -> Result<StreamProtocol, AppStreamError> {
    if !(1..=64).contains(&endpoint.len())
        || !endpoint
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(AppStreamError::InvalidEndpoint);
    }
    StreamProtocol::try_from_owned(format!("{FUNGI_APP_STREAM_PREFIX}0.1.0/{endpoint}"))
        .map_err(|_| AppStreamError::InvalidEndpoint)
}

impl FungiControl {
    fn app_stream_peer(&self, target: Target<'_>) -> Result<PeerId, AppStreamError> {
        let peer = match target {
            Target::Peer(peer) => peer,
            Target::Name(name) => {
                let name =
                    DevicesConfig::validate_name(name).map_err(|_| AppStreamError::UnknownName)?;
                let name = DevicesConfig::normalize_name(&name);
                let devices = self.devices().lock();
                let mut matches = devices.get_all_devices().iter().filter(|device| {
                    device
                        .name
                        .as_deref()
                        .is_some_and(|n| DevicesConfig::normalize_name(n) == name)
                });
                let first = matches.next().ok_or(AppStreamError::UnknownName)?;
                if matches.next().is_some() {
                    return Err(AppStreamError::AmbiguousName);
                }
                first.peer_id
            }
        };
        if peer == self.devices().local().id() || !self.inbound_access().is_authorized(peer) {
            return Err(AppStreamError::Denied);
        }
        Ok(peer)
    }

    /// Dial a mutually trusted device. The host chooses both target and endpoint.
    /// Dropping the future cancels this request without closing the shared connection.
    pub async fn open_app_stream(
        &self,
        target: Target<'_>,
        endpoint: &str,
    ) -> Result<AppStream, AppStreamError> {
        let protocol = protocol(endpoint)?;
        let peer = self.app_stream_peer(target)?;
        let policy = self.inbound_access();
        let slot = policy.app_sessions().reserve()?;
        let swarm = self.connectivity().swarm_control();
        let open = async {
            let (stream, observation, _) =
                swarm.open_stream(peer, protocol).await.map_err(|err| {
                    match err.downcast_ref::<OpenStreamError>() {
                        Some(OpenStreamError::UnsupportedProtocol(_)) => {
                            AppStreamError::UnsupportedEndpoint
                        }
                        _ => AppStreamError::Transport(err),
                    }
                })?;
            let mut stream = AppStream::new(policy, peer, None, stream, observation, slot)?;
            // Negotiation alone doesn't prove that the remote ACL or queue admitted us.
            send(&mut stream, OPEN).await?;
            expect(&mut stream, READY).await?;
            send(&mut stream, CONFIRM).await?;
            Ok(stream)
        };
        timeout(OPEN_TIMEOUT, open)
            .await
            .map_err(|_| AppStreamError::Timeout)?
    }

    /// Register one deny-by-default endpoint. Registration is local and ephemeral.
    pub fn listen_app_streams(&self, endpoint: &str) -> Result<AppListener, AppStreamError> {
        let protocol = protocol(endpoint)?;
        let swarm = self.connectivity().swarm_control().clone();
        if swarm.is_closed() {
            return Err(AppStreamError::Closed);
        }
        let access = EndpointAccess {
            policy: self.inbound_access().clone(),
            allowed: SharedPeerAllowList::default(),
        };
        let incoming = swarm
            .accept_incoming_streams_with_allow_list(
                protocol,
                ProtocolAllowList::peer_set(access.allowed.clone()),
            )
            .map_err(|_| AppStreamError::AlreadyListening)?;

        // Drive a bounded set of handshakes from accept itself. A slow peer
        // cannot block the next one, and dropping the listener drops all work.
        let grants = access.clone();
        let handshakes = incoming
            .map(move |incoming| {
                let grants = grants.clone();
                let swarm = swarm.clone();
                async move {
                    timeout(HANDSHAKE_TIMEOUT, grants.admit(&swarm, incoming))
                        .await
                        .ok()?
                        .ok()
                }
            })
            .buffer_unordered(PENDING_HANDSHAKES)
            .filter_map(future::ready)
            .boxed();
        Ok(AppListener {
            access,
            handshakes,
            swarm: self.connectivity().swarm_control().clone(),
        })
    }
}

/// Host-only permissions for a single listener registration. A grant never
/// changes device trust and never applies to another registration of the name.
#[derive(Clone)]
pub struct EndpointAccess {
    policy: InboundAccessPolicy,
    allowed: SharedPeerAllowList,
}

impl EndpointAccess {
    pub fn allow(&self, peer: PeerId) {
        self.allowed.write().insert(peer);
    }

    /// Stop new admissions and abort existing inbound streams from this peer.
    pub fn revoke(&self, peer: PeerId) {
        self.allowed.write().remove(&peer);
        self.policy.app_sessions().revoke(peer, Some(&self.allowed));
    }

    async fn admit(
        &self,
        swarm: &SwarmControl,
        incoming: IncomingStream,
    ) -> Result<AppStream, AppStreamError> {
        let slot = self.policy.app_sessions().reserve()?;
        let observation = swarm.state().track_stream_opened(
            incoming.peer_id,
            incoming.connection_id,
            incoming.protocol,
        );
        let mut stream = AppStream::new(
            &self.policy,
            incoming.peer_id,
            Some(self.allowed.clone()),
            incoming.stream,
            observation,
            slot,
        )?;
        expect(&mut stream, OPEN).await?;
        send(&mut stream, READY).await?;
        // Do not dispatch a queued request abandoned before the host was ready.
        expect(&mut stream, CONFIRM).await?;
        Ok(stream)
    }
}

/// Dropping a listener unregisters it. Already accepted streams remain owned
/// by their consumers and can still be revoked through [EndpointAccess].
pub struct AppListener {
    access: EndpointAccess,
    handshakes: BoxStream<'static, AppStream>,
    swarm: SwarmControl,
}

impl AppListener {
    pub fn access(&self) -> EndpointAccess {
        self.access.clone()
    }

    /// Wait for one admitted stream. Rejected or abandoned attempts are skipped.
    pub async fn accept(&mut self) -> Result<AppStream, AppStreamError> {
        tokio::select! {
            biased;
            _ = self.swarm.closed() => Err(AppStreamError::Closed),
            stream = self.handshakes.next() => stream.ok_or(AppStreamError::Closed),
        }
    }
}

// One byte per step, consumed before either application sees the stream.
// All subsequent bytes belong to the applications, with no further framing.
const OPEN: u8 = 1;
const READY: u8 = 2;
const CONFIRM: u8 = 3;

async fn send(stream: &mut AppStream, value: u8) -> Result<(), AppStreamError> {
    stream
        .write_u8(value)
        .await
        .map_err(|_| AppStreamError::NotAccepted)?;
    stream
        .flush()
        .await
        .map_err(|_| AppStreamError::NotAccepted)
}

async fn expect(stream: &mut AppStream, value: u8) -> Result<(), AppStreamError> {
    match stream.read_u8().await {
        Ok(byte) if byte == value => Ok(()),
        _ => Err(AppStreamError::NotAccepted),
    }
}
