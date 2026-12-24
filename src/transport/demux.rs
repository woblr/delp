//! Hand-over of datagrams between two session halves sharing one socket.
//!
//! Either half may be the one that reads a given datagram from the socket.
//! Feedback belongs to the sender, everything else to the receiver, so a half
//! that reads the other's datagram passes it on instead of dropping it.

use std::future::poll_fn;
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
    peer: mpsc::Sender<Datagram>,
}

/// Create the connected links for the two halves of a session.
pub(super) fn pair() -> (Link, Link) {
    let (to_a, inbox_a) = mpsc::channel(QUEUE);
    let (to_b, inbox_b) = mpsc::channel(QUEUE);
    (
        Link {
            inbox: inbox_a,
            peer: to_b,
        },
        Link {
            inbox: inbox_b,
            peer: to_a,
        },
    )
}

impl Link {
    pub(super) fn forward(&self, raw: &[u8], src: SocketAddr) {
        let _ = self.peer.try_send((raw.to_vec(), src));
    }
}

pub(super) fn try_recv(link: &mut Option<Link>) -> Option<Datagram> {
    link.as_mut()?.inbox.try_recv().ok()
}

/// Poll for a datagram handed over by the other half.
///
/// Stays pending when there is no other half or it has been dropped: the
/// caller always polls the socket as well.
pub(super) fn poll_recv(link: &mut Option<Link>, cx: &mut Context<'_>) -> Poll<Datagram> {
    match link {
        Some(l) => match l.inbox.poll_recv(cx) {
            Poll::Ready(Some(d)) => Poll::Ready(d),
            _ => Poll::Pending,
        },
        None => Poll::Pending,
    }
}

pub(super) async fn recv(link: &mut Option<Link>) -> Datagram {
    poll_fn(|cx| poll_recv(link, cx)).await
}

/// Whether the datagram claims to be a feedback packet.
pub(super) fn is_feedback(raw: &[u8]) -> bool {
    raw.get(3) == Some(&(PacketType::Feedback as u8))
}
