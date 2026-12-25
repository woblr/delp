//! `delp tunnel` — carries UDP datagrams of other programs over a lossy link.
//!
//! ```text
//! programs ──► delp tunnel connect ══ lossy link ══► delp tunnel serve ──► service
//! ```
//!
//! Each datagram becomes one message of a delp session:
//!
//! ```text
//! [flow: 4 bytes BE][datagram]
//! ```
//!
//! A flow stands for one address that programs send from.  The serving end
//! opens a socket of its own for each, so that the service can tell them apart
//! and its answers find their way back.  An empty message only shows that the
//! sender is still there.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context};
use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};

use delp::config::BackpressureMode;
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{DelpSession, FecReceiver, FecSender, TransportError, TransportResult};

type Session =
    DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>;
type Sender = FecSender<AnyAckPolicy, NoCongestionControl, HybridFecRate>;
type Receiver = FecReceiver<LossAwareFeedbackPolicy>;

/// Bytes in front of each datagram.
const FLOW_LEN: usize = 4;
const MAX_DATAGRAM: usize = 65_535;
/// Without another datagram for this long, a repair packet takes its place, so
/// that the loss of the last one is made up for or at least noticed.
const GAP: Duration = Duration::from_millis(8);
/// Only on links that lose at least this fraction of the packets.
const GAP_MIN_LOSS: f64 = 0.005;
/// Without another datagram for this long, the last ones are repaired without
/// waiting for the next.
const PAUSE: Duration = Duration::from_millis(50);
/// Datagrams from local sockets that wait to be sent.
const QUEUE: usize = 256;
/// Forget a flow that carried nothing for this long.
const FLOW_IDLE: Duration = Duration::from_secs(300);
/// Above this, the one that was idle for longest makes room.
const MAX_FLOWS: usize = 512;
/// How long to try before saying what is wrong and starting over.
const ATTEMPT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);

pub struct Config {
    pub role: Role,
    pub key: [u8; 32],
    pub symbol_size: usize,
    pub window: usize,
    /// Coded packets per datagram at most, on average.
    pub max_overhead: f64,
    /// Kilobits per second at most for repair packets that fill gaps between
    /// datagrams, on top of `max_overhead`.
    pub gap_kbps: u32,
    /// Consider the other end gone after this long without a message.
    pub silence: Duration,
}

pub enum Role {
    /// Take datagrams at `listen` and carry them to the end that serves at `peer`.
    Connect {
        listen: SocketAddr,
        peer: SocketAddr,
    },
    /// Wait for the other end at `bind` and pass its datagrams on to `forward`.
    Serve {
        bind: SocketAddr,
        forward: SocketAddr,
    },
}

/// A datagram and the flow it belongs to.
type Item = (u32, Vec<u8>);

pub async fn run(cfg: Config) -> anyhow::Result<()> {
    ensure!(
        (64..=8192).contains(&cfg.symbol_size),
        "--symbol-size must be 64 to 8192"
    );
    ensure!(
        (1..=2040).contains(&cfg.window),
        "--window must be 1 to 2040"
    );
    ensure!(
        cfg.max_overhead >= 0.0,
        "--max-overhead must not be negative"
    );
    ensure!(!cfg.silence.is_zero(), "--timeout-secs must be at least 1");

    let (tx, mut outgoing) = mpsc::channel(QUEUE);
    let mut local = match cfg.role {
        Role::Connect { listen, peer } => {
            let socket = UdpSocket::bind(listen)
                .await
                .with_context(|| format!("binding {listen}"))?;
            println!("delp tunnel  {} → {peer}, connecting", socket.local_addr()?);
            Local::Entry(Entry::new(socket, tx))
        }
        Role::Serve { bind, forward } => {
            println!("delp tunnel  {bind} → {forward}, waiting for the other end");
            Local::Exit(Exit::new(forward, tx))
        }
    };

    // Ends only if it cannot work.  What went wrong last, not to repeat it.
    let mut complaint = String::new();
    loop {
        let session = tokio::select! {
            session = establish(&cfg) => session,
            // Would be out of date by the time there is a session.
            () = async { while outgoing.recv().await.is_some() {} } => unreachable!(),
        };
        let error = match session {
            Ok(session) => {
                println!("connected to {}", session.sender().remote());
                complaint.clear();
                carry(session, &mut local, &mut outgoing, &cfg).await
            }
            Err(TransportError::Io(e)) if is_permanent(e.kind()) => {
                return Err(e).context("opening the tunnel's socket")
            }
            Err(e) => e,
        };
        let error = error.to_string();
        if error != complaint {
            eprintln!("not connected: {error}; still trying");
            complaint = error;
        }
        sleep(RETRY.min(cfg.silence)).await;
    }
}

/// Problems with the address given, which will not go away.
fn is_permanent(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable | ErrorKind::PermissionDenied
    )
}

async fn establish(cfg: &Config) -> TransportResult<Session> {
    let builder = SessionBuilder::new()
        .key(cfg.key)
        .symbol_size(cfg.symbol_size)
        .window_capacity(cfg.window)
        // Programs may send more than the link takes.  Repairing what that loses
        // would only make it worse.
        .max_overhead(cfg.max_overhead)
        // A datagram is of use without those before it, and a new one is worth
        // more than an old one.
        .unordered(true)
        .backpressure(BackpressureMode::EvictOldest)
        .trim(true);
    match cfg.role {
        Role::Connect { peer, .. } => builder.connect(any_addr(peer), peer, ATTEMPT).await,
        Role::Serve { bind, .. } => builder.accept(bind, ATTEMPT).await,
    }
}

/// Any local address from which `to` can be reached.
fn any_addr(to: SocketAddr) -> SocketAddr {
    match to {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

/// Run a session until it fails.  Returns why.
async fn carry(
    session: Session,
    local: &mut Local,
    outgoing: &mut mpsc::Receiver<Item>,
    cfg: &Config,
) -> TransportError {
    let silence = cfg.silence;
    let mut allowance = Allowance::new(cfg.gap_kbps);
    let (mut tx, rx) = session.split();
    let mut rx = rx.max_message_len(FLOW_LEN + MAX_DATAGRAM);
    let result = tokio::select! {
        result = send(&mut tx, outgoing, &mut allowance, silence / 5) => result,
        result = receive(&mut rx, local, silence) => result,
    };
    match result {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

enum Never {}

async fn send(
    tx: &mut Sender,
    outgoing: &mut mpsc::Receiver<Item>,
    allowance: &mut Allowance,
    keepalive: Duration,
) -> TransportResult<Never> {
    let mut message = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            next = outgoing.recv() => next,
            idle = idle(tx, allowance, keepalive) => {
                idle?;
                None
            }
        };
        message.clear();
        if let Some((flow, datagram)) = next {
            message.extend_from_slice(&flow.to_be_bytes());
            message.extend_from_slice(&datagram);
        }
        tx.send_message(&message).await?;
    }
}

/// While there is nothing to send: repair what was sent last.  Returns when it
/// is time for a sign of life.
async fn idle(
    tx: &mut Sender,
    allowance: &mut Allowance,
    keepalive: Duration,
) -> TransportResult<()> {
    let start = Instant::now();
    let until = start + keepalive;
    tx.answer_feedback(GAP).await?;
    let encoder = tx.encoder();
    if encoder.loss_rate() >= GAP_MIN_LOSS && encoder.window_size() > 0 && allowance.is_left() {
        let before = tx.bytes_sent();
        tx.send_coded().await?;
        allowance.spend(tx.bytes_sent() - before);
    }
    let pause = PAUSE.min(keepalive).saturating_sub(start.elapsed());
    tx.answer_feedback(pause).await?;
    tx.flush(until.saturating_duration_since(Instant::now()))
        .await?;
    tokio::time::sleep_until(until).await;
    Ok(())
}

/// Limits the packets sent to fill gaps, so that they cannot fill a slow link.
struct Allowance {
    bytes_per_sec: f64,
    /// May fall below zero, as the size of a packet is only known afterwards.
    bytes: f64,
    updated: Instant,
}

impl Allowance {
    /// IP and UDP headers.
    const HEADERS: f64 = 28.0;

    fn new(kbps: u32) -> Self {
        let bytes_per_sec = f64::from(kbps) * 1000.0 / 8.0;
        Self {
            bytes_per_sec,
            bytes: bytes_per_sec,
            updated: Instant::now(),
        }
    }

    /// Whether there is some left.  Up to that of one second accumulates.
    fn is_left(&mut self) -> bool {
        let now = Instant::now();
        let new = (now - self.updated).as_secs_f64() * self.bytes_per_sec;
        self.updated = now;
        self.bytes = (self.bytes + new).min(self.bytes_per_sec);
        self.bytes > 0.0
    }

    fn spend(&mut self, bytes: u64) {
        self.bytes -= bytes as f64 + Self::HEADERS;
    }
}

async fn receive(
    rx: &mut Receiver,
    local: &mut Local,
    silence: Duration,
) -> TransportResult<Never> {
    loop {
        let Ok(message) = timeout(silence, rx.recv_message()).await else {
            let reason = "nothing heard from the other end";
            return Err(std::io::Error::new(ErrorKind::TimedOut, reason).into());
        };
        let message: Bytes = message?;
        if let Some((flow, datagram)) = message.split_first_chunk::<FLOW_LEN>() {
            local.deliver(u32::from_be_bytes(*flow), datagram).await;
        }
    }
}

/// The side of the programs that use the tunnel.
enum Local {
    Entry(Entry),
    Exit(Exit),
}

impl Local {
    /// Like the network, this may lose a datagram without saying so.
    async fn deliver(&mut self, flow: u32, datagram: &[u8]) {
        match self {
            Self::Entry(entry) => entry.deliver(flow, datagram).await,
            Self::Exit(exit) => exit.deliver(flow, datagram).await,
        }
    }
}

/// Where programs send to.
struct Entry {
    socket: Arc<UdpSocket>,
    flows: Arc<std::sync::Mutex<Table<SocketAddr>>>,
    reader: JoinHandle<()>,
}

impl Entry {
    fn new(socket: UdpSocket, outgoing: mpsc::Sender<Item>) -> Self {
        let socket = Arc::new(socket);
        let flows = Arc::new(std::sync::Mutex::new(Table::default()));
        let reader = tokio::spawn(read_entry(socket.clone(), flows.clone(), outgoing));
        Self {
            socket,
            flows,
            reader,
        }
    }

    async fn deliver(&self, flow: u32, datagram: &[u8]) {
        let to = self.flows.lock().unwrap().touch(flow).copied();
        if let Some(to) = to {
            let _ = self.socket.send_to(datagram, to).await;
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn read_entry(
    socket: Arc<UdpSocket>,
    flows: Arc<std::sync::Mutex<Table<SocketAddr>>>,
    outgoing: mpsc::Sender<Item>,
) {
    // The other end keeps its flows if this one is restarted, so do not begin
    // with a number that was used before.
    let key = delp::transport::random_key();
    let mut next = u32::from_be_bytes([key[0], key[1], key[2], key[3]]);
    let mut ids: HashMap<SocketAddr, u32> = HashMap::new();
    let mut buf = vec![0; MAX_DATAGRAM];
    loop {
        // Fails if a program that was sent an answer is gone.
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            sleep(Duration::from_millis(1)).await;
            continue;
        };
        let flow = {
            let mut flows = flows.lock().unwrap();
            let known = ids.get(&from).copied();
            match known.filter(|&id| flows.touch(id).is_some()) {
                Some(id) => id,
                None => {
                    let id = next;
                    next = next.wrapping_add(1);
                    flows.insert(id, from);
                    ids.insert(from, id);
                    ids.retain(|_, id| flows.contains(*id));
                    id
                }
            }
        };
        if outgoing.send((flow, buf[..n].to_vec())).await.is_err() {
            return;
        }
    }
}

/// Where the service is.
struct Exit {
    forward: SocketAddr,
    outgoing: mpsc::Sender<Item>,
    flows: Table<Outlet>,
    /// Flows that the service has answered, which keeps them in use.
    answered_tx: mpsc::Sender<u32>,
    answered: mpsc::Receiver<u32>,
}

/// The socket of one flow.
struct Outlet {
    socket: Arc<UdpSocket>,
    reader: JoinHandle<()>,
}

impl Drop for Outlet {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Exit {
    fn new(forward: SocketAddr, outgoing: mpsc::Sender<Item>) -> Self {
        let (answered_tx, answered) = mpsc::channel(QUEUE);
        Self {
            forward,
            outgoing,
            flows: Table::default(),
            answered_tx,
            answered,
        }
    }

    async fn deliver(&mut self, flow: u32, datagram: &[u8]) {
        while let Ok(flow) = self.answered.try_recv() {
            self.flows.touch(flow);
        }
        if !self.flows.contains(flow) {
            let mut opened = self.open(flow).await;
            // There may be a limit on open sockets.
            while opened.is_err() && self.flows.remove_oldest() {
                opened = self.open(flow).await;
            }
            match opened {
                Ok(outlet) => self.flows.insert(flow, outlet),
                Err(e) => return eprintln!("cannot reach {}: {e}", self.forward),
            }
        }
        if let Some(outlet) = self.flows.touch(flow) {
            // Fails if nobody listens there (yet).
            let _ = outlet.socket.send(datagram).await;
        }
    }

    async fn open(&self, flow: u32) -> std::io::Result<Outlet> {
        let socket = UdpSocket::bind(any_addr(self.forward)).await?;
        socket.connect(self.forward).await?;
        let socket = Arc::new(socket);
        let reader = read_outlet(
            flow,
            socket.clone(),
            self.outgoing.clone(),
            self.answered_tx.clone(),
        );
        Ok(Outlet {
            socket,
            reader: tokio::spawn(reader),
        })
    }
}

async fn read_outlet(
    flow: u32,
    socket: Arc<UdpSocket>,
    outgoing: mpsc::Sender<Item>,
    answered: mpsc::Sender<u32>,
) {
    let mut buf = vec![0; MAX_DATAGRAM];
    loop {
        // Fails if nobody listens there (yet).
        let Ok(n) = socket.recv(&mut buf).await else {
            sleep(Duration::from_millis(1)).await;
            continue;
        };
        // If this is full, others have been answered a lot lately.
        let _ = answered.try_send(flow);
        if outgoing.send((flow, buf[..n].to_vec())).await.is_err() {
            return;
        }
    }
}

/// Flows in use, by number.
struct Table<T> {
    flows: HashMap<u32, (T, Instant)>,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self {
            flows: HashMap::new(),
        }
    }
}

impl<T> Table<T> {
    fn contains(&self, flow: u32) -> bool {
        self.flows.contains_key(&flow)
    }

    /// What belongs to `flow`, which stays in use.
    fn touch(&mut self, flow: u32) -> Option<&T> {
        let (value, used) = self.flows.get_mut(&flow)?;
        *used = Instant::now();
        Some(value)
    }

    /// Add a flow, and remove those that are not in use any more.
    fn insert(&mut self, flow: u32, value: T) {
        let now = Instant::now();
        self.flows
            .retain(|_, (_, used)| now.duration_since(*used) < FLOW_IDLE);
        while self.flows.len() >= MAX_FLOWS && self.remove_oldest() {}
        self.flows.insert(flow, (value, now));
    }

    /// Returns `false` if there is none.
    fn remove_oldest(&mut self) -> bool {
        let oldest = self.flows.iter().min_by_key(|(_, (_, used))| *used);
        let oldest = oldest.map(|(&flow, _)| flow);
        oldest.is_some_and(|flow| self.flows.remove(&flow).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn gaps_are_filled_within_the_allowance() {
        for (kbps, len, most) in [(128, 1400, 113), (128, 172, 600), (0, 100, 0)] {
            let mut allowance = Allowance::new(kbps);
            // One second's worth is there from the start.
            let mut sent = 0;
            for _ in 0..600 {
                if allowance.is_left() {
                    allowance.spend(len);
                    sent += 1;
                }
                tokio::time::advance(Duration::from_secs(1) / 60).await;
            }
            // 16 kB/s for 10 s, and up to one packet more.
            let limit = (f64::from(kbps) * 125.0 * 11.0 / (len as f64 + 28.0)) as u32 + 1;
            assert!(sent <= limit, "{sent} packets of {len}");
            assert!(
                sent.abs_diff(most.min(limit)) <= 12,
                "{sent} packets of {len}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn flows_that_are_not_used_make_room() {
        let mut table = Table::default();
        for flow in 0..MAX_FLOWS as u32 {
            table.insert(flow, ());
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        table.touch(0);
        table.insert(1000, ());
        assert!(table.contains(0) && !table.contains(1) && table.contains(2));
        assert_eq!(table.flows.len(), MAX_FLOWS);

        tokio::time::advance(FLOW_IDLE / 2).await;
        table.touch(7);
        tokio::time::advance(FLOW_IDLE / 2).await;
        table.insert(1001, ());
        let mut left: Vec<_> = table.flows.keys().copied().collect();
        left.sort_unstable();
        assert_eq!(left, [7, 1001]);
    }
}
