use std::{
    io,
    pin::Pin,
    sync::{Arc, Weak},
    task::{Context, Poll, Waker},
};

use fungi_stream::SharedPeerAllowList;
use fungi_swarm::StreamObservationHandle;
use libp2p::{PeerId, Stream};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};

use super::AppStreamError;
use crate::InboundAccessPolicy;

const SESSION_LIMIT: usize = 32;

/// Shared by every control clone. Weak references let the application release
/// its slot by dropping the stream, without a background task or a cleanup RPC.
pub(crate) struct Sessions {
    slots: Arc<Semaphore>,
    active: Mutex<Vec<Weak<Session>>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(SESSION_LIMIT)),
            active: Mutex::default(),
        }
    }
}

impl Sessions {
    pub(super) fn reserve(&self) -> Result<OwnedSemaphorePermit, AppStreamError> {
        self.slots.clone().try_acquire_owned().map_err(|_| {
            if self.slots.is_closed() {
                AppStreamError::Closed
            } else {
                AppStreamError::Busy
            }
        })
    }

    pub(crate) fn shutdown(&self) {
        self.slots.close();
        self.abort_where(|_| true);
    }

    pub(crate) fn revoke(&self, peer: PeerId, endpoint: Option<&SharedPeerAllowList>) {
        self.abort_where(|session| {
            session.peer == peer
                && endpoint.is_none_or(|acl| {
                    session
                        .inbound
                        .as_ref()
                        .is_some_and(|list| Arc::ptr_eq(list, acl))
                })
        });
    }

    fn abort_where(&self, matches: impl Fn(&Session) -> bool) {
        let mut closing = Vec::new();
        self.active.lock().retain(|entry| {
            let Some(session) = entry.upgrade() else {
                return false;
            };
            if matches(&session) {
                // Invalidate every matching handle before another revoke
                // can observe an empty registry, even if a waker re-enters.
                if let Some(io) = session.io.lock().take() {
                    closing.push(io);
                }
                return false;
            }
            true
        });
        // Drop transports, observations and permits before notifying either half.
        let mut waiters = Vec::new();
        for io in closing {
            waiters.extend([io.reader, io.writer].into_iter().flatten());
        }
        for waker in waiters {
            waker.wake();
        }
    }
}

struct Session {
    peer: PeerId,
    inbound: Option<SharedPeerAllowList>,
    io: Mutex<Option<Io>>,
}

struct Io {
    stream: Compat<Stream>,
    _observation: StreamObservationHandle,
    _slot: OwnedSemaphorePermit,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

/// One authorized, ordered, full-duplex byte stream. Pass only this handle to
/// application code. Dropping it releases the substream and its observation.
pub struct AppStream(Arc<Session>);

impl AppStream {
    pub fn peer_id(&self) -> PeerId {
        self.0.peer
    }

    pub(super) fn new(
        policy: &InboundAccessPolicy,
        peer: PeerId,
        inbound: Option<SharedPeerAllowList>,
        stream: Stream,
        observation: StreamObservationHandle,
        slot: OwnedSemaphorePermit,
    ) -> Result<Self, AppStreamError> {
        let sessions = policy.app_sessions();
        // Serialize the post-dial / post-queue policy check with revocation.
        // A concurrent revoke either denies admission or finds the new stream.
        let mut active = sessions.active.lock();
        if sessions.slots.is_closed() {
            return Err(AppStreamError::Closed);
        }
        if !policy.is_authorized(peer)
            || inbound
                .as_ref()
                .is_some_and(|list| !list.read().contains(&peer))
        {
            return Err(AppStreamError::Denied);
        }
        let session = Arc::new(Session {
            peer,
            inbound,
            io: Mutex::new(Some(Io {
                stream: stream.compat(),
                _observation: observation,
                _slot: slot,
                reader: None,
                writer: None,
            })),
        });
        active.retain(|entry| entry.strong_count() > 0);
        active.push(Arc::downgrade(&session));
        Ok(Self(session))
    }

    fn poll_io<T>(
        &self,
        cx: &mut Context<'_>,
        read: bool,
        poll: impl FnOnce(Pin<&mut Compat<Stream>>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let mut guard = self.0.io.lock();
        let Some(io) = guard.as_mut() else {
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        };
        let result = poll(Pin::new(&mut io.stream), cx);
        // Split readers and writers can be waiting in different tasks.
        let waiter = if read { &mut io.reader } else { &mut io.writer };
        *waiter = result.is_pending().then(|| cx.waker().clone());
        result
    }
}

impl AsyncRead for AppStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_io(cx, true, |stream, cx| stream.poll_read(cx, buf))
    }
}

impl AsyncWrite for AppStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_io(cx, false, |stream, cx| stream.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_io(cx, false, |stream, cx| stream.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_io(cx, false, |stream, cx| stream.poll_shutdown(cx))
    }
}
