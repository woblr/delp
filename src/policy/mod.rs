pub mod defaults;

use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

pub use defaults::{
    AllAckPolicy, AnyAckPolicy, ConstantFecRate, ConstantFeedbackPolicy, NoCongestionControl,
};

use crate::wire::feedback::FeedbackPacket;

// ── Type aliases ──────────────────────────────────────────────────────────

pub type SourceSymbolId = u32;
pub type CodedSymbolId = u32;
pub type ReceiverId = u64;

// ── State snapshots (borrow-split helpers) ────────────────────────────────

/// Read-only view of encoder state passed to policy callbacks.
///
/// Using a separate struct prevents borrow conflicts when the encoder
/// simultaneously borrows its policy fields mutably.
#[derive(Debug, Clone, Copy)]
pub struct EncoderState<'a> {
    pub window_size: usize,
    pub window_capacity: usize,
    pub next_source_id: SourceSymbolId,
    pub next_coded_id: CodedSymbolId,
    /// Highest source ID the receiver is known to have, from the latest
    /// feedback packet.  Anything sent after it may still be in flight.
    pub receiver_high_id: SourceSymbolId,
    /// Loss rate from the latest feedback packet (0.0..=1.0).  When packets are
    /// about to be generated: the highest of all receivers.
    pub loss_rate: f64,
    /// Source IDs currently in the encoding window.
    pub window_ids: &'a [SourceSymbolId],
}

/// Read-only view of decoder state passed to policy callbacks.
#[derive(Debug, Clone, Copy)]
pub struct DecoderState {
    pub next_delivery_id: SourceSymbolId,
    pub packets_received: u64,
    pub loss_rate: f64,
    pub nb_missing_src: u32,
    pub nb_not_used_coded: u32,
}

// ── Per-receiver ACK tracking (shared between encoder and window policy) ──

/// Tracks which source IDs each receiver has acknowledged.
#[derive(Debug, Default)]
pub struct ReceiverAckState {
    /// Map from receiver ID to highest contiguous ACK + SACK set.
    receivers: BTreeMap<ReceiverId, ReceiverEntry>,
}

#[derive(Debug, Default)]
struct ReceiverEntry {
    /// Cumulative ACK: all IDs < this value are acknowledged.
    cumulative_ack: SourceSymbolId,
    /// Selective ACK: a bit for each ID from the last multiple of 64 up to
    /// `cumulative_ack` on, lowest first.  Those below `cumulative_ack` mean nothing.
    sack: VecDeque<u64>,
    /// [`FeedbackPacket::compact_ids`] of the latest packet.
    compact_ids: bool,
    /// Loss rate in the latest packet.
    loss_rate: f64,
    /// The next source ID when the latest packet came.
    heard_at: SourceSymbolId,
}

impl ReceiverEntry {
    const BITS: u32 = u64::BITS;

    fn is_acked(&self, id: SourceSymbolId) -> bool {
        id < self.cumulative_ack || self.word(id) >> (id % Self::BITS) & 1 == 1
    }

    /// The word with the bit of `id`, which must not be below `cumulative_ack`.
    fn word(&self, id: SourceSymbolId) -> u64 {
        let index = id / Self::BITS - self.cumulative_ack / Self::BITS;
        self.sack.get(index as usize).copied().unwrap_or(0)
    }

    /// Everything below `id` is acknowledged.
    fn advance_to(&mut self, id: SourceSymbolId) {
        let passed = (id / Self::BITS - self.cumulative_ack / Self::BITS) as usize;
        self.sack.drain(..passed.min(self.sack.len()));
        self.cumulative_ack = id;
    }

    /// Add the bits of a SACK vector that begins with `first`, which must not be
    /// above `cumulative_ack`.
    fn add(&mut self, first: SourceSymbolId, sack: &[u8]) {
        let front = u64::from(self.cumulative_ack / Self::BITS);
        for (i, bytes) in sack.chunks(8).enumerate() {
            let mut word = [0; 8];
            word[..bytes.len()].copy_from_slice(bytes);
            // The first ID is the highest bit there and the lowest one here.
            let bits = u64::from_be_bytes(word).reverse_bits();
            let id = u64::from(first) + i as u64 * u64::from(Self::BITS);
            let at = id / u64::from(Self::BITS);
            let shift = (id % u64::from(Self::BITS)) as u32;
            let above = bits.checked_shr(Self::BITS - shift).unwrap_or(0);
            for (at, bits) in [(at, bits << shift), (at + 1, above)] {
                // IDs past `u32::MAX` do not exist.
                if bits == 0 || at < front || at > u64::from(u32::MAX / Self::BITS) {
                    continue;
                }
                let index = (at - front) as usize;
                if index >= self.sack.len() {
                    self.sack.resize(index + 1, 0);
                }
                self.sack[index] |= bits;
            }
        }
    }
}

impl ReceiverAckState {
    pub fn update(&mut self, receiver_id: ReceiverId, pkt: &FeedbackPacket) {
        let entry = self.receivers.entry(receiver_id).or_default();
        entry.compact_ids = pkt.compact_ids;

        // Advance cumulative ACK from first_src_id
        if pkt.first_src_id > entry.cumulative_ack {
            entry.advance_to(pkt.first_src_id);
        }

        entry.add(pkt.first_src_id, &pkt.sack);

        // Advance cumulative ACK through contiguous SACK entries
        loop {
            let from = entry.cumulative_ack;
            let run = (entry.word(from) >> (from % ReceiverEntry::BITS)).trailing_ones();
            let next = from.saturating_add(run);
            if next == from {
                break;
            }
            entry.advance_to(next);
        }
    }

    /// Feedback has come from this receiver, which [`Self::update`] knows.
    pub(crate) fn on_heard(
        &mut self,
        receiver_id: ReceiverId,
        loss_rate: f64,
        next_source_id: SourceSymbolId,
    ) {
        if let Some(entry) = self.receivers.get_mut(&receiver_id) {
            entry.loss_rate = loss_rate;
            entry.heard_at = next_source_id;
        }
    }

    /// Receivers that were last heard from before `id` was the next source ID.
    pub(crate) fn silent_since(&self, id: SourceSymbolId) -> Vec<ReceiverId> {
        let silent = self.receivers.iter().filter(|(_, e)| e.heard_at < id);
        silent.map(|(&receiver_id, _)| receiver_id).collect()
    }

    /// Returns `false` if there is no such receiver.
    pub(crate) fn remove(&mut self, receiver_id: ReceiverId) -> bool {
        self.receivers.remove(&receiver_id).is_some()
    }

    /// The highest loss rate that a receiver has reported last.
    pub(crate) fn max_loss_rate(&self) -> f64 {
        self.receivers
            .values()
            .map(|e| e.loss_rate)
            .fold(0.0, f64::max)
    }

    /// Returns `true` if `id` has been acknowledged by `receiver_id`.
    pub fn is_acked(&self, receiver_id: ReceiverId, id: SourceSymbolId) -> bool {
        self.receivers
            .get(&receiver_id)
            .is_some_and(|entry| entry.is_acked(id))
    }

    /// Whether any receiver has acknowledged `id`.
    fn is_acked_by_any(&self, id: SourceSymbolId) -> bool {
        self.receivers.values().any(|entry| entry.is_acked(id))
    }

    /// Whether all receivers heard from so far have acknowledged `id`.
    fn is_acked_by_all(&self, id: SourceSymbolId) -> bool {
        self.receivers.values().all(|entry| entry.is_acked(id))
    }

    /// Whether all receivers heard from so far know compact ID lists.
    pub(crate) fn all_know_compact_ids(&self) -> bool {
        !self.receivers.is_empty() && self.receivers.values().all(|e| e.compact_ids)
    }

    /// All known receiver IDs.
    pub fn receiver_ids(&self) -> impl Iterator<Item = ReceiverId> + '_ {
        self.receivers.keys().copied()
    }

    pub fn num_receivers(&self) -> usize {
        self.receivers.len()
    }
}

// ── WindowPolicy ──────────────────────────────────────────────────────────

/// Decides which source symbols may be removed from the encoding window
/// after a receiver acknowledges a set of IDs.
///
/// Implementations are called after [`ReceiverAckState`] is updated.
pub trait WindowPolicy: Send + 'static {
    fn symbols_to_remove(
        &mut self,
        ack_state: &ReceiverAckState,
        window_ids: &[SourceSymbolId],
    ) -> Vec<SourceSymbolId>;
}

// ── CongestionControl ────────────────────────────────────────────────────

/// Pluggable congestion control hook.
///
/// The encoder calls these methods on every send/feedback event.
/// The return values control CCI header content and send pacing.
pub trait CongestionControl: Send + 'static {
    /// Generate CCI bytes to embed in the next packet (0, 4, 8, or 12 bytes).
    fn generate_cci(&self) -> &[u8];
    /// Process received CCI bytes from a feedback packet.
    fn process_cci(&mut self, cci: &[u8]);
    /// Called when a feedback packet is received with loss statistics.
    fn on_feedback(
        &mut self,
        state: EncoderState<'_>,
        loss_rate: f64,
        nb_missing: u32,
        nb_unused_coded: u32,
    );
    /// Returns `true` when the CC algorithm permits sending a new packet.
    fn can_send(&self) -> bool;
    /// Notify the CC algorithm that a packet of `size` bytes was just sent.
    fn on_send(&mut self, size: usize);
}

// ── FecRateController ────────────────────────────────────────────────────

/// Decides how many coded packets to emit after each source submission.
pub trait FecRateController: Send + 'static {
    /// Called after a source symbol is submitted.
    ///
    /// Returns the number of coded packets the encoder should generate
    /// immediately.  Returning 0 suppresses coded output for this symbol.
    fn coded_packets_to_generate(&mut self, state: EncoderState<'_>) -> usize;

    /// Called when repair could be sent without waiting for the next source
    /// symbol, by [`Encoder::generate_repair`](crate::codec::Encoder::generate_repair).
    ///
    /// Returns the number of coded packets that are worth sending now.  The
    /// default is none.
    fn repair_packets_to_generate(&mut self, _state: EncoderState<'_>) -> usize {
        0
    }

    /// Called when a feedback packet is received.
    fn on_feedback(
        &mut self,
        state: EncoderState<'_>,
        loss_rate: f64,
        nb_missing: u32,
        nb_unused: u32,
    );

    /// Called instead of [`Self::on_feedback`], with the receiver that sent it.
    ///
    /// The default leaves out who it was.  Controllers that serve several receivers
    /// at once have to tell their reports apart, and those that wrap another
    /// controller should pass this on.
    fn on_feedback_from(
        &mut self,
        _receiver_id: ReceiverId,
        state: EncoderState<'_>,
        loss_rate: f64,
        nb_missing: u32,
        nb_unused: u32,
    ) {
        self.on_feedback(state, loss_rate, nb_missing, nb_unused);
    }

    /// Called when a receiver is not taken into account any more, see
    /// [`Encoder::remove_receiver`](crate::codec::Encoder::remove_receiver).
    fn on_receiver_removed(&mut self, _receiver_id: ReceiverId) {}
}

// ── FeedbackPolicy ───────────────────────────────────────────────────────

/// Decides when the decoder should emit a `WindowUpdate` feedback packet.
pub trait FeedbackPolicy: Send + 'static {
    /// Called after every received packet.
    ///
    /// Returns `true` when the decoder should send a `WindowUpdate` now.
    fn should_send_feedback(&mut self, state: DecoderState) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    /// Compares with a plain set of IDs, whatever the packets claim.
    #[test]
    fn acknowledges_what_the_packets_say() {
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |below: u32| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x >> 32) as u32) % below
        };
        for start in [0, 1, 63, 1000, u32::MAX - 700] {
            let mut state = ReceiverAckState::default();
            let mut first = start;
            // All below `below`, and those in `acked`.
            let (mut below, mut acked) = (0, BTreeSet::new());
            for _ in 0..300 {
                // Sometimes an older one that was overtaken.
                let old = random(4) == 0;
                let from = first.saturating_sub(if old { random(300) } else { 0 });
                let mut packet = FeedbackPacket::build(from, 0, 0, 0.0, &[]);
                let dense = random(2) == 0;
                packet.sack = (0..random(40))
                    .map(|_| if dense { 0xFF } else { random(256) as u8 })
                    .collect();
                state.update(7, &packet);
                below = below.max(from);
                acked.extend(packet.acked_ids());
                while below < u32::MAX && acked.contains(&below) {
                    below += 1;
                }
                for id in (from.saturating_sub(400)..=from.saturating_add(400)).chain([
                    0,
                    below,
                    below.saturating_sub(1),
                    u32::MAX - 1,
                ]) {
                    let expected = id < below || acked.contains(&id);
                    assert_eq!(state.is_acked(7, id), expected, "{id} from {from}");
                }
                assert!(state.receivers[&7].sack.len() <= 40 * 8 / 64 + 2);
                first = first.saturating_add(random(20));
            }
        }
    }

    /// An ID that jumps far ahead or back takes no memory or time.
    #[test]
    fn far_jumps_are_cheap() {
        let mut state = ReceiverAckState::default();
        for first in [0, u32::MAX, 5, u32::MAX - 3, 1 << 31, 0] {
            let mut packet = FeedbackPacket::build(first, 0, 0, 0.0, &[]);
            packet.sack = [0xFF; FeedbackPacket::MAX_SACK_BYTES].to_vec();
            state.update(1, &packet);
            assert!(state.receivers[&1].sack.len() <= 33);
        }
        assert!(state.is_acked(1, u32::MAX - 1));
    }
}
