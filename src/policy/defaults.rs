use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

use super::{
    CongestionControl, DecoderState, EncoderState, FecRateController, FeedbackPolicy,
    ReceiverAckState, ReceiverId, SourceSymbolId, WindowPolicy,
};

// ── WindowPolicy implementations ─────────────────────────────────────────

/// Remove a symbol as soon as **any** receiver acknowledges it.
///
/// Optimal for unicast; reduces window size aggressively.
/// Not safe for multicast (a slow receiver may never recover lost symbols).
#[derive(Debug, Default, Clone)]
pub struct AnyAckPolicy;

impl WindowPolicy for AnyAckPolicy {
    fn symbols_to_remove(
        &mut self,
        ack_state: &ReceiverAckState,
        window_ids: &[SourceSymbolId],
    ) -> Vec<SourceSymbolId> {
        window_ids
            .iter()
            .filter(|&&id| ack_state.is_acked_by_any(id))
            .copied()
            .collect()
    }
}

/// Remove a symbol only when **every** known receiver has acknowledged it.
///
/// Safe for multicast: every receiver gets a chance to recover the symbol.
/// May keep the window large when receivers have divergent ACK progress.
#[derive(Debug, Default, Clone)]
pub struct AllAckPolicy;

impl WindowPolicy for AllAckPolicy {
    fn symbols_to_remove(
        &mut self,
        ack_state: &ReceiverAckState,
        window_ids: &[SourceSymbolId],
    ) -> Vec<SourceSymbolId> {
        if ack_state.num_receivers() == 0 {
            return Vec::new();
        }
        window_ids
            .iter()
            .filter(|&&id| ack_state.is_acked_by_all(id))
            .copied()
            .collect()
    }
}

/// Quorum policy: remove a symbol when at least `quorum` out of all known
/// receivers have acknowledged it.
#[derive(Debug, Clone)]
pub struct QuorumAckPolicy {
    pub quorum: usize,
}

impl QuorumAckPolicy {
    pub fn new(quorum: usize) -> Self {
        Self { quorum }
    }
}

impl WindowPolicy for QuorumAckPolicy {
    fn symbols_to_remove(
        &mut self,
        ack_state: &ReceiverAckState,
        window_ids: &[SourceSymbolId],
    ) -> Vec<SourceSymbolId> {
        window_ids
            .iter()
            .filter(|&&id| {
                let acked_count = ack_state
                    .receiver_ids()
                    .filter(|&rid| ack_state.is_acked(rid, id))
                    .count();
                acked_count >= self.quorum
            })
            .copied()
            .collect()
    }
}

// ── CongestionControl implementations ────────────────────────────────────

/// No congestion control — always allows sending, emits zero CCI bytes.
///
/// Suitable for controlled lab environments or when the transport layer
/// already provides congestion control (e.g. QUIC).
#[derive(Debug, Default, Clone)]
pub struct NoCongestionControl;

impl CongestionControl for NoCongestionControl {
    fn generate_cci(&self) -> &[u8] {
        &[]
    }
    fn process_cci(&mut self, _cci: &[u8]) {}
    fn on_feedback(&mut self, _: EncoderState<'_>, _: f64, _: u32, _: u32) {}
    fn can_send(&self) -> bool {
        true
    }
    fn on_send(&mut self, _size: usize) {}
}

// ── FecRateController implementations ────────────────────────────────────

/// Emit exactly `numer` coded packets for every `denom` source packets.
///
/// Example: `ConstantFecRate::new(1, 4)` → 25 % overhead (1 coded per 4 source).
#[derive(Debug, Clone)]
pub struct ConstantFecRate {
    numer: usize,
    denom: usize,
    /// Running numerator accumulator.
    acc: usize,
}

impl ConstantFecRate {
    /// Create a rate controller emitting `numer` coded packets per `denom` source packets.
    pub fn new(numer: usize, denom: usize) -> Self {
        assert!(denom > 0, "denom must be ≥ 1");
        Self {
            numer,
            denom,
            acc: 0,
        }
    }

    /// 1:1 ratio — one coded packet for every source packet.
    pub fn one_to_one() -> Self {
        Self::new(1, 1)
    }

    /// No coded packets emitted at all (FEC disabled).
    pub fn disabled() -> Self {
        Self::new(0, 1)
    }
}

impl FecRateController for ConstantFecRate {
    fn coded_packets_to_generate(&mut self, _state: EncoderState<'_>) -> usize {
        self.acc += self.numer;
        let count = self.acc / self.denom;
        self.acc %= self.denom;
        count
    }

    fn on_feedback(&mut self, _: EncoderState<'_>, _: f64, _: u32, _: u32) {}
}

/// Adaptive FEC rate: adjusts coded output based on observed loss rate.
///
/// When loss_rate > `target_loss` the rate is doubled (up to `max_rate`);
/// when loss_rate < `target_loss / 2` the rate is halved (down to `min_rate`).
#[derive(Debug, Clone)]
pub struct AdaptiveFecRate {
    /// Baseline FEC rate (coded per source).
    current_rate: f64,
    min_rate: f64,
    max_rate: f64,
    target_loss: f64,
    /// Fractional accumulator for fractional rates.
    acc: f64,
}

impl AdaptiveFecRate {
    pub fn new(initial_rate: f64, min_rate: f64, max_rate: f64, target_loss: f64) -> Self {
        Self {
            current_rate: initial_rate.clamp(min_rate, max_rate),
            min_rate,
            max_rate,
            target_loss,
            acc: 0.0,
        }
    }
}

impl FecRateController for AdaptiveFecRate {
    fn coded_packets_to_generate(&mut self, _state: EncoderState<'_>) -> usize {
        self.acc += self.current_rate;
        let count = self.acc as usize;
        self.acc -= count as f64;
        count
    }

    fn on_feedback(
        &mut self,
        _state: EncoderState<'_>,
        loss_rate: f64,
        _nb_miss: u32,
        _nb_unused: u32,
    ) {
        if loss_rate > self.target_loss {
            self.current_rate = (self.current_rate * 2.0).min(self.max_rate);
        } else if loss_rate < self.target_loss / 2.0 {
            self.current_rate = (self.current_rate / 2.0).max(self.min_rate);
        }
    }
}

/// Proactive redundancy sized by the measured loss, plus repair on demand.
///
/// Every feedback packet says how many symbols the receiver is missing and how
/// many equations it holds for them.  The difference is the number of coded
/// packets it still needs.  As many are sent as it takes for that number to
/// arrive in spite of the measured loss, because falling short costs another
/// round trip.  They come on top of a proactive rate of `margin × loss` that
/// avoids the first round trip in the common case.
///
/// If several receivers get the same packets, both are sized for the one that needs
/// most: a coded packet makes up for a different loss at each of them.
///
/// Repair needs the symbols to be in the window when feedback arrives: the
/// window has to hold more than one round trip's worth of symbols.
#[derive(Debug, Clone)]
pub struct HybridFecRate {
    margin: f64,
    min_rate: f64,
    max_rate: f64,
    allowance: bool,
    /// Coded packets per source packet at most, and how many of them may be sent
    /// right now.
    max_overhead: Option<(f64, f64)>,
    rate: f64,
    acc: f64,
    /// Repair packets still to be sent.
    pending: usize,
    receivers: BTreeMap<ReceiverId, Need>,
    /// Repair packets sent, as `(next source ID at the time, number of all up to
    /// then)`, that the feedback of some receiver does not reflect yet.
    in_flight: VecDeque<(SourceSymbolId, u64)>,
    /// Number of those that all feedback reflects.
    settled: u64,
    /// Number of all repair packets sent.
    repaired: u64,
}

/// What one receiver has reported last.
#[derive(Debug, Clone, Copy)]
struct Need {
    loss_rate: f64,
    /// Repair packets to send for it, those on their way included.
    repair: usize,
    high_id: SourceSymbolId,
}

impl HybridFecRate {
    /// Repair packets sent at least and at most along with one source packet, if
    /// as many are needed.  In between it is half of them: the sooner they arrive
    /// the better, but spreading them out keeps one loss burst from taking all,
    /// and a slow link from being flooded.
    const MIN_REPAIR_PER_SOURCE: usize = 2;
    const MAX_REPAIR_PER_SOURCE: usize = 8;
    /// Repair packets sent at most for each one needed.
    const MAX_REPAIR_FACTOR: usize = 4;
    /// Coded packets that [`Self::max_overhead`] lets through at once if few were
    /// needed before.  Enough for a loss burst.
    const OVERHEAD_BURST: f64 = 32.0;

    /// `margin` scales the measured loss rate to the proactive rate, which is
    /// kept within `min_rate..=max_rate` coded packets per source packet.
    /// Repair packets come on top.
    ///
    /// # Panics
    /// If `min_rate` is greater than `max_rate`, or either is NaN.
    pub fn new(margin: f64, min_rate: f64, max_rate: f64) -> Self {
        assert!(min_rate <= max_rate, "min_rate must not exceed max_rate");
        Self {
            margin,
            min_rate,
            max_rate,
            allowance: true,
            max_overhead: None,
            rate: min_rate,
            acc: 0.0,
            pending: 0,
            receivers: BTreeMap::new(),
            in_flight: VecDeque::new(),
            settled: 0,
            repaired: 0,
        }
    }

    /// Follow what the receivers have reported.
    fn update(&mut self) {
        let needs = self.receivers.values();
        let loss_rate = needs.clone().map(|n| n.loss_rate).fold(0.0, f64::max);
        self.rate = (loss_rate * self.margin).clamp(self.min_rate, self.max_rate);

        let seen_by_all = needs.clone().map(|n| n.high_id).min();
        while self
            .in_flight
            .front()
            .is_some_and(|&(id, _)| seen_by_all.is_none_or(|seen| id <= seen))
        {
            self.settled = self.in_flight.pop_front().map_or(0, |(_, n)| n);
        }
        let missing = needs.map(|need| {
            let seen = self
                .in_flight
                .partition_point(|&(id, _)| id <= need.high_id);
            // Those before the first that it has not seen.
            let before = match seen.checked_sub(1) {
                Some(last) => self.in_flight[last].1,
                None => self.settled,
            };
            need.repair
                .saturating_sub((self.repaired - before) as usize)
        });
        self.pending = missing.max().unwrap_or(0);
    }

    /// Whether to send more repair packets than needed, for those that get lost
    /// themselves (default: `true`).
    ///
    /// Turn it off when bandwidth matters more than latency, as in a bulk
    /// transfer: what is still missing is then repaired a round trip later.
    pub fn repair_allowance(mut self, on: bool) -> Self {
        self.allowance = on;
        self
    }

    /// Send at most `limit` coded packets per source packet on average, repair
    /// included (default: no limit).
    ///
    /// Losses caused by the sender itself, because a link is full, look like any
    /// others.  Repairing them makes them worse, up to several times as many
    /// packets as the data takes.  Set this unless something else keeps the sender
    /// from exceeding the link's capacity, such as pacing.  Loss of a fraction `p`
    /// takes more than `p / (1 - p)`.
    ///
    /// # Panics
    /// If `limit` is negative or NaN.
    pub fn max_overhead(mut self, limit: f64) -> Self {
        assert!(limit >= 0.0, "the limit must not be negative");
        self.max_overhead = Some((limit, Self::OVERHEAD_BURST));
        self
    }

    /// As many of `packets` as [`Self::max_overhead`] permits, which count as sent.
    fn spend(&mut self, packets: usize) -> usize {
        let Some((_, budget)) = &mut self.max_overhead else {
            return packets;
        };
        let packets = packets.min(*budget as usize);
        *budget -= packets as f64;
        packets
    }

    /// Packets to send so that `needed` arrive with some certainty: the number
    /// expected to arrive exceeds `needed` by two standard deviations, taking
    /// losses as independent.
    pub(crate) fn repair_size(needed: usize, loss: f64) -> usize {
        let most = needed.saturating_mul(Self::MAX_REPAIR_FACTOR);
        (needed..most)
            .find(|&n| {
                let n = n as f64;
                let spare = n * (1.0 - loss) - needed as f64;
                // Compares squares: `core` has no square root.
                spare >= 0.0 && spare * spare >= 4.0 * n * loss * (1.0 - loss)
            })
            .unwrap_or(most)
    }
}

/// A margin of 1.25, and between 2 % and 100 % proactive redundancy.
impl Default for HybridFecRate {
    fn default() -> Self {
        Self::new(1.25, 0.02, 1.0)
    }
}

impl FecRateController for HybridFecRate {
    fn coded_packets_to_generate(&mut self, state: EncoderState<'_>) -> usize {
        self.acc += self.rate;
        let mut proactive = self.acc as usize;
        self.acc -= proactive as f64;

        if let Some((limit, budget)) = &mut self.max_overhead {
            *budget = (*budget + *limit).min(Self::OVERHEAD_BURST);
        }
        proactive = self.spend(proactive);
        proactive + self.repair_packets_to_generate(state)
    }

    fn repair_packets_to_generate(&mut self, state: EncoderState<'_>) -> usize {
        let share = self
            .pending
            .div_ceil(2)
            .clamp(Self::MIN_REPAIR_PER_SOURCE, Self::MAX_REPAIR_PER_SOURCE);
        let repair = self.spend(self.pending.min(share));
        if repair > 0 {
            self.pending -= repair;
            self.repaired += repair as u64;
            match self.in_flight.back_mut() {
                Some((id, repaired)) if *id == state.next_source_id => *repaired = self.repaired,
                _ => self
                    .in_flight
                    .push_back((state.next_source_id, self.repaired)),
            }
        }
        repair
    }

    fn on_feedback(
        &mut self,
        state: EncoderState<'_>,
        loss_rate: f64,
        nb_missing: u32,
        nb_unused: u32,
    ) {
        self.on_feedback_from(0, state, loss_rate, nb_missing, nb_unused);
    }

    fn on_feedback_from(
        &mut self,
        receiver_id: ReceiverId,
        state: EncoderState<'_>,
        loss_rate: f64,
        nb_missing: u32,
        nb_unused: u32,
    ) {
        // No more than the window can be repaired, whatever the peer claims.
        let deficit = nb_missing.saturating_sub(nb_unused) as usize;
        let deficit = deficit.min(state.window_size);
        let repair = if self.allowance {
            Self::repair_size(deficit, loss_rate)
        } else {
            deficit
        };
        let need = Need {
            loss_rate,
            repair,
            high_id: state.receiver_high_id,
        };
        self.receivers.insert(receiver_id, need);
        self.update();
    }

    fn on_receiver_removed(&mut self, receiver_id: ReceiverId) {
        self.receivers.remove(&receiver_id);
        self.update();
    }
}

// ── FeedbackPolicy implementations ───────────────────────────────────────

/// Emit one feedback packet every `period` received packets.
#[derive(Debug, Clone)]
pub struct ConstantFeedbackPolicy {
    period: u32,
    counter: u32,
}

impl ConstantFeedbackPolicy {
    pub fn new(period: u32) -> Self {
        assert!(period > 0, "feedback period must be ≥ 1");
        Self { period, counter: 0 }
    }
}

impl FeedbackPolicy for ConstantFeedbackPolicy {
    fn should_send_feedback(&mut self, _state: DecoderState) -> bool {
        self.counter += 1;
        if self.counter >= self.period {
            self.counter = 0;
            true
        } else {
            false
        }
    }
}

/// Emit feedback as soon as more symbols go missing, then every `busy_period`
/// packets until none are, and every `idle_period` packets otherwise.
///
/// This tells the encoder about losses early, and repeats it in case the
/// report itself is lost, without the cost of frequent feedback on a link that
/// is working well.
#[derive(Debug, Clone)]
pub struct LossAwareFeedbackPolicy {
    busy_period: u32,
    idle_period: u32,
    counter: u32,
    /// Symbols missing as of the last packet.
    missing: u32,
}

impl LossAwareFeedbackPolicy {
    /// # Panics
    /// If either period is 0.
    pub fn new(busy_period: u32, idle_period: u32) -> Self {
        assert!(
            busy_period > 0 && idle_period > 0,
            "feedback periods must be ≥ 1"
        );
        Self {
            busy_period,
            idle_period,
            counter: 0,
            missing: 0,
        }
    }
}

/// Every 4 packets while symbols are missing, every 32 otherwise.
impl Default for LossAwareFeedbackPolicy {
    fn default() -> Self {
        Self::new(4, 32)
    }
}

impl FeedbackPolicy for LossAwareFeedbackPolicy {
    fn should_send_feedback(&mut self, state: DecoderState) -> bool {
        let more_missing = state.nb_missing_src > self.missing;
        self.missing = state.nb_missing_src;
        self.counter += 1;
        let period = if self.missing > 0 {
            self.busy_period
        } else {
            self.idle_period
        };
        let send = more_missing || self.counter >= period;
        if send {
            self.counter = 0;
        }
        send
    }
}

/// Emit feedback immediately after every received packet.  Maximises
/// encoder responsiveness at the cost of reverse-path overhead.
#[derive(Debug, Default, Clone)]
pub struct ImmediateFeedbackPolicy;

impl FeedbackPolicy for ImmediateFeedbackPolicy {
    fn should_send_feedback(&mut self, _state: DecoderState) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_state() -> EncoderState<'static> {
        EncoderState {
            window_size: 4,
            window_capacity: 256,
            next_source_id: 10,
            next_coded_id: 3,
            receiver_high_id: 0,
            loss_rate: 0.0,
            window_ids: &[],
        }
    }

    #[test]
    fn constant_fec_rate_one_to_one() {
        let mut ctrl = ConstantFecRate::one_to_one();
        for _ in 0..8 {
            assert_eq!(ctrl.coded_packets_to_generate(dummy_state()), 1);
        }
    }

    #[test]
    fn constant_fec_rate_one_in_four() {
        let mut ctrl = ConstantFecRate::new(1, 4);
        let counts: Vec<usize> = (0..8)
            .map(|_| ctrl.coded_packets_to_generate(dummy_state()))
            .collect();
        // Expect 1 coded per 4 source on average
        assert_eq!(counts.iter().sum::<usize>(), 2); // 8 / 4 = 2
    }

    #[test]
    fn adaptive_rate_increases_on_loss() {
        let mut ctrl = AdaptiveFecRate::new(0.25, 0.1, 1.0, 0.05);
        let state = dummy_state();
        ctrl.on_feedback(state, 0.2, 5, 0); // loss > target → rate doubles
        assert!(ctrl.current_rate > 0.25);
    }

    #[test]
    fn adaptive_rate_decreases_on_low_loss() {
        let mut ctrl = AdaptiveFecRate::new(0.5, 0.1, 1.0, 0.05);
        let state = dummy_state();
        ctrl.on_feedback(state, 0.0, 0, 0); // loss < target/2 → rate halves
        assert!(ctrl.current_rate < 0.5);
    }

    #[test]
    fn any_ack_policy_removes_on_first_ack() {
        use crate::wire::feedback::FeedbackPacket;
        let mut state = ReceiverAckState::default();
        let acked = vec![10u32, 11, 12];
        let pkt = FeedbackPacket::build(10, 0, 0, 0.0, &acked);
        state.update(1, &pkt);
        let mut policy = AnyAckPolicy;
        let window: Vec<u32> = (10..15).collect();
        let to_remove = policy.symbols_to_remove(&state, &window);
        assert!(to_remove.contains(&10));
        assert!(to_remove.contains(&11));
        assert!(to_remove.contains(&12));
        assert!(!to_remove.contains(&13));
    }

    #[test]
    fn all_ack_policy_requires_all_receivers() {
        use crate::wire::feedback::FeedbackPacket;
        let mut state = ReceiverAckState::default();
        let pkt1 = FeedbackPacket::build(10, 0, 0, 0.0, &[10, 11]);
        let pkt2 = FeedbackPacket::build(10, 0, 0, 0.0, &[10]);
        state.update(1, &pkt1);
        state.update(2, &pkt2);
        let mut policy = AllAckPolicy;
        let window: Vec<u32> = (10..13).collect();
        let to_remove = policy.symbols_to_remove(&state, &window);
        assert!(to_remove.contains(&10)); // acked by both
        assert!(!to_remove.contains(&11)); // only receiver 1
        assert!(!to_remove.contains(&12)); // neither
    }

    fn drain(ctrl: &mut HybridFecRate, state: EncoderState<'_>) -> usize {
        (0..100)
            .map(|_| ctrl.coded_packets_to_generate(state))
            .sum()
    }

    #[test]
    fn hybrid_repairs_the_deficit_once() {
        let mut ctrl = HybridFecRate::new(0.0, 0.0, 1.0);
        let state = dummy_state();
        ctrl.on_feedback(state, 0.0, 4, 1);
        assert_eq!(ctrl.coded_packets_to_generate(state), 2);
        assert_eq!(drain(&mut ctrl, state), 1);

        // The receiver has not seen anything sent since: do not repeat.
        ctrl.on_feedback(state, 0.0, 4, 1);
        assert_eq!(drain(&mut ctrl, state), 0);

        // It has now, and is still missing the same: the repair was lost.
        let later = EncoderState {
            receiver_high_id: 10,
            ..state
        };
        ctrl.on_feedback(later, 0.0, 4, 1);
        assert_eq!(drain(&mut ctrl, later), 3);
    }

    #[test]
    fn hybrid_repair_allows_for_its_own_loss() {
        for needed in [1, 3, 20, 200] {
            assert_eq!(HybridFecRate::repair_size(needed, 0.0), needed);
            for loss in [0.02, 0.1, 0.3, 0.5] {
                let n = HybridFecRate::repair_size(needed, loss);
                let arrive = n as f64 * (1.0 - loss);
                let deviation = (arrive * loss).sqrt();
                let enough = needed as f64 + 2.0 * deviation;
                let capped = n == needed * HybridFecRate::MAX_REPAIR_FACTOR;
                assert!(arrive >= enough || capped, "{needed} at {loss}: {n}");
                assert!(arrive < enough + 1.0, "{needed} at {loss}: {n}");
            }
        }
        assert_eq!(HybridFecRate::repair_size(0, 0.5), 0);
        assert_eq!(HybridFecRate::repair_size(3, 1.0), 12);
    }

    /// What is under way was sized for the loss already; it must not be topped
    /// up by feedback sent before it arrived.
    #[test]
    fn hybrid_does_not_repeat_the_allowance() {
        let mut ctrl = HybridFecRate::new(0.0, 0.0, 1.0);
        let state = dummy_state();
        ctrl.on_feedback(state, 0.1, 4, 1);
        assert_eq!(drain(&mut ctrl, state), 5);
        ctrl.on_feedback(state, 0.1, 4, 1);
        assert_eq!(drain(&mut ctrl, state), 0);

        let mut exact = HybridFecRate::new(0.0, 0.0, 1.0).repair_allowance(false);
        exact.on_feedback(state, 0.1, 4, 1);
        assert_eq!(drain(&mut exact, state), 3);
    }

    #[test]
    fn hybrid_sends_half_of_the_repair_at_a_time() {
        let mut ctrl = HybridFecRate::new(0.0, 0.0, 1.0);
        let state = EncoderState {
            window_size: 100,
            ..dummy_state()
        };
        ctrl.on_feedback(state, 0.0, 30, 0);
        let sent: Vec<_> = (0..8)
            .map(|_| ctrl.coded_packets_to_generate(state))
            .collect();
        assert_eq!(sent, [8, 8, 7, 4, 2, 1, 0, 0]);
    }

    /// Repair does not have to wait for a symbol, but has the same limits.
    #[test]
    fn hybrid_repairs_between_symbols() {
        let state = EncoderState {
            window_size: 100,
            ..dummy_state()
        };
        let mut ctrl = HybridFecRate::new(1.0, 1.0, 1.0).max_overhead(0.5);
        assert_eq!(ctrl.repair_packets_to_generate(state), 0);
        ctrl.on_feedback(state, 0.0, 6, 0);
        let mut sent = || ctrl.repair_packets_to_generate(state);
        assert_eq!([sent(), sent(), sent(), sent()], [3, 2, 1, 0]);

        // What was sent is not sent again with the next symbol or report, and
        // the budget of 32 is used up in the end.
        ctrl.on_feedback(state, 0.0, 6, 0);
        assert_eq!(ctrl.coded_packets_to_generate(state), 1);
        let mut total = 7;
        for i in 0..100 {
            let state = EncoderState {
                receiver_high_id: 100 + i,
                next_source_id: 100 + i,
                ..state
            };
            ctrl.on_feedback(state, 0.0, 50, 0);
            total += ctrl.repair_packets_to_generate(state);
        }
        assert_eq!(total, 32);
    }

    /// The report of one receiver says nothing about another one.
    #[test]
    fn hybrid_serves_the_receiver_that_needs_most() {
        let at = |next_source_id, receiver_high_id| EncoderState {
            window_size: 100,
            next_source_id,
            receiver_high_id,
            ..dummy_state()
        };
        let mut ctrl = HybridFecRate::new(1.0, 0.0, 1.0).repair_allowance(false);
        ctrl.on_feedback_from(1, at(20, 9), 0.5, 6, 0);
        ctrl.on_feedback_from(2, at(20, 9), 0.0, 0, 0);
        ctrl.on_feedback_from(3, at(20, 9), 0.25, 2, 0);
        assert_eq!(ctrl.rate, 0.5);
        // The same packets repair the losses of both, so 6 are enough.
        assert_eq!(drain_repair(&mut ctrl, at(20, 9)), 6);

        // One has seen all of these and misses 3 more.  The others have not seen
        // them yet, and need no more than what is on its way.
        ctrl.on_feedback_from(3, at(30, 25), 0.25, 3, 0);
        ctrl.on_feedback_from(1, at(30, 15), 0.5, 6, 0);
        assert_eq!(drain_repair(&mut ctrl, at(30, 0)), 3);
        // This one has seen the first 6 and still misses 4: 3 are on their way.
        ctrl.on_feedback_from(1, at(30, 22), 0.5, 4, 0);
        assert_eq!(drain_repair(&mut ctrl, at(30, 0)), 1);

        ctrl.on_feedback_from(1, at(40, 22), 0.5, 50, 0);
        ctrl.on_receiver_removed(1);
        assert_eq!(ctrl.rate, 0.25);
        assert_eq!(drain_repair(&mut ctrl, at(40, 0)), 0);
        ctrl.on_receiver_removed(2);
        ctrl.on_receiver_removed(3);
        assert_eq!((ctrl.rate, ctrl.in_flight.len()), (0.0, 0));
    }

    fn drain_repair(ctrl: &mut HybridFecRate, state: EncoderState<'_>) -> usize {
        let sent = core::iter::repeat_with(|| ctrl.repair_packets_to_generate(state));
        sent.take_while(|&n| n > 0).sum()
    }

    /// A burst is repaired at once, but not one after the other.
    #[test]
    fn hybrid_overhead_can_be_limited() {
        let state = EncoderState {
            window_size: 100,
            ..dummy_state()
        };
        let mut sent = [0; 2];
        for (sent, ctrl) in sent.iter_mut().zip([
            HybridFecRate::new(1.25, 0.02, 1.0),
            HybridFecRate::new(1.25, 0.02, 1.0).max_overhead(0.5),
        ]) {
            let mut ctrl = ctrl;
            for i in 0..1000 {
                let state = EncoderState {
                    receiver_high_id: i,
                    next_source_id: i,
                    ..state
                };
                ctrl.on_feedback(state, 0.6, 20, 0);
                *sent += ctrl.coded_packets_to_generate(state);
                if i == 3 {
                    assert!(*sent > 20, "{sent}");
                }
            }
        }
        assert!(sent[0] > 5000, "{sent:?}");
        assert!((500..=532).contains(&sent[1]), "{sent:?}");
    }

    #[test]
    fn hybrid_repair_is_bounded_by_the_window() {
        let mut ctrl = HybridFecRate::new(0.0, 0.0, 1.0);
        ctrl.on_feedback(dummy_state(), 0.0, u32::MAX, 0);
        assert_eq!(drain(&mut ctrl, dummy_state()), 4);
    }

    #[test]
    fn hybrid_proactive_rate_follows_loss_within_limits() {
        let mut ctrl = HybridFecRate::new(2.0, 0.1, 0.5);
        assert_eq!(drain(&mut ctrl, dummy_state()), 9); // 0.1, rounded down
        for (loss, rate) in [(0.125, 0.25), (0.9, 0.5), (0.0, 0.1)] {
            ctrl.on_feedback(dummy_state(), loss, 0, 0);
            assert_eq!(ctrl.rate, rate);
        }
    }

    #[test]
    fn loss_aware_feedback_follows_missing_symbols() {
        let mut policy = LossAwareFeedbackPolicy::new(2, 5);
        let sent: Vec<bool> = [0, 0, 0, 0, 0, 0, 1, 1, 1, 3, 2, 2, 0, 0, 0]
            .into_iter()
            .map(|nb_missing_src| {
                policy.should_send_feedback(DecoderState {
                    next_delivery_id: 0,
                    packets_received: 0,
                    loss_rate: 0.0,
                    nb_missing_src,
                    nb_not_used_coded: 0,
                })
            })
            .collect();
        let at: Vec<usize> = (0..sent.len()).filter(|&i| sent[i]).collect();
        // Idle period, new gap, busy period, bigger gap, busy period.
        assert_eq!(at, [4, 6, 8, 9, 11]);
    }
}
