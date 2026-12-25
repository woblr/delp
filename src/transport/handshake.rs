//! Exchange of parameters before a session.
//!
//! Each end announces what it is going to send in a [`HelloPacket`], which it
//! repeats until the other end has shown that it got one.  There is nothing to
//! negotiate: the two directions are independent, and a decoder can follow
//! whatever the encoder at the other end uses.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout_at, Instant};

use crate::config::EncoderConfig;
use crate::wire::HelloPacket;

use super::demux::Datagram;
use super::TransportResult;

/// Time between two announcements at first, and at most.
const FIRST_PAUSE: Duration = Duration::from_millis(20);
const MAX_PAUSE: Duration = Duration::from_millis(500);
/// Datagrams kept that arrive before the handshake is over.
const MAX_EARLY: usize = 1024;

/// What a handshake established.
pub(super) struct Established {
    pub peer: HelloPacket,
    pub greeting: Greeting,
    /// Data that arrived too soon, as the peer was ready first.
    pub early: Vec<Datagram>,
}

/// Answers a peer that does not know yet that we have its parameters.
#[derive(Debug, Clone, Copy)]
pub(super) struct Greeting {
    ours: HelloPacket,
    remote: SocketAddr,
}

impl Greeting {
    /// Returns `true` if `raw` belongs to a handshake, whatever became of it.
    pub(super) fn answer(
        greeting: Option<&Self>,
        raw: &[u8],
        src: SocketAddr,
        socket: &UdpSocket,
    ) -> bool {
        let Some(this) = greeting.filter(|_| HelloPacket::matches(raw)) else {
            return false;
        };
        // A new nonce means that the peer has started over.  This session cannot
        // go on with it, so do not pretend it could.
        if src == this.remote
            && HelloPacket::parse(raw)
                .is_ok_and(|h| h.nonce == this.ours.peer_nonce && !h.confirmed)
        {
            let _ = socket.try_send_to(&this.ours.serialise(), src);
        }
        true
    }
}

/// A number that is unlikely to repeat, but no secret.
fn nonce() -> u32 {
    (RandomState::new().build_hasher().finish() as u32).max(1)
}

/// Exchange parameters with `remote`, which has to do the same, for at most
/// `limit`.  `config` is that of our encoder.
pub(super) async fn shake_hands(
    socket: &UdpSocket,
    remote: SocketAddr,
    config: &EncoderConfig,
    limit: Duration,
) -> TransportResult<Established> {
    let mut ours = HelloPacket {
        nonce: nonce(),
        peer_nonce: 0,
        symbol_size: config.symbol_size() as u16,
        window: config.window_capacity() as u16,
        field: config.field(),
        confirmed: false,
    };
    let mut peer = None;
    let mut early = Vec::new();
    let mut unusable = None;
    let mut buf = vec![0u8; 65536];
    // One too far away to represent will not be reached either.
    let give_up = Instant::now().checked_add(limit);
    let mut pause = FIRST_PAUSE;
    let mut next_hello = Instant::now();

    loop {
        let now = Instant::now();
        if give_up.is_some_and(|at| at <= now) {
            let reason = match unusable {
                Some(error) => format!("cannot use the parameters of {remote}: {error}"),
                None => format!("no handshake from {remote}"),
            };
            return Err(Error::new(ErrorKind::TimedOut, reason).into());
        }
        if next_hello <= now {
            send(socket, remote, &ours).await?;
            next_hello = now + pause;
            pause = (pause * 2).min(MAX_PAUSE);
        }
        let wake = give_up.map_or(next_hello, |at| at.min(next_hello));
        let Ok(received) = timeout_at(wake, socket.recv_from(&mut buf)).await else {
            continue;
        };
        let (n, src) = match received {
            Ok(ok) => ok,
            Err(e) if is_unreachable(&e) => {
                sleep(Duration::from_millis(1)).await;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let raw = &buf[..n];
        if src != remote {
            continue;
        }

        let done = if HelloPacket::matches(raw) {
            let theirs = match HelloPacket::parse(raw) {
                Ok(theirs) if theirs.nonce != 0 => theirs,
                Ok(_) => continue,
                Err(error) => {
                    unusable = Some(error);
                    continue;
                }
            };
            if ours.peer_nonce != theirs.nonce {
                // What came before was from an earlier session of the peer.
                early.clear();
                ours.peer_nonce = theirs.nonce;
                pause = FIRST_PAUSE;
            }
            peer = Some(theirs);
            ours.confirmed = theirs.peer_nonce == ours.nonce;
            if !(ours.confirmed && theirs.confirmed) {
                // It may not know yet that we have its parameters.
                send(socket, remote, &ours).await?;
            }
            ours.confirmed
        } else {
            if early.len() < MAX_EARLY {
                early.push((raw.to_vec(), src));
            }
            // The peer only sends data once it has our parameters.
            ours.confirmed = peer.is_some();
            ours.confirmed
        };
        if let Some(peer) = peer.filter(|_| done) {
            return Ok(Established {
                peer,
                greeting: Greeting { ours, remote },
                early,
            });
        }
    }
}

async fn send(socket: &UdpSocket, to: SocketAddr, hello: &HelloPacket) -> TransportResult<()> {
    match socket.send_to(&hello.serialise(), to).await {
        Err(e) if !is_unreachable(&e) => Err(e.into()),
        _ => Ok(()),
    }
}

/// Some systems report that nobody listens at the other end, which only means
/// that it is not there yet.
fn is_unreachable(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset
    )
}
