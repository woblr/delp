//! [`FecSender`] — encodes source symbols and transmits them over UDP.
//!
//! Each call to [`FecSender::send_source`] encodes one source symbol,
//! dispatches the resulting source + coded packets to the remote address,
//! and returns only when all bytes are on the wire.
//!
//! Feedback packets arriving from the remote decoder are drained via
//! [`FecSender::recv_feedback`].  Call it periodically (e.g. in a `select!`
//! branch) to keep the encoder's window and rate controller up to date.
//!
//! Redundancy is only sent along with source symbols, so nothing repairs the
//! last ones of a stream.  Call [`FecSender::flush`] when there is nothing more
//! to send for now.

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tokio::time::{sleep, sleep_until, timeout, Instant, Sleep};

use crate::codec::encoder::{Encoder, EncoderOutput};
use crate::config::BackpressureMode;
use crate::message;
use crate::policy::defaults::HybridFecRate;
use crate::policy::{
    CongestionControl, FecRateController, ReceiverId, SourceSymbolId, WindowPolicy,
};
use crate::wire::feedback::FeedbackPacket;

use super::demux::{self, Link};
use super::handshake::Greeting;
use super::pace::Pacer;
use super::receiver::FEEDBACK_DELAY;
use super::{TransportError, TransportResult};

// ── FecSender ────────────────────────────────────────────────────────────

/// Async FEC sender wrapping an [`Encoder`] over a UDP socket.
///
/// # Generic parameters
///
/// - `W` — [`WindowPolicy`]: controls which symbols are evicted from the
///   encoding window after acknowledgement.
/// - `C` — [`CongestionControl`]: rate-limits transmission.
/// - `F` — [`FecRateController`]: decides how many coded packets to emit
///   per source packet.
pub struct FecSender<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    encoder: Encoder<W, C, F>,
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    /// Stable receiver ID derived from the remote address.
    receiver_id: ReceiverId,
    /// Temporary receive buffer — reused across `recv_feedback` calls.
    rx_buf: Vec<u8>,
    /// Connection to the receiver half when both share the socket.
    link: Option<Link>,
    /// Present if the session began with a handshake.
    greeting: Option<Greeting>,
    path: Path,
    /// Fires when pacing permits the next packet.
    pause: Option<Pin<Box<Sleep>>>,
}

/// What [`FecSender::flush`] needs to know about the way to the receiver.
struct Path {
    /// Source symbols not acknowledged yet, when they were sent, and how many
    /// packets had been sent by then.
    sent_at: VecDeque<(SourceSymbolId, Instant, u64)>,
    /// When the latest coded packets were sent.
    coded_at: VecDeque<Instant>,
    /// Shortest time from sending a symbol to its acknowledgment.  Not an
    /// average: a symbol that was lost and recovered later takes far longer.
    min_rtt: Option<Duration>,
    /// When the latest packet was sent.
    last_send: Instant,
    /// Equations the receiver holds for symbols it is missing.
    unused: usize,
    /// Packets sent.
    sent: u64,
    /// How many packets had been sent when the newest one that the receiver
    /// reacted to was.  All later ones may be in flight.
    settled: u64,
    /// Times in a row that no feedback came while too much was in flight.
    stalls: u32,
    /// Present if [`FecSender::pacing`] is on.
    pacer: Option<Pacer>,
}

impl Path {
    /// Packets of a kind timed at most.  Without feedback nothing else removes
    /// them.
    const MAX_TIMED: usize = 2048;

    fn new() -> Self {
        Self {
            sent_at: VecDeque::new(),
            coded_at: VecDeque::new(),
            min_rtt: None,
            last_send: Instant::now(),
            unused: 0,
            sent: 0,
            settled: 0,
            stalls: 0,
            pacer: None,
        }
    }

    /// A packet was sent: this source symbol, or a coded packet.
    fn on_send(&mut self, source: Option<SourceSymbolId>) {
        let now = Instant::now();
        self.last_send = now;
        self.sent += 1;
        if let Some(pacer) = &mut self.pacer {
            pacer.on_send(now.into_std());
        }
        if let Some(id) = source {
            if self.sent_at.len() >= Self::MAX_TIMED {
                self.sent_at.pop_front();
            }
            self.sent_at.push_back((id, now, self.sent));
        } else {
            if self.coded_at.len() >= Self::MAX_TIMED {
                self.coded_at.pop_front();
            }
            self.coded_at.push_back(now);
        }
    }

    /// `window` symbols are not acknowledged after this feedback.
    fn on_feedback(&mut self, fp: &FeedbackPacket, window: usize) {
        self.unused = fp.nb_not_used_coded as usize;
        self.stalls = 0;
        // The newest symbol received is the one that was in flight last.
        let mut rtt = None;
        if let Some(high) = fp.acked_ids().last().or(fp.first_src_id.checked_sub(1)) {
            while let Some(&(id, at, nr)) = self.sent_at.front().filter(|&&(id, ..)| id <= high) {
                self.sent_at.pop_front();
                if id == high {
                    rtt = Some(at.elapsed());
                    self.settled = self.settled.max(nr);
                }
            }
        }
        if let Some(rtt) = rtt {
            self.min_rtt = Some(self.min_rtt.map_or(rtt, |min| min.min(rtt)));
        }
        let Some(pacer) = &mut self.pacer else {
            return;
        };
        // With everything acknowledged, nothing in flight matters any more.
        if window == 0 {
            self.settled = self.sent;
        }
        if let Ok(delivered) = fp.cci.as_slice().try_into() {
            let now = Instant::now().into_std();
            let delivered = u32::from_be_bytes(delivered);
            pacer.on_feedback(now, delivered, rtt, self.settled, self.sent);
        }
    }

    /// When to send the next packet, if not now.
    fn paced_until(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let pacer = self.pacer.as_ref()?;
        if (self.sent - self.settled) as f64 >= pacer.max_in_flight() {
            // The receiver may report late, and its report may get lost.
            let wait = pacer
                .smoothed_rtt()
                .map_or(INITIAL_WAIT, |rtt| rtt * 2 + 2 * FEEDBACK_DELAY);
            let at = self.last_send + (wait * (1 << self.stalls.min(4))).min(MAX_WAIT);
            if at > now {
                return Some(at);
            }
            // Whatever was in flight has arrived or is lost.
            self.settled = self.sent;
            self.stalls += 1;
        }
        // Timers are too coarse to wait for less than a millisecond.
        Some(Instant::from_std(pacer.next_send())).filter(|&at| at >= now + MIN_PAUSE)
    }

    /// Coded packets the receiver still needs, as of the feedback that has just
    /// arrived, beyond those on their way.  `window` symbols are not
    /// acknowledged.
    fn needed(&mut self, window: usize, loss: f64) -> usize {
        // What was sent since then cannot be reflected in the feedback.
        let Some(seen) = self.min_rtt.and_then(|rtt| Instant::now().checked_sub(rtt)) else {
            return 0;
        };
        while self.coded_at.front().is_some_and(|&at| at <= seen) {
            self.coded_at.pop_front();
        }
        let sources = self.sent_at.iter().filter(|&&(_, at, _)| at > seen).count();
        let missing = window.saturating_sub(sources + self.unused);
        HybridFecRate::repair_size(missing, loss).saturating_sub(self.coded_at.len())
    }

    /// How long an answer takes to arrive.
    fn answer_time(&self) -> Duration {
        self.min_rtt
            .map_or(INITIAL_WAIT, |rtt| rtt * 3 / 2 + 2 * FEEDBACK_DELAY)
    }
}

/// Wait for an answer while the round-trip time is unknown.
const INITIAL_WAIT: Duration = Duration::from_millis(100);
/// Longest wait for an answer, and longest time between coded packets while
/// flushing.
const MAX_WAIT: Duration = Duration::from_secs(1);
/// What the [`Pacer`] should put down to the receiver rather than to a queue.
/// Less than [`FEEDBACK_DELAY`], which few reports use up: taking all of it into
/// account hides queues that are shorter.
const REPORT_DELAY: Duration = Duration::from_millis(5);
/// Shortest time to wait for when pacing.
const MIN_PAUSE: Duration = Duration::from_millis(1);
/// Repair packets sent at most in response to one feedback packet.
const MAX_REPAIR: usize = 64;

/// Progress of a [`FecSender::flush`].
struct Flush {
    give_up: Option<Instant>,
    /// Coded packets to send as soon as congestion control permits.
    owed: usize,
    /// Encoded, but not accepted by the socket yet.
    packet: Option<Vec<u8>>,
    /// When to start sending at intervals if nothing seems to be missing.
    patient_until: Instant,
    /// Shortest time between coded packets that nobody asked for.
    interval: Duration,
    last_heard: Instant,
    timer: Pin<Box<Sleep>>,
}

impl Flush {
    fn new(limit: Duration, path: &Path) -> Self {
        let now = Instant::now();
        Self {
            // One too far away to represent will not be reached either.
            give_up: now.checked_add(limit),
            // Repairs a single loss at once, and asks for an answer.
            owed: 1,
            packet: None,
            patient_until: now + path.answer_time(),
            // Fixed now, while symbols that arrive directly still time the
            // path.  What a flush repairs only looks like a long round trip.
            interval: PROBE_INTERVAL.max(path.min_rtt.unwrap_or_default() / 4),
            last_heard: now,
            timer: Box::pin(sleep_until(now)),
        }
    }
}

/// A datagram, with the ID of the source symbol if it is one.
type Packet = (Option<SourceSymbolId>, Vec<u8>);

/// How often a blocked congestion controller is asked again while no feedback
/// arrives.
const CC_RETRY: Duration = Duration::from_millis(5);

impl<W, C, F> FecSender<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    // ── Construction ─────────────────────────────────────────────────────

    /// Create a new sender.
    ///
    /// `socket` must already be bound.  `remote` is the destination address
    /// of the decoder.
    pub fn new(encoder: Encoder<W, C, F>, socket: Arc<UdpSocket>, remote: SocketAddr) -> Self {
        let receiver_id = addr_to_receiver_id(remote);
        Self {
            encoder,
            socket,
            remote,
            receiver_id,
            rx_buf: vec![0u8; 65536],
            link: None,
            greeting: None,
            path: Path::new(),
            pause: None,
        }
    }

    /// Adjust the sending rate to what the link takes (default: off).
    ///
    /// Measures the bandwidth and the round-trip time and sends no faster than
    /// that, so that packets do not pile up in queues along the way and get
    /// dropped there.  Loss alone does not slow it down; a growing round-trip
    /// time does.  See [`Pacer`].
    ///
    /// [`send_source`](Self::send_source) and [`send_coded`](Self::send_coded)
    /// then wait as long as necessary and process feedback meanwhile, so there
    /// is no need to call [`recv_feedback`](Self::recv_feedback) between them.
    /// This works on top of the encoder's [`CongestionControl`] policy.
    ///
    /// The receiver has to report the number of packets it received, as
    /// [`FecReceiver`](super::FecReceiver) does.
    pub fn pacing(mut self, on: bool) -> Self {
        self.path.pacer = on.then(|| Pacer::new(Instant::now().into_std(), REPORT_DELAY));
        self
    }

    pub(super) fn with_link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
    }

    pub(super) fn with_greeting(mut self, greeting: Greeting) -> Self {
        self.greeting = Some(greeting);
        self
    }

    /// Pass datagrams on to the receiver half.
    pub(super) fn hand_over(&self, datagrams: &[demux::Datagram]) {
        if let Some(link) = &self.link {
            for (raw, src) in datagrams {
                link.forward(raw, *src);
            }
        }
    }

    // ── Source transmission ───────────────────────────────────────────────

    /// Encode and send one source symbol.
    ///
    /// Emits one `Source` packet plus zero or more `Coded` packets as
    /// determined by the [`FecRateController`].  All packets are sent
    /// before this method returns.
    ///
    /// While the [`CongestionControl`] policy does not permit sending, this
    /// waits, processing feedback as it arrives.
    ///
    /// # Errors
    ///
    /// - [`TransportError::Codec`] if the symbol size does not match the
    ///   encoder configuration, or if the window is full and backpressure
    ///   policy is `Reject`.
    /// - [`TransportError::Io`] on socket send failure.
    pub async fn send_source(&mut self, data: Bytes) -> TransportResult<()> {
        while !self.encoder.can_send() {
            if let Ok(res) = timeout(CC_RETRY, self.wait_feedback()).await {
                res?;
            }
        }
        self.pause().await?;
        for (id, raw) in self.encode(data)? {
            if id.is_none() {
                self.pause().await?;
            }
            self.socket.send_to(&raw, self.remote).await?;
            self.path.on_send(id);
        }
        Ok(())
    }

    /// Send a message of any length, for
    /// [`recv_message`](super::FecReceiver::recv_message) at the other end.
    ///
    /// It takes one symbol for every `symbol_size - 2` bytes, and at least one.
    /// Do not mix this with [`Self::send_source`] in one session.
    ///
    /// Processes feedback by itself.  While the window is full and backpressure
    /// is [`BackpressureMode::Reject`], this waits for the receiver, for as long
    /// as it takes: use a timeout if the receiver may be gone.  If that cancels
    /// this in the middle of a message, the receiver drops the message and goes
    /// on with the next one.
    pub async fn send_message(&mut self, message: &[u8]) -> TransportResult<()> {
        let symbol_size = self.encoder.config().symbol_size();
        for symbol in message::split(message, symbol_size)? {
            self.recv_feedback().await?;
            while self.window_full() {
                // Makes a silent receiver report, and repairs a loss.
                match timeout(PROBE_INTERVAL, self.wait_feedback()).await {
                    Ok(res) => res?,
                    Err(_) => {
                        self.send_coded().await?;
                    }
                }
            }
            self.send_source(symbol).await?;
        }
        Ok(())
    }

    /// Whether the encoder would refuse another symbol.
    fn window_full(&self) -> bool {
        self.encoder.config().backpressure() == BackpressureMode::Reject
            && self.encoder.window_size() >= self.encoder.window_capacity()
    }

    /// Wait until pacing permits the next packet.
    async fn pause(&mut self) -> TransportResult<()> {
        poll_fn(|cx| self.poll_pause(cx)).await
    }

    fn poll_pause(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<()>> {
        if self.path.pacer.is_none() {
            return Poll::Ready(Ok(()));
        }
        loop {
            while let Poll::Ready(res) = self.poll_feedback(cx) {
                res?;
            }
            let Some(at) = self.path.paced_until() else {
                return Poll::Ready(Ok(()));
            };
            let pause = self.pause.get_or_insert_with(|| Box::pin(sleep_until(at)));
            if pause.deadline() != at {
                pause.as_mut().reset(at);
            }
            ready!(pause.as_mut().poll(cx));
        }
    }

    /// The packets to send for one source symbol, the source packet first.
    /// Only that one comes with its ID.
    fn encode(&mut self, data: Bytes) -> TransportResult<impl Iterator<Item = Packet>> {
        let id = self.encoder.next_source_id();
        let packets = self.encoder.submit_source(data)?;
        Ok(packets.into_iter().map(move |pkt| match pkt {
            EncoderOutput::Source(b) => (Some(id), b),
            EncoderOutput::Coded(b) => (None, b),
        }))
    }

    /// Attempt to generate and send one additional coded packet.
    ///
    /// Returns `Ok(true)` if a coded packet was sent, `Ok(false)` if the
    /// window is empty, and `Err` on exhaustion or socket failure.
    pub async fn send_coded(&mut self) -> TransportResult<bool> {
        self.pause().await?;
        match self.encoder.generate_coded()? {
            None => Ok(false),
            Some(EncoderOutput::Coded(raw) | EncoderOutput::Source(raw)) => {
                self.socket.send_to(&raw, self.remote).await?;
                self.path.on_send(None);
                Ok(true)
            }
        }
    }

    /// Repair what has been sent so far until the receiver has acknowledged all
    /// of it, for at most `limit`.
    ///
    /// Call this at the end of a stream or before a pause: the
    /// [`FecRateController`] only adds redundancy to source symbols that are
    /// being sent, so without it the last ones stay lost if they get lost.
    /// Sends one coded packet at once and others at intervals, as either they or
    /// the answers may get lost, plus as many as the receiver turns out to need.
    ///
    /// Returns `true` once the encoder's window is empty.  The receiver also
    /// acknowledges symbols it has given up on, and symbols evicted by
    /// [`BackpressureMode::EvictOldest`] are no longer waited for.  Returns
    /// `false` if `limit` passes first; the symbols stay in the window.
    ///
    /// The receiver only answers while its application is receiving: it has to
    /// go on for a moment after the last symbol.
    ///
    /// Can be cancelled at any time, for example in a `select!` that also waits
    /// for more data to send.
    pub async fn flush(&mut self, limit: Duration) -> TransportResult<bool> {
        let mut flush = Flush::new(limit, &self.path);
        poll_fn(|cx| self.poll_flush_with(&mut flush, cx)).await
    }

    fn poll_flush_with(
        &mut self,
        flush: &mut Flush,
        cx: &mut Context<'_>,
    ) -> Poll<TransportResult<bool>> {
        loop {
            while let Poll::Ready(res) = self.poll_feedback(cx) {
                res?;
                flush.last_heard = Instant::now();
                let window = self.encoder.window_size();
                let needed = self.path.needed(window, self.encoder.loss_rate());
                flush.owed = needed.min(MAX_REPAIR);
            }
            if self.encoder.window_size() == 0 {
                return Poll::Ready(Ok(true));
            }
            let now = Instant::now();
            if flush.give_up.is_some_and(|at| at <= now) {
                return Poll::Ready(Ok(false));
            }

            let paced_until = self.path.paced_until();
            let permitted = paced_until.is_none() && self.encoder.can_send();
            if flush.packet.is_none() && flush.owed > 0 && permitted {
                flush.owed -= 1;
                if let Some(EncoderOutput::Coded(raw)) = self.encoder.generate_coded()? {
                    flush.packet = Some(raw);
                }
            }
            if let Some(raw) = &flush.packet {
                if let Poll::Ready(res) = self.socket.poll_send_to(cx, raw, self.remote) {
                    res?;
                    flush.packet = None;
                    self.path.on_send(None);
                    continue;
                }
            }

            let wake = if flush.owed > 0 {
                paced_until.unwrap_or(now + CC_RETRY)
            } else {
                let silence = now - flush.last_heard;
                // Ever more rarely if the receiver seems to be gone.
                let interval = flush.interval.max(silence / 32).min(MAX_WAIT);
                let mut at = self.path.last_send + interval;
                if self.encoder.loss_rate() == 0.0 {
                    // Probably nothing is missing.
                    at = at.max(flush.patient_until);
                }
                if at <= now && flush.packet.is_none() {
                    flush.owed = 1;
                    continue;
                }
                at.max(now + CC_RETRY)
            };
            let wake = flush.give_up.map_or(wake, |at| at.min(wake));
            flush.timer.as_mut().reset(wake);
            ready!(flush.timer.as_mut().poll(cx));
        }
    }

    // ── Feedback reception ────────────────────────────────────────────────

    /// Non-blocking: drain all pending feedback packets from the socket.
    ///
    /// Call this inside a `tokio::select!` branch or after sending a batch
    /// of packets to keep the encoder's window and rate controller updated.
    ///
    /// Returns the number of feedback packets processed.
    pub async fn recv_feedback(&mut self) -> TransportResult<usize> {
        let mut count = 0;
        while let Some((raw, src)) = demux::try_recv(&mut self.link) {
            count += usize::from(self.ingest(&raw, src));
        }
        loop {
            match self.socket.try_recv_from(&mut self.rx_buf) {
                Ok((n, src)) => count += usize::from(self.ingest_from_socket(n, src)),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
        Ok(count)
    }

    /// Blocking: wait for the next feedback packet and process it.
    ///
    /// Datagrams that are not valid feedback do not end the wait.
    pub async fn wait_feedback(&mut self) -> TransportResult<()> {
        loop {
            let processed = tokio::select! {
                (raw, src) = demux::recv(&mut self.link) => self.ingest(&raw, src),
                res = self.socket.recv_from(&mut self.rx_buf) => {
                    let (n, src) = res?;
                    self.ingest_from_socket(n, src)
                }
            };
            if processed {
                return Ok(());
            }
        }
    }

    /// Poll version of [`Self::wait_feedback`].
    fn poll_feedback(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<()>> {
        loop {
            let processed = if let Poll::Ready((raw, src)) = demux::poll_recv(&mut self.link, cx) {
                self.ingest(&raw, src)
            } else {
                let mut buf = ReadBuf::new(&mut self.rx_buf);
                let src = ready!(self.socket.poll_recv_from(cx, &mut buf))?;
                let n = buf.filled().len();
                self.ingest_from_socket(n, src)
            };
            if processed {
                return Poll::Ready(Ok(()));
            }
        }
    }

    /// Process the first `n` bytes of `rx_buf`.
    fn ingest_from_socket(&mut self, n: usize, src: SocketAddr) -> bool {
        let raw = &self.rx_buf[..n];
        if demux::is_feedback(raw) {
            ingest_feedback(&mut self.encoder, &mut self.path, raw, src)
        } else if Greeting::answer(self.greeting.as_ref(), raw, src, &self.socket) {
            false
        } else {
            // Data for the receiver half, if there is one.
            if let Some(link) = &self.link {
                link.forward(raw, src);
            }
            false
        }
    }

    fn ingest(&mut self, raw: &[u8], src: SocketAddr) -> bool {
        ingest_feedback(&mut self.encoder, &mut self.path, raw, src)
    }

    // ── Accessors ─────────────────────────────────────────────────────────

    pub fn encoder(&self) -> &Encoder<W, C, F> {
        &self.encoder
    }
    pub fn encoder_mut(&mut self) -> &mut Encoder<W, C, F> {
        &mut self.encoder
    }
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }
    pub fn remote(&self) -> SocketAddr {
        self.remote
    }
    pub fn receiver_id(&self) -> ReceiverId {
        self.receiver_id
    }
}

// ── futures_sink::Sink<Bytes> ─────────────────────────────────────────────
//
// Allows FecSender to be used as a `Sink` in a futures pipeline.
// `start_send` encodes and queues packets; `poll_flush` drains the queue
// over the UDP socket.

/// Sink-capable sender wraps [`FecSender`] with a packet queue.
///
/// Use [`SinkSender::new`] and call [`futures_util::SinkExt::send`] to send
/// source symbols through a `Sink<Bytes>` interface.
///
/// The sink processes feedback by itself.  When the encoding window is full
/// and backpressure is [`BackpressureMode::Reject`], it is not ready until the
/// receiver has acknowledged something; meanwhile it keeps sending coded
/// packets so that a lost tail or lost feedback cannot stall it.
///
/// Closing the sink repairs the end of the stream as [`FecSender::flush`] does,
/// for at most [`close_timeout`](Self::close_timeout).  Flushing it only hands
/// the packets to the socket.
pub struct SinkSender<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    inner: FecSender<W, C, F>,
    pending: VecDeque<Packet>,
    /// Running while blocked; sends another coded packet when it fires.
    probe: Option<Pin<Box<Sleep>>>,
    close_timeout: Duration,
    /// Present while closing.
    closing: Option<Flush>,
}

/// Interval between coded packets while the sink waits for feedback.
const PROBE_INTERVAL: Duration = Duration::from_millis(20);

impl<W, C, F> SinkSender<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    pub fn new(encoder: Encoder<W, C, F>, socket: Arc<UdpSocket>, remote: SocketAddr) -> Self {
        Self {
            inner: FecSender::new(encoder, socket, remote),
            pending: VecDeque::new(),
            probe: None,
            close_timeout: Duration::from_secs(1),
            closing: None,
        }
    }

    /// See [`FecSender::pacing`].
    pub fn pacing(mut self, on: bool) -> Self {
        self.inner = self.inner.pacing(on);
        self
    }

    /// How long closing waits for the receiver to acknowledge everything
    /// (default: 1 s).  It succeeds either way; if symbols are left in the
    /// window of `inner().encoder()`, they were not acknowledged in time.
    pub fn close_timeout(mut self, limit: Duration) -> Self {
        self.close_timeout = limit;
        self
    }

    pub fn inner(&self) -> &FecSender<W, C, F> {
        &self.inner
    }

    pub fn into_inner(self) -> FecSender<W, C, F> {
        self.inner
    }
}

impl<W, C, F> SinkSender<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    /// Send all queued packets.
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<()>> {
        while !self.pending.is_empty() {
            ready!(self.inner.poll_pause(cx))?;
            let (id, raw) = &self.pending[0];
            ready!(self.inner.socket.poll_send_to(cx, raw, self.inner.remote))?;
            self.inner.path.on_send(*id);
            self.pending.pop_front();
        }
        Poll::Ready(Ok(()))
    }
}

impl<W, C, F> futures_sink::Sink<Bytes> for SinkSender<W, C, F>
where
    W: WindowPolicy + Unpin,
    C: CongestionControl + Unpin,
    F: FecRateController + Unpin,
{
    type Error = TransportError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        /// Packets queued before the sink insists on flushing.
        const MAX_PENDING: usize = 512;

        let this = self.get_mut();
        loop {
            while let Poll::Ready(res) = this.inner.poll_feedback(cx) {
                res?;
            }
            if this.pending.len() >= MAX_PENDING {
                ready!(this.poll_drain(cx))?;
            }

            if !this.inner.window_full() && this.inner.encoder.can_send() {
                this.probe = None;
                return Poll::Ready(Ok(()));
            }

            // Blocked on the receiver, so it has to see what is queued.
            ready!(this.poll_drain(cx))?;
            let probe = this
                .probe
                .get_or_insert_with(|| Box::pin(sleep(PROBE_INTERVAL)));
            ready!(probe.as_mut().poll(cx));
            this.probe = None;
            if this.inner.encoder.can_send() {
                if let Some(EncoderOutput::Coded(raw)) = this.inner.encoder.generate_coded()? {
                    this.pending.push_back((None, raw));
                }
            }
        }
    }

    fn start_send(mut self: Pin<&mut Self>, data: Bytes) -> Result<(), Self::Error> {
        let packets = self.inner.encode(data)?;
        self.pending.extend(packets);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_drain(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        ready!(this.poll_drain(cx))?;
        let limit = this.close_timeout;
        let path = &this.inner.path;
        let closing = this.closing.get_or_insert_with(|| Flush::new(limit, path));
        ready!(this.inner.poll_flush_with(closing, cx))?;
        this.closing = None;
        Poll::Ready(Ok(()))
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────

/// Feed one feedback datagram to the encoder.  Returns `false` if it is
/// malformed; those are dropped, as anyone can send to a UDP port.
fn ingest_feedback<W, C, F>(
    encoder: &mut Encoder<W, C, F>,
    path: &mut Path,
    raw: &[u8],
    src: SocketAddr,
) -> bool
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    match FeedbackPacket::parse(raw) {
        Ok(fp) => {
            encoder.handle_feedback(addr_to_receiver_id(src), &fp);
            path.on_feedback(&fp, encoder.window_size());
            true
        }
        Err(_) => false,
    }
}

/// Derive a stable `ReceiverId` from a socket address.
///
/// Simple multiplicative hash — not cryptographic, purely for in-process
/// demultiplexing of feedback packets from multiple receivers.
fn addr_to_receiver_id(addr: SocketAddr) -> ReceiverId {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    addr.hash(&mut h);
    h.finish()
}
