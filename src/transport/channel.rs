//! The socket as the two halves of a session see it: datagrams go through
//! [`Channel::send_to`] and come through [`Channel::open`], which take care of
//! encryption and of late handshake packets.

use std::borrow::Cow;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::ReadBuf;
use tokio::net::UdpSocket;

use super::contact::Contact;
use super::demux::is_feedback;
use super::handshake::Greeting;
#[cfg(feature = "secure")]
use super::secure::SessionKeys;

#[derive(Clone)]
pub(super) struct Channel {
    pub(super) socket: Arc<UdpSocket>,
    /// Shared by all clones.
    pub(super) contact: Contact,
    /// Present if the session began with a handshake.
    pub(super) greeting: Option<Arc<Greeting>>,
    /// Present if the two ends share a key.
    #[cfg(feature = "secure")]
    pub(super) keys: Option<Arc<SessionKeys>>,
    /// A listener reads the socket, for this session among others.  Datagrams
    /// then come through the [`Link`](super::demux::Link) only, opened already.
    #[cfg(feature = "secure")]
    pub(super) listener: Option<super::listener::Alive>,
}

impl Channel {
    pub(super) fn new(socket: Arc<UdpSocket>) -> Self {
        Self {
            socket,
            contact: Contact::new(),
            greeting: None,
            #[cfg(feature = "secure")]
            keys: None,
            #[cfg(feature = "secure")]
            listener: None,
        }
    }

    fn has_listener(&self) -> bool {
        #[cfg(feature = "secure")]
        return self.listener.is_some();
        #[cfg(not(feature = "secure"))]
        false
    }

    /// Like that of the socket, but never ready if a listener reads it.
    pub(super) fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<SocketAddr>> {
        if self.has_listener() {
            return Poll::Pending;
        }
        self.socket.poll_recv_from(cx, buf)
    }

    /// See [`Self::poll_recv_from`].
    pub(super) async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        if self.has_listener() {
            return poll_fn(|_| Poll::Pending).await;
        }
        self.socket.recv_from(buf).await
    }

    /// See [`Self::poll_recv_from`].
    pub(super) fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        if self.has_listener() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.socket.try_recv_from(buf)
    }

    fn seal<'a>(&self, raw: &'a [u8]) -> Cow<'a, [u8]> {
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            return keys.seal(raw).into();
        }
        raw.into()
    }

    pub(super) async fn send_to(&self, raw: &[u8], to: SocketAddr) -> io::Result<usize> {
        self.socket.send_to(&self.seal(raw), to).await
    }

    pub(super) fn try_send_to(&self, raw: &[u8], to: SocketAddr) -> io::Result<usize> {
        self.socket.try_send_to(&self.seal(raw), to)
    }

    pub(super) fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        raw: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        self.socket.poll_send_to(cx, &self.seal(raw), to)
    }

    /// Returns the packet in a datagram from the socket, unless there is none
    /// for the session in it.
    pub(super) fn open<'a>(&self, raw: &'a mut [u8], src: SocketAddr) -> Option<&'a [u8]> {
        if let Some(greeting) = &self.greeting {
            if greeting.answer(raw, src, &self.socket) {
                return None;
            }
        }
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            let packet = keys.open(raw)?;
            self.contact.on_heard(is_feedback(packet));
            return Some(packet);
        }
        self.contact.on_heard(is_feedback(raw));
        Some(raw)
    }

    /// Datagrams dropped because they were not sealed by the other end.
    pub(super) fn rejected(&self) -> u64 {
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            return keys.rejected();
        }
        0
    }
}
