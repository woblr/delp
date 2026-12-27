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
//! to send for now, and [`FecSender::answer_feedback`] while waiting for symbols
//! that are far apart.
//!
//! If the network is down for a moment, or the system cannot send a packet for
//! another reason that may pass ([`is_temporary`](super::is_temporary)), the packet
//! is lost like one that the link drops, and sending goes on.  Only if no packet was
//! ever sent it is an error, as the address is probably wrong then.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
use crate::links::{Spread, TwoLinks, Via};
use crate::message;
use crate::pace::{PacedGroup, FEEDBACK_DELAY, INITIAL_WAIT, MAX_TIMED, MAX_WAIT};
use crate::policy::defaults::HybridFecRate;
use crate::policy::{
    CongestionControl, FecRateController, ReceiverId, SourceSymbolId, WindowPolicy,
};
use crate::silence::Silence;
use crate::wire::feedback::FeedbackPacket;

use super::channel::Channel;
use super::contact::Contact;
use super::demux::{self, Link};
use super::monitor::Monitor;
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
    channel: Channel,
    /// Stable receiver ID derived from the remote address at the beginning.
    receiver_id: ReceiverId,
    /// Temporary receive buffer — reused across `recv_feedback` calls.
    rx_buf: Vec<u8>,
    /// Connection to the receiver half when both share the socket.
    link: Option<Link>,
    path: Path,
    /// Chooses the link for each packet while there are two.
    links: TwoLinks,
    /// Fires when pacing permits the next packet.
    pause: Option<Pin<Box<Sleep>>>,
    /// Whether the receiver finds all messages in a symbol that several share.
    share: bool,
}

/// What [`FecSender::flush`] needs to know about the way to the receivers.
struct Path {
    /// The time that all others here are relative to.
    epoch: Instant,
    packets: PacedGroup,
    /// When the latest coded packets were sent.
    coded_at: VecDeque<Duration>,
    bytes_sent: u64,
    /// That of the channel.
    contact: Contact,
    /// That of the channel.
    monitor: Monitor,
    /// See [`FecSender::forget_silent_after`].
    silence: Option<Silence>,
}

impl Path {
    fn new(channel: &Channel) -> Self {
        Self {
            epoch: Instant::now(),
            packets: PacedGroup::unpaced(Duration::ZERO),
            coded_at: VecDeque::new(),
            bytes_sent: 0,
            contact: channel.contact.clone(),
            monitor: channel.monitor.clone(),
            silence: None,
        }
    }

    /// A packet was sent, in a datagram of `len` bytes: this source symbol, or a
    /// coded packet.
    fn on_send(&mut self, source: Option<SourceSymbolId>, len: usize) {
        self.bytes_sent += len as u64;
        self.monitor.on_send(source.is_some(), len);
        let now = self.epoch.elapsed();
        self.packets.on_send(source, now);
        if source.is_none() {
            self.contact.on_ask();
            if let Some(silence) = &mut self.silence {
                silence.on_ask();
            }
            if self.coded_at.len() >= MAX_TIMED {
                self.coded_at.pop_front();
            }
            self.coded_at.push_back(now);
        }
    }

    /// Receivers that seem to have left, now that this one has reported.
    fn gone(&mut self, from: ReceiverId) -> Vec<ReceiverId> {
        let now = self.epoch.elapsed();
        let silence = self.silence.as_mut();
        silence.map_or_else(Vec::new, |s| s.on_feedback(from, now))
    }

    /// `missing` symbols are not acknowledged by this receiver after this feedback.
    fn on_feedback(&mut self, from: ReceiverId, fp: &FeedbackPacket, missing: usize) {
        let now = self.epoch.elapsed();
        self.packets.on_feedback(from, fp, missing, now);
    }

    /// See [`PacedGroup::admits`].
    fn admits(&mut self, from: ReceiverId, fp: &FeedbackPacket) -> bool {
        self.packets.admits(from, fp, self.epoch.elapsed())
    }

    /// See [`PacedGroup::leave_out_slowest`].
    fn leave_out_slowest(&mut self) -> Option<ReceiverId> {
        self.packets.leave_out_slowest(self.epoch.elapsed())
    }

    fn last_send(&self) -> Instant {
        self.epoch + self.packets.last_send()
    }

    /// When to send the next packet, if not now.
    fn paced_until(&mut self) -> Option<Instant> {
        // Timers are too coarse to wait for less than a millisecond.
        let at = self.packets.wait(self.epoch.elapsed(), MIN_PAUSE);
        at.map(|at| self.epoch + at)
    }

    /// Coded packets that a receiver still needs, as of `report`, which has just
    /// arrived, beyond those on their way.
    fn needed(&self, report: &Report) -> usize {
        // What was sent since then cannot be reflected in the feedback.
        let Some(seen) = self
            .packets
            .min_rtt_to(report.from)
            .and_then(|rtt| self.epoch.elapsed().checked_sub(rtt))
        else {
            return 0;
        };
        let coded = self.coded_at.iter().rev().take_while(|&&at| at > seen);
        let sources = self.packets.sources_since(report.from, seen);
        let missing = report.missing.saturating_sub(sources + report.unused);
        HybridFecRate::repair_size(missing, report.loss).saturating_sub(coded.count())
    }

    /// How long an answer takes to arrive.
    fn answer_time(&self) -> Duration {
        self.packets
            .longest_rtt()
            .map_or(INITIAL_WAIT, |rtt| rtt * 3 / 2 + 2 * FEEDBACK_DELAY)
    }
}

/// Shortest time to wait for when pacing.
const MIN_PAUSE: Duration = Duration::from_millis(1);
/// Repair packets sent at most in response to one feedback packet.
const MAX_REPAIR: usize = 64;

/// What the feedback of one receiver says about the symbols in the window.
struct Report {
    from: ReceiverId,
    /// Symbols that this receiver has not acknowledged.
    missing: usize,
    /// Equations that it holds for them.
    unused: usize,
    loss: f64,
}

/// Progress of a [`FecSender::flush`].
struct Flush {
    give_up: Option<Instant>,
    /// Coded packets to send as soon as congestion control permits, for each
    /// receiver that needs any.  One packet counts for all of them.
    owed: BTreeMap<ReceiverId, usize>,
    /// Whether to send one that no receiver has asked for.
    probe: bool,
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
            probe: true,
            owed: BTreeMap::new(),
            packet: None,
            patient_until: now + path.answer_time(),
            // Fixed now, while symbols that arrive directly still time the
            // path.  What a flush repairs only looks like a long round trip.
            interval: PROBE_INTERVAL.max(path.packets.longest_rtt().unwrap_or_default() / 4),
            last_heard: now,
            timer: Box::pin(sleep_until(now)),
        }
    }

    /// The latest report of a receiver replaces what it needed before, but not what
    /// others need.
    fn on_report(&mut self, from: ReceiverId, needed: usize) {
        self.last_heard = Instant::now();
        self.probe = false;
        self.owed.insert(from, needed.min(MAX_REPAIR));
    }

    /// Whether a coded packet is to be sent.
    fn owes(&self) -> bool {
        self.probe || self.owed.values().any(|&owed| owed > 0)
    }

    /// A coded packet is being sent, which helps all receivers.
    fn on_coded(&mut self) {
        self.probe = false;
        for owed in self.owed.values_mut() {
            *owed = owed.saturating_sub(1);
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
        let channel = Channel::new(socket, remote);
        Self {
            encoder,
            path: Path::new(&channel),
            channel,
            receiver_id,
            rx_buf: vec![0u8; 65536],
            link: None,
            links: TwoLinks::default(),
            pause: None,
            share: true,
        }
    }

    /// Adjust the sending rate to what the link takes (default: off).
    ///
    /// Measures the bandwidth and the round-trip time and sends no faster than
    /// that, so that packets do not pile up in queues along the way and get
    /// dropped there.  Loss alone does not slow it down; a growing round-trip
    /// time does.  See [`Pacer`](super::Pacer).
    ///
    /// [`send_source`](Self::send_source) and [`send_coded`](Self::send_coded)
    /// then wait as long as necessary and process feedback meanwhile, so there
    /// is no need to call [`recv_feedback`](Self::recv_feedback) between them.
    /// This works on top of the encoder's [`CongestionControl`] policy.
    ///
    /// If several receivers get the packets, the slowest one sets the pace.  Tell the
    /// encoder how many there are
    /// ([`Encoder::expect_receivers`]), or the rate may
    /// rise too far before the last one has been heard from.  See
    /// [`PacedGroup`].
    ///
    /// The receiver has to report the number of packets it received, as
    /// [`FecReceiver`](super::FecReceiver) does.
    pub fn pacing(mut self, on: bool) -> Self {
        let now = self.path.epoch.elapsed();
        self.path.packets.set_pacing(on, now);
        self
    }

    /// With [`pacing`](Self::pacing) and several receivers, leave out those whose links
    /// take fewer packets per second than this, repair included, instead of slowing down
    /// to them (default: 0, for never).
    ///
    /// One that is left out loses what its link cannot take, and nothing is repaired for
    /// it or kept in the window for it.  It counts again once it keeps up.  See
    /// [`PacedGroup::set_min_rate`] for when that is, and
    /// [`left_out`](Self::left_out) for how many there are.
    pub fn min_rate(mut self, packets_per_second: f64) -> Self {
        self.path.packets.set_min_rate(packets_per_second);
        self
    }

    /// How many receivers are left out at the moment because of
    /// [`min_rate`](Self::min_rate).
    pub fn left_out(&self) -> usize {
        self.path.packets.left_out().count()
    }

    /// With several receivers, stop waiting for one that has not answered for `limit`
    /// while others have (default: off).
    ///
    /// With [`AllAckPolicy`](crate::policy::AllAckPolicy) and
    /// [`BackpressureMode::Reject`], one that leaves without a word otherwise holds up
    /// the others for good as soon as the window is full, and
    /// [`flush`](Self::flush) until its time is up.  This calls
    /// [`Encoder::remove_receiver`] for it.
    ///
    /// Only the time in which others answer coded packets counts, and at least 16
    /// answers.  So nobody is removed because the sender itself was cut off for a
    /// while, nor the only receiver there is, nor one that was never heard from (see
    /// [`Encoder::expect_receivers`]).
    ///
    /// One that was cut off alone and comes back is counted again from its next
    /// feedback on, but may have missed symbols for good.  `limit` should be as long as
    /// the longest such outage to get over, and several times the longest round trip
    /// plus the time that receivers take to answer: see
    /// [`FecReceiver::feedback_delay`](super::FecReceiver::feedback_delay), which must
    /// not be `None`, and
    /// [`calm_feedback_interval`](super::FecReceiver::calm_feedback_interval).
    pub fn forget_silent_after(mut self, limit: Duration) -> Self {
        self.path.silence = Some(Silence::new(limit));
        self
    }

    /// How to use two links, if there are two (default: [`Spread::Switch`]).  Concerns
    /// what this end sends; the other end decides for itself.  See
    /// [`DelpSession::add_link`](super::DelpSession::add_link).
    pub fn spread(mut self, spread: Spread) -> Self {
        self.links = TwoLinks::new(spread);
        self
    }

    /// Which link a packet takes that is sent now: this source symbol, or a coded
    /// packet.
    fn way(&mut self, source: Option<SourceSymbolId>) -> Via {
        if !self.channel.routes().two_work() {
            self.links.forget();
            // The channel knows which one works.
            return Via::First;
        }
        let now = self.path.epoch.elapsed();
        match source {
            Some(id) => {
                let before = self.links.doubts();
                let via = self.links.symbol(id, now);
                self.doubt_if_changed(before);
                via
            }
            None => self.links.coded(now),
        }
    }

    /// A link that has lost something or was silent may have failed.  `before` is
    /// what [`TwoLinks::doubts`] was until now.
    fn doubt_if_changed(&self, before: u32) {
        if self.links.doubts() != before {
            self.channel.on_doubt();
        }
    }

    pub(super) fn with_sharing(mut self, on: bool) -> Self {
        self.share = on;
        self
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
        self.path.contact = channel.contact.clone();
        self.path.monitor = channel.monitor.clone();
        self.channel = channel;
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
    /// - [`TransportError::Io`] on socket send failure, unless it may pass: see
    ///   [`is_temporary`](super::is_temporary).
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
            let via = self.way(id);
            let len = self.channel.send(&raw, via).await?;
            self.path.on_send(id, len);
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
    /// as it takes: use a timeout if the receiver may be gone, or
    /// [`Self::forget_silent_after`] if one of several may be.  If a timeout cancels
    /// this in the middle of a message, the receiver drops the message and goes
    /// on with the next one.
    pub async fn send_message(&mut self, message: &[u8]) -> TransportResult<()> {
        let symbol_size = self.encoder.config().symbol_size();
        for symbol in message::split(message, symbol_size)? {
            self.send_when_possible(symbol).await?;
        }
        Ok(())
    }

    /// Send several messages that are there at the same time, in order.  As many
    /// as fit into one symbol, at two bytes each on top of their length, share it,
    /// which takes fewer packets than [`Self::send_message`] for each.
    ///
    /// The other end receives them one by one with
    /// [`recv_message`](super::FecReceiver::recv_message).  A symbol that is lost
    /// for good costs all messages in it.  Returns the number of symbols.
    ///
    /// Versions before this function was added only see the first message in a
    /// symbol.  A session set up with a handshake knows, and then sends each in a
    /// symbol of its own.  Without a handshake, do not use this with such a
    /// receiver.
    ///
    /// Otherwise like [`Self::send_message`], also if it is cancelled: the messages
    /// before that may have been sent.
    pub async fn send_messages<M: AsRef<[u8]>>(
        &mut self,
        messages: &[M],
    ) -> TransportResult<usize> {
        let symbol_size = self.encoder.config().symbol_size();
        let mut sent = 0;
        // Without sharing, each is a group of its own.
        let group = if self.share { messages.len() } else { 1 };
        for messages in messages.chunks(group.max(1)) {
            for symbol in message::split_all(messages, symbol_size)? {
                self.send_when_possible(symbol).await?;
                sent += 1;
            }
        }
        Ok(sent)
    }

    /// Process feedback, wait while the window is full, and send a symbol.
    async fn send_when_possible(&mut self, symbol: Bytes) -> TransportResult<()> {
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
        self.send_source(symbol).await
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
        if !self.path.packets.is_pacing() {
            return Poll::Ready(Ok(()));
        }
        loop {
            while let Poll::Ready(res) = self.poll_feedback(cx) {
                res?;
            }
            follow_encoder(&self.encoder, &mut self.path);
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
                let via = self.way(None);
                let len = self.channel.send(&raw, via).await?;
                self.path.on_send(None, len);
                Ok(true)
            }
        }
    }

    /// For the time `limit`, process feedback as it arrives and send at once the
    /// repair packets that the [`FecRateController`] derives from it.
    ///
    /// Without this, they go along with the next source symbol.  Call it while
    /// waiting for one if they are more than a few milliseconds apart.  Sends no
    /// more packets than otherwise, only sooner.  While the [`CongestionControl`]
    /// policy does not permit sending, repair is left to the next source symbol.
    ///
    /// Can be cancelled at any time, for example in a `select!` that also waits
    /// for more data to send.  Repair that pacing holds back at that moment is
    /// dropped, as if the link had lost it.
    pub async fn answer_feedback(&mut self, limit: Duration) -> TransportResult<()> {
        let end = sleep(limit);
        tokio::pin!(end);
        loop {
            tokio::select! {
                () = &mut end => return Ok(()),
                res = self.wait_feedback() => res?,
            }
            if !self.encoder.can_send() {
                continue;
            }
            for pkt in self.encoder.generate_repair()? {
                let (EncoderOutput::Coded(raw) | EncoderOutput::Source(raw)) = pkt;
                self.pause().await?;
                let via = self.way(None);
                let len = self.channel.send(&raw, via).await?;
                self.path.on_send(None, len);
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
    /// With several receivers, they are as many as the one that lacks most needs,
    /// and this waits for all that the encoder's window waits for.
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
            while let Poll::Ready(res) = self.poll_report(cx) {
                let report = res?;
                flush.on_report(report.from, self.path.needed(&report));
            }
            if self.encoder.window_size() == 0 {
                return Poll::Ready(Ok(true));
            }
            let now = Instant::now();
            if flush.give_up.is_some_and(|at| at <= now) {
                return Poll::Ready(Ok(false));
            }

            follow_encoder(&self.encoder, &mut self.path);
            let paced_until = self.path.paced_until();
            let permitted = paced_until.is_none() && self.encoder.can_send();
            if flush.packet.is_none() && flush.owes() && permitted {
                flush.on_coded();
                if let Some(EncoderOutput::Coded(raw)) = self.encoder.generate_coded()? {
                    flush.packet = Some(raw);
                }
            }
            if let Some(raw) = &flush.packet {
                let via = self.way(None);
                if let Poll::Ready(res) = self.channel.poll_send(cx, raw, via) {
                    let len = res?;
                    flush.packet = None;
                    self.path.on_send(None, len);
                    continue;
                }
            }

            let wake = if flush.owes() {
                paced_until.unwrap_or(now + CC_RETRY)
            } else {
                let silence = now - flush.last_heard;
                // Ever more rarely if the receiver seems to be gone.
                let interval = flush.interval.max(silence / 32).min(MAX_WAIT);
                let mut at = self.path.last_send() + interval;
                if self.encoder.loss_rate() == 0.0 {
                    // Probably nothing is missing.
                    at = at.max(flush.patient_until);
                }
                if at <= now && flush.packet.is_none() {
                    flush.probe = true;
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
        while let Some((raw, src)) = demux::try_recv(&mut self.link)? {
            count += usize::from(self.ingest(&raw, src).is_some());
        }
        loop {
            match self.channel.try_recv_from(&mut self.rx_buf) {
                Ok((n, src)) => {
                    count += usize::from(self.ingest_from_socket(n, src).is_some());
                }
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
                res = demux::recv(&mut self.link) => {
                    let (raw, src) = res?;
                    self.ingest(&raw, src)
                }
                res = self.channel.recv_from(&mut self.rx_buf) => {
                    let (n, src) = res?;
                    self.ingest_from_socket(n, src)
                }
            };
            if processed.is_some() {
                return Ok(());
            }
        }
    }

    /// Poll version of [`Self::wait_feedback`].
    fn poll_feedback(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<()>> {
        self.poll_report(cx).map_ok(|_| ())
    }

    fn poll_report(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<Report>> {
        loop {
            let processed = if let Poll::Ready(res) = demux::poll_recv(&mut self.link, cx) {
                let (raw, src) = res?;
                self.ingest(&raw, src)
            } else {
                let mut buf = ReadBuf::new(&mut self.rx_buf);
                let src = ready!(self.channel.poll_recv_from(cx, &mut buf))?;
                let n = buf.filled().len();
                self.ingest_from_socket(n, src)
            };
            if let Some(report) = processed {
                return Poll::Ready(Ok(report));
            }
        }
    }

    /// Process the first `n` bytes of `rx_buf`.
    fn ingest_from_socket(&mut self, n: usize, src: SocketAddr) -> Option<Report> {
        let raw = self.channel.open(&mut self.rx_buf[..n], src)?;
        if demux::is_feedback(raw) {
            let from = receiver_at(src, &self.channel, self.receiver_id);
            let before = self.links.doubts();
            let processed = ingest_feedback(
                &mut self.encoder,
                &mut self.path,
                &mut self.links,
                raw,
                from,
            );
            self.doubt_if_changed(before);
            processed
        } else {
            // Data for the receiver half, if there is one.
            if let Some(link) = &self.link {
                link.forward(raw, src);
            }
            None
        }
    }

    fn ingest(&mut self, raw: &[u8], src: SocketAddr) -> Option<Report> {
        let from = receiver_at(src, &self.channel, self.receiver_id);
        let before = self.links.doubts();
        let processed = ingest_feedback(
            &mut self.encoder,
            &mut self.path,
            &mut self.links,
            raw,
            from,
        );
        self.doubt_if_changed(before);
        processed
    }

    // ── Accessors ─────────────────────────────────────────────────────────

    pub fn encoder(&self) -> &Encoder<W, C, F> {
        &self.encoder
    }
    pub fn encoder_mut(&mut self) -> &mut Encoder<W, C, F> {
        &mut self.encoder
    }
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.channel.socket
    }
    /// The address of the other end.
    ///
    /// If the ends share a key, it changes when the other end's does, for example
    /// because a NAT has forgotten it or it has moved to another network: the
    /// session goes on with wherever the latest genuine datagram came from.  If there
    /// are two links, this is the address over the first one while that works.
    pub fn remote(&self) -> SocketAddr {
        self.channel.remote()
    }
    pub fn receiver_id(&self) -> ReceiverId {
        self.receiver_id
    }

    /// Tells whether the other end still answers.
    pub fn contact(&self) -> Contact {
        self.path.contact.clone()
    }

    /// Shows what was sent, also while this is busy elsewhere.  In a
    /// [`DelpSession`](super::DelpSession), also what was received.
    pub fn monitor(&self) -> Monitor {
        self.path.monitor.clone()
    }

    /// Bytes in all datagrams sent so far, without IP and UDP headers.
    pub fn bytes_sent(&self) -> u64 {
        self.path.bytes_sent
    }

    /// Datagrams among them that the system could not send, for example because the
    /// network was down, over one link at least.  In a [`DelpSession`](super::DelpSession), this includes
    /// feedback.
    pub fn unsent(&self) -> u64 {
        self.channel.unsent()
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
    /// Which link the first of them takes, if it has been asked for.
    via: Option<Via>,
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
            via: None,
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

    /// See [`FecSender::min_rate`].
    pub fn min_rate(mut self, packets_per_second: f64) -> Self {
        self.inner = self.inner.min_rate(packets_per_second);
        self
    }

    /// See [`FecSender::forget_silent_after`].
    pub fn forget_silent_after(mut self, limit: Duration) -> Self {
        self.inner = self.inner.forget_silent_after(limit);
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
            // Asked for once, not each time that the socket is not ready.
            let via = *self.via.get_or_insert_with(|| self.inner.way(*id));
            let len = ready!(self.inner.channel.poll_send(cx, raw, via))?;
            self.inner.path.on_send(*id, len);
            self.pending.pop_front();
            self.via = None;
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

/// Feed one feedback datagram to the encoder.  Returns `None` if it is
/// malformed; those are dropped, as anyone can send to a UDP port.
fn ingest_feedback<W, C, F>(
    encoder: &mut Encoder<W, C, F>,
    path: &mut Path,
    links: &mut TwoLinks,
    raw: &[u8],
    from: ReceiverId,
) -> Option<Report>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    let fp = FeedbackPacket::parse(raw).ok()?;
    let admitted = path.admits(from, &fp);
    if admitted {
        encoder.handle_feedback(from, &fp);
    }
    for gone in path.gone(from) {
        encoder.remove_receiver(gone);
        path.packets.remove_receiver(gone);
    }
    if !admitted {
        return None;
    }
    let missing = encoder.unacknowledged_by(from);
    path.on_feedback(from, &fp, missing);
    if let Some(slow) = path.leave_out_slowest() {
        // It has been heard from, and will not be again for the encoder.
        encoder.expect_receivers(encoder.expected_receivers().saturating_sub(1));
        encoder.remove_receiver(slow);
    }
    // Not before that: the last receiver that was expected is no late one.
    follow_encoder(encoder, path);
    let min_rtt = path.packets.shortest_rtt();
    path.monitor.on_feedback(encoder.loss_rate(), min_rtt);
    links.on_feedback(&fp, path.epoch.elapsed());
    Some(Report {
        from,
        missing,
        unused: fp.nb_not_used_coded as usize,
        loss: FeedbackPacket::decode_plr(fp.plr_raw),
    })
}

/// Wait for the receivers that the encoder waits for, and not for any that it does not
/// count any more.
fn follow_encoder<W, C, F>(encoder: &Encoder<W, C, F>, path: &mut Path)
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    path.packets.expect_receivers(encoder.expected_receivers());
    // Both are in ascending order.
    if path.packets.receiver_ids().eq(encoder.receiver_ids()) {
        return;
    }
    let known: BTreeSet<_> = encoder.receiver_ids().collect();
    let ids: Vec<_> = path.packets.receiver_ids().collect();
    for id in ids {
        if !known.contains(&id) {
            path.packets.remove_receiver(id);
        }
    }
}

/// Who sent feedback from `src`.  With a key, only the one receiver of the session
/// can have, whatever its address is by now.
fn receiver_at(src: SocketAddr, channel: &Channel, only: ReceiverId) -> ReceiverId {
    if channel.is_sealed() {
        only
    } else {
        addr_to_receiver_id(src)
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

#[cfg(all(test, feature = "secure"))]
mod tests {
    use super::*;
    use crate::config::EncoderConfig;
    use crate::policy::{AnyAckPolicy, NoCongestionControl};

    #[tokio::test]
    async fn doubts_a_link_that_symbols_leave() {
        let bind = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let config = EncoderConfig::builder(8).build().unwrap();
        let encoder = Encoder::new(
            config,
            AnyAckPolicy,
            NoCongestionControl,
            HybridFecRate::default(),
        );
        let (socket, second) = (bind().await, bind().await);
        let remote = bind().await.local_addr().unwrap();
        let mut sender = FecSender::new(encoder, socket, remote);
        let channel = sender.channel.clone();
        channel.routes().add(second, remote);
        channel.routes().on_genuine(1, remote, true, None, false);
        let in_doubt = || async {
            let doubt = timeout(Duration::from_millis(1), channel.doubt.notified());
            doubt.await.is_ok()
        };

        // Far enough apart to tell a loss from a detour.
        for id in 0..3 {
            sender.way(Some(id));
            sleep(Duration::from_millis(5)).await;
        }
        assert!(!in_doubt().await);
        let feedback = |first, above: &[u32]| FeedbackPacket::build(first, 0, 0, 0.0, above);
        let report = sender.ingest(&feedback(1, &[]).serialise(), remote);
        assert!(report.is_some());
        assert!(!in_doubt().await);
        let report = sender.ingest(&feedback(1, &[2]).serialise(), remote);
        assert!(report.is_some());
        assert!(in_doubt().await);

        // Nothing is heard of this one.
        sender.way(Some(3));
        sleep(Duration::from_millis(1100)).await;
        channel.routes().on_genuine(2, remote, false, None, false);
        sender.way(Some(4));
        assert!(in_doubt().await);
    }
}
