//! [`Listener`] — sessions with any number of peers over one socket.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::config::EncoderConfig;
use crate::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use crate::policy::{AnyAckPolicy, NoCongestionControl};

use super::channel::Channel;
use super::demux::{self, Inlet, Link};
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

/// Sessions with any number of peers that have the same key, over one socket.
/// Made by [`SessionBuilder::listen`].
///
/// A task in the background reads the socket, completes handshakes and hands the
/// datagrams to the sessions.  It runs until the listener and all of its sessions
/// are dropped, so sessions go on without the listener, but no new ones begin.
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
        let desk = Desk {
            reception: Reception::new(key, enc_cfg.clone(), Arc::clone(&socket), MAX_CANDIDATES),
            sessions: Sessions::default(),
            search: Allowance::new(),
            arrivals: arrivals_tx,
            alive: alive.downgrade(),
            refused: Arc::clone(&refused),
        };
        tokio::spawn(desk.run(Arc::clone(&socket), gone));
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
    fn at(&self, addr: SocketAddr) -> Option<&Entry> {
        self.entries.get(self.at.get(&addr)?)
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
    async fn run(mut self, socket: Arc<UdpSocket>, mut gone: mpsc::Receiver<Infallible>) {
        let result = tokio::select! {
            result = self.serve(&socket) => result,
            _ = gone.recv() => return,
        };
        let Err(error) = result;
        // The sessions are told by the end of their inlets.
        self.sessions = Sessions::default();
        let _ = self.arrivals.send(Err(error)).await;
    }

    async fn serve(&mut self, socket: &UdpSocket) -> Result<Infallible, TransportError> {
        let mut buf = vec![0u8; 65536];
        loop {
            self.reception.repeat().await;
            let wake = self.reception.next_repeat();
            let Some((n, from)) = recv_until(socket, &mut buf, wake).await? else {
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
                        self.pass_on(raw, from);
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

    fn pass_on(&mut self, raw: &mut [u8], from: SocketAddr) {
        if let Some(entry) = self.sessions.at(from) {
            if entry.inlet.is_closed() {
                self.sessions.remove_closed();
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
            self.sessions.insert(remote, Entry { channel, inlet });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{advance, Duration};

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
