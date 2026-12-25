//! Exchange of parameters before a session.
//!
//! Each end announces what it is going to send in a [`HelloPacket`], which it
//! repeats until the other end has shown that it got one.  There is nothing to
//! negotiate: the two directions are independent, and a decoder can follow
//! whatever the encoder at the other end uses.
//!
//! If the ends share a key, the announcements are sealed with it, and the random
//! numbers in them make the keys of the session.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout_at, Instant};

use crate::config::EncoderConfig;
use crate::wire::HelloPacket;

use super::channel::Channel;
use super::demux::Datagram;
#[cfg(feature = "secure")]
use super::secure::{self, SharedKey};
use super::TransportResult;

/// Time between two announcements at first, and at most.
const FIRST_PAUSE: Duration = Duration::from_millis(20);
const MAX_PAUSE: Duration = Duration::from_millis(500);
/// Datagrams kept that arrive before the handshake is over.
const MAX_EARLY: usize = 1024;

/// Random bytes that make the keys of a session unique.  Zero without a key.
pub(super) type Salt = [u8; 16];

/// An announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hello {
    pub packet: HelloPacket,
    pub salt: Salt,
    /// The one received from the other end, zero if none was yet.
    pub peer_salt: Salt,
}

impl Hello {
    /// Identifies the session of the end that sent this.
    fn id(&self) -> (u32, Salt) {
        (self.packet.nonce, self.salt)
    }

    fn peer_id(&self) -> (u32, Salt) {
        (self.packet.peer_nonce, self.peer_salt)
    }
}

/// How announcements travel.
#[derive(Clone)]
pub(super) enum Envelope {
    Plain,
    #[cfg(feature = "secure")]
    Sealed(SharedKey),
}

/// What a datagram is to a handshake.
enum Opened {
    Hello(Hello),
    /// An announcement that is of no use, and why.
    Unusable(String),
    Other,
}

impl Envelope {
    fn close(&self, hello: &Hello) -> Vec<u8> {
        match self {
            Self::Plain => hello.packet.serialise(),
            #[cfg(feature = "secure")]
            Self::Sealed(key) => key.seal_hello(hello),
        }
    }

    fn open(&self, raw: &[u8]) -> Opened {
        let hello = match self {
            Self::Plain if HelloPacket::matches(raw) => {
                HelloPacket::parse(raw).map(|packet| Hello {
                    packet,
                    salt: Salt::default(),
                    peer_salt: Salt::default(),
                })
            }
            #[cfg(feature = "secure")]
            Self::Plain if secure::is_hello(raw) => {
                return Opened::Unusable("it requires a key".into())
            }
            Self::Plain => return Opened::Other,
            #[cfg(feature = "secure")]
            Self::Sealed(key) => match key.open_hello(raw) {
                Some(hello) => hello,
                None if secure::is_hello(raw) || HelloPacket::matches(raw) => {
                    return Opened::Unusable("it has another key or none".into())
                }
                None => return Opened::Other,
            },
        };
        match hello {
            Ok(hello) if hello.packet.nonce != 0 => Opened::Hello(hello),
            Ok(_) => Opened::Unusable("malformed announcement".into()),
            Err(error) => Opened::Unusable(error.to_string()),
        }
    }
}

/// What a handshake established.
pub(super) struct Established {
    pub peer: HelloPacket,
    pub channel: Channel,
    /// Data that arrived too soon, as the peer was ready first.
    pub early: Vec<Datagram>,
}

/// Answers a peer that does not know yet that we have its parameters.
pub(super) struct Greeting {
    envelope: Envelope,
    ours: Hello,
    remote: SocketAddr,
}

impl Greeting {
    /// Returns `true` if `raw` belongs to a handshake, whatever became of it.
    pub(super) fn answer(&self, raw: &[u8], src: SocketAddr, socket: &UdpSocket) -> bool {
        match self.envelope.open(raw) {
            Opened::Hello(theirs) => {
                // Another ID means that the peer has started over.  This session
                // cannot go on with it, so do not pretend it could.
                if src == self.remote
                    && theirs.id() == self.ours.peer_id()
                    && !theirs.packet.confirmed
                {
                    let _ = socket.try_send_to(&self.envelope.close(&self.ours), src);
                }
                true
            }
            Opened::Unusable(_) => true,
            Opened::Other => false,
        }
    }
}

/// A number that is unlikely to repeat, but no secret.
fn nonce() -> u32 {
    (RandomState::new().build_hasher().finish() as u32).max(1)
}

/// Exchange parameters with `remote`, which has to do the same, for at most
/// `limit`.  `config` is that of our encoder.
pub(super) async fn shake_hands(
    socket: UdpSocket,
    remote: SocketAddr,
    config: &EncoderConfig,
    limit: Duration,
    envelope: Envelope,
) -> TransportResult<Established> {
    let mut ours = Hello {
        packet: HelloPacket {
            nonce: nonce(),
            peer_nonce: 0,
            symbol_size: config.symbol_size() as u16,
            window: config.window_capacity() as u16,
            field: config.field(),
            confirmed: false,
        },
        salt: match envelope {
            Envelope::Plain => Salt::default(),
            #[cfg(feature = "secure")]
            Envelope::Sealed(_) => secure::random_salt(),
        },
        peer_salt: Salt::default(),
    };
    let mut channel = Channel::new(Arc::new(socket));
    let socket = Arc::clone(&channel.socket);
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
                Some(why) => format!("cannot use the parameters of {remote}: {why}"),
                None => format!("no handshake from {remote}"),
            };
            return Err(Error::new(ErrorKind::TimedOut, reason).into());
        }
        if next_hello <= now {
            send(&socket, remote, &envelope.close(&ours)).await?;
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
        let raw = &mut buf[..n];
        if src != remote {
            continue;
        }

        let done = match envelope.open(raw) {
            // Our own, sent back to us.
            Opened::Hello(theirs) if theirs.id() == ours.id() => continue,
            Opened::Hello(theirs) => {
                if ours.peer_id() != theirs.id() {
                    // What came before was from an earlier session of the peer.
                    early.clear();
                    (ours.packet.peer_nonce, ours.peer_salt) = theirs.id();
                    pause = FIRST_PAUSE;
                    #[cfg(feature = "secure")]
                    if let Envelope::Sealed(key) = &envelope {
                        channel.keys = Some(Arc::new(key.session(&ours.salt, &theirs.salt)));
                    }
                }
                peer = Some(theirs.packet);
                ours.packet.confirmed = theirs.peer_id() == ours.id();
                if !(ours.packet.confirmed && theirs.packet.confirmed) {
                    // It may not know yet that we have its parameters.
                    send(&socket, remote, &envelope.close(&ours)).await?;
                }
                ours.packet.confirmed
            }
            Opened::Unusable(why) => {
                unusable = Some(why);
                continue;
            }
            Opened::Other => {
                #[cfg(feature = "secure")]
                if channel.keys.is_none() && matches!(envelope, Envelope::Sealed(_)) {
                    continue;
                }
                let Some(packet) = channel.open(raw, src) else {
                    continue;
                };
                if early.len() < MAX_EARLY {
                    early.push((packet.to_vec(), src));
                }
                // The peer only sends data once it has our parameters.
                ours.packet.confirmed = peer.is_some();
                ours.packet.confirmed
            }
        };
        if let Some(peer) = peer.filter(|_| done) {
            channel.greeting = Some(Arc::new(Greeting {
                envelope,
                ours,
                remote,
            }));
            return Ok(Established {
                peer,
                channel,
                early,
            });
        }
    }
}

async fn send(socket: &UdpSocket, to: SocketAddr, raw: &[u8]) -> TransportResult<()> {
    match socket.send_to(raw, to).await {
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
