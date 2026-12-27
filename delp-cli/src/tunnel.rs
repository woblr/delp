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
//!
//! The connecting end may have two links to the serving end, for example Wi-Fi and
//! a mobile network.  It takes care of both; the other end learns of them by itself.

use std::collections::HashMap;
use std::future::{pending, Future};
use std::hash::Hash;
use std::io;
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
use delp::links::Spread;
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{
    Contact, DelpSession, FecReceiver, FecSender, LinkStats, LinkTraffic, Monitor, SecondLink,
    SessionStats, TransportError, TransportResult,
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
/// If nobody answers over the first link for this long, call over the second, too.
const HEAD_START: Duration = Duration::from_millis(500);
/// Open the socket of a second link anew after this long without an answer over it,
/// this often: its interface may have been missing, or have another address now.
const REOPEN: Duration = Duration::from_secs(3);
/// How long a link has to work, or not to, before that is worth telling.
const STEADY: Duration = Duration::from_secs(1);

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
    /// How to use two links if there are two.
    pub spread: Spread,
    /// Consider the other end gone after this long without a message.
    pub silence: Duration,
    /// How often to print what a session does.  Zero for never.
    pub stats_every: Duration,
}

pub enum Role {
    /// Take datagrams at `listen` and carry them to the end that serves, over one
    /// link or two.
    Connect {
        listen: SocketAddr,
        first: Path,
        second: Option<Path>,
    },
    /// Wait for other ends at `bind` and pass their datagrams on to `forward`.
    Serve {
        bind: SocketAddr,
        forward: SocketAddr,
    },
}

/// A link to the end that serves.
#[derive(Debug, Clone)]
pub struct Path {
    /// Where it begins.  `None` to let the system choose.
    pub from: Option<Origin>,
    /// Address of the end that serves.
    pub peer: SocketAddr,
}

/// Where a link begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Addr(IpAddr),
    /// Name of a network interface.
    Interface(String),
}

impl std::str::FromStr for Origin {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if let Ok(ip) = s.parse() {
            return Ok(Self::Addr(ip));
        }
        if cfg!(target_os = "linux") {
            return Ok(Self::Interface(s.to_owned()));
        }
        Err("only the IP address of an interface works on this system, not its name".into())
    }
}

impl Path {
    async fn open(&self) -> io::Result<UdpSocket> {
        let bind = match self.from {
            Some(Origin::Addr(ip)) => (ip, 0).into(),
            _ => any_addr(self.peer),
        };
        let socket = UdpSocket::bind(bind).await?;
        #[cfg(target_os = "linux")]
        if let Some(Origin::Interface(name)) = &self.from {
            socket.bind_device(Some(name.as_bytes()))?;
        }
        Ok(socket)
    }

    async fn call(&self, cfg: &Config) -> TransportResult<Session> {
        let socket = self.open().await?;
        builder(cfg).connect_from(socket, self.peer, ATTEMPT).await
    }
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
        Role::Connect {
            listen,
            ref first,
            ref second,
        } => {
            if let Some(path) = second {
                let fits = match path.from {
                    Some(Origin::Addr(ip)) => ip.is_ipv4() == path.peer.is_ipv4(),
                    _ => true,
                };
                ensure!(
                    fits,
                    "the second link cannot begin at an IPv4 address and lead to an IPv6 one, \
                     or the other way round"
                );
            }
            connect(&cfg, listen, Paths { first, second }).await
        }
        Role::Serve { bind, forward } => serve(cfg, bind, forward).await,
    }
}

/// The ways to the end that serves.
#[derive(Clone, Copy)]
struct Paths<'a> {
    first: &'a Path,
    second: &'a Option<Path>,
}

/// A session, and whether it was begun over the second link.
type Begun = (Session, bool);

impl Paths<'_> {
    /// Begin a session over the first link, or over the second if that is quicker by
    /// far, as the first one may be down.
    async fn call(self, cfg: &Config) -> TransportResult<Begun> {
        let first = async { Ok((self.first.call(cfg).await?, false)) };
        let Some(second) = self.second else {
            return first.await;
        };
        let second = async { Ok((second.call(cfg).await?, true)) };
        sooner(first, second, HEAD_START).await
    }
}

/// The result of `first`, or that of `second` if it succeeds before.  That one begins
/// after `head_start`, or when `first` has failed.  If both fail, why `first` did.
async fn sooner<T, E>(
    first: impl Future<Output = Result<T, E>>,
    second: impl Future<Output = Result<T, E>>,
    head_start: Duration,
) -> Result<T, E> {
    tokio::pin!(first, second);
    let failed = tokio::select! {
        result = &mut first => match result {
            Ok(value) => return Ok(value),
            Err(e) => Some(e),
        },
        () = sleep(head_start) => None,
    };
    if let Some(e) = failed {
        return second.await.map_err(|_| e);
    }
    tokio::select! {
        result = &mut first => match result {
            Ok(value) => Ok(value),
            Err(e) => second.await.map_err(|_| e),
        },
        result = &mut second => match result {
            Ok(value) => Ok(value),
            Err(_) => first.await,
        },
    }
}

/// Ends only if it cannot work.
async fn connect(cfg: &Config, listen: SocketAddr, paths: Paths<'_>) -> anyhow::Result<()> {
    let peer = paths.first.peer;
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
                session = paths.call(cfg) => session,
                // Would be out of date by the time there is a session.
                () = async { while outgoing.recv().await.is_some() {} } => unreachable!(),
            },
        };
        let error = match session {
            Ok((session, over_second)) => {
                println!("connected to {}", session.sender().remote());
                complaint.clear();
                let contact = session.sender().contact();
                let link = session.second_link();
                tokio::select! {
                    error = carry(session, &mut local, &mut outgoing, cfg, over_second) => error,
                    never = keep_second_link(link, paths, over_second) => match never {},
                    session = replace(contact, cfg, paths) => {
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
async fn replace(contact: Contact, cfg: &Config, paths: Paths<'_>) -> Begun {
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
            session = paths.call(cfg) => match session {
                Ok(session) => {
                    // If the links work again, the old one may be about to get its
                    // answer, and it still has what was sent meanwhile.
                    sleep(2 * CHECK).await;
                    if is_cut_off(&contact) {
                        return session;
                    }
                }
                // The old session ends as well if this goes on.
                Err(_) => sleep(RETRY).await,
            },
        }
    }
}

/// Add the link that a session was not begun over to it, and open it anew when it
/// does not work.  Says which links do.
async fn keep_second_link(
    link: TransportResult<SecondLink>,
    paths: Paths<'_>,
    over_second: bool,
) -> Never {
    const CHECK: Duration = Duration::from_millis(100);
    let Some(second) = paths.second else {
        return pending().await;
    };
    let link = match link {
        Ok(link) => link,
        Err(e) => {
            eprintln!("using one link only: {e}");
            return pending().await;
        }
    };
    let (added, names) = if over_second {
        (paths.first, ["second", "first"])
    } else {
        (second, ["first", "second"])
    };

    let mut opened: Option<Instant> = None;
    // Whether the link has ever worked.  If so, `told` is about it.
    let mut answered = false;
    // What went wrong last, not to repeat it.
    let mut complaint = String::new();
    let mut status = Steady::new([true, false]);
    let mut told = [true, false];
    loop {
        let down = !status.now[1] && status.since.elapsed() >= REOPEN;
        if opened.is_none_or(|at| down && at.elapsed() >= REOPEN) {
            let problem = match added.open().await {
                Ok(socket) => {
                    link.open(socket, added.peer);
                    // The first time it had no time to answer.
                    let silent = opened.is_some() && !answered;
                    silent.then(|| "no answer".to_owned())
                }
                Err(e) => Some(e.to_string()),
            };
            opened = Some(Instant::now());
            if let Some(problem) = problem.filter(|p| *p != complaint) {
                eprintln!("{} link: {problem}; still trying", names[1]);
                complaint = problem;
            }
        }
        sleep(CHECK).await;
        status.update(link.working());
        answered |= status.now[1];
        if status.since.elapsed() >= STEADY && status.now != told {
            match status.now {
                [true, true] => {
                    println!("both links work");
                    complaint.clear();
                }
                [false, true] => eprintln!("{} link down, using the other one", names[0]),
                [true, false] => eprintln!("{} link down, using the other one", names[1]),
                // Said elsewhere if it goes on.
                [false, false] => {}
            }
            told = status.now;
        }
    }
}

/// Which links work, and since when that has not changed.
struct Steady {
    now: [bool; 2],
    since: Instant,
}

impl Steady {
    fn new(now: [bool; 2]) -> Self {
        let since = Instant::now();
        Self { now, since }
    }

    fn update(&mut self, now: [bool; 2]) {
        if now != self.now {
            *self = Self::new(now);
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
            let error = carry(session, &mut local, &mut outgoing, &cfg, false).await;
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

/// Run a session until it fails.  Returns why.  `over_second` if this end has begun it
/// over what the user calls the second link.
async fn carry(
    session: Session,
    local: &mut Local,
    outgoing: &mut mpsc::Receiver<Item>,
    cfg: &Config,
    over_second: bool,
) -> TransportError {
    let silence = cfg.silence;
    let batch = if cfg.sharing { BATCH } else { 1 };
    let mut allowance = Allowance::new(cfg.gap_kbps);
    let report = report(
        session.monitor(),
        session.sender().remote(),
        cfg.stats_every,
        over_second,
    );
    let (mut tx, rx) = session.spread(cfg.spread).split();
    let mut rx = rx
        .max_message_len(FLOW_LEN + MAX_DATAGRAM)
        .calm_feedback_interval(CALM_FEEDBACK);
    let result = tokio::select! {
        result = send(&mut tx, outgoing, &mut allowance, silence / 5, batch) => result,
        result = receive(&mut rx, local, silence) => result,
        never = report => match never {},
    };
    match result {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

enum Never {}

/// Print what the session with `remote` does, `every` so often.
async fn report(monitor: Monitor, remote: SocketAddr, every: Duration, over_second: bool) -> Never {
    if every.is_zero() {
        return pending().await;
    }
    let stats = || as_named(monitor.stats(), over_second);
    let mut before = stats();
    loop {
        sleep(every).await;
        let now = stats();
        println!("{remote}  {}", summary(&before, &now, every));
        for line in links(&before, &now, every) {
            println!("{remote}  {line}");
        }
        before = now;
    }
}

/// What has happened between two moments that are `period` apart.
fn summary(before: &SessionStats, now: &SessionStats, period: Duration) -> String {
    let secs = period.as_secs_f64();
    let sent = now.sent.symbols - before.sent.symbols;
    let repair = now.sent.coded_packets - before.sent.coded_packets;
    let kbps = (now.sent.bytes - before.sent.bytes) as f64 * 8.0 / 1000.0 / secs;
    let rtt = now.sent.min_rtt.map_or("?".into(), |rtt| {
        format!("{:.0} ms", rtt.as_secs_f64() * 1000.0)
    });
    let received = now.received.received - before.received.received;
    let recovered = now.received.recovered - before.received.recovered;
    let lost = now.received.lost - before.received.lost;
    let mut line = format!(
        "sent {sent} + {repair} repair, {kbps:.0} kbit/s, link loses {:.1} %, round trip {rtt} | \
         received {received} + {recovered} recovered",
        now.sent.loss_rate * 100.0,
    );
    if recovered > 0 {
        let time = now.received.recovery_time - before.received.recovery_time;
        let ms = time.as_secs_f64() * 1000.0 / recovered as f64;
        line += &format!(" after {ms:.0} ms");
        let times = &now.received.recovery_times;
        let times = times.since(&before.received.recovery_times);
        if let Some(most) = times.quantile(0.99) {
            line += &format!(" (99 % within {:.0} ms)", most.as_secs_f64() * 1000.0);
        }
    }
    line + &format!(", {lost} lost")
}

/// With the links in the order in which the user has given them.
fn as_named(mut stats: SessionStats, over_second: bool) -> SessionStats {
    if over_second {
        stats.links.swap(0, 1);
    }
    stats
}

/// The same for each of two links, or nothing if there is only one.
fn links(before: &SessionStats, now: &SessionStats, period: Duration) -> Vec<String> {
    let unused = |link: &LinkStats| link.sent.datagrams + link.received.datagrams == 0;
    if now.links.iter().any(unused) {
        return Vec::new();
    }
    let traffic = |before: &LinkTraffic, now: &LinkTraffic| {
        let packets = now.datagrams - before.datagrams;
        let kbps = (now.bytes - before.bytes) as f64 * 8.0 / 1000.0 / period.as_secs_f64();
        let loss = now.loss_since(before);
        let loss = loss.map_or("?".into(), |loss| format!("{:.1} %", loss * 100.0));
        format!("{packets} packets, {kbps:.0} kbit/s, {loss} lost")
    };
    let line = |(name, (before, now)): (&str, (&LinkStats, &LinkStats))| {
        let mut line = format!("{name} link: sent {}", traffic(&before.sent, &now.sent));
        // Only the end that has added the second link measures it.
        if let Some(rtt) = now.rtt {
            line += &format!(", round trip {:.0} ms", rtt.as_secs_f64() * 1000.0);
        }
        line + " | received " + &traffic(&before.received, &now.received)
    };
    let both = before.links.iter().zip(&now.links);
    ["first", "second"]
        .into_iter()
        .zip(both)
        .map(line)
        .collect()
}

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

    #[test]
    fn a_summary_is_about_one_period() {
        let mut before = SessionStats::default();
        assert_eq!(
            summary(&before, &before, Duration::from_secs(1)),
            "sent 0 + 0 repair, 0 kbit/s, link loses 0.0 %, round trip ? | \
             received 0 + 0 recovered, 0 lost"
        );
        before.sent.symbols = 100;
        before.sent.bytes = 5000;
        before.received.recovered = 7;
        before.received.recovery_time = Duration::from_millis(700);
        let mut now = before;
        now.sent.symbols += 400;
        now.sent.coded_packets += 50;
        now.sent.bytes += 100_000;
        now.sent.loss_rate = 0.0312;
        now.sent.min_rtt = Some(Duration::from_millis(51));
        now.received.received += 390;
        now.received.recovered += 10;
        now.received.recovery_time += Duration::from_millis(300);
        now.received.lost += 1;
        assert_eq!(
            summary(&before, &now, Duration::from_secs(4)),
            "sent 400 + 50 repair, 200 kbit/s, link loses 3.1 %, round trip 51 ms | \
             received 390 + 10 recovered after 30 ms, 1 lost"
        );
    }

    #[test]
    fn each_of_two_links_has_a_line() {
        let before = SessionStats::default();
        let mut now = before;
        now.links[0].sent.datagrams = 100;
        assert!(links(&before, &now, Duration::from_secs(1)).is_empty());
        now.links[0].sent.bytes = 50_000;
        now.links[0].sent.compared = 80;
        now.links[0].sent.arrived = 72;
        now.links[0].rtt = Some(Duration::from_millis(51));
        now.links[1].received.datagrams = 7;
        now.links[1].received.bytes = 1000;
        now.links[1].received.compared = 7;
        now.links[1].received.arrived = 7;
        assert_eq!(
            links(&before, &now, Duration::from_secs(4)),
            [
                "first link: sent 100 packets, 100 kbit/s, 10.0 % lost, round trip 51 ms | \
                 received 0 packets, 0 kbit/s, ? lost",
                "second link: sent 0 packets, 0 kbit/s, ? lost | \
                 received 7 packets, 2 kbit/s, 0.0 % lost",
            ]
        );
        // The session was begun over the second one, which is its first then.
        let swapped = links(&before, &as_named(now, true), Duration::from_secs(4));
        assert!(swapped[0].starts_with("first link: sent 0 packets"));
        assert!(swapped[1].starts_with("second link: sent 100 packets"));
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

    #[tokio::test(start_paused = true)]
    async fn the_second_call_is_for_when_the_first_does_not_get_through() {
        const HEAD: Duration = Duration::from_millis(500);
        let after = |ms: u64, result: Result<&'static str, &'static str>| async move {
            sleep(Duration::from_millis(ms)).await;
            result
        };
        // Milliseconds and results of the first and the second, and in all.
        for (first, second, ms, result) in [
            ((400, Ok("1")), (0, Ok("2")), 400, Ok("1")),
            ((9000, Ok("1")), (50, Ok("2")), 550, Ok("2")),
            ((600, Ok("1")), (500, Ok("2")), 600, Ok("1")),
            // At once, without waiting for the head start.
            ((10, Err("1")), (50, Ok("2")), 60, Ok("2")),
            ((600, Err("1")), (500, Ok("2")), 1000, Ok("2")),
            ((900, Ok("1")), (50, Err("2")), 900, Ok("1")),
            ((10, Err("1")), (50, Err("2")), 60, Err("1")),
            ((900, Err("1")), (50, Err("2")), 900, Err("1")),
        ] {
            let begin = Instant::now();
            let got = sooner(after(first.0, first.1), after(second.0, second.1), HEAD).await;
            assert_eq!((begin.elapsed().as_millis(), got), (ms, result));
        }
    }

    #[test]
    fn a_link_begins_at_an_address_or_an_interface() {
        let addr = |s: &str| Ok(Origin::Addr(s.parse().unwrap()));
        assert_eq!("192.0.2.1".parse(), addr("192.0.2.1"));
        assert_eq!("2001:db8::1".parse(), addr("2001:db8::1"));
        let name = "wwan0".parse::<Origin>();
        if cfg!(target_os = "linux") {
            assert_eq!(name, Ok(Origin::Interface("wwan0".into())));
        } else {
            assert!(name.is_err());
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
