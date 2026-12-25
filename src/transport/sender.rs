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
use crate::policy::defaults::HybridFecRate;
use crate::policy::{
    CongestionControl, FecRateController, ReceiverId, SourceSymbolId, WindowPolicy,
};
use crate::wire::feedback::FeedbackPacket;

use super::demux::{self, Link};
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
    path: Path,
}

/// What [`FecSender::flush`] needs to know about the way to the receiver.
struct Path {
    /// Source symbols not acknowledged yet, and when they were sent.
    sent_at: VecDeque<(SourceSymbolId, Instant)>,
    /// When the latest coded packets were sent.
    coded_at: VecDeque<Instant>,
    /// Shortest time from sending a symbol to its acknowledgment.  Not an
    /// average: a symbol that was lost and recovered later takes far longer.
    min_rtt: Option<Duration>,
    /// When the latest packet was sent.
    last_send: Instant,
    /// Equations the receiver holds for symbols it is missing.
    unused: usize,
}

impl Path {
    /// Packets of a kind timed at most.  Without feedback nothing else removes
    /// them.
    const MAX_TIMED: usize = 1024;

    fn new() -> Self {
        Self {
            sent_at: VecDeque::new(),
            coded_at: VecDeque::new(),
            min_rtt: None,
            last_send: Instant::now(),
            unused: 0,
        }
    }

    fn on_source(&mut self, id: SourceSymbolId) {
        if self.sent_at.len() >= Self::MAX_TIMED {
            self.sent_at.pop_front();
        }
        self.last_send = Instant::now();
        self.sent_at.push_back((id, self.last_send));
    }

    fn on_coded(&mut self) {
        if self.coded_at.len() >= Self::MAX_TIMED {
            self.coded_at.pop_front();
        }
        self.last_send = Instant::now();
        self.coded_at.push_back(self.last_send);
    }

    fn on_feedback(&mut self, fp: &FeedbackPacket) {
        self.unused = fp.nb_not_used_coded as usize;
        // The newest symbol received is the one that was in flight last.
        let Some(high) = fp.acked_ids().last().or(fp.first_src_id.checked_sub(1)) else {
            return;
        };
        while let Some(&(id, at)) = self.sent_at.front().filter(|&&(id, _)| id <= high) {
            self.sent_at.pop_front();
            if id == high {
                let rtt = at.elapsed();
                self.min_rtt = Some(self.min_rtt.map_or(rtt, |min| min.min(rtt)));
            }
        }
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
        let sources = self.sent_at.iter().filter(|&&(_, at)| at > seen).count();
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
/// Longest time between coded packets while flushing.
const MAX_WAIT: Duration = Duration::from_secs(1);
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
            path: Path::new(),
        }
    }

    pub(super) fn with_link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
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
        for raw in self.encode(data)? {
            self.socket.send_to(&raw, self.remote).await?;
        }
        Ok(())
    }

    /// The packets to send for one source symbol, which is taken as sent now.
    fn encode(&mut self, data: Bytes) -> TransportResult<impl Iterator<Item = Vec<u8>>> {
        let id = self.encoder.next_source_id();
        let packets = self.encoder.submit_source(data)?;
        self.path.on_source(id);
        for _ in 1..packets.len() {
            self.path.on_coded();
        }
        Ok(packets.into_iter().map(|pkt| match pkt {
            EncoderOutput::Source(b) | EncoderOutput::Coded(b) => b,
        }))
    }

    /// Attempt to generate and send one additional coded packet.
    ///
    /// Returns `Ok(true)` if a coded packet was sent, `Ok(false)` if the
    /// window is empty, and `Err` on exhaustion or socket failure.
    pub async fn send_coded(&mut self) -> TransportResult<bool> {
        self.path.on_coded();
        match self.encoder.generate_coded()? {
            None => Ok(false),
            Some(EncoderOutput::Coded(raw)) => {
                self.socket.send_to(&raw, self.remote).await?;
                Ok(true)
            }
            Some(EncoderOutput::Source(raw)) => {
                self.socket.send_to(&raw, self.remote).await?;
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

            if flush.packet.is_none() && flush.owed > 0 && self.encoder.can_send() {
                flush.owed -= 1;
                if let Some(EncoderOutput::Coded(raw)) = self.encoder.generate_coded()? {
                    flush.packet = Some(raw);
                }
            }
            if let Some(raw) = &flush.packet {
                if let Poll::Ready(res) = self.socket.poll_send_to(cx, raw, self.remote) {
                    res?;
                    flush.packet = None;
                    self.path.on_coded();
                    continue;
                }
            }

            let wake = if flush.owed > 0 {
                now + CC_RETRY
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
    pending: VecDeque<Vec<u8>>,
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
        while let Some(pkt) = self.pending.front() {
            ready!(self.inner.socket.poll_send_to(cx, pkt, self.inner.remote))?;
            self.pending.pop_front();
            self.inner.path.last_send = Instant::now();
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

            let enc = &this.inner.encoder;
            let window_full = enc.config().backpressure() == BackpressureMode::Reject
                && enc.window_size() >= enc.window_capacity();
            if !window_full && enc.can_send() {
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
                    this.pending.push_back(raw);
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
            path.on_feedback(&fp);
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
