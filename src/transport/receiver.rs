//! [`FecReceiver`] — receives UDP packets, decodes FEC, delivers symbols in order.
//!
//! Each datagram is dispatched through the [`crate::codec::decoder::Decoder`]
//! state machine.  Recovered source symbols are queued internally and exposed
//! via both a blocking [`FecReceiver::recv_source`] method and a
//! [`futures_core::Stream`] impl for use in async pipelines.
//!
//! Feedback packets are sent back to the encoder automatically whenever the
//! decoder's [`crate::policy::FeedbackPolicy`] requests it.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tracing::debug;

use crate::codec::decoder::{Decoder, DecoderEvent};
use crate::policy::{FeedbackPolicy, SourceSymbolId};
use crate::wire::DelpPacket;

use super::demux::{self, Link};
use super::{TransportError, TransportResult};

// ── FecReceiver ───────────────────────────────────────────────────────────

/// Async FEC receiver wrapping a [`Decoder`] over a UDP socket.
///
/// # Generic parameters
///
/// - `P` — [`FeedbackPolicy`]: controls when window-update packets are sent
///   back to the encoder.
pub struct FecReceiver<P: FeedbackPolicy> {
    decoder: Decoder<P>,
    socket: Arc<UdpSocket>,
    encoder_addr: SocketAddr,
    /// Decoded symbols waiting to be consumed by the caller.
    ready: VecDeque<(SourceSymbolId, Bytes)>,
    /// Reusable datagram receive buffer (max UDP payload = 65 507 bytes).
    rx_buf: Vec<u8>,
    /// Connection to the sender half when both share the socket.
    link: Option<Link>,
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
        Self {
            decoder,
            socket,
            encoder_addr,
            ready: VecDeque::new(),
            rx_buf: vec![0u8; 65536],
            link: None,
            symbols_lost: 0,
            datagrams_rejected: 0,
        }
    }

    pub(super) fn with_link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
    }

    // ── Receiving ─────────────────────────────────────────────────────────

    /// Wait for and process one UDP datagram.
    ///
    /// Recovered symbols end up in `ready`; feedback packets are sent back to
    /// `encoder_addr`.
    async fn process_one(&mut self) -> TransportResult<()> {
        let feedback = tokio::select! {
            (raw, _src) = demux::recv(&mut self.link) => self.ingest(&raw),
            res = self.socket.recv_from(&mut self.rx_buf) => {
                let (n, src) = res?;
                self.ingest_from_socket(n, src)
            }
        };
        for fb in feedback {
            // Best-effort: a lost feedback packet is superseded by the next.
            let _ = self.socket.send_to(&fb, self.encoder_addr).await;
        }
        Ok(())
    }

    /// Process the first `n` bytes of `rx_buf`.
    fn ingest_from_socket(&mut self, n: usize, src: SocketAddr) -> Vec<Vec<u8>> {
        if demux::is_feedback(&self.rx_buf[..n]) {
            // Meant for the sender half, if there is one.
            if let Some(link) = &self.link {
                link.forward(&self.rx_buf[..n], src);
            }
            return Vec::new();
        }
        let buf = std::mem::take(&mut self.rx_buf);
        let feedback = self.ingest(&buf[..n]);
        self.rx_buf = buf;
        feedback
    }

    /// Run one datagram through the decoder and queue what it delivers.
    /// Returns the feedback packets to send.
    ///
    /// Anyone can send to a UDP port, so a datagram the decoder rejects is
    /// counted and dropped; it must not end the session.
    fn ingest(&mut self, raw: &[u8]) -> Vec<Vec<u8>> {
        let events = match DelpPacket::parse(raw) {
            Ok(DelpPacket::Source(p)) => self.decoder.handle_source(&p),
            Ok(DelpPacket::Coded(p)) => self.decoder.handle_coded(&p),
            Ok(DelpPacket::Feedback(_)) => return Vec::new(),
            Err(e) => Err(e),
        };
        let events = match events {
            Ok(events) => events,
            Err(error) => {
                debug!(%error, "rejected datagram");
                self.datagrams_rejected += 1;
                return Vec::new();
            }
        };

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
    /// [`Self::symbols_lost`].
    pub async fn recv_source(&mut self) -> TransportResult<(SourceSymbolId, Bytes)> {
        loop {
            if let Some(sym) = self.ready.pop_front() {
                return Ok(sym);
            }
            self.process_one().await?;
        }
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
        &self.socket
    }
    pub fn encoder_addr(&self) -> SocketAddr {
        self.encoder_addr
    }

    /// How many decoded symbols are queued and waiting for the caller.
    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }

    /// Symbols given up on so far because the sender can no longer code for
    /// them.
    pub fn symbols_lost(&self) -> u64 {
        self.symbols_lost
    }

    /// Datagrams dropped so far because they were malformed or did not match
    /// the decoder's configuration.  If this grows while nothing is delivered,
    /// the two ends probably disagree on symbol size or field.
    pub fn datagrams_rejected(&self) -> u64 {
        self.datagrams_rejected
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

            let feedback = if let Poll::Ready((raw, _src)) = demux::poll_recv(&mut this.link, cx) {
                this.ingest(&raw)
            } else {
                let mut buf = ReadBuf::new(&mut this.rx_buf);
                match this.socket.poll_recv_from(cx, &mut buf) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(TransportError::Io(e)))),
                    Poll::Ready(Ok(src)) => {
                        let n = buf.filled().len();
                        this.ingest_from_socket(n, src)
                    }
                }
            };
            for fb in feedback {
                // Best-effort: a lost feedback packet is superseded by the next.
                let _ = this.socket.try_send_to(&fb, this.encoder_addr);
            }
        }
    }
}
