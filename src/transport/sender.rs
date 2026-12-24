//! [`FecSender`] — encodes source symbols and transmits them over UDP.
//!
//! Each call to [`FecSender::send_source`] encodes one source symbol,
//! dispatches the resulting source + coded packets to the remote address,
//! and returns only when all bytes are on the wire.
//!
//! Feedback packets arriving from the remote decoder are drained via
//! [`FecSender::recv_feedback`].  Call it periodically (e.g. in a `select!`
//! branch) to keep the encoder's window and rate controller up to date.

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout, Sleep};

use crate::codec::encoder::{Encoder, EncoderOutput};
use crate::config::BackpressureMode;
use crate::policy::{CongestionControl, FecRateController, ReceiverId, WindowPolicy};
use crate::wire::feedback::FeedbackPacket;

use super::demux::{self, Link};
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
        let packets = self.encoder.submit_source(data)?;
        for pkt in packets {
            let raw = match pkt {
                EncoderOutput::Source(b) => b,
                EncoderOutput::Coded(b) => b,
            };
            self.socket.send_to(&raw, self.remote).await?;
        }
        Ok(())
    }

    /// Attempt to generate and send one additional coded packet.
    ///
    /// Returns `Ok(true)` if a coded packet was sent, `Ok(false)` if the
    /// window is empty, and `Err` on exhaustion or socket failure.
    pub async fn send_coded(&mut self) -> TransportResult<bool> {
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
            ingest_feedback(&mut self.encoder, raw, src)
        } else {
            // Data for the receiver half, if there is one.
            if let Some(link) = &self.link {
                link.forward(raw, src);
            }
            false
        }
    }

    fn ingest(&mut self, raw: &[u8], src: SocketAddr) -> bool {
        ingest_feedback(&mut self.encoder, raw, src)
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
        }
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
        let packets = self.inner.encoder.submit_source(data)?;
        for pkt in packets {
            let raw = match pkt {
                EncoderOutput::Source(b) => b,
                EncoderOutput::Coded(b) => b,
            };
            self.pending.push_back(raw);
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_drain(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────

/// Feed one feedback datagram to the encoder.  Returns `false` if it is
/// malformed; those are dropped, as anyone can send to a UDP port.
fn ingest_feedback<W, C, F>(encoder: &mut Encoder<W, C, F>, raw: &[u8], src: SocketAddr) -> bool
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    match FeedbackPacket::parse(raw) {
        Ok(fp) => {
            encoder.handle_feedback(addr_to_receiver_id(src), &fp);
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
