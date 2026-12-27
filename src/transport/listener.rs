//! [`Listener`] — sessions with any number of peers over one socket.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::net::UdpSocket;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::config::EncoderConfig;
use crate::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use crate::policy::{AnyAckPolicy, NoCongestionControl};

use super::channel::Channel;
use super::demux::{self, Datagram, Inlet, Link};
use super::handshake::{recv_until, Established, Received, Reception};
use super::secure::SharedKey;
use super::session::SessionBuilder;
use super::{DelpSession, TransportError, TransportResult};

/// Peers whose handshake may be under way at once.  Many may call at the same
/// moment, for example after a restart of this end, and one that is pushed out
/// may believe that it is connected.
const MAX_CANDIDATES: usize = 1024;
/// Sessions that wait for [`Listener::accept`].
const BACKLOG: usize = 128;
/// Datagrams of one session that wait to be opened.  Beyond this they are dropped, as
/// a full socket buffer would.
const UNOPENED: usize = 1024;
/// Datagrams that turned out not to belong to the session at their address.
const STRAYS: usize = 128;

/// Sessions with any number of peers that have the same key, over one socket.
/// Made by [`SessionBuilder::listen`].
///
/// A task in the background reads the socket, completes handshakes and hands the
/// datagrams to the sessions.  When they come faster than it can decrypt them, each
/// session gets a task of its own for that, except in a `current_thread` runtime.
/// The first task runs until the listener and all of its sessions are dropped, so
/// sessions go on without the listener, but no new ones begin.
///
/// Sessions are told apart by the address of the peer.  When that changes, because a
/// NAT has forgotten it or the peer has moved to another network, the session goes
/// on with the first datagram from the new one.  When a peer starts over from the
/// same address, its old session ends: receiving from it, data as well
/// as feedback, then fails with
/// [`ConnectionReset`](std::io::ErrorKind::ConnectionReset).  Only a peer that has
/// the key and takes part in the handshake can bring that about, not someone who
/// repeats recorded packets.  A peer that just disappears is not noticed.
pub struct Listener {
    builder: SessionBuilder,
    enc_cfg: EncoderConfig,
    socket: Arc<UdpSocket>,
    arrivals: mpsc::Receiver<TransportResult<Arrival>>,
    refused: Refused,
    _alive: Alive,
}

/// Who could not connect last, and why.
type Refused = Arc<Mutex<Option<(SocketAddr, String)>>>;

/// Held by the listener and its sessions.  Nothing is ever sent.
pub(super) type Alive = mpsc::Sender<Infallible>;

struct Arrival {
    established: Established,
    links: (Link, Link),
    remote: SocketAddr,
}

impl Listener {
    pub(super) fn new(
        builder: SessionBuilder,
        enc_cfg: EncoderConfig,
        socket: UdpSocket,
        key: SharedKey,
    ) -> Self {
        let socket = Arc::new(socket);
        let (arrivals_tx, arrivals) = mpsc::channel(BACKLOG);
        let (alive, gone) = mpsc::channel(1);
        let refused = Refused::default();
        let (strays_tx, strays) = mpsc::channel(STRAYS);
        let one_thread = Handle::current().runtime_flavor() == RuntimeFlavor::CurrentThread;
        let desk = Desk {
            strays_tx: (!one_thread).then_some(strays_tx),
            reception: Reception::new(key, enc_cfg.clone(), Arc::clone(&socket), MAX_CANDIDATES),
            sessions: Sessions::default(),
            search: Allowance::new(),
            arrivals: arrivals_tx,
            alive: alive.downgrade(),
            refused: Arc::clone(&refused),
        };
        tokio::spawn(desk.run(Arc::clone(&socket), strays, gone));
        Self {
            builder,
            enc_cfg,
            socket,
            arrivals,
            refused,
            _alive: alive,
        }
    }

    /// Wait for the next peer.  Can be cancelled at any time without losing one.
    ///
    /// Peers connect without this being called, up to 128 of them; more are
    /// ignored until it is.
    #[allow(clippy::type_complexity)]
    pub async fn accept(
        &mut self,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>,
    > {
        let Some(arrival) = self.arrivals.recv().await else {
            return Err(std::io::Error::other("the listener has failed").into());
        };
        let Arrival {
            established,
            links,
            remote,
        } = arrival?;
        self.builder
            .establish(self.enc_cfg.clone(), established, links, remote)
    }

    /// The address that peers connect to.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Who tried last to connect and could not, since the last call of this, and
    /// why.  Most likely they have another key.  What does not look like a
    /// handshake is ignored.
    pub fn take_refused(&mut self) -> Option<(SocketAddr, String)> {
        self.refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Reads the socket.
struct Desk {
    /// For the openers.  `None` if there is nothing to gain from them.
    strays_tx: Option<mpsc::Sender<Datagram>>,
    reception: Reception,
    sessions: Sessions,
    /// For finding the sessions of peers whose address has changed.
    search: Allowance,
    arrivals: mpsc::Sender<TransportResult<Arrival>>,
    alive: mpsc::WeakSender<Infallible>,
    refused: Refused,
}

struct Entry {
    channel: Channel,
    inlet: Inlet,
    /// Present once it was needed.
    opener: Option<Opener>,
}

impl Entry {
    fn new(channel: Channel, inlet: Inlet) -> Self {
        Self {
            channel,
            inlet,
            opener: None,
        }
    }

    /// Have a datagram opened by a task of this session's own, which returns what does
    /// not belong to it.
    fn open_later(&mut self, raw: &[u8], from: SocketAddr, strays: &mpsc::Sender<Datagram>) {
        self.opener
            .get_or_insert_with(|| {
                Opener::start(self.channel.clone(), self.inlet.clone(), strays.clone())
            })
            .put(raw, from);
    }

    /// Whether some datagrams are still being opened, which later ones must not overtake.
    fn is_opening(&self) -> bool {
        self.opener.as_ref().is_some_and(Opener::is_busy)
    }
}

/// A task that decrypts the datagrams of one session, so that the one that reads the
/// socket does not have to.  Ends when this is dropped and nothing is left to do.
struct Opener {
    queue: mpsc::Sender<Datagram>,
    /// Datagrams that were put in and have not been dealt with.
    pending: Arc<AtomicUsize>,
}

impl Opener {
    fn start(channel: Channel, inlet: Inlet, strays: mpsc::Sender<Datagram>) -> Self {
        let (queue, mut datagrams) = mpsc::channel::<Datagram>(UNOPENED);
        let pending = Arc::new(AtomicUsize::new(0));
        let left = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some((mut raw, from)) = datagrams.recv().await {
                match channel.try_open(&mut raw, from, true) {
                    Some(Some(packet)) => inlet.put(packet, from),
                    Some(None) => {}
                    None => {
                        let _ = strays.try_send((raw, from));
                    }
                }
                left.fetch_sub(1, Ordering::Release);
            }
        });
        Self { queue, pending }
    }

    fn put(&self, raw: &[u8], from: SocketAddr) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        if self.queue.try_send((raw.to_vec(), from)).is_err() {
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn is_busy(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }
}

#[derive(Default)]
struct Sessions {
    entries: HashMap<u64, Entry>,
    /// Where their peers are.  One whose address another peer has got by now is
    /// missing here until something comes from it.
    at: HashMap<SocketAddr, u64>,
    /// Number of the next one.
    next: u64,
}

impl Sessions {
    fn at(&mut self, addr: SocketAddr) -> Option<&mut Entry> {
        self.entries.get_mut(self.at.get(&addr)?)
    }

    /// Ends the one that was there before.
    fn insert(&mut self, addr: SocketAddr, entry: Entry) {
        let id = self.next;
        self.next += 1;
        self.entries.insert(id, entry);
        if let Some(old) = self.at.insert(addr, id) {
            self.entries.remove(&old);
        }
    }

    fn remove_closed(&mut self) {
        self.entries.retain(|_, entry| !entry.inlet.is_closed());
        self.at.retain(|_, id| self.entries.contains_key(id));
    }

    /// Find the session of a datagram that does not belong to the peer that was at
    /// its address so far, and pass it on.
    fn find(&mut self, raw: &[u8], from: SocketAddr, search: &mut Allowance) {
        // Looking at a session is much cheaper than trying its key.
        if !search.spend(1 + self.entries.len() as u32 / 32) {
            return;
        }
        let mut likely: Vec<(u64, u64)> = self
            .entries
            .iter()
            .filter_map(|(&id, entry)| Some((entry.channel.distance(raw)?, id)))
            .collect();
        likely.sort_unstable();
        for (_, id) in likely {
            let entry = &self.entries[&id];
            if entry.inlet.is_closed() {
                continue;
            }
            if !search.spend(1 + raw.len() as u32 / 1024) {
                return;
            }
            let before: Vec<_> = entry.channel.routes().addresses().collect();
            let mut copy = raw.to_vec();
            let Some(packet) = entry.channel.try_open(&mut copy, from, false) else {
                continue;
            };
            if let Some(packet) = packet {
                entry.inlet.put(packet, from);
            }
            let now: Vec<_> = entry.channel.routes().addresses().collect();
            for old in before.iter().filter(|old| !now.contains(old)) {
                if self.at.get(old) == Some(&id) {
                    self.at.remove(old);
                }
            }
            // Unless it is a late one from where the peer was before.
            if now.contains(&from) {
                self.at.insert(from, id);
            }
            return;
        }
    }
}

/// Limits the time spent on finding out whose datagrams from unknown addresses
/// are, as anybody can send some.  One unit is in the order of a microsecond.  What
/// is not found for that reason is dropped, as it would be without a search.
struct Allowance {
    left: u32,
    updated: Instant,
}

impl Allowance {
    /// In the order of one percent of the time.
    const PER_MS: u32 = 10;
    const MOST: u32 = 5000;

    fn new() -> Self {
        Self {
            left: Self::MOST,
            updated: Instant::now(),
        }
    }

    /// Returns `false` if there is not enough left.
    fn spend(&mut self, units: u32) -> bool {
        let ms = self.updated.elapsed().as_millis() as u64;
        if ms > 0 {
            let new = ms.saturating_mul(Self::PER_MS.into());
            self.left = new.saturating_add(self.left.into()).min(Self::MOST.into()) as u32;
            self.updated = Instant::now();
        }
        let left = self.left.checked_sub(units);
        self.left = left.unwrap_or(self.left);
        left.is_some()
    }
}

impl Desk {
    async fn run(
        mut self,
        socket: Arc<UdpSocket>,
        strays: mpsc::Receiver<Datagram>,
        mut gone: mpsc::Receiver<Infallible>,
    ) {
        let result = tokio::select! {
            result = self.serve(&socket, strays) => result,
            _ = gone.recv() => return,
        };
        let Err(error) = result;
        // The sessions are told by the end of their inlets.
        self.sessions = Sessions::default();
        let _ = self.arrivals.send(Err(error)).await;
    }

    async fn serve(
        &mut self,
        socket: &UdpSocket,
        mut strays: mpsc::Receiver<Datagram>,
    ) -> Result<Infallible, TransportError> {
        let mut buf = vec![0u8; 65536];
        loop {
            self.reception.repeat().await;
            let wake = self.reception.next_repeat();
            let (received, waited) = tokio::select! {
                (received, waited) = noting_waits(recv_until(socket, &mut buf, wake)) => {
                    (received?, waited)
                }
                Some((raw, from)) = strays.recv() => {
                    self.sessions.find(&raw, from, &mut self.search);
                    continue;
                }
            };
            let Some((n, from)) = received else {
                continue;
            };
            let raw = &mut buf[..n];
            let genuine = match self.reception.open(raw, from) {
                Received::Hello(theirs) => {
                    let entry = self.sessions.at(from);
                    let greeting = entry.and_then(|e| e.channel.greeting.as_ref());
                    if greeting.is_some_and(|g| g.answer_hello(&theirs, from, socket))
                        || !self.has_room()
                    {
                        None
                    } else {
                        self.reception.hello(theirs, from).await
                    }
                }
                Received::Other => {
                    let genuine = self.reception.data(raw, from);
                    if genuine.is_none() {
                        self.pass_on(raw, from, !waited);
                    }
                    genuine
                }
                Received::Nothing => None,
            };
            if let Some(refused) = self.reception.unusable.take() {
                *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(refused);
            }
            if let Some((established, remote)) = genuine {
                self.begin(established, remote);
            }
        }
    }

    /// Whether there may be another session.
    fn has_room(&self) -> bool {
        self.arrivals.capacity() > 0 && !self.arrivals.is_closed()
    }

    /// `behind` if datagrams come faster than they are dealt with.
    fn pass_on(&mut self, raw: &mut [u8], from: SocketAddr, behind: bool) {
        if let Some(entry) = self.sessions.at(from) {
            let strays = self.strays_tx.as_ref();
            if entry.inlet.is_closed() {
                self.sessions.remove_closed();
            } else if let Some(strays) = strays.filter(|_| behind || entry.is_opening()) {
                entry.open_later(raw, from, strays);
                return;
            } else if let Some(packet) = entry.channel.try_open(raw, from, true) {
                if let Some(packet) = packet {
                    entry.inlet.put(packet, from);
                }
                return;
            }
        }
        self.sessions.find(raw, from, &mut self.search);
    }

    fn begin(&mut self, mut established: Established, remote: SocketAddr) {
        // `None` if the listener and all sessions are gone.
        let Some(alive) = self.alive.upgrade() else {
            return;
        };
        self.sessions.remove_closed();
        // Without `alive`, which would keep this task running.
        let channel = established.channel.clone();
        established.channel.listener = Some(alive);
        let (inlet, links) = demux::inlet();
        for (raw, src) in established.early.drain(..) {
            inlet.put(&raw, src);
        }
        let arrival = Arrival {
            established,
            links,
            remote,
        };
        if self.arrivals.try_send(Ok(arrival)).is_ok() {
            // Ends the peer's previous session, if there is one.
            self.sessions.insert(remote, Entry::new(channel, inlet));
        }
    }
}

/// Also tells whether the result was not there at once.
async fn noting_waits<T>(task: impl Future<Output = T>) -> (T, bool) {
    let mut task = pin!(task);
    let mut waited = false;
    poll_fn(|cx| {
        let polled = task.as_mut().poll(cx);
        waited |= polled.is_pending();
        polled.map(|result| (result, waited))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::secure::{Ephemeral, SessionKeys};
    use tokio::time::{advance, timeout, Duration};

    /// A peer, and its session here.
    struct Peer {
        keys: SessionKeys,
        /// Datagrams for the receiver of the session.
        link: Option<Link>,
        _other_half: Link,
    }

    impl Peer {
        fn new(sessions: &mut Sessions, socket: &Arc<UdpSocket>, addr: SocketAddr) -> Self {
            let shared = SharedKey::new(&[7; 32]);
            let (ours, theirs) = (Ephemeral::new(), Ephemeral::new());
            let mut channel = Channel::new(Arc::clone(socket), addr);
            channel.keys = Some(Arc::new(shared.session(&ours, &theirs.public()).unwrap()));
            let (inlet, (_other_half, link)) = demux::inlet();
            sessions.insert(addr, Entry::new(channel, inlet));
            Self {
                keys: shared.session(&theirs, &ours.public()).unwrap(),
                link: Some(link),
                _other_half,
            }
        }

        async fn next(&mut self) -> Vec<u8> {
            let limit = Duration::from_secs(30);
            let datagram = timeout(limit, demux::recv(&mut self.link)).await;
            datagram.unwrap().unwrap().0
        }
    }

    async fn desk() -> (Desk, mpsc::Receiver<Datagram>, Arc<UdpSocket>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let config = EncoderConfig::builder(100).build().unwrap();
        let (strays_tx, strays) = mpsc::channel(STRAYS);
        let desk = Desk {
            strays_tx: Some(strays_tx),
            reception: Reception::new(SharedKey::new(&[7; 32]), config, Arc::clone(&socket), 1),
            sessions: Sessions::default(),
            search: Allowance::new(),
            arrivals: mpsc::channel(1).0,
            alive: mpsc::channel(1).0.downgrade(),
            refused: Refused::default(),
        };
        (desk, strays, socket)
    }

    /// Whether they are opened at once or later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datagrams_do_not_overtake_each_other() {
        let (mut desk, _strays, socket) = desk().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], 1));
        let mut peer = Peer::new(&mut desk.sessions, &socket, addr);
        for round in 0..200u32 {
            for i in 0..20u32 {
                let mut raw = peer
                    .keys
                    .seal(&[0, round, i].map(u32::to_be_bytes).concat());
                desk.pass_on(&mut raw, addr, i % 5 < 3);
            }
            for i in 0..20u32 {
                let expected = [0, round, i].map(u32::to_be_bytes).concat();
                assert_eq!(peer.next().await, expected);
            }
        }
    }

    /// One peer gets the address that another one had, while datagrams are opened later.
    #[tokio::test]
    async fn what_belongs_to_another_session_finds_it() {
        let (mut desk, mut strays, socket) = desk().await;
        let [a, b] = [1, 2].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        let mut first = Peer::new(&mut desk.sessions, &socket, a);
        let mut second = Peer::new(&mut desk.sessions, &socket, b);
        desk.pass_on(&mut second.keys.seal(b"moved"), a, true);
        desk.pass_on(&mut first.keys.seal(b"still here"), a, true);
        assert_eq!(first.next().await, b"still here");
        let stray = timeout(Duration::from_secs(30), strays.recv()).await;
        let (raw, from) = stray.unwrap().unwrap();
        desk.sessions.find(&raw, from, &mut desk.search);
        assert_eq!(second.next().await, b"moved");
        // From now on it is known to be there.
        desk.pass_on(&mut second.keys.seal(b"next"), a, true);
        assert_eq!(second.next().await, b"next");
        assert!(strays.try_recv().is_err());
    }

    #[tokio::test]
    async fn waits_are_noted() {
        assert_eq!(noting_waits(async { 1 }).await, (1, false));
        let later = tokio::task::yield_now();
        assert_eq!(noting_waits(later).await, ((), true));
    }

    #[tokio::test(start_paused = true)]
    async fn an_allowance_is_limited_and_grows_back() {
        let mut allowance = Allowance::new();
        assert!(allowance.spend(Allowance::MOST));
        assert!(!allowance.spend(1));
        // Less than a millisecond at a time adds up as well.
        for _ in 0..10 {
            advance(Duration::from_micros(500)).await;
            assert!(!allowance.spend(Allowance::MOST));
        }
        assert!(allowance.spend(5 * Allowance::PER_MS));
        assert!(!allowance.spend(1));
        advance(Duration::from_secs(3600)).await;
        assert!(allowance.spend(Allowance::MOST) && !allowance.spend(1));
    }
}
