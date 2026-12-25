//! The socket as the two halves of a session see it: datagrams go through
//! [`Channel::send_to`] and come through [`Channel::open`], which take care of
//! encryption and of late handshake packets.

use std::borrow::Cow;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::net::UdpSocket;

use super::handshake::Greeting;
#[cfg(feature = "secure")]
use super::secure::SessionKeys;

#[derive(Clone)]
pub(super) struct Channel {
    pub(super) socket: Arc<UdpSocket>,
    /// Present if the session began with a handshake.
    pub(super) greeting: Option<Arc<Greeting>>,
    /// Present if the two ends share a key.
    #[cfg(feature = "secure")]
    pub(super) keys: Option<Arc<SessionKeys>>,
}

impl Channel {
    pub(super) fn new(socket: Arc<UdpSocket>) -> Self {
        Self {
            socket,
            greeting: None,
            #[cfg(feature = "secure")]
            keys: None,
        }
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
            return keys.open(raw);
        }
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
