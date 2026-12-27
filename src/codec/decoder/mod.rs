pub mod buffer;
mod gather;
mod loss;
pub mod matrix;
mod times;

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};
use core::time::Duration;

use bytes::Bytes;
use tracing::{debug, trace};

use crate::config::DecoderConfig;
use crate::error::{DelpError, Result};
use crate::policy::{DecoderState, FeedbackPolicy, SourceSymbolId};
use crate::wire::{
    coded::CodedPacket,
    common::CommonHeader,
    ev::{MAX_ID_SPAN, MAX_SOURCE_IDS},
    feedback::FeedbackPacket,
    source::SourcePacket,
};
use buffer::SymbolBuffer;
use gather::Gather;
use loss::LossTracker;
use matrix::DecodingMatrix;
pub use times::RecoveryTimes;

// ── Decoder events ────────────────────────────────────────────────────────

/// Events emitted by the decoder after each packet is processed.
///
/// The caller must handle them in the order in which they are returned and should
/// transmit `SendFeedback` packets back to the encoder promptly.
#[derive(Debug, Clone)]
pub enum DecoderEvent {
    /// A source symbol is ready for delivery.
    ///
    /// IDs are emitted in strictly ascending order, unless delivery is
    /// [`unordered`](crate::config::DecoderConfigBuilder::unordered).
    /// Either way each ID is emitted at most once, and never after having been
    /// part of an `UnrecoverableGap`.
    SourceReady { id: SourceSymbolId, data: Bytes },
    /// The decoder requests that the caller send this feedback packet
    /// to the encoder (usually via the reverse path of the same transport).
    SendFeedback(Vec<u8>),
    /// These symbols have been given up on: the encoder's window has advanced
    /// past them, or they held up delivery for longer than
    /// [`max_wait`](crate::config::DecoderConfigBuilder::max_wait).  The
    /// application must decide how to handle missing data (e.g. request
    /// retransmission at a higher level).
    UnrecoverableGap {
        first_missing: SourceSymbolId,
        count: u32,
    },
}

/// What a [`Decoder`] has received so far and made of it.
///
/// `received + recovered + lost` is the number of symbols whose fate is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecoderStats {
    /// Symbols that arrived by themselves.
    pub received: u64,
    /// Symbols obtained from coded packets, as they were lost on the way or late.
    pub recovered: u64,
    /// Symbols given up on.
    pub lost: u64,
    /// How long the recovered ones were missing, added up: from the arrival of the
    /// first symbol after each of them to its recovery.  More than two seconds may
    /// count as two.  Zero if the decoder is not told the time.
    pub recovery_time: Duration,
    /// The same for each of them, to tell how long the worst ones took.
    pub recovery_times: RecoveryTimes,
    /// Valid source packets.  Those beyond `received` were repetitions, or came when
    /// the symbol had been recovered or given up on.
    pub source_packets: u64,
    /// Valid coded packets.
    pub coded_packets: u64,
}

/// Delivered symbols kept for decoding when the encoder's window minimum is
/// unknown.  Comfortably more than a full SACK vector plus a full window, the
/// furthest back a window can reach with one receiver.
const KNOWN_HISTORY: u32 = 4096;

// ── Decoder ───────────────────────────────────────────────────────────────

/// RFC 9407 Delp decoder state machine.
///
/// Generic over [`FeedbackPolicy`] which controls how often feedback
/// (window update) packets are sent back to the encoder.
///
/// The decoder is a pure state machine — no I/O, no threads, no async.
/// Feed packets in (possibly out of order, possibly with gaps) and
/// collect [`DecoderEvent`]s.
pub struct Decoder<P: FeedbackPolicy> {
    config: DecoderConfig,
    buffer: SymbolBuffer,
    matrix: DecodingMatrix,
    /// Known source symbols (received directly + recovered) that a coded
    /// packet may still refer to.
    known: BTreeMap<SourceSymbolId, Bytes>,
    /// Lowest source ID the encoder may still have in its window.
    encoder_win_min: SourceSymbolId,
    loss: LossTracker,
    /// Missing symbols as of the last time that the policy was asked.
    missing_seen: u32,
    feedback_policy: P,
    /// With `gather_feedback`: when to send what the policy has asked for.
    gather: Option<Gather>,
    stats: DecoderStats,
    /// Latest time given by the caller.
    now: Duration,
    /// Symbols in `buffer` in order of arrival, for `max_wait`.  May contain
    /// delivered ones, but not at the front.
    held: VecDeque<(Duration, SourceSymbolId)>,
    /// With unordered delivery: new symbols in `buffer` that are yet to be
    /// delivered.  `buffer` then only keeps track of what is still missing.
    fresh: Vec<(SourceSymbolId, Bytes)>,
    /// See [`Self::has_started`].
    started: bool,
    /// Report on this packet whatever the policy says.
    announce: bool,
}

impl<P: FeedbackPolicy> Decoder<P> {
    // ── Construction ─────────────────────────────────────────────────────

    pub fn new(config: DecoderConfig, feedback_policy: P) -> Self {
        let sym_size = config.symbol_size;
        let field = config.field;
        let max_rows = config.max_matrix_rows;
        Self {
            buffer: SymbolBuffer::new(0),
            matrix: DecodingMatrix::new(field, sym_size, max_rows),
            known: BTreeMap::new(),
            encoder_win_min: 0,
            loss: LossTracker::default(),
            missing_seen: 0,
            feedback_policy,
            gather: config
                .gather_feedback
                .map(|(max, seed)| Gather::new(max, seed)),
            stats: DecoderStats::default(),
            now: Duration::ZERO,
            held: VecDeque::new(),
            fresh: Vec::new(),
            started: !config.join_late,
            announce: false,
            config,
        }
    }

    // ── Public API ────────────────────────────────────────────────────────

    /// Process a received source packet.
    pub fn handle_source(&mut self, pkt: &SourcePacket<'_>) -> Result<Vec<DecoderEvent>> {
        self.check_size(&pkt.header, pkt.payload)?;

        let id = pkt.source_symbol_id;
        trace!(id, "received source packet");
        if !self.started {
            self.start_at(id);
        }
        self.loss.on_source(id, self.now);
        self.stats.source_packets += 1;

        // No coded packet can span further back than this, so anything older
        // has left the encoder's reach even if no coded packet says so.
        self.advance_encoder_window(id.saturating_sub(MAX_ID_SPAN - 1));

        if !self.known.contains_key(&id) {
            let data = Bytes::from(self.padded(pkt.payload).into_owned());
            let recovered = self.matrix.add_known_source(id, &data)?;
            self.stats.received += u64::from(self.store(id, data));
            self.absorb_recovered(recovered);
        }

        Ok(self.finish_packet())
    }

    /// Process a received coded packet.
    pub fn handle_coded(&mut self, pkt: &CodedPacket<'_>) -> Result<Vec<DecoderEvent>> {
        self.check_size(&pkt.header, pkt.payload)?;

        trace!(coded_id = pkt.coded_symbol_id, "received coded packet");
        self.stats.coded_packets += 1;
        if !self.started {
            // It may cover any number of symbols that will never come.
            return Ok(Vec::new());
        }

        let recovered = self
            .matrix
            .add_coded(&pkt.ev, &self.padded(pkt.payload), &self.known)?;

        // A full-window packet starts at the encoder's oldest symbol.  A
        // targeted one says nothing about what else is still in the window.
        if let (false, Some(&first)) = (pkt.header.is_targeted(), pkt.ev.source_ids.first()) {
            self.advance_encoder_window(first);
        }
        self.absorb_recovered(recovered);

        Ok(self.finish_packet())
    }

    /// Tell the decoder the current time, as the time since any fixed moment.
    ///
    /// Call it before each `handle_source` or `handle_coded`, and call
    /// [`Self::handle_timeout`] when [`Self::next_deadline`] is reached without
    /// a packet.  Time never goes backwards; an earlier value is ignored.
    ///
    /// [`max_wait`](crate::config::DecoderConfigBuilder::max_wait) needs it, and
    /// so does telling late symbols from lost ones: without the time, every symbol
    /// that a later one overtakes is reported as missing at once, and the encoder
    /// sends repair for it.
    pub fn set_time(&mut self, now: Duration) {
        self.now = self.now.max(now);
    }

    /// When [`Self::handle_timeout`] has to be called next, on the clock used
    /// for [`Self::set_time`].  `None` if there is nothing to wait for.  Changes
    /// with every packet.
    pub fn next_deadline(&self) -> Option<Duration> {
        let lost = self.late().next().map(|(_, until)| until);
        let report = self.gather.as_ref().and_then(Gather::next_deadline);
        [self.next_expiry(), lost, report]
            .into_iter()
            .flatten()
            .min()
    }

    /// When a symbol will have held up others for `max_wait`.
    fn next_expiry(&self) -> Option<Duration> {
        let &(arrival, _) = self.held.front()?;
        Some(arrival.saturating_add(self.config.max_wait?))
    }

    /// Missing symbols that probably still come, and when each will be taken for
    /// lost.
    fn late(&self) -> impl Iterator<Item = (SourceSymbolId, Duration)> + '_ {
        let next = self.buffer.next_delivery_id;
        let waiting = self.loss.waiting();
        waiting.filter(move |&(id, _)| id >= next && !self.buffer.contains(id))
    }

    /// Give up on the symbols that have held up others for too long as of
    /// `now`, and deliver what was waiting for them.  Report symbols that are too
    /// late to be still on their way, and send feedback that was put off until now.
    ///
    /// Does nothing before [`Self::next_deadline`].
    pub fn handle_timeout(&mut self, now: Duration) -> Vec<DecoderEvent> {
        self.set_time(now);
        let mut events = Vec::new();
        self.expire(&mut events);
        self.loss.settle(self.now);
        // The policy is meant to be asked once per packet otherwise.
        if self.count_missing() > self.missing_seen {
            self.maybe_send_feedback(&mut events);
        } else {
            self.send_gathered(&mut events);
        }
        self.prune();
        events
    }

    // ── Accessors ─────────────────────────────────────────────────────────

    pub fn config(&self) -> &DecoderConfig {
        &self.config
    }
    /// The first symbol that is neither here nor given up on.  With ordered
    /// delivery that is the next one to be delivered.
    pub fn next_delivery_id(&self) -> SourceSymbolId {
        self.buffer.next_delivery_id
    }

    /// `false` only with [`join_late`](crate::config::DecoderConfigBuilder::join_late),
    /// as long as no symbol has arrived.
    ///
    /// Do not send [`Self::feedback`] until then: it would tell the encoder that this
    /// receiver needs the stream from its beginning.
    pub fn has_started(&self) -> bool {
        self.started
    }

    pub fn loss_rate(&self) -> f64 {
        self.loss.loss_rate()
    }
    pub fn packets_received(&self) -> u64 {
        self.stats.source_packets + self.stats.coded_packets
    }
    /// What has arrived, been recovered and been lost so far.
    pub fn stats(&self) -> DecoderStats {
        self.stats
    }

    // ── Internals ────────────────────────────────────────────────────────

    /// Only a packet that says so may be shorter than a symbol: others of the
    /// wrong size come from a sender with a different configuration.
    fn check_size(&self, header: &CommonHeader, payload: &[u8]) -> Result<()> {
        let (expected, actual) = (self.config.symbol_size, payload.len());
        if actual == expected || actual < expected && header.is_trimmed() {
            Ok(())
        } else {
            Err(DelpError::SymbolSizeMismatch { expected, actual })
        }
    }

    /// The payload with the zeros that were left out at its end.
    fn padded<'a>(&self, payload: &'a [u8]) -> Cow<'a, [u8]> {
        if payload.len() == self.config.symbol_size {
            return Cow::Borrowed(payload);
        }
        let mut data = Vec::with_capacity(self.config.symbol_size);
        data.extend_from_slice(payload);
        data.resize(self.config.symbol_size, 0);
        Cow::Owned(data)
    }

    /// The first symbol to arrive has this ID, and those before it are of no interest.
    fn start_at(&mut self, id: SourceSymbolId) {
        debug!(id, "joining the stream");
        self.started = true;
        self.announce = true;
        self.buffer.prune_below(id);
        self.loss.start_at(id);
    }

    fn advance_encoder_window(&mut self, first: SourceSymbolId) {
        self.encoder_win_min = self.encoder_win_min.max(first);
    }

    /// Returns whether the symbol was still wanted.
    fn store(&mut self, id: SourceSymbolId, data: Bytes) -> bool {
        self.known.insert(id, data.clone());
        let copy = self.config.unordered.then(|| data.clone());
        let wanted = self.buffer.insert(id, data);
        if let (true, Some(data)) = (wanted, copy) {
            self.fresh.push((id, data));
        }
        if self.config.max_wait.is_some() && self.buffer.contains(id) {
            self.held.push_back((self.now, id));
        }
        wanted
    }

    fn absorb_recovered(&mut self, recovered: Vec<(SourceSymbolId, Bytes)>) {
        for (id, data) in recovered {
            debug!(id, "recovered source symbol");
            if self.store(id, data) {
                self.stats.recovered += 1;
                let missing = self.loss.missing_for(id, self.now);
                self.stats.recovery_time += missing;
                self.stats.recovery_times.add(missing);
            }
        }
    }

    /// Common tail of packet processing: deliver what is ready, give up on
    /// what the encoder has evicted, report back, and free old state.
    fn finish_packet(&mut self) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        self.drain_to_events(&mut events);
        self.skip_gaps(&mut events);
        self.expire(&mut events);
        self.loss.settle(self.now);
        self.maybe_send_feedback(&mut events);
        self.prune();
        events
    }

    fn drain_to_events(&mut self, events: &mut Vec<DecoderEvent>) {
        let mut deliverable = self.buffer.drain_deliverable();
        if self.config.unordered {
            deliverable = core::mem::take(&mut self.fresh);
        }
        for (id, data) in deliverable {
            events.push(DecoderEvent::SourceReady { id, data });
        }
    }

    /// Step over missing symbols that can no longer be recovered.
    ///
    /// Leaving the encoder's window is not enough for that: equations already
    /// received may still yield the symbol once the symbols that are in the
    /// window have been solved (see `DecoderConfigBuilder::late_recovery`).
    ///
    /// Symbols that did arrive between or after the missing ones are still
    /// delivered, with one `UnrecoverableGap` per run of missing IDs.
    fn skip_gaps(&mut self, events: &mut Vec<DecoderEvent>) {
        loop {
            let first_missing = self.buffer.next_delivery_id;
            if first_missing >= self.encoder_win_min {
                return;
            }
            let buffered = self.buffer.ids_from(first_missing).next();
            let recoverable = if self.config.late_recovery {
                self.matrix
                    .first_recoverable(first_missing, self.encoder_win_min)
            } else {
                None
            };
            let resume = [buffered, recoverable]
                .into_iter()
                .flatten()
                .fold(self.encoder_win_min, SourceSymbolId::min);
            if resume == first_missing {
                return;
            }
            self.skip_to(resume, events);
        }
    }

    /// Give up on everything from the next symbol due up to `resume`, and
    /// deliver what follows.
    fn skip_to(&mut self, resume: SourceSymbolId, events: &mut Vec<DecoderEvent>) {
        let first_missing = self.buffer.next_delivery_id;
        self.stats.lost += u64::from(resume - first_missing);
        events.push(DecoderEvent::UnrecoverableGap {
            first_missing,
            count: resume - first_missing,
        });
        self.buffer.prune_below(resume);
        self.drain_to_events(events);
    }

    /// Step over missing symbols that have held up a later one for `max_wait`.
    fn expire(&mut self, events: &mut Vec<DecoderEvent>) {
        while let Some(&(_, id)) = self.held.front() {
            if id >= self.buffer.next_delivery_id {
                if self.next_expiry().is_none_or(|at| at > self.now) {
                    return;
                }
                while self.buffer.next_delivery_id <= id {
                    let next = self.buffer.next_delivery_id;
                    let buffered = self.buffer.ids_from(next).next();
                    self.skip_to(buffered.unwrap_or(id).min(id), events);
                }
            }
            self.held.pop_front();
        }
    }

    /// Free state that no future packet can need.
    fn prune(&mut self) {
        let next = self.buffer.next_delivery_id;
        // A symbol given up on because of `max_wait` may still be in the
        // encoder's window.  Coded packets go on covering it then, and its
        // equations help to solve them for the symbols after it.
        self.matrix.drop_below(next.min(self.encoder_win_min));

        // Coded packets reach back to the encoder's window minimum, plus some
        // slack for reordered ones.  The second bound applies when no
        // full-window packet ever reports that minimum.
        let floor = self
            .encoder_win_min
            .saturating_sub(MAX_SOURCE_IDS as u32)
            .max(next.saturating_sub(KNOWN_HISTORY));
        while self
            .known
            .first_key_value()
            .is_some_and(|(&id, _)| id < floor)
        {
            self.known.pop_first();
        }
    }

    fn maybe_send_feedback(&mut self, events: &mut Vec<DecoderEvent>) {
        let state = self.make_state();
        self.missing_seen = state.nb_missing_src;
        let wanted =
            self.feedback_policy.should_send_feedback(state) | core::mem::take(&mut self.announce);
        if let Some(gather) = &mut self.gather {
            if wanted {
                let missing = state.nb_missing_src;
                gather.request(missing.saturating_sub(state.nb_not_used_coded), self.now);
            }
            self.send_gathered(events);
        } else if wanted {
            events.push(DecoderEvent::SendFeedback(self.feedback()));
        }
    }

    /// Send feedback that was put off, if it is time.
    fn send_gathered(&mut self, events: &mut Vec<DecoderEvent>) {
        let missing = self.count_missing() > 0;
        let gather = self.gather.as_mut();
        if gather.is_some_and(|gather| gather.is_due(missing, self.now)) {
            events.push(DecoderEvent::SendFeedback(self.report()));
        }
    }

    /// [`Self::feedback`] that is about to be sent.  What was put off because of
    /// [`gather_feedback`](crate::config::DecoderConfigBuilder::gather_feedback) does not
    /// have to follow it then.
    pub fn report(&mut self) -> Vec<u8> {
        if let Some(gather) = &mut self.gather {
            gather.on_report();
        }
        self.feedback()
    }

    /// A feedback packet describing the current state.
    ///
    /// The feedback policy only runs when a packet arrives.  Use this to report
    /// at other times, such as when the sender has gone quiet.
    ///
    /// Its congestion control information is the number of packets received so
    /// far, modulo 2³², in network byte order.
    pub fn feedback(&self) -> Vec<u8> {
        let next = self.buffer.next_delivery_id;
        let acked: Vec<u32> = self
            .buffer
            .ids_from(next)
            .take(FeedbackPacket::MAX_SACK_BYTES * 8)
            .collect();
        let nb_missing = self.count_missing();

        let mut pkt = FeedbackPacket::build(
            next,
            nb_missing,
            self.matrix.rows_from(next) as u32,
            self.loss.loss_rate(),
            &acked,
        );
        pkt.cci = (self.packets_received() as u32).to_be_bytes().to_vec();
        pkt.serialise()
    }

    /// Symbols that are missing in front of one that has arrived, except for those
    /// that are probably only late.
    #[cfg(feature = "async")]
    pub(crate) fn missing(&self) -> u32 {
        self.count_missing()
    }

    fn count_missing(&self) -> u32 {
        let next = self.buffer.next_delivery_id;
        let Some(high) = self.buffer.highest_id().filter(|&high| high >= next) else {
            return 0; // nothing is waiting for an earlier symbol
        };
        let span = high - next + 1;
        // It holds nothing below `next`.
        let buffered = self.buffer.len() as u32;
        span.saturating_sub(buffered + self.late().count() as u32)
    }

    fn make_state(&self) -> DecoderState {
        DecoderState {
            next_delivery_id: self.buffer.next_delivery_id,
            packets_received: self.packets_received(),
            loss_rate: self.loss.loss_rate(),
            nb_missing_src: self.count_missing(),
            nb_not_used_coded: self.matrix.rows_from(self.buffer.next_delivery_id) as u32,
        }
    }
}

// ── Convenience type alias ────────────────────────────────────────────────

use crate::policy::defaults::ConstantFeedbackPolicy;

/// Ready-to-use decoder with sensible defaults.
pub type DefaultDecoder = Decoder<ConstantFeedbackPolicy>;

impl DefaultDecoder {
    /// Feedback is sent every [`DecoderConfig::feedback_every`] packets.
    pub fn with_defaults(config: DecoderConfig) -> Self {
        let period = config.feedback_every.max(1);
        Decoder::new(config, ConstantFeedbackPolicy::new(period))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::encoder::{DefaultEncoder, EncoderOutput};
    use crate::config::{DecoderConfig, EncoderConfig, Field};
    use crate::policy::defaults::LossAwareFeedbackPolicy;
    use crate::wire::{coded::CodedPacket, ev::EncodingVector, source::SourcePacket};
    use bytes::Bytes;

    fn run_round_trip(
        sym_size: usize,
        n_symbols: usize,
        field: Field,
        fec_numer: usize,
        fec_denom: usize,
        drop_indices: &[usize],
    ) -> Vec<(SourceSymbolId, Bytes)> {
        let enc_cfg = EncoderConfig::builder(sym_size)
            .field(field)
            .window_capacity(64)
            .fec_rate(fec_numer, fec_denom)
            .build()
            .unwrap();
        let dec_cfg = DecoderConfig::builder(sym_size)
            .field(field)
            .feedback_every(1000) // suppress feedback in tests
            .build()
            .unwrap();

        let mut enc = DefaultEncoder::with_defaults(enc_cfg);
        let mut dec = DefaultDecoder::with_defaults(dec_cfg);

        let payloads: Vec<Vec<u8>> = (0..n_symbols)
            .map(|i| vec![(i & 0xFF) as u8; sym_size])
            .collect();

        let mut all_pkts: Vec<Vec<u8>> = Vec::new();
        for payload in &payloads {
            let out = enc.submit_source(Bytes::copy_from_slice(payload)).unwrap();
            for item in out {
                match item {
                    EncoderOutput::Source(b) | EncoderOutput::Coded(b) => all_pkts.push(b),
                }
            }
        }

        let mut delivered: Vec<(SourceSymbolId, Bytes)> = Vec::new();
        for (i, pkt) in all_pkts.iter().enumerate() {
            if drop_indices.contains(&i) {
                continue;
            }
            // Determine type from header byte 3
            let pkt_type = pkt[3];
            let events = if pkt_type == 0x00 {
                let sp = SourcePacket::parse(pkt).unwrap();
                dec.handle_source(&sp).unwrap()
            } else {
                let cp = CodedPacket::parse(pkt).unwrap();
                dec.handle_coded(&cp).unwrap()
            };
            for ev in events {
                if let DecoderEvent::SourceReady { id, data } = ev {
                    delivered.push((id, data));
                }
            }
        }
        delivered.sort_by_key(|(id, _)| *id);
        delivered
    }

    #[test]
    fn no_loss_full_delivery() {
        let delivered = run_round_trip(64, 8, Field::Gf2_8, 0, 1, &[]);
        assert_eq!(delivered.len(), 8);
        for (i, (id, data)) in delivered.iter().enumerate() {
            assert_eq!(*id, i as u32);
            assert_eq!(data[0], (i & 0xFF) as u8);
        }
    }

    #[test]
    fn single_erasure_recovered_with_fec() {
        // Drop the 3rd source packet (index 2*2=4 with 1:1 FEC→ alternate src/coded)
        // With 1:1 FEC we have pkts: [src0, cod0, src1, cod1, src2, cod2, ...]
        // Drop src1 (index 2) — cod1 recovers it
        let delivered = run_round_trip(64, 4, Field::Gf2_8, 1, 1, &[2]);
        // All 4 source symbols should be delivered
        assert_eq!(delivered.len(), 4, "single erasure should be recovered");
    }

    #[test]
    fn gf2_4_no_loss() {
        let delivered = run_round_trip(64, 6, Field::Gf2_4, 0, 1, &[]);
        assert_eq!(delivered.len(), 6);
    }

    #[test]
    fn source_size_mismatch_rejected() {
        let cfg = DecoderConfig::builder(64).build().unwrap();
        let mut dec = DefaultDecoder::with_defaults(cfg);
        // Craft a source packet with wrong payload size
        let raw = SourcePacket::serialise(0, &[0u8; 32], &[], None);
        let sp = SourcePacket::parse(&raw).unwrap();
        let err = dec.handle_source(&sp);
        assert!(matches!(err, Err(DelpError::SymbolSizeMismatch { .. })));
    }

    /// On a link where packets overtake each other, one that is overtaken is only
    /// reported once it is too late to be still on its way, even if no other
    /// packet comes.
    #[test]
    fn late_symbols_are_only_reported_when_they_are_probably_lost() {
        let missing = |events: Vec<DecoderEvent>| {
            let mut counts = events.into_iter().filter_map(|ev| match ev {
                DecoderEvent::SendFeedback(raw) => {
                    Some(FeedbackPacket::parse(&raw).unwrap().nb_missing_src)
                }
                _ => None,
            });
            counts.next()
        };
        let cfg = DecoderConfig::builder(8).unordered(true).build().unwrap();
        let mut dec = Decoder::new(cfg, LossAwareFeedbackPolicy::new(4, 1000));
        let send = |dec: &mut Decoder<_>, id: u32, at: Duration| {
            let raw = SourcePacket::serialise(id, &[1; 8], &[], None);
            dec.set_time(at);
            missing(
                dec.handle_source(&SourcePacket::parse(&raw).unwrap())
                    .unwrap(),
            )
        };
        const MS: Duration = Duration::from_millis(1);

        // Every other symbol comes 6 ms late.
        for id in (0..400).step_by(2) {
            let mut reports = vec![send(&mut dec, id + 1, id * MS)];
            if id >= 6 {
                reports.push(send(&mut dec, id - 6, id * MS));
            }
            // It takes a while to find out.
            let alarm = reports.into_iter().flatten().any(|n| n > 0);
            assert!(!alarm || id < 200, "symbol {id}");
            assert!(alarm || id != 0);
        }

        // The link goes quiet, and the last late ones never come.
        let at = dec.next_deadline().unwrap();
        assert!(at > 398 * MS && at < 402 * MS, "{at:?}");
        assert_eq!(missing(dec.handle_timeout(at - MS / 10)), None);
        assert_eq!(missing(dec.handle_timeout(at)), Some(1));
        let at = dec.next_deadline().unwrap();
        assert_eq!(missing(dec.handle_timeout(at)), Some(2));
    }

    /// Symbols go missing, and coded packets may bring back some or all of them before
    /// the receiver reports.
    #[test]
    fn gathered_feedback_describes_what_is_still_missing() {
        const MS: Duration = Duration::from_millis(1);
        const WAIT: Duration = Duration::from_millis(10);
        let reports = |events: Vec<DecoderEvent>| -> Vec<u32> {
            let reports = events.into_iter().filter_map(|ev| match ev {
                DecoderEvent::SendFeedback(raw) => Some(FeedbackPacket::parse(&raw).unwrap()),
                _ => None,
            });
            reports.map(|packet| packet.nb_missing_src).collect()
        };
        // Symbols that a coded packet brings back, and what is reported when.
        for (repaired, expected, from, to) in [
            (0, 3, Duration::ZERO, WAIT),
            (1, 2, Duration::ZERO, WAIT),
            (3, 0, 4 * WAIT, 8 * WAIT),
        ] {
            for seed in 0..50 {
                let cfg = DecoderConfig::builder(8)
                    .gather_feedback(WAIT, seed)
                    .build()
                    .unwrap();
                assert_eq!(cfg.feedback_wait(), Some(WAIT));
                let mut dec = Decoder::new(cfg, LossAwareFeedbackPolicy::new(1000, 1000));
                let start = 500 * MS;
                dec.set_time(start);
                // The first report does not wait.
                for (id, expected) in [(0, &[][..]), (2, &[1]), (5, &[])] {
                    let raw = SourcePacket::serialise(id, &[1; 8], &[], None);
                    let events = dec
                        .handle_source(&SourcePacket::parse(&raw).unwrap())
                        .unwrap();
                    assert_eq!(reports(events), expected);
                }
                for id in [1, 3, 4].into_iter().take(repaired) {
                    let ev =
                        EncodingVector::vandermonde(Field::Gf2_8, id, [id].into_iter().collect());
                    // With one symbol, the coefficient is a power of the coded ID.
                    let raw = CodedPacket::serialise(id, &ev, &[1; 8], &[], None);
                    let packet = CodedPacket::parse(&raw).unwrap();
                    assert_eq!(reports(dec.handle_coded(&packet).unwrap()), []);
                }
                let mut sent = Vec::new();
                let mut at = start;
                while let (true, Some(next)) = (sent.is_empty(), dec.next_deadline()) {
                    assert!(next > at || at == start);
                    at = next;
                    sent = reports(dec.handle_timeout(at));
                }
                assert_eq!(sent, [expected]);
                assert!((start + from..=start + to).contains(&at), "{at:?}");
                assert_eq!(dec.next_deadline(), None);
            }
        }
    }

    /// One that joins late begins with the first symbol that it gets, and asks for
    /// nothing from before.
    #[test]
    fn a_late_receiver_begins_where_it_joins() {
        const JOIN: u32 = 100_000;
        for unordered in [false, true] {
            let cfg = DecoderConfig::builder(8)
                .join_late(true)
                .unordered(unordered)
                .build()
                .unwrap();
            let mut dec = Decoder::new(cfg, LossAwareFeedbackPolicy::new(1000, 1000));
            let coded = |dec: &mut Decoder<_>, ids: core::ops::Range<u32>, data: u8| {
                let ev = EncodingVector::vandermonde(Field::Gf2_8, 1, ids.collect());
                let raw = CodedPacket::serialise(1, &ev, &[data; 8], &[], None);
                dec.handle_coded(&CodedPacket::parse(&raw).unwrap())
                    .unwrap()
            };
            // The symbols that events deliver, and the feedback among them.
            let source = |dec: &mut Decoder<_>, id: u32| {
                let raw = SourcePacket::serialise(id, &[0; 8], &[], None);
                let events = dec
                    .handle_source(&SourcePacket::parse(&raw).unwrap())
                    .unwrap();
                let (mut ids, mut reports) = (Vec::new(), Vec::new());
                for ev in events {
                    match ev {
                        DecoderEvent::SourceReady { id, .. } => ids.push(id),
                        DecoderEvent::SendFeedback(raw) => {
                            reports.push(FeedbackPacket::parse(&raw).unwrap());
                        }
                        DecoderEvent::UnrecoverableGap { .. } => panic!("nothing is lost"),
                    }
                }
                (ids, reports)
            };

            // Not even a report, which would ask for everything.
            assert!(coded(&mut dec, JOIN - 5..JOIN, 0).is_empty());
            assert!(!dec.has_started());

            let (ids, reports) = source(&mut dec, JOIN);
            assert!(dec.has_started());
            assert_eq!(ids, [JOIN]);
            assert_eq!(reports.len(), 1, "the sender has to know at once");
            assert_eq!(reports[0].first_src_id, JOIN + 1);
            assert_eq!(reports[0].nb_missing_src, 0);
            assert_eq!(FeedbackPacket::decode_plr(reports[0].plr_raw), 0.0);

            // It was overtaken by the first one.
            let (ids, reports) = source(&mut dec, JOIN - 1);
            assert!(ids.is_empty() && reports.is_empty());

            // What is lost from now on counts, and only that.
            let (ids, reports) = source(&mut dec, JOIN + 2);
            assert_eq!(ids, if unordered { vec![JOIN + 2] } else { vec![] });
            assert_eq!(reports[0].first_src_id, JOIN + 1);
            assert_eq!(reports[0].nb_missing_src, 1);
            let recovered = coded(&mut dec, JOIN - 1..JOIN + 3, 0);
            let ids: Vec<_> = recovered
                .iter()
                .filter_map(|ev| match ev {
                    DecoderEvent::SourceReady { id, .. } => Some(*id),
                    _ => None,
                })
                .collect();
            let expected = [JOIN + 1, JOIN + 2];
            assert_eq!(ids, expected[..if unordered { 1 } else { 2 }]);
            assert_eq!(dec.next_delivery_id(), JOIN + 3);

            let stats = dec.stats();
            assert_eq!((stats.received, stats.recovered, stats.lost), (2, 1, 0));
        }
    }
}
