//! [`DelpSession`] — bidirectional FEC session over a shared UDP socket.
//!
//! Combines a [`FecSender`] and a [`FecReceiver`] that share a single
//! `Arc<UdpSocket>`.  Call [`DelpSession::split`] to get independent halves
//! that can be driven concurrently in separate `tokio::spawn` tasks.
//!
//! # Topology
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │  Node A                           Node B                │
//! │  DelpSession                      DelpSession           │
//! │  ├─ FecSender ──── UDP ─────────► FecReceiver           │
//! │  │    (encoder)                   (decoder + feedback)  │
//! │  └─ FecReceiver ◄──── UDP ─────── FecSender             │
//! │       (decoder)                   (encoder)             │
//! └─────────────────────────────────────────────────────────┘
//! ```

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::codec::decoder::Decoder;
use crate::codec::encoder::Encoder;
use crate::config::{DecoderConfig, EncoderConfig};
use crate::links::Spread;
use crate::policy::{CongestionControl, FecRateController, FeedbackPolicy, WindowPolicy};

use super::channel::Channel;
use super::demux::{self, Link};
use super::handshake::{shake_hands, Envelope, Established};
use super::{FecReceiver, FecSender, Monitor, TransportResult};
#[cfg(feature = "secure")]
use super::{Listener, SecondLink};

// ── DelpSession ───────────────────────────────────────────────────────────

/// A full-duplex Delp session: sender + receiver over one socket.
pub struct DelpSession<W, C, F, P>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
    P: FeedbackPolicy,
{
    sender: FecSender<W, C, F>,
    receiver: FecReceiver<P>,
    #[cfg(feature = "secure")]
    pub(super) channel: Channel,
    /// Whether the other end knows what to do with a second link.
    #[cfg(feature = "secure")]
    peer_takes_links: bool,
}

impl<W, C, F, P> DelpSession<W, C, F, P>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
    P: FeedbackPolicy,
{
    // ── Construction ─────────────────────────────────────────────────────

    /// Build a session from pre-constructed encoder and decoder.
    ///
    /// The `socket` is wrapped in an `Arc` and shared between sender and
    /// receiver so both halves can use the same OS socket handle without
    /// unsafe aliasing.  Whichever half reads a datagram meant for the other
    /// passes it on, so they may be driven in any order or concurrently.
    pub fn new(
        encoder: Encoder<W, C, F>,
        decoder: Decoder<P>,
        socket: UdpSocket,
        remote: SocketAddr,
    ) -> Self {
        let channel = Channel::new(Arc::new(socket), remote);
        Self::over(encoder, decoder, channel, demux::pair(), remote)
    }

    fn over(
        encoder: Encoder<W, C, F>,
        decoder: Decoder<P>,
        channel: Channel,
        (tx_link, rx_link): (Link, Link),
        remote: SocketAddr,
    ) -> Self {
        let socket = &channel.socket;
        Self {
            sender: FecSender::new(encoder, Arc::clone(socket), remote)
                .with_channel(channel.clone())
                .with_link(tx_link),
            receiver: FecReceiver::new(decoder, Arc::clone(socket), remote)
                .with_channel(channel.clone())
                .with_link(rx_link),
            #[cfg(feature = "secure")]
            channel,
            #[cfg(feature = "secure")]
            peer_takes_links: false,
        }
    }

    /// See [`FecSender::pacing`].
    pub fn pacing(mut self, on: bool) -> Self {
        self.sender = self.sender.pacing(on);
        self
    }

    /// See [`FecSender::spread`].
    pub fn spread(mut self, spread: Spread) -> Self {
        self.sender = self.sender.spread(spread);
        self
    }

    /// Use a second link to the other end, too, for example a mobile network next to
    /// Wi-Fi, so that the session goes on without a pause when one of them fails.
    ///
    /// `socket` has to be bound to the address of the interface that the second link
    /// begins at, or be tied to it in another way; otherwise the system may send
    /// everything over the same one.  `remote` is where the other end can be reached
    /// from there, usually the same address as over the first link.
    ///
    /// Only one end does this, usually the one that called
    /// [`SessionBuilder::connect`].  The other one learns of it by itself, and then
    /// uses both links as well.  How is up to each end: see [`Self::spread`].  The
    /// second link is used once something has come over it.  A link over which nothing
    /// has come for two seconds, or that has failed in one direction only, is left out
    /// until it works again.  What cannot be sent over it counts as lost, whatever the
    /// reason.
    ///
    /// Each end sends a small packet over each link every half second, also while
    /// there is nothing else to send, and sooner after a loss, to find out whether
    /// the link has failed.  Feedback takes both links.  This is not
    /// meant to add up their bandwidths, and [`Self::pacing`] takes the two for one.
    ///
    /// Fails with [`Unsupported`](std::io::ErrorKind::Unsupported) without a
    /// [`key`](SessionBuilder::key), if the other end is a version that does not know
    /// second links, or if the session comes from a [`Listener`]; and with
    /// [`AlreadyExists`](std::io::ErrorKind::AlreadyExists) if there is one already.
    /// Call it before [`Self::split`], within a Tokio runtime; [`Self::second_link`]
    /// is for links that come and go later.
    #[cfg(feature = "secure")]
    pub fn add_link(&mut self, socket: UdpSocket, remote: SocketAddr) -> TransportResult<()> {
        use std::io::{Error, ErrorKind};
        let link = self.second_link()?;
        if self.channel.routes().has_second_socket() {
            let why = "there is a second link already";
            return Err(Error::new(ErrorKind::AlreadyExists, why).into());
        }
        link.open(socket, remote);
        Ok(())
    }

    /// For adding a second link once the session is split, and for replacing it, for
    /// example when its interface has got another address.  Does nothing by itself.
    ///
    /// See [`Self::add_link`], also for when it fails with
    /// [`Unsupported`](std::io::ErrorKind::Unsupported).
    #[cfg(feature = "secure")]
    pub fn second_link(&self) -> TransportResult<SecondLink> {
        use std::io::{Error, ErrorKind};
        let refuse = |kind, why: &str| Err(Error::new(kind, why).into());
        if !self.channel.is_sealed() {
            return refuse(ErrorKind::Unsupported, "a second link requires a key");
        }
        if !self.peer_takes_links {
            let why = "the other end does not know second links";
            return refuse(ErrorKind::Unsupported, why);
        }
        let halves = self.sender.link().zip(self.receiver.link());
        let Some(inlet) = halves.and_then(|(tx, rx)| demux::Inlet::beside(tx, rx)) else {
            let why = "the end that connects has to add the second link";
            return refuse(ErrorKind::Unsupported, why);
        };
        Ok(SecondLink::new(self.channel.clone(), inlet))
    }

    /// Whether there are two links at the moment that both work.
    #[cfg(feature = "secure")]
    pub fn has_two_links(&self) -> bool {
        self.channel.routes().two_work()
    }

    /// Shows what the session has carried and repaired, also after [`Self::split`].
    pub fn monitor(&self) -> Monitor {
        self.sender.monitor()
    }

    // ── Split ─────────────────────────────────────────────────────────────

    /// Consume the session and return independent sender and receiver halves.
    ///
    /// Because both halves share an `Arc<UdpSocket>`, they can safely be
    /// moved to separate `tokio::spawn` tasks:
    ///
    /// ```rust,ignore
    /// let (mut tx, mut rx) = session.split();
    /// tokio::spawn(async move { tx.send_source(data).await.unwrap() });
    /// tokio::spawn(async move { rx.recv_source().await.unwrap()     });
    /// ```
    pub fn split(self) -> (FecSender<W, C, F>, FecReceiver<P>) {
        (self.sender, self.receiver)
    }

    // ── Convenience methods ───────────────────────────────────────────────

    pub fn sender(&self) -> &FecSender<W, C, F> {
        &self.sender
    }
    pub fn sender_mut(&mut self) -> &mut FecSender<W, C, F> {
        &mut self.sender
    }
    pub fn receiver(&self) -> &FecReceiver<P> {
        &self.receiver
    }
    pub fn receiver_mut(&mut self) -> &mut FecReceiver<P> {
        &mut self.receiver
    }
}

// ── Default session builder ───────────────────────────────────────────────

use crate::config::{BackpressureMode, Field, MatrixStrategy};
use crate::policy::defaults::{
    AnyAckPolicy, ConstantFecRate, ConstantFeedbackPolicy, HybridFecRate, LossAwareFeedbackPolicy,
    NoCongestionControl,
};
use crate::{DefaultDecoder, DefaultEncoder};

/// Builder for the most common session configuration.
///
/// Binds a new UDP socket for you and uses default policies: AnyAck, no
/// congestion control, and either a constant FEC rate with periodic feedback
/// ([`build`](Self::build)) or redundancy that follows the measured loss
/// ([`build_adaptive`](Self::build_adaptive)).
///
/// ```rust,ignore
/// let session = SessionBuilder::new()
///     .symbol_size(1024)
///     .window_capacity(32)
///     .fec_rate(1, 2)        // 50 % redundancy
///     .build("0.0.0.0:5000".parse()?, "192.168.1.2:5001".parse()?)
///     .await?;
/// ```
pub struct SessionBuilder {
    symbol_size: usize,
    window_capacity: Option<usize>,
    fec_numer: usize,
    fec_denom: usize,
    field: Field,
    strategy: MatrixStrategy,
    backpressure: BackpressureMode,
    feedback_every: Option<u32>,
    max_wait: Option<Duration>,
    unordered: bool,
    trim: bool,
    max_overhead: Option<f64>,
    envelope: Envelope,
}

impl Default for SessionBuilder {
    fn default() -> Self {
        Self {
            symbol_size: 1024,
            window_capacity: None,
            fec_numer: 1,
            fec_denom: 4,
            field: Field::Gf2_8,
            strategy: MatrixStrategy::Vandermonde,
            backpressure: BackpressureMode::Reject,
            feedback_every: None,
            max_wait: None,
            unordered: false,
            trim: false,
            max_overhead: None,
            envelope: Envelope::Plain,
        }
    }
}

impl SessionBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn symbol_size(mut self, v: usize) -> Self {
        self.symbol_size = v;
        self
    }
    /// Symbols the encoder keeps for repair (default: 32, or 128 with
    /// [`Self::build_adaptive`]).
    pub fn window_capacity(mut self, v: usize) -> Self {
        self.window_capacity = Some(v);
        self
    }
    /// Coded packets per source packets (default: 1 per 4).  Not used by
    /// [`Self::build_adaptive`].
    pub fn fec_rate(mut self, numer: usize, denom: usize) -> Self {
        self.fec_numer = numer;
        self.fec_denom = denom;
        self
    }
    /// Limit the redundancy that an adaptive session adds as data is sent, in coded
    /// packets per source packet (default: no limit).  See
    /// [`HybridFecRate::max_overhead`].  Not used by [`Self::build`], and
    /// [`FecSender::flush`] is not subject to it.
    pub fn max_overhead(mut self, limit: f64) -> Self {
        self.max_overhead = Some(limit);
        self
    }
    pub fn field(mut self, f: Field) -> Self {
        self.field = f;
        self
    }
    pub fn strategy(mut self, s: MatrixStrategy) -> Self {
        self.strategy = s;
        self
    }
    /// What to do when the window is full (default: `Reject`).
    pub fn backpressure(mut self, mode: BackpressureMode) -> Self {
        self.backpressure = mode;
        self
    }
    /// Send feedback after this many received packets (default: 8, or 32 with
    /// [`Self::build_adaptive`], where it only applies while nothing is missing).
    pub fn feedback_every(mut self, n: u32) -> Self {
        self.feedback_every = Some(n);
        self
    }

    /// Deliver what has arrived after at most this long, giving up on missing
    /// symbols before it (default: no limit).  See
    /// [`DecoderConfigBuilder::max_wait`](crate::config::DecoderConfigBuilder::max_wait).
    pub fn max_wait(mut self, limit: Duration) -> Self {
        self.max_wait = Some(limit);
        self
    }

    /// Deliver each symbol, and each message, as soon as it is there, even if
    /// earlier ones are missing (default: `false`).  See
    /// [`DecoderConfigBuilder::unordered`](crate::config::DecoderConfigBuilder::unordered).
    pub fn unordered(mut self, on: bool) -> Self {
        self.unordered = on;
        self
    }

    /// Leave zeros at the end of a symbol out of its packets, so that messages
    /// that do not fill their symbols take less bandwidth (default: `false`).
    /// See [`EncoderConfigBuilder::trim`](crate::config::EncoderConfigBuilder::trim).
    ///
    /// Has no effect if the peer turns out in the handshake of
    /// [`connect`](Self::connect) to be a version that cannot read such packets.
    /// An observer can tell the lengths of short messages from those of the
    /// packets, even with a key.
    pub fn trim(mut self, on: bool) -> Self {
        self.trim = on;
        self
    }

    /// Encrypt and authenticate everything with a key that the peer has to set
    /// too.  Only for [`connect`](Self::connect), as fresh keys for each session
    /// are derived in the handshake; the other functions then fail.
    ///
    /// The key must be 32 bytes from a cryptographic random number generator, not
    /// a password.  Whoever has it can pose as either end from then on, and so read
    /// and forge everything.  They cannot decrypt sessions that were recorded
    /// before they got it: that takes secrets that each end makes for one session
    /// and discards.
    ///
    /// The session goes on if the address of an end changes, as each packet shows
    /// whose it is: answers go to where the latest genuine one came from.  Someone in
    /// between who passes on a packet from another address before it arrives by itself
    /// can thus have them sent there, still encrypted, until the next packet comes.
    ///
    /// Each packet grows by 28 bytes.  Forged, damaged and repeated ones are
    /// dropped.  An observer still sees the times and sizes of packets, and
    /// someone in between can still delay or drop them.
    #[cfg(feature = "secure")]
    pub fn key(mut self, key: [u8; 32]) -> Self {
        self.envelope = Envelope::Sealed(super::secure::SharedKey::new(&key));
        self
    }

    /// Bind a socket for a session without a handshake.
    async fn bind(&self, addr: SocketAddr) -> TransportResult<UdpSocket> {
        if !matches!(self.envelope, Envelope::Plain) {
            let reason = "a session with a key has to be set up with `connect`";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason).into());
        }
        Ok(UdpSocket::bind(addr).await?)
    }

    /// Bind and return a ready-to-use session with a constant FEC rate.
    pub async fn build(
        self,
        bind_addr: SocketAddr,
        remote: SocketAddr,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, ConstantFecRate, ConstantFeedbackPolicy>,
    > {
        let (enc_cfg, dec_cfg) = self.configs(32, 8)?;
        let encoder = DefaultEncoder::with_defaults(enc_cfg);
        let decoder = DefaultDecoder::with_defaults(dec_cfg);
        let socket = self.bind(bind_addr).await?;
        Ok(DelpSession::new(encoder, decoder, socket, remote))
    }

    /// Bind and return a session whose redundancy follows the loss the peer
    /// reports, plus repair of what it is missing: [`HybridFecRate`] and
    /// [`LossAwareFeedbackPolicy`] with their default settings.
    ///
    /// Costs little on a clean link and recovers more than a constant rate on a
    /// lossy one, but it depends on feedback.  Use it on both ends, call
    /// [`FecSender::recv_feedback`] regularly while sending, and make the window
    /// hold more than one round trip's worth of symbols.
    pub async fn build_adaptive(
        self,
        bind_addr: SocketAddr,
        remote: SocketAddr,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>,
    > {
        let (enc_cfg, dec_cfg) = self.configs(128, 32)?;
        let (encoder, decoder) = self.adaptive(enc_cfg, dec_cfg);
        let socket = self.bind(bind_addr).await?;
        Ok(DelpSession::new(encoder, decoder, socket, remote))
    }

    /// Like [`build_adaptive`](Self::build_adaptive), but exchange parameters
    /// with the peer first, which has to call this too.
    ///
    /// The two ends need not be configured alike: what is set here applies to
    /// what this end sends, and its decoder follows the symbol size, the field
    /// and the window that the peer announces.  Only `feedback_every`,
    /// `max_wait` and `unordered` apply to what it receives.
    ///
    /// The ends may start in any order.  Waits for the peer for at most `limit`,
    /// then fails with [`ErrorKind::TimedOut`](std::io::ErrorKind::TimedOut).
    ///
    /// The peer may still be waiting when this returns, if the last packet to it
    /// got lost.  It is answered while this end sends or receives, so do not wait
    /// for the peer by other means before that.
    ///
    /// Without a key (`key`, with the `secure` feature) neither the exchange nor
    /// the session is authenticated: they trust whoever can send from the peer's
    /// address.
    pub async fn connect(
        self,
        bind_addr: SocketAddr,
        remote: SocketAddr,
        limit: Duration,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>,
    > {
        let socket = UdpSocket::bind(bind_addr).await?;
        self.connect_from(socket, remote, limit).await
    }

    /// Like [`connect`](Self::connect), but with a socket that is there already, for
    /// example as it has to be tied to an interface.
    pub async fn connect_from(
        self,
        socket: UdpSocket,
        remote: SocketAddr,
        limit: Duration,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>,
    > {
        let (enc_cfg, _) = self.configs(128, 32)?;
        let established =
            shake_hands(socket, remote, &enc_cfg, limit, self.envelope.clone()).await?;
        self.establish(enc_cfg, established, demux::pair(), remote)
    }

    /// Like [`connect`](Self::connect), but with the first peer that calls that
    /// for this end's address and has the same key, wherever it is.
    /// [`FecSender::remote`] tells its address.
    ///
    /// For an end that cannot know the other's address beforehand, for example
    /// because that is behind a NAT.  Fails without a [`key`](Self::key), which is
    /// what tells the peer from strangers.  Waits for at most `limit`, then fails
    /// with [`ErrorKind::TimedOut`](std::io::ErrorKind::TimedOut).
    #[cfg(feature = "secure")]
    pub async fn accept(
        self,
        bind_addr: SocketAddr,
        limit: Duration,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>,
    > {
        let Envelope::Sealed(key) = self.envelope.clone() else {
            let reason = "accepting a session from any address requires a key";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason).into());
        };
        let (enc_cfg, _) = self.configs(128, 32)?;
        let socket = UdpSocket::bind(bind_addr).await?;
        let (established, remote) = super::handshake::accept(socket, &enc_cfg, limit, key).await?;
        self.establish(enc_cfg, established, demux::pair(), remote)
    }

    /// Like [`accept`](Self::accept), but with any number of peers, all through
    /// one socket.  Fails without a [`key`](Self::key).
    #[cfg(feature = "secure")]
    pub async fn listen(self, bind_addr: SocketAddr) -> TransportResult<Listener> {
        let Envelope::Sealed(key) = self.envelope.clone() else {
            let reason = "accepting sessions from any address requires a key";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason).into());
        };
        let (enc_cfg, _) = self.configs(128, 32)?;
        let socket = UdpSocket::bind(bind_addr).await?;
        Ok(Listener::new(self, enc_cfg, socket, key))
    }

    /// The session after a handshake.
    #[allow(clippy::type_complexity)]
    pub(super) fn establish(
        &self,
        mut enc_cfg: EncoderConfig,
        established: Established,
        links: (Link, Link),
        remote: SocketAddr,
    ) -> TransportResult<
        DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>,
    > {
        let peer = &established.peer;
        enc_cfg.trim &= peer.takes_trimmed;
        let share = peer.takes_shared;
        let mut dec_cfg = DecoderConfig::builder(usize::from(peer.symbol_size))
            .field(peer.field)
            .max_matrix_rows(usize::from(peer.window).max(512))
            .unordered(self.unordered);
        if let Some(limit) = self.max_wait {
            dec_cfg = dec_cfg.max_wait(limit);
        }
        let (encoder, decoder) = self.adaptive(enc_cfg, dec_cfg.build()?);
        let mut session = DelpSession::over(encoder, decoder, established.channel, links, remote);
        session.sender = session.sender.with_sharing(share);
        #[cfg(feature = "secure")]
        {
            session.peer_takes_links = peer.takes_links;
        }
        session.sender.hand_over(&established.early);
        Ok(session)
    }

    /// Encoder and decoder with the policies of [`Self::build_adaptive`].
    #[allow(clippy::type_complexity)]
    fn adaptive(
        &self,
        enc_cfg: EncoderConfig,
        dec_cfg: DecoderConfig,
    ) -> (
        Encoder<AnyAckPolicy, NoCongestionControl, HybridFecRate>,
        Decoder<LossAwareFeedbackPolicy>,
    ) {
        let feedback = match self.feedback_every {
            Some(idle) => LossAwareFeedbackPolicy::new(idle.min(4), idle),
            None => LossAwareFeedbackPolicy::default(),
        };
        let mut rate = HybridFecRate::default();
        if let Some(limit) = self.max_overhead {
            rate = rate.max_overhead(limit);
        }
        let encoder = Encoder::new(enc_cfg, AnyAckPolicy, NoCongestionControl, rate);
        (encoder, Decoder::new(dec_cfg, feedback))
    }

    /// The configurations of both halves, given the defaults that depend on the
    /// policies.
    fn configs(
        &self,
        window: usize,
        feedback_every: u32,
    ) -> TransportResult<(EncoderConfig, DecoderConfig)> {
        let enc_cfg = EncoderConfig::builder(self.symbol_size)
            .window_capacity(self.window_capacity.unwrap_or(window))
            .fec_rate(self.fec_numer, self.fec_denom)
            .field(self.field)
            .matrix_strategy(self.strategy)
            .backpressure(self.backpressure)
            .trim(self.trim)
            .build()?;

        let mut dec_cfg = DecoderConfig::builder(self.symbol_size)
            .field(self.field)
            .feedback_every(self.feedback_every.unwrap_or(feedback_every))
            .unordered(self.unordered);
        if let Some(limit) = self.max_wait {
            dec_cfg = dec_cfg.max_wait(limit);
        }
        Ok((enc_cfg, dec_cfg.build()?))
    }
}
