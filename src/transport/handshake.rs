//! Exchange of parameters before a session.
//!
//! Each end announces what it is going to send in a [`HelloPacket`], which it
//! repeats until the other end has shown that it got one.  There is nothing to
//! negotiate: the two directions are independent, and a decoder can follow
//! whatever the encoder at the other end uses.
//!
//! If the ends share a key, the announcements are sealed with it, and the public
//! keys in them make the keys of the session.

use std::collections::hash_map::RandomState;
#[cfg(feature = "secure")]
use std::collections::VecDeque;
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
use super::secure::{self, Ephemeral, SharedKey};
use super::TransportResult;

/// Time between two announcements at first, and at most.
const FIRST_PAUSE: Duration = Duration::from_millis(20);
const MAX_PAUSE: Duration = Duration::from_millis(500);
/// Datagrams kept that arrive before the handshake is over.
const MAX_EARLY: usize = 1024;

/// Of X25519, made for one handshake.  Zero without a shared key.
pub(super) type PublicKey = [u8; 32];

/// An announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hello {
    pub packet: HelloPacket,
    pub key: PublicKey,
    /// The one received from the other end, zero if none was yet.
    pub peer_key: PublicKey,
}

impl Hello {
    /// The first one of a session.
    fn first(config: &EncoderConfig, key: PublicKey) -> Self {
        Self {
            packet: HelloPacket {
                nonce: nonce(),
                peer_nonce: 0,
                symbol_size: config.symbol_size() as u16,
                window: config.window_capacity() as u16,
                field: config.field(),
                confirmed: false,
                takes_trimmed: true,
                takes_shared: true,
            },
            key,
            peer_key: PublicKey::default(),
        }
    }

    /// Identifies the session of the end that sent this.
    fn id(&self) -> (u32, PublicKey) {
        (self.packet.nonce, self.key)
    }

    fn peer_id(&self) -> (u32, PublicKey) {
        (self.packet.peer_nonce, self.peer_key)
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
                    key: PublicKey::default(),
                    peer_key: PublicKey::default(),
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
                    return Opened::Unusable("it has another key or version, or no key".into())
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
                if src == self.remote {
                    self.answer_hello(&theirs, socket);
                }
                true
            }
            Opened::Unusable(_) => true,
            Opened::Other => false,
        }
    }

    /// Returns `false` if this is not from the end that the session is with.
    pub(super) fn answer_hello(&self, theirs: &Hello, socket: &UdpSocket) -> bool {
        // Our own may be sent back to us.
        if theirs.id() == self.ours.id() {
            return true;
        }
        if theirs.id() != self.ours.peer_id() {
            return false;
        }
        if !theirs.packet.confirmed {
            let _ = socket.try_send_to(&self.envelope.close(&self.ours), self.remote);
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
    socket: UdpSocket,
    remote: SocketAddr,
    config: &EncoderConfig,
    limit: Duration,
    envelope: Envelope,
) -> TransportResult<Established> {
    // Dropped at the end, so that nobody can derive the keys again.
    #[cfg(feature = "secure")]
    let secret = matches!(envelope, Envelope::Sealed(_)).then(Ephemeral::new);
    #[cfg(feature = "secure")]
    let public = secret.as_ref().map_or([0; 32], Ephemeral::public);
    #[cfg(not(feature = "secure"))]
    let public = PublicKey::default();
    let mut ours = Hello::first(config, public);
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
                    #[cfg(feature = "secure")]
                    if let (Envelope::Sealed(key), Some(secret)) = (&envelope, &secret) {
                        let Some(keys) = key.session(secret, &theirs.key) else {
                            unusable = Some(BAD_KEY.into());
                            continue;
                        };
                        channel.keys = Some(Arc::new(keys));
                    }
                    // What came before was from an earlier session of the peer.
                    early.clear();
                    (ours.packet.peer_nonce, ours.peer_key) = theirs.id();
                    pause = FIRST_PAUSE;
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

#[cfg(feature = "secure")]
const BAD_KEY: &str = "its public key is unusable";

/// Peers whose handshake may be under way at once when waiting for one of them.
/// One that is pushed out has to start over.
#[cfg(feature = "secure")]
const MAX_CANDIDATES: usize = 16;
/// How often each is told again that it was heard.  Limited, as what it sent may
/// be a recording that came from a forged address.
#[cfg(feature = "secure")]
const REPEAT_ANSWER: u32 = 10;
/// Forget a peer that has not completed the handshake after this long.
#[cfg(feature = "secure")]
const CANDIDATE_LIFE: Duration = Duration::from_secs(30);

#[cfg(feature = "secure")]
struct Candidate {
    addr: SocketAddr,
    /// What it announced.
    packet: HelloPacket,
    /// Our answer.
    ours: Hello,
    channel: Channel,
    since: Instant,
    /// When to repeat it, the pause after that, and how many times are left.
    next: Instant,
    pause: Duration,
    repeats: u32,
}

/// The side that is called, by ends whose addresses it does not know.
#[cfg(feature = "secure")]
pub(super) struct Reception {
    key: SharedKey,
    envelope: Envelope,
    config: EncoderConfig,
    socket: Arc<UdpSocket>,
    /// Those that announced themselves, with the answer and the keys.  They may
    /// be recordings: only one that has used our public key is known to be genuine.
    candidates: VecDeque<Candidate>,
    most: usize,
    /// Who could not connect last, and why.
    pub unusable: Option<(SocketAddr, String)>,
}

#[cfg(feature = "secure")]
impl Reception {
    pub(super) fn new(
        key: SharedKey,
        config: EncoderConfig,
        socket: Arc<UdpSocket>,
        most: usize,
    ) -> Self {
        Self {
            envelope: Envelope::Sealed(key.clone()),
            key,
            config,
            socket,
            candidates: VecDeque::new(),
            most,
            unusable: None,
        }
    }

    /// When [`Self::repeat`] has something to do.
    pub(super) fn next_repeat(&self) -> Option<Instant> {
        let waiting = self.candidates.iter().filter(|c| c.repeats > 0);
        waiting.map(|c| c.next).min()
    }

    /// A peer may consider the handshake done and be waiting for us, while its
    /// last packet was lost.
    pub(super) async fn repeat(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        for c in &mut self.candidates {
            if c.repeats > 0 && c.next <= now {
                c.repeats -= 1;
                c.next = now + c.pause;
                c.pause = (c.pause * 2).min(MAX_PAUSE);
                due.push((c.addr, c.ours));
            }
        }
        for (addr, ours) in due {
            self.send(addr, &ours).await;
        }
    }

    /// Failure does not matter to anyone but this peer, whose address may be forged.
    async fn send(&self, to: SocketAddr, ours: &Hello) {
        let _ = self.socket.send_to(&self.envelope.close(ours), to).await;
    }

    /// Find out what a datagram is, and note why if it is an unusable announcement.
    pub(super) fn open(&mut self, raw: &[u8], from: SocketAddr) -> Received {
        match self.envelope.open(raw) {
            Opened::Hello(theirs) => Received::Hello(theirs),
            Opened::Unusable(why) => {
                self.unusable = Some((from, why));
                Received::Nothing
            }
            Opened::Other => Received::Other,
        }
    }

    /// Answer an announcement.  Returns the peer if that completes the handshake.
    pub(super) async fn hello(
        &mut self,
        theirs: Hello,
        from: SocketAddr,
    ) -> Option<(Established, SocketAddr)> {
        let now = Instant::now();
        self.candidates
            .retain(|c| now.duration_since(c.since) < CANDIDATE_LIFE);
        // Our own, sent back to us.
        if self.candidates.iter().any(|c| c.ours.id() == theirs.id()) {
            return None;
        }
        let known = |c: &Candidate| c.addr == from && c.ours.peer_id() == theirs.id();
        let i = match self.candidates.iter().position(known) {
            Some(i) => i,
            None => {
                // Dropped at once, so that nobody can derive the keys again.
                let secret = Ephemeral::new();
                let Some(keys) = self.key.session(&secret, &theirs.key) else {
                    self.unusable = Some((from, BAD_KEY.into()));
                    return None;
                };
                if self.candidates.len() >= self.most {
                    self.candidates.pop_front();
                }
                let mut ours = Hello::first(&self.config, secret.public());
                (ours.packet.peer_nonce, ours.peer_key) = theirs.id();
                let mut channel = Channel::new(Arc::clone(&self.socket));
                channel.keys = Some(Arc::new(keys));
                self.candidates.push_back(Candidate {
                    addr: from,
                    packet: theirs.packet,
                    ours,
                    channel,
                    since: now,
                    next: now + FIRST_PAUSE,
                    pause: 2 * FIRST_PAUSE,
                    repeats: REPEAT_ANSWER,
                });
                self.candidates.len() - 1
            }
        };
        let ours = &mut self.candidates[i].ours;
        ours.packet.confirmed = theirs.peer_id() == ours.id();
        let ours = *ours;
        if !(ours.packet.confirmed && theirs.packet.confirmed) {
            self.send(from, &ours).await;
        }
        if !ours.packet.confirmed {
            return None;
        }
        self.complete(i, vec![])
    }

    /// Data shows as well that a peer has our public key.  Returns the peer if
    /// this is the first from one.
    pub(super) fn data(
        &mut self,
        raw: &[u8],
        from: SocketAddr,
    ) -> Option<(Established, SocketAddr)> {
        let (i, packet) = self.candidates.iter().enumerate().find_map(|(i, c)| {
            if c.addr != from {
                return None;
            }
            Some((i, c.channel.open(&mut raw.to_vec(), from)?.to_vec()))
        })?;
        self.complete(i, vec![(packet, from)])
    }

    fn complete(&mut self, i: usize, early: Vec<Datagram>) -> Option<(Established, SocketAddr)> {
        let mut c = self.candidates.remove(i)?;
        c.ours.packet.confirmed = true;
        c.channel.greeting = Some(Arc::new(Greeting {
            envelope: self.envelope.clone(),
            ours: c.ours,
            remote: c.addr,
        }));
        let established = Established {
            peer: c.packet,
            channel: c.channel,
            early,
        };
        Some((established, c.addr))
    }
}

/// What a datagram is to a [`Reception`].
#[cfg(feature = "secure")]
pub(super) enum Received {
    Hello(Hello),
    Other,
    Nothing,
}

/// Like [`shake_hands`], but with the first end that calls it for this one and
/// has the same key.  Returns its address too.
#[cfg(feature = "secure")]
pub(super) async fn accept(
    socket: UdpSocket,
    config: &EncoderConfig,
    limit: Duration,
    key: SharedKey,
) -> TransportResult<(Established, SocketAddr)> {
    let socket = Arc::new(socket);
    let give_up = Instant::now().checked_add(limit);
    let mut reception = Reception::new(key, config.clone(), Arc::clone(&socket), MAX_CANDIDATES);
    let mut buf = vec![0u8; 65536];
    loop {
        if give_up.is_some_and(|at| at <= Instant::now()) {
            let reason = match reception.unusable {
                Some((from, why)) => format!("cannot connect to {from}: {why}"),
                None => "nobody has connected".into(),
            };
            return Err(Error::new(ErrorKind::TimedOut, reason).into());
        }
        reception.repeat().await;
        let wake = reception.next_repeat().into_iter().chain(give_up).min();
        let Some((n, from)) = recv_until(&socket, &mut buf, wake).await? else {
            continue;
        };
        let genuine = match reception.open(&buf[..n], from) {
            Received::Hello(theirs) => reception.hello(theirs, from).await,
            Received::Other => reception.data(&buf[..n], from),
            Received::Nothing => None,
        };
        if let Some(genuine) = genuine {
            return Ok(genuine);
        }
    }
}

/// Receive a datagram.  `None` if there was none until `wake`, or if there may be
/// one if tried again.
#[cfg(feature = "secure")]
pub(super) async fn recv_until(
    socket: &UdpSocket,
    buf: &mut [u8],
    wake: Option<Instant>,
) -> TransportResult<Option<(usize, SocketAddr)>> {
    let receiving = socket.recv_from(buf);
    let received = match wake {
        Some(at) => match timeout_at(at, receiving).await {
            Ok(received) => received,
            Err(_) => return Ok(None),
        },
        None => receiving.await,
    };
    match received {
        Ok(ok) => Ok(Some(ok)),
        Err(e) if is_unreachable(&e) => {
            sleep(Duration::from_millis(1)).await;
            Ok(None)
        }
        Err(e) => Err(e.into()),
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

#[cfg(all(test, feature = "secure"))]
mod tests {
    use super::*;

    /// A listener would go down with all of its sessions.
    #[tokio::test]
    async fn an_address_that_cannot_be_answered_does_no_harm() {
        let config = EncoderConfig::builder(100).build().unwrap();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        // The socket is one for IPv4.
        let nowhere = "[::1]:9".parse().unwrap();
        assert!(socket.send_to(b"x", nowhere).await.is_err());

        let key = SharedKey::new(&[7; 32]);
        let mut reception = Reception::new(key, config.clone(), socket, 2);
        for _ in 0..3 {
            let theirs = Hello::first(&config, Ephemeral::new().public());
            assert!(reception.hello(theirs, nowhere).await.is_none());
        }
        sleep(2 * FIRST_PAUSE).await;
        reception.repeat().await;
        // The oldest had to make room.
        assert_eq!(reception.candidates.len(), 2);
    }
}
