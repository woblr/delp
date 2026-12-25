//! [`Listener`] — sessions with any number of peers over one socket.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;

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
/// Sessions are told apart by the address of the peer.  When a peer starts over
/// from the same address, its old session ends: receiving from it, data as well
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
            sessions: HashMap::new(),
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
    sessions: HashMap<SocketAddr, Entry>,
    arrivals: mpsc::Sender<TransportResult<Arrival>>,
    alive: mpsc::WeakSender<Infallible>,
    refused: Refused,
}

struct Entry {
    channel: Channel,
    inlet: Inlet,
}

impl Desk {
    async fn run(mut self, socket: Arc<UdpSocket>, mut gone: mpsc::Receiver<Infallible>) {
        let result = tokio::select! {
            result = self.serve(&socket) => result,
            _ = gone.recv() => return,
        };
        let Err(error) = result;
        // The sessions are told by the end of their inlets.
        self.sessions.clear();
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
                    let entry = self.sessions.get(&from);
                    let greeting = entry.and_then(|e| e.channel.greeting.as_ref());
                    if greeting.is_some_and(|g| g.answer_hello(&theirs, socket)) || !self.has_room()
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
        let Some(entry) = self.sessions.get(&from) else {
            return;
        };
        if entry.inlet.is_closed() {
            self.sessions.remove(&from);
        } else if let Some(raw) = entry.channel.open(raw, from) {
            entry.inlet.put(raw, from);
        }
    }

    fn begin(&mut self, mut established: Established, remote: SocketAddr) {
        // `None` if the listener and all sessions are gone.
        let Some(alive) = self.alive.upgrade() else {
            return;
        };
        self.sessions.retain(|_, entry| !entry.inlet.is_closed());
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
