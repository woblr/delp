//! `delp tunnel` — carries UDP datagrams of other programs over a lossy link.
//!
//! ```text
//! programs ──► delp tunnel connect ══ lossy link ══► delp tunnel serve ──► service
//! programs ──► delp tunnel connect ══ lossy link ══►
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
//! sender is still there.  Datagrams that wait to be sent at the same time share
//! a packet if they fit.

use std::collections::HashMap;
use std::hash::Hash;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context};
use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout, Instant};

use delp::config::BackpressureMode;
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{
    Contact, DelpSession, FecReceiver, FecSender, TransportError, TransportResult,
};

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
/// Of these, the most to take at once.
const BATCH: usize = 32;
/// Forget a flow that carried nothing for this long.
const FLOW_IDLE: Duration = Duration::from_secs(300);
/// Above this, the one that was idle for longest makes room.
const MAX_FLOWS: usize = 512;
/// The same for the flows of all ends that are served together.
const MAX_OUTLETS: usize = 4096;
/// How long to try before saying what is wrong and starting over.
const ATTEMPT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);
/// Without an answer for this long, the connecting end tries to begin a new
/// session while the old one goes on.
const NO_ANSWER: Duration = Duration::from_secs(1);
/// After this long without an answer, ask for one, this often.
const ASK_AFTER: Duration = Duration::from_millis(500);
const ASK_EVERY: Duration = Duration::from_millis(250);
/// Acknowledge repair packets at most this often while nothing is missing.
const CALM_FEEDBACK: Duration = Duration::from_millis(50);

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
    /// Whether datagrams that wait at the same time may share a packet.
    pub sharing: bool,
    /// Consider the other end gone after this long without a message.
    pub silence: Duration,
}

pub enum Role {
    /// Take datagrams at `listen` and carry them to the end that serves at `peer`.
    Connect {
        listen: SocketAddr,
        peer: SocketAddr,
    },
    /// Wait for other ends at `bind` and pass their datagrams on to `forward`.
    Serve {
        bind: SocketAddr,
        forward: SocketAddr,
    },
}

/// A message with a datagram and the flow it belongs to.
type Item = Vec<u8>;

fn item(flow: u32, datagram: &[u8]) -> Item {
    [&flow.to_be_bytes()[..], datagram].concat()
}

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

    match cfg.role {
        Role::Connect { listen, peer } => connect(&cfg, listen, peer).await,
        Role::Serve { bind, forward } => serve(cfg, bind, forward).await,
    }
}

/// Ends only if it cannot work.
async fn connect(cfg: &Config, listen: SocketAddr, peer: SocketAddr) -> anyhow::Result<()> {
    let socket = UdpSocket::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    println!("delp tunnel  {} → {peer}, connecting", socket.local_addr()?);
    let (tx, mut outgoing) = mpsc::channel(QUEUE);
    let mut local = Local::Entry(Entry::new(socket, tx));

    // What went wrong last, not to repeat it.
    let mut complaint = String::new();
    // Begun because the last session did not seem to work any more.
    let mut replacement = None;
    loop {
        let session = match replacement.take() {
            Some(session) => Ok(session),
            None => tokio::select! {
                session = builder(cfg).connect(any_addr(peer), peer, ATTEMPT) => session,
                // Would be out of date by the time there is a session.
                () = async { while outgoing.recv().await.is_some() {} } => unreachable!(),
            },
        };
        let error = match session {
            Ok(session) => {
                println!("connected to {peer}");
                complaint.clear();
                let contact = session.sender().contact();
                tokio::select! {
                    error = carry(session, &mut local, &mut outgoing, cfg) => error,
                    session = replace(contact, cfg, peer) => {
                        eprintln!("no answer from the old session, beginning a new one");
                        replacement = Some(session);
                        continue;
                    }
                }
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

/// Whether a session gets no answers, for whatever reason: the other end has been
/// restarted, this one has another address now, or a NAT has forgotten it.
fn is_cut_off(contact: &Contact) -> bool {
    contact.unanswered().is_some_and(|time| time >= NO_ANSWER)
}

/// Wait until a session does not work any more but a new one does.  If the link
/// was interrupted, whichever hears from the other end first goes on.
async fn replace(contact: Contact, cfg: &Config, peer: SocketAddr) -> Session {
    const CHECK: Duration = Duration::from_millis(20);
    loop {
        while !is_cut_off(&contact) {
            sleep(CHECK).await;
        }
        let answered = async {
            while is_cut_off(&contact) {
                sleep(CHECK).await;
            }
        };
        tokio::select! {
            biased;
            () = answered => {}
            // From another port, which the other end and any NAT take for new.
            session = builder(cfg).connect(any_addr(peer), peer, ATTEMPT) => match session {
                Ok(session) => return session,
                // The old session ends as well if this goes on.
                Err(_) => sleep(RETRY).await,
            },
        }
    }
}

/// Ends only if it cannot work.
async fn serve(cfg: Config, bind: SocketAddr, forward: SocketAddr) -> anyhow::Result<()> {
    let mut listener = builder(&cfg)
        .listen(bind)
        .await
        .context("opening the tunnel's socket")?;
    println!(
        "delp tunnel  {} → {forward}, waiting for other ends",
        listener.local_addr()?
    );
    let cfg = Arc::new(cfg);
    let outlets = Outlets::new(forward);
    // End with this function.
    let mut sessions = JoinSet::new();
    // Who could not connect last, not to repeat it.
    let mut complaint = None;
    loop {
        let session = match timeout(ATTEMPT, listener.accept()).await {
            Ok(session) => session.context("the tunnel's socket has failed")?,
            Err(_) => {
                if let Some((from, why)) = listener.take_refused() {
                    let now = Some((from.ip(), why));
                    if let Some((_, why)) = now.as_ref().filter(|_| now != complaint) {
                        eprintln!("cannot connect to {from}: {why}");
                    }
                    complaint = now;
                }
                continue;
            }
        };
        while sessions.try_join_next().is_some() {}
        let (cfg, outlets) = (cfg.clone(), outlets.clone());
        sessions.spawn(async move {
            let remote = session.sender().remote();
            println!("connected to {remote}");
            let (tx, mut outgoing) = mpsc::channel(QUEUE);
            let mut local = Local::Exit(Exit::new(
                outlets,
                remote.ip(),
                session.sender().contact(),
                tx,
            ));
            let error = carry(session, &mut local, &mut outgoing, &cfg).await;
            eprintln!("not connected to {remote} any more: {error}");
        });
    }
}

/// Problems with the address given, which will not go away.
fn is_permanent(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable | ErrorKind::PermissionDenied
    )
}

fn builder(cfg: &Config) -> SessionBuilder {
    SessionBuilder::new()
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
        .trim(true)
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
    let batch = if cfg.sharing { BATCH } else { 1 };
    let mut allowance = Allowance::new(cfg.gap_kbps);
    let (mut tx, rx) = session.split();
    let mut rx = rx
        .max_message_len(FLOW_LEN + MAX_DATAGRAM)
        .calm_feedback_interval(CALM_FEEDBACK);
    let result = tokio::select! {
        result = send(&mut tx, outgoing, &mut allowance, silence / 5, batch) => result,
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
    batch: usize,
) -> TransportResult<Never> {
    let mut messages = Vec::with_capacity(batch);
    let contact = tx.contact();
    let mut asked = Instant::now();
    loop {
        messages.clear();
        tokio::select! {
            biased;
            _ = outgoing.recv_many(&mut messages, batch) => {}
            idle = idle(tx, allowance, keepalive) => idle?,
        }
        if messages.is_empty() {
            messages.push(Vec::new());
        }
        let packets = tx.send_messages(&messages).await?;
        allowance.save(messages.len().saturating_sub(packets));
        // The other end reports by itself only once in a while if nothing is lost.
        if contact.since_answer() >= ASK_AFTER && asked.elapsed() >= ASK_EVERY {
            tx.send_coded().await?;
            asked = Instant::now();
        }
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
    /// What a datagram takes less if it shares a packet: these, 8 bytes of delp's
    /// header and 28 of the encryption.
    const SAVED: f64 = Self::HEADERS + 36.0;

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

    /// Packets that several datagrams share are longer, and so are those that
    /// repair them.  Let these have what `packets` less have saved.
    fn save(&mut self, packets: usize) {
        self.bytes += packets as f64 * Self::SAVED;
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
    flows: Arc<Mutex<Table<u32, SocketAddr>>>,
    reader: JoinHandle<()>,
}

impl Entry {
    fn new(socket: UdpSocket, outgoing: mpsc::Sender<Item>) -> Self {
        let socket = Arc::new(socket);
        let flows = Arc::new(Mutex::new(Table::new(MAX_FLOWS)));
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
    flows: Arc<Mutex<Table<u32, SocketAddr>>>,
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
        if outgoing.send(item(flow, &buf[..n])).await.is_err() {
            return;
        }
    }
}

/// Where the service is, as one of the other ends sees it.
struct Exit {
    outlets: Outlets,
    owner: Owner,
}

/// The session that a flow belongs to.
#[derive(Clone)]
struct Owner {
    /// Distinguishes the sessions of this process.
    session: u64,
    ip: IpAddr,
    contact: Contact,
    /// Closed once the session has ended.
    outgoing: mpsc::Sender<Item>,
}

/// The sockets of all flows, whichever end they come from.  They outlive the
/// sessions, so that the service does not notice when an end connects anew.
#[derive(Clone)]
struct Outlets {
    forward: SocketAddr,
    open: Arc<Mutex<Table<(u64, u32), Outlet>>>,
}

/// The socket of one flow.
struct Outlet {
    socket: Arc<UdpSocket>,
    owner: Arc<Mutex<Owner>>,
    reader: JoinHandle<()>,
}

impl Drop for Outlet {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Exit {
    fn new(outlets: Outlets, ip: IpAddr, contact: Contact, outgoing: mpsc::Sender<Item>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let owner = Owner {
            session: NEXT.fetch_add(1, Ordering::Relaxed),
            ip,
            contact,
            outgoing,
        };
        Self { outlets, owner }
    }

    async fn deliver(&self, flow: u32, datagram: &[u8]) {
        match self.outlets.get(flow, &self.owner) {
            // Fails if nobody listens there (yet).
            Ok(socket) => drop(socket.send(datagram).await),
            Err(e) => eprintln!("cannot reach {}: {e}", self.outlets.forward),
        }
    }
}

impl Outlets {
    fn new(forward: SocketAddr) -> Self {
        let open = Arc::new(Mutex::new(Table::new(MAX_OUTLETS)));
        Self { forward, open }
    }

    /// The socket of a flow, a new one if necessary.
    fn get(&self, flow: u32, owner: &Owner) -> std::io::Result<Arc<UdpSocket>> {
        let mut open = self.open.lock().unwrap();
        let key = (owner.session, flow);
        if !open.contains(key) {
            // An end numbers its flows starting at random, and goes on with the
            // same ones when it has connected anew.
            let before = open.flows.iter().find_map(|(&key, (outlet, _))| {
                let owned = outlet.owner.lock().unwrap();
                let left = owned.outgoing.is_closed()
                    || owned.ip == owner.ip
                    // Its address may have changed.  It tries for longer than this
                    // before it connects anew.
                    || owned.contact.quiet() >= NO_ANSWER / 2;
                (key.1 == flow && left).then_some(key)
            });
            let outlet = match before.and_then(|key| open.flows.remove(&key)) {
                Some((outlet, _)) => {
                    *outlet.owner.lock().unwrap() = owner.clone();
                    outlet
                }
                None => {
                    let mut opened = self.open(flow, owner);
                    // There may be a limit on open sockets.
                    while opened.is_err() && open.remove_oldest() {
                        opened = self.open(flow, owner);
                    }
                    opened?
                }
            };
            open.insert(key, outlet);
        }
        let outlet = open.touch(key).expect("it is there now");
        Ok(outlet.socket.clone())
    }

    fn open(&self, flow: u32, owner: &Owner) -> std::io::Result<Outlet> {
        let socket = std::net::UdpSocket::bind(any_addr(self.forward))?;
        socket.connect(self.forward)?;
        socket.set_nonblocking(true)?;
        let socket = Arc::new(UdpSocket::from_std(socket)?);
        let owner = Arc::new(Mutex::new(owner.clone()));
        let reader = read_outlet(flow, socket.clone(), owner.clone(), self.open.clone());
        Ok(Outlet {
            socket,
            owner,
            reader: tokio::spawn(reader),
        })
    }
}

async fn read_outlet(
    flow: u32,
    socket: Arc<UdpSocket>,
    owner: Arc<Mutex<Owner>>,
    open: Arc<Mutex<Table<(u64, u32), Outlet>>>,
) {
    let mut buf = vec![0; MAX_DATAGRAM];
    loop {
        // Fails if nobody listens there (yet).
        let Ok(n) = socket.recv(&mut buf).await else {
            sleep(Duration::from_millis(1)).await;
            continue;
        };
        let owner = owner.lock().unwrap().clone();
        // Answers keep a flow in use, too.
        open.lock().unwrap().touch((owner.session, flow));
        // Fails if the other end is gone.  It may come back.
        let _ = owner.outgoing.send(item(flow, &buf[..n])).await;
    }
}

/// Flows in use.
struct Table<K, T> {
    flows: HashMap<K, (T, Instant)>,
    most: usize,
}

impl<K: Copy + Eq + Hash, T> Table<K, T> {
    fn new(most: usize) -> Self {
        Self {
            flows: HashMap::new(),
            most,
        }
    }

    fn contains(&self, flow: K) -> bool {
        self.flows.contains_key(&flow)
    }

    /// What belongs to `flow`, which stays in use.
    fn touch(&mut self, flow: K) -> Option<&T> {
        let (value, used) = self.flows.get_mut(&flow)?;
        *used = Instant::now();
        Some(value)
    }

    /// Add a flow, and remove those that are not in use any more.
    fn insert(&mut self, flow: K, value: T) {
        let now = Instant::now();
        self.flows
            .retain(|_, (_, used)| now.duration_since(*used) < FLOW_IDLE);
        while self.flows.len() >= self.most && self.remove_oldest() {}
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
    use delp::codec::encoder::Encoder;
    use delp::config::EncoderConfig;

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
    async fn sharing_adds_to_the_allowance() {
        // Not if gaps are not to be filled.
        for (kbps, some) in [(8, true), (0, false)] {
            let mut allowance = Allowance::new(kbps);
            allowance.spend(1000 * u64::from(some));
            assert!(!allowance.is_left());
            allowance.save(10);
            assert_eq!(allowance.is_left(), some);
        }
    }

    /// The session from the old address has not ended yet.
    #[tokio::test(start_paused = true)]
    async fn a_flow_stays_with_an_end_whose_address_changes() {
        let outlets = Outlets::new("127.0.0.1:9".parse().unwrap());
        let (outgoing, _open) = mpsc::channel(1);
        // The port of flow 7 of an end that has just connected and is never heard
        // from again.
        let port = |ip: &'static str| {
            let (outlets, outgoing) = (outlets.clone(), outgoing.clone());
            async move {
                let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                let to = socket.local_addr().unwrap();
                let config = EncoderConfig::builder(100).build().unwrap();
                let rate = HybridFecRate::default();
                let encoder = Encoder::new(config, AnyAckPolicy, NoCongestionControl, rate);
                let contact = Sender::new(encoder, socket, to).contact();
                let exit = Exit::new(outlets, ip.parse().unwrap(), contact, outgoing);
                let socket = exit.outlets.get(7, &exit.owner).unwrap();
                socket.local_addr().unwrap().port()
            }
        };
        let first = port("192.0.2.1").await;
        tokio::time::advance(NO_ANSWER).await;
        assert_eq!(port("192.0.2.2").await, first);
        // Another end that happens to use the same number while this one is there.
        assert_ne!(port("192.0.2.3").await, first);
    }

    #[tokio::test(start_paused = true)]
    async fn flows_that_are_not_used_make_room() {
        let mut table = Table::new(MAX_FLOWS);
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
