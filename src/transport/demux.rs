//! Hand-over of datagrams between two session halves sharing one socket.
//!
//! Either half may be the one that reads a given datagram from the socket.
//! Feedback belongs to the sender, everything else to the receiver, so a half
//! that reads the other's datagram passes it on instead of dropping it.
//!
//! If a [`Listener`](super::Listener) reads the socket for many sessions, it
//! sorts the datagrams instead, and the halves have nothing else to read.

use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::task::{Context, Poll};

use tokio::sync::mpsc;

use crate::wire::common::PacketType;

pub(super) type Datagram = (Vec<u8>, SocketAddr);

/// Datagrams held for a half that is not reading.  Beyond this they are
/// dropped, as a full socket buffer would.
const QUEUE: usize = 1024;

/// One half's connection to the other.
pub(super) struct Link {
    inbox: mpsc::Receiver<Datagram>,
    /// `None` if a listener reads the socket.
    peer: Option<mpsc::Sender<Datagram>>,
}

/// Create the connected links for the two halves of a session.
pub(super) fn pair() -> (Link, Link) {
    let (to_a, inbox_a) = mpsc::channel(QUEUE);
    let (to_b, inbox_b) = mpsc::channel(QUEUE);
    (
        Link {
            inbox: inbox_a,
            peer: Some(to_b),
        },
        Link {
            inbox: inbox_b,
            peer: Some(to_a),
        },
    )
}

impl Link {
    pub(super) fn forward(&self, raw: &[u8], src: SocketAddr) {
        if let Some(peer) = &self.peer {
            let _ = peer.try_send((raw.to_vec(), src));
        }
    }

    /// The other end of an inbox that only a listener fills was dropped.
    fn is_cut_off(&self) -> bool {
        self.peer.is_none()
    }
}

/// Where a listener puts the datagrams of one session.
#[cfg(feature = "secure")]
#[derive(Clone)]
pub(super) struct Inlet {
    sender: mpsc::Sender<Datagram>,
    receiver: mpsc::Sender<Datagram>,
}

/// Create the links for the sender and the receiver of a session whose socket a
/// listener reads.
#[cfg(feature = "secure")]
pub(super) fn inlet() -> (Inlet, (Link, Link)) {
    let (sender, to_sender) = mpsc::channel(QUEUE);
    let (receiver, to_receiver) = mpsc::channel(QUEUE);
    let link = |inbox| Link { inbox, peer: None };
    (
        Inlet { sender, receiver },
        (link(to_sender), link(to_receiver)),
    )
}

#[cfg(feature = "secure")]
impl Inlet {
    /// For the two halves of a session, in addition to the socket that they read.
    /// `None` if a listener does that for them.
    pub(super) fn beside(sender: &Link, receiver: &Link) -> Option<Self> {
        Some(Self {
            sender: receiver.peer.clone()?,
            receiver: sender.peer.clone()?,
        })
    }

    /// Wait until both halves of the session are gone.
    pub(super) async fn closed(&self) {
        self.sender.closed().await;
        self.receiver.closed().await;
    }

    pub(super) fn put(&self, raw: &[u8], src: SocketAddr) {
        let half = if is_feedback(raw) {
            &self.sender
        } else {
            &self.receiver
        };
        let _ = half.try_send((raw.to_vec(), src));
    }

    /// Whether both halves of the session are gone.
    pub(super) fn is_closed(&self) -> bool {
        self.sender.is_closed() && self.receiver.is_closed()
    }
}

fn cut_off() -> io::Error {
    let reason = "the peer has started a new session, or the listener has failed";
    io::Error::new(io::ErrorKind::ConnectionReset, reason)
}

pub(super) fn try_recv(link: &mut Option<Link>) -> io::Result<Option<Datagram>> {
    let Some(link) = link else { return Ok(None) };
    match link.inbox.try_recv() {
        Ok(datagram) => Ok(Some(datagram)),
        Err(mpsc::error::TryRecvError::Disconnected) if link.is_cut_off() => Err(cut_off()),
        Err(_) => Ok(None),
    }
}

/// Poll for a datagram handed over by the other half.
///
/// Stays pending when there is no other half or it has been dropped: the
/// caller always polls the socket as well.  Fails if it was a listener that
/// has dropped this session.
pub(super) fn poll_recv(
    link: &mut Option<Link>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<Datagram>> {
    match link {
        Some(l) => match l.inbox.poll_recv(cx) {
            Poll::Ready(Some(d)) => Poll::Ready(Ok(d)),
            Poll::Ready(None) if l.is_cut_off() => Poll::Ready(Err(cut_off())),
            _ => Poll::Pending,
        },
        None => Poll::Pending,
    }
}

pub(super) async fn recv(link: &mut Option<Link>) -> io::Result<Datagram> {
    poll_fn(|cx| poll_recv(link, cx)).await
}

/// Whether the datagram claims to be a feedback packet.
pub(super) fn is_feedback(raw: &[u8]) -> bool {
    raw.get(3) == Some(&(PacketType::Feedback as u8))
}
