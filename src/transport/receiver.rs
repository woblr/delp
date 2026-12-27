//! [`FecReceiver`] — receives UDP packets, decodes FEC, delivers symbols, by
//! default in order.
//!
//! Each datagram is dispatched through the [`crate::codec::decoder::Decoder`]
//! state machine.  Recovered source symbols are queued internally and exposed
//! via both a blocking [`FecReceiver::recv_source`] method and a
//! [`futures_core::Stream`] impl for use in async pipelines.
//!
//! Feedback packets are sent back to the encoder automatically whenever the
//! decoder's [`crate::policy::FeedbackPolicy`] requests it.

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
use tokio::time::{sleep_until, Instant, Sleep};
use tracing::debug;

use crate::codec::decoder::{Decoder, DecoderEvent};
use crate::links::Via;
use crate::message::Reassembler;
use crate::pace::FEEDBACK_DELAY;
use crate::policy::{FeedbackPolicy, SourceSymbolId};
use crate::wire::DelpPacket;

use super::channel::Channel;
use super::demux::{self, Link};
use super::monitor::Monitor;
use super::{TransportError, TransportResult};

// ── FecReceiver ───────────────────────────────────────────────────────────

/// Async FEC receiver wrapping a [`Decoder`] over a UDP socket.
///
/// # Generic parameters
///
/// - `P` — [`FeedbackPolicy`]: controls when window-update packets are sent
///   back to the encoder.  A coded packet is answered within
///   [`feedback_delay`](Self::feedback_delay) even if the policy stays silent.
pub struct FecReceiver<P: FeedbackPolicy> {
    decoder: Decoder<P>,
    channel: Channel,
    /// Decoded symbols waiting to be consumed by the caller.
    ready: VecDeque<(SourceSymbolId, Bytes)>,
    messages: Reassembler,
    /// Reusable datagram receive buffer (max UDP payload = 65 507 bytes).
    rx_buf: Vec<u8>,
    /// Connection to the sender half when both share the socket.
    link: Option<Link>,
    /// Moment the decoder's clock counts from.
    epoch: Instant,
    /// See [`Self::feedback_delay`].
    feedback_delay: Option<Duration>,
    /// See [`Self::calm_feedback_interval`].
    calm_interval: Duration,
    /// When to report on a coded packet that no feedback has followed yet.
    report_at: Option<Instant>,
    /// When the last feedback was sent, if it said that nothing was missing and
    /// the sender was not waiting for it.
    calm_since: Option<Instant>,
    /// Whether the last packet was a coded one.
    after_coded: bool,
    /// Whether the last two were.  The sender may be waiting for an answer then.
    sender_waits: bool,
    /// Fires at the next deadline; used by the `Stream` impl.
    timer: Option<Pin<Box<Sleep>>>,
    symbols_lost: u64,
    datagrams_rejected: u64,
}

impl<P: FeedbackPolicy> FecReceiver<P> {
    // ── Construction ─────────────────────────────────────────────────────

    /// Create a new receiver.
    ///
    /// `socket` must already be bound.  `encoder_addr` is the address of
    /// the remote sender; feedback packets are sent there.
    pub fn new(decoder: Decoder<P>, socket: Arc<UdpSocket>, encoder_addr: SocketAddr) -> Self {
        let wait = decoder.config().feedback_wait().unwrap_or_default();
        Self {
            messages: reassembler(&decoder, Reassembler::DEFAULT_MAX_LEN),
            decoder,
            channel: Channel::new(socket, encoder_addr),
            ready: VecDeque::new(),
            rx_buf: vec![0u8; 65536],
            link: None,
            epoch: Instant::now(),
            feedback_delay: Some(FEEDBACK_DELAY.max(wait.saturating_mul(4))),
            calm_interval: Duration::ZERO,
            report_at: None,
            calm_since: None,
            after_coded: false,
            sender_waits: false,
            timer: None,
            symbols_lost: 0,
            datagrams_rejected: 0,
        }
    }

    pub(super) fn with_link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
    }

    #[cfg(feature = "secure")]
    pub(super) fn link(&self) -> Option<&Link> {
        self.link.as_ref()
    }

    pub(super) fn with_channel(mut self, channel: Channel) -> Self {
        self.channel = channel;
        self
    }

    /// Longest time from the arrival of a coded packet to the next feedback
    /// (default: 10 ms, or four times the wait set with
    /// [`gather_feedback`](crate::config::DecoderConfigBuilder::gather_feedback) if that
    /// is longer).  `None` leaves feedback to the [`FeedbackPolicy`].
    ///
    /// The policy only runs when a packet arrives, so it cannot report on the
    /// last ones of a stream.  [`FecSender::flush`](super::FecSender::flush)
    /// relies on this answer.
    pub fn feedback_delay(mut self, delay: Option<Duration>) -> Self {
        self.feedback_delay = delay;
        self
    }

    /// Shortest time between two answers to coded packets while no symbol is
    /// missing (default: none).
    ///
    /// If the sender sends coded packets of its own accord, for example to fill
    /// gaps between symbols, most of the answers tell it nothing new.  With this,
    /// one answers several of them, and the sender learns up to this much later
    /// that symbols have arrived.
    ///
    /// Only [`feedback_delay`](Self::feedback_delay) counts once a symbol is
    /// missing, until the sender was told that none is any more, and for a coded
    /// packet that directly follows another one: then the sender has nothing else
    /// to send and may be waiting for the answer, as
    /// [`FecSender::flush`](super::FecSender::flush) does.
    pub fn calm_feedback_interval(mut self, interval: Duration) -> Self {
        self.calm_interval = interval;
        self
    }

    // ── Receiving ─────────────────────────────────────────────────────────

    /// Wait for and process one UDP datagram, or the next deadline.
    ///
    /// Recovered symbols end up in `ready`; feedback packets are sent back to
    /// the encoder.
    async fn process_one(&mut self) -> TransportResult<()> {
        let deadline = self.deadline();
        let feedback = tokio::select! {
            res = demux::recv(&mut self.link) => self.ingest(&res?.0),
            res = self.channel.recv_from(&mut self.rx_buf) => {
                let (n, src) = res?;
                self.ingest_from_socket(n, src)
            }
            () = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                self.on_deadline()
            }
        };
        for fb in feedback {
            // Best-effort: a lost feedback packet is superseded by the next.  It is
            // small, and the sender depends on it, so it takes every link.
            let _ = self.channel.send(&fb, Via::Both).await;
        }
        Ok(())
    }

    /// When the decoder wants to give up on missing symbols or a report is due,
    /// if at all.
    fn deadline(&self) -> Option<Instant> {
        // One too far away to represent will not be reached either.
        let expiry = self
            .decoder
            .next_deadline()
            .and_then(|at| self.epoch.checked_add(at));
        [expiry, self.report_at].into_iter().flatten().min()
    }

    fn on_deadline(&mut self) -> Vec<Vec<u8>> {
        let events = self.decoder.handle_timeout(self.epoch.elapsed());
        let mut feedback = self.queue(events);
        if self.report_at.is_some_and(|at| at <= Instant::now()) {
            feedback.push(self.decoder.report());
        }
        if !feedback.is_empty() {
            self.on_report();
        }
        feedback
    }

    /// Feedback on the current state is being sent.
    fn on_report(&mut self) {
        self.report_at = None;
        self.calm_since = self.is_calm().then(Instant::now);
    }

    /// Whether the sender learns nothing urgent from feedback.
    fn is_calm(&self) -> bool {
        !self.sender_waits && self.decoder.missing() == 0
    }

    /// When to report on a coded packet that has arrived.
    fn next_report(&self) -> Option<Instant> {
        let soon = Instant::now().checked_add(self.feedback_delay?)?;
        match self.calm_since {
            Some(at) if self.is_calm() => Some(soon.max(at.checked_add(self.calm_interval)?)),
            _ => Some(soon),
        }
    }

    /// Process the first `n` bytes of `rx_buf`.
    fn ingest_from_socket(&mut self, n: usize, src: SocketAddr) -> Vec<Vec<u8>> {
        let mut buf = std::mem::take(&mut self.rx_buf);
        let feedback = match self.channel.open(&mut buf[..n], src) {
            Some(raw) if demux::is_feedback(raw) => {
                // Meant for the sender half, if there is one.
                if let Some(link) = &self.link {
                    link.forward(raw, src);
                }
                Vec::new()
            }
            Some(raw) => self.ingest(raw),
            None => Vec::new(),
        };
        self.rx_buf = buf;
        feedback
    }

    /// Run one datagram through the decoder and queue what it delivers.
    /// Returns the feedback packets to send.
    ///
    /// Anyone can send to a UDP port, so a datagram the decoder rejects is
    /// counted and dropped; it must not end the session.
    fn ingest(&mut self, raw: &[u8]) -> Vec<Vec<u8>> {
        self.decoder.set_time(self.epoch.elapsed());
        let mut coded = false;
        let events = match DelpPacket::parse(raw) {
            Ok(DelpPacket::Source(p)) => self.decoder.handle_source(&p),
            Ok(DelpPacket::Coded(p)) => {
                coded = true;
                self.decoder.handle_coded(&p)
            }
            Ok(DelpPacket::Feedback(_)) => return Vec::new(),
            Err(e) => Err(e),
        };
        match events {
            Ok(events) => {
                self.sender_waits = coded && self.after_coded;
                self.after_coded = coded;
                let feedback = self.queue(events);
                if !feedback.is_empty() {
                    self.on_report();
                } else if (coded || self.report_at.is_some()) && self.decoder.has_started() {
                    // Sooner if a symbol turns out to be missing by now.
                    self.report_at = [self.report_at, self.next_report()]
                        .into_iter()
                        .flatten()
                        .min();
                }
                feedback
            }
            Err(error) => {
                debug!(%error, "rejected datagram");
                self.datagrams_rejected += 1;
                Vec::new()
            }
        }
    }

    /// Queue delivered symbols and return the feedback packets to send.
    fn queue(&mut self, events: Vec<DecoderEvent>) -> Vec<Vec<u8>> {
        self.channel.monitor.on_received(self.decoder.stats());
        let mut feedback = Vec::new();
        for ev in events {
            match ev {
                DecoderEvent::SourceReady { id, data } => self.ready.push_back((id, data)),
                DecoderEvent::SendFeedback(fb) => feedback.push(fb),
                DecoderEvent::UnrecoverableGap { count, .. } => {
                    self.symbols_lost += u64::from(count);
                }
            }
        }
        feedback
    }

    /// Receive the next delivered source symbol, waiting as long as necessary.
    ///
    /// Symbols are delivered in strictly ascending ID order.  A jump in the IDs
    /// means the symbols in between could not be recovered; see also
    /// [`Self::symbols_lost`].  Unless the decoder is
    /// [`unordered`](crate::config::DecoderConfigBuilder::unordered): then they
    /// may still come.
    pub async fn recv_source(&mut self) -> TransportResult<(SourceSymbolId, Bytes)> {
        loop {
            if let Some(sym) = self.ready.pop_front() {
                return Ok(sym);
            }
            self.process_one().await?;
        }
    }

    /// Receive the next message sent with
    /// [`send_message`](super::FecSender::send_message) or
    /// [`send_messages`](super::FecSender::send_messages), waiting as long as
    /// necessary.
    ///
    /// Messages arrive in order, or each as soon as it is complete if the decoder
    /// is [`unordered`](crate::config::DecoderConfigBuilder::unordered).  One that lacks a symbol that could not be
    /// recovered is left out.  Can be cancelled at any time without losing
    /// anything.
    pub async fn recv_message(&mut self) -> TransportResult<Bytes> {
        loop {
            if let Some(message) = self.messages.pop() {
                return Ok(message);
            }
            while let Some((id, symbol)) = self.ready.pop_front() {
                if let Some(message) = self.messages.push(id, &symbol) {
                    return Ok(message);
                }
            }
            self.messages.settle(self.decoder.next_delivery_id());
            self.process_one().await?;
        }
    }

    /// Longest message to accept, in bytes (default: 16 MiB).  Longer ones are
    /// left out.
    pub fn max_message_len(mut self, len: usize) -> Self {
        self.messages = reassembler(&self.decoder, len);
        self
    }

    /// Non-blocking: return a symbol if one is already decoded, without
    /// waiting for more network data.
    pub fn try_recv_source(&mut self) -> Option<(SourceSymbolId, Bytes)> {
        self.ready.pop_front()
    }

    // ── Accessors ─────────────────────────────────────────────────────────

    pub fn decoder(&self) -> &Decoder<P> {
        &self.decoder
    }
    pub fn decoder_mut(&mut self) -> &mut Decoder<P> {
        &mut self.decoder
    }
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.channel.socket
    }
    /// Where feedback goes.  May change if the ends share a key: see
    /// [`FecSender::remote`](super::FecSender::remote).
    pub fn encoder_addr(&self) -> SocketAddr {
        self.channel.remote()
    }

    /// Shows what was received and recovered, also while this is busy elsewhere.  In
    /// a [`DelpSession`](super::DelpSession), also what was sent.
    pub fn monitor(&self) -> Monitor {
        self.channel.monitor.clone()
    }

    /// How many decoded symbols are queued and waiting for the caller.
    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }

    /// Symbols given up on so far, because the sender can no longer code for
    /// them or because they were not recovered within
    /// [`max_wait`](crate::config::DecoderConfigBuilder::max_wait).
    pub fn symbols_lost(&self) -> u64 {
        self.symbols_lost
    }

    /// Datagrams dropped so far because they were malformed or did not match
    /// the decoder's configuration.  If this grows while nothing is delivered,
    /// the two ends probably disagree on symbol size or field.  If the ends share
    /// a key, this includes what was not sealed with it and repeated datagrams.
    pub fn datagrams_rejected(&self) -> u64 {
        self.datagrams_rejected + self.channel.rejected()
    }
}

impl<P: FeedbackPolicy> FecReceiver<P> {
    /// Ready once the next deadline has passed.
    fn poll_deadline(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let Some(at) = self.deadline() else {
            return Poll::Pending;
        };
        let timer = self.timer.get_or_insert_with(|| Box::pin(sleep_until(at)));
        if timer.deadline() != at {
            timer.as_mut().reset(at);
        }
        ready!(timer.as_mut().poll(cx));
        self.timer = None;
        Poll::Ready(())
    }
}

fn reassembler<P: FeedbackPolicy>(decoder: &Decoder<P>, max_len: usize) -> Reassembler {
    if decoder.config().unordered() {
        Reassembler::unordered(max_len)
    } else {
        Reassembler::new(max_len)
    }
}

// ── futures_core::Stream ──────────────────────────────────────────────────
//
// Allows FecReceiver to be used as a `Stream<Item = TransportResult<(u32, Bytes)>>`
// in async pipelines (`StreamExt::next`, `pin_mut!`, etc.).

impl<P: FeedbackPolicy + Unpin> futures_core::Stream for FecReceiver<P> {
    type Item = TransportResult<(SourceSymbolId, Bytes)>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(sym) = this.ready.pop_front() {
                return Poll::Ready(Some(Ok(sym)));
            }

            let feedback = if let Poll::Ready(res) = demux::poll_recv(&mut this.link, cx) {
                match res {
                    Ok((raw, _src)) => this.ingest(&raw),
                    Err(e) => return Poll::Ready(Some(Err(TransportError::Io(e)))),
                }
            } else {
                let mut buf = ReadBuf::new(&mut this.rx_buf);
                match this.channel.poll_recv_from(cx, &mut buf) {
                    Poll::Pending => {
                        ready!(this.poll_deadline(cx));
                        this.on_deadline()
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(TransportError::Io(e)))),
                    Poll::Ready(Ok(src)) => {
                        let n = buf.filled().len();
                        this.ingest_from_socket(n, src)
                    }
                }
            };
            for fb in feedback {
                // Best-effort: a lost feedback packet is superseded by the next.
                let _ = this.channel.try_send(&fb, Via::Both);
            }
        }
    }
}
