//! Congestion control by pacing, after the ideas of BBR.
//!
//! Loss says little about congestion when the point of the code is to live with
//! loss.  So this measures how fast packets arrive at the receiver and how
//! short the round trip can be, and keeps the sending rate near the former and
//! the amount in flight near the product of both.
//!
//! A growing round-trip time shows that the link is full.  Loss does not, but
//! more loss than usual may: a short queue fills up and overflows with hardly
//! any delay.  In that case the sender goes at half the speed for a moment.  If
//! the loss stays, it has other reasons, and slowing down would not save
//! anything.
//!
//! [`Pacer`] does the measuring.  [`PacedPath`] feeds it: it knows which packets
//! are on their way and draws the conclusions from each feedback packet.
//! [`PacedGroup`] does so for several receivers of the same packets.
//!
//! Neither reads a clock.  They are told the time as that since any fixed
//! moment, like [`Decoder::set_time`](crate::Decoder::set_time).  A time earlier
//! than one before does no harm, but measures nothing.

use alloc::collections::{BTreeMap, VecDeque};
use core::time::Duration;

use crate::policy::{ReceiverId, SourceSymbolId};
use crate::wire::feedback::FeedbackPacket;

/// How fast to probe for bandwidth at the start.
const STARTUP_GAIN: f64 = 2.0;
/// One step per round trip: probe for more, drain what that queued, cruise.
const CYCLE: [f64; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];
/// Packets in flight that are always allowed.  Covers the packets the receiver
/// takes in before it reports.
const MIN_IN_FLIGHT: f64 = 32.0;
/// Gain while packets are queueing, to let the queue drain.
const QUEUE_GAIN: f64 = 0.85;
/// The rate never drops below this many packets per round trip.  More would be
/// too much for a slow link with several senders.
const MIN_PER_ROUND_TRIP: f64 = 2.0;
const MIN_RTT_LIFETIME: Duration = Duration::from_secs(10);
/// Loss beyond the usual that calls for a [`Phase::Probe`].
const EXCESS_LOSS: f64 = 0.1;
/// Shortest time between two of them because of loss.
const PROBE_PAUSE: Duration = Duration::from_secs(1);
/// Packets it takes at least to tell how much gets lost.
const PROBE_PACKETS: u64 = 20;
/// Shortest time over which a delivery rate is measured.
const MIN_INTERVAL: Duration = Duration::from_millis(5);
/// Round trips to look at to tell a queue from single late reports.
const RTT_SAMPLES: usize = 8;
/// How far a late timer may lag behind the pacing schedule and catch up.
const CATCH_UP: Duration = Duration::from_millis(2);
/// The same while a packet was waiting, and at most half a round trip.  On a
/// busy machine timers are late by that much again and again.  More would drop
/// more packets from short queues.
const LATE_CATCH_UP: Duration = Duration::from_millis(20);
/// How long after a late timer to doubt that a low rate is due to the link.
const LATE_LIFETIME: Duration = Duration::from_secs(1);
/// A rate below this fraction of the estimate is less than the sender should
/// have reached even with [`QUEUE_GAIN`].
const HELD_DOWN: f64 = 0.7;
/// Packets that a sender which had little to send may send at once.  The
/// bandwidth measured is then no more than what it used, and without this a
/// repair packet would wait as long as the next data takes to come.  Not for a
/// sender held up by [`Pacer::max_in_flight`]: such bursts flood shared links.
const BURST: u32 = 4;
/// Packets per round trip that a sender which had little to send lately may
/// always send, as TCP does at the start.  The bandwidth measured for it is no
/// more than what it used, and would never grow enough to let repair through.
const IDLE_PER_ROUND_TRIP: f64 = 10.0;
/// How long that applies after the sender last paused for lack of data.
const IDLE_LIFETIME: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Double the rate every round trip until the bandwidth stops growing.
    Startup {
        best: f64,
        stalled: u32,
    },
    /// Let the queue built up by startup empty.
    Drain,
    Cruise {
        step: usize,
    },
    /// Send at half the rate at which packets arrived, to see how short the
    /// round trip is and how much gets lost without congestion.
    Probe {
        /// Rate at which packets arrived before, per second.
        delivery: f64,
        /// Number of packets sent before.
        sent: u64,
        /// Set once the first packet since then was reported: the time, packets
        /// delivered and packets due.
        from: Option<(Duration, u32, u64)>,
        min_rtt: Option<Duration>,
    },
}

/// Decides when the next packet may be sent.
///
/// `FecSender::pacing` of the async transport does all of this by itself, and
/// [`PacedPath`] most of it for those who drive an [`Encoder`](crate::Encoder)
/// with their own I/O.  To use a `Pacer` directly, send when
/// [`next_send`](Self::next_send) has passed and fewer than
/// [`max_in_flight`](Self::max_in_flight) packets are on their way, and report
/// every packet sent, every one that has to wait and every feedback packet
/// received.
#[derive(Clone)]
pub struct Pacer {
    /// How long the receiver may hold back a report.
    report_delay: Duration,
    phase: Phase,
    phase_since: Duration,
    /// `(time, packets delivered, packets due by then)`, the first at least a
    /// round trip old.
    progress: VecDeque<(Duration, u32, u64)>,
    recent_rtts: VecDeque<Duration>,
    /// Estimates of the bandwidth in packets per second, descending.
    /// The flag tells those measured while the link was full.
    rates: VecDeque<(Duration, f64, bool)>,
    /// Fraction of packets lost without congestion.
    random_loss: f64,
    /// Fraction of packets lost lately.
    recent_loss: f64,
    /// Rate at which packets arrived lately, per second.
    delivery: f64,
    probed_at: Option<Duration>,
    /// Whether packets are waiting in a queue somewhere.
    queueing: bool,
    min_rtt: Option<(Duration, Duration)>,
    smoothed_rtt: Option<Duration>,
    next_send: Duration,
    /// When the sender last had nothing to send although it might have.
    idle_at: Option<Duration>,
    /// Whether a packet waits for `next_send`.
    waiting: bool,
    /// When such a packet was last sent far too late.
    late_at: Option<Duration>,
    /// Packets sent, and those of them that are no longer in flight.
    sent: u64,
    settled: u64,
    /// Whether another receiver of a group held up the sender in this round trip, while
    /// this one would have taken more.
    held_up: bool,
    /// Whether the latest measurement showed more than the link takes.
    full: bool,
}

impl Pacer {
    /// `report_delay` is how long the receiver usually waits at most after a
    /// packet before it sends feedback.  Queueing for less time than that goes
    /// unnoticed.
    pub fn new(now: Duration, report_delay: Duration) -> Self {
        Self {
            report_delay,
            phase: Phase::Startup {
                best: 0.0,
                stalled: 0,
            },
            phase_since: now,
            progress: VecDeque::from([(now, 0, 0)]),
            recent_rtts: VecDeque::new(),
            rates: VecDeque::new(),
            random_loss: 0.0,
            recent_loss: 0.0,
            delivery: 0.0,
            probed_at: None,
            queueing: false,
            min_rtt: None,
            smoothed_rtt: None,
            next_send: now,
            idle_at: None,
            waiting: false,
            late_at: None,
            sent: 0,
            settled: 0,
            held_up: false,
            full: false,
        }
    }

    /// For a receiver that others were there before.  What was sent until now says
    /// nothing about how much gets through to it.
    fn joining(now: Duration, report_delay: Duration) -> Self {
        let mut pacer = Self::new(now, report_delay);
        pacer.progress.clear();
        pacer
    }

    /// Shortest round trip lately.
    pub fn min_rtt(&self) -> Option<Duration> {
        self.min_rtt.map(|(_, rtt)| rtt)
    }
    /// Average round trip, including time spent in queues.
    pub fn smoothed_rtt(&self) -> Option<Duration> {
        self.smoothed_rtt
    }

    /// Bottleneck bandwidth in packets per second.
    fn bandwidth(&self) -> Option<f64> {
        let &(_, rate, _) = self.rates.front()?;
        Some(rate.max(MIN_PER_ROUND_TRIP / self.smoothed_rtt?.as_secs_f64().max(1e-3)))
    }

    /// Whether the bandwidth is known to be all that the link takes.
    fn is_full(&self) -> bool {
        self.rates.front().is_some_and(|&(.., full)| full)
    }

    /// Packets that fill the link without queueing.
    pub fn link_capacity(&self) -> Option<f64> {
        Some(self.bandwidth()? * self.min_rtt()?.as_secs_f64())
    }

    /// Packets that may be in flight at once.
    pub fn max_in_flight(&self) -> f64 {
        self.link_capacity()
            .map_or(MIN_IN_FLIGHT, |c| 2.0 * c + MIN_IN_FLIGHT)
    }

    fn gain(&self, common_step: Option<usize>) -> f64 {
        match self.phase {
            Phase::Startup { .. } => STARTUP_GAIN,
            Phase::Drain => 1.0 / STARTUP_GAIN,
            Phase::Cruise { .. } if self.queueing => QUEUE_GAIN,
            Phase::Cruise { step } => CYCLE[common_step.unwrap_or(step)],
            Phase::Probe { .. } => 0.5,
        }
    }

    /// Packets per second to send now.
    fn rate(&self, common_step: Option<usize>) -> Option<f64> {
        let base = match self.phase {
            Phase::Probe { delivery, .. } => delivery,
            _ => self.bandwidth()?,
        };
        let least = MIN_PER_ROUND_TRIP / self.smoothed_rtt?.as_secs_f64().max(1e-3);
        Some((base * self.gain(common_step)).max(least))
    }

    /// When the next packet may be sent.
    pub fn next_send(&self) -> Duration {
        self.next_send
    }

    /// A packet is being sent.
    pub fn on_send(&mut self, now: Duration) {
        self.on_send_in_step(now, None);
    }

    /// The same, with the step of [`CYCLE`] that all receivers of a group are in.
    fn on_send_in_step(&mut self, now: Duration, common_step: Option<usize>) {
        self.forfeit_burst(now);
        self.sent += 1;
        let waited = core::mem::take(&mut self.waiting);
        let mut catching_up = self.was_late(now, CATCH_UP);
        if now > self.next_send + CATCH_UP && !catching_up {
            if waited {
                self.late_at = Some(now);
                catching_up = true;
            } else {
                self.idle_at = Some(now);
            }
        }
        let (Some(mut rate), Some(rtt)) = (self.rate(common_step), self.smoothed_rtt) else {
            return;
        };
        if self
            .idle_at
            .is_some_and(|at| now.saturating_sub(at) < IDLE_LIFETIME)
        {
            rate = rate.max(IDLE_PER_ROUND_TRIP / rtt.as_secs_f64().max(1e-3));
        }
        let gap = Duration::from_secs_f64((1.0 / rate).min(0.1));
        let mut catch_up = CATCH_UP.max(gap * BURST);
        if catching_up {
            catch_up = catch_up.max(LATE_CATCH_UP.min(rtt / 2));
        }
        let earliest = now.saturating_sub(catch_up);
        self.next_send = self.next_send.max(earliest) + gap;
    }

    /// The next packet is ready, but has to wait for [`next_send`](Self::next_send).
    ///
    /// If it is sent much later than that, the timer was late and not the data:
    /// the sender may then catch up, and does not take the link for slower.
    pub fn on_wait(&mut self) {
        self.waiting = true;
    }

    /// Whether a timer was late within the last `time`.
    fn was_late(&self, now: Duration, time: Duration) -> bool {
        self.late_at.is_some_and(|at| now.saturating_sub(at) < time)
    }

    /// Called before the amount in flight changes: if it was at its limit, the
    /// sender did not pause for lack of data.
    fn forfeit_burst(&mut self, now: Duration) {
        if self.sent.saturating_sub(self.settled) as f64 >= self.max_in_flight() {
            self.next_send = self.next_send.max(now.saturating_sub(CATCH_UP));
        }
    }

    /// `delivered` counts all packets the receiver got so far, modulo 2³².  The
    /// decoder puts it into the feedback as 4 big-endian bytes of CCI.
    ///
    /// `rtt` is the age of the newest packet this feedback confirms, `due`
    /// the number of packets sent up to and including that one, and `sent` the
    /// number of all packets sent.
    pub fn on_feedback(
        &mut self,
        now: Duration,
        delivered: u32,
        rtt: Option<Duration>,
        due: u64,
        sent: u64,
    ) {
        self.forfeit_burst(now);
        (self.sent, self.settled) = (sent, due);
        if let Some(rtt) = rtt {
            self.min_rtt = Some(match self.min_rtt {
                Some((at, min)) if rtt > min + min / 8 => (at, min),
                // Close enough to show that it is still true.
                Some((_, min)) => (now, min.min(rtt)),
                None => (now, rtt),
            });
            self.recent_rtts.push_back(rtt);
            if self.recent_rtts.len() > RTT_SAMPLES {
                self.recent_rtts.pop_front();
            }
            self.smoothed_rtt = Some(self.smoothed_rtt.map_or(rtt, |s| (s * 7 + rtt) / 8));
        }
        let Some((min_rtt_at, min_rtt)) = self.min_rtt else {
            return;
        };

        if let Phase::Probe { .. } = self.phase {
            self.probe(now, delivered, rtt, due);
            return;
        }
        self.measure(now, delivered, due, min_rtt);

        let round_over = now.saturating_sub(self.phase_since) >= min_rtt;
        let bandwidth = self.bandwidth().unwrap_or(0.0);
        let excess_loss = self.recent_loss > self.random_loss + EXCESS_LOSS
            && self
                .probed_at
                .is_none_or(|at| now.saturating_sub(at) >= PROBE_PAUSE);
        let next = match self.phase {
            Phase::Cruise { .. }
                if excess_loss || now.saturating_sub(min_rtt_at) > MIN_RTT_LIFETIME =>
            {
                Phase::Probe {
                    delivery: self.delivery,
                    sent,
                    from: None,
                    min_rtt: None,
                }
            }
            Phase::Startup { best, stalled } if round_over => {
                if bandwidth >= best * 1.25 {
                    Phase::Startup {
                        best: bandwidth,
                        stalled: 0,
                    }
                } else if core::mem::take(&mut self.held_up) && !self.full {
                    // That it did not grow says nothing about this link.
                    Phase::Startup { best, stalled }
                } else if stalled < 2 {
                    Phase::Startup {
                        best,
                        stalled: stalled + 1,
                    }
                } else {
                    Phase::Drain
                }
            }
            Phase::Drain if (sent - due) as f64 <= self.link_capacity().unwrap_or(0.0) => {
                Phase::Cruise { step: 2 }
            }
            // Never get stuck here if the estimates are off.
            Phase::Drain if now.saturating_sub(self.phase_since) >= 4 * min_rtt => {
                Phase::Cruise { step: 2 }
            }
            Phase::Cruise { step } if round_over => Phase::Cruise {
                step: (step + 1) % CYCLE.len(),
            },
            _ => return,
        };
        self.phase = next;
        self.phase_since = now;
    }

    /// Handle feedback during a [`Phase::Probe`].
    fn probe(&mut self, now: Duration, delivered: u32, rtt: Option<Duration>, due: u64) {
        let Phase::Probe {
            delivery,
            sent,
            from,
            min_rtt,
        } = &mut self.phase
        else {
            return;
        };
        if due <= *sent {
            return;
        }
        let &mut (since, delivered_before, due_before) = from.get_or_insert((now, delivered, due));
        if let Some(rtt) = rtt {
            *min_rtt = Some(min_rtt.map_or(rtt, |min| min.min(rtt)));
        }
        let (Some(min_rtt), Some(smoothed)) = (*min_rtt, self.smoothed_rtt) else {
            return;
        };
        let due = due - due_before;
        if now.saturating_sub(since) < smoothed.max(4 * MIN_INTERVAL) || due < PROBE_PACKETS {
            return;
        }
        let delivery = *delivery;
        let delivered = f64::from(delivered.wrapping_sub(delivered_before));
        let loss = (1.0 - delivered / due as f64).clamp(0.0, 0.9);
        if self.recent_loss > loss + EXCESS_LOSS {
            // Sending less lost less: the link took no more than what arrived.
            self.rates.clear();
            self.rates.push_back((now, delivery / (1.0 - loss), true));
        }
        self.random_loss = loss;
        self.recent_loss = loss;
        self.min_rtt = Some(match self.min_rtt {
            Some((at, old)) if min_rtt > old && now.saturating_sub(at) <= MIN_RTT_LIFETIME => {
                (at, old)
            }
            // Others may be keeping the queue full.  Do not forget too soon how
            // short the round trip is without it.
            Some((_, old)) if min_rtt > old && loss > EXCESS_LOSS => {
                (now, old + (min_rtt - old) / 4)
            }
            _ => (now, min_rtt),
        });
        self.recent_rtts.clear();
        self.progress.clear();
        self.probed_at = Some(now);
        self.phase = Phase::Cruise { step: 2 };
        self.phase_since = now;
    }

    fn detect_queue(&self, min_rtt: Duration) -> bool {
        // The receiver may hold back a report for a while, and does so more
        // often the slower the sender is.  Taking that for a queue would keep
        // the sender slow.
        let slack = (self.report_delay + CATCH_UP).max(min_rtt / 8);
        self.recent_rtts
            .iter()
            .min()
            .is_some_and(|&rtt| rtt > min_rtt + slack)
    }

    fn measure(&mut self, now: Duration, delivered: u32, due: u64, min_rtt: Duration) {
        let queueing = self.detect_queue(min_rtt);
        self.queueing = queueing;
        let interval = min_rtt.max(MIN_INTERVAL);
        self.progress.push_back((now, delivered, due));
        while self
            .progress
            .get(1)
            .is_some_and(|&(at, ..)| now.saturating_sub(at) >= interval)
        {
            self.progress.pop_front();
        }
        let (since, delivered_before, due_before) = self.progress[0];
        if now.saturating_sub(since) < interval {
            return;
        }
        // Feedback may be reordered.
        let delivered = delivered.wrapping_sub(delivered_before) as i32;
        if delivered <= 0 {
            return;
        }
        let ratio = f64::from(delivered) / ((due - due_before) as f64).max(1.0);
        let loss = (1.0 - ratio).clamp(0.0, 0.9);
        self.full = queueing || loss > EXCESS_LOSS;
        self.delivery = f64::from(delivered) / now.saturating_sub(since).as_secs_f64();
        let cruising = matches!(self.phase, Phase::Cruise { .. });
        if cruising {
            self.recent_loss += (loss - self.recent_loss) / 16.0;
            // It may only rise after a probe, or congestion would pass for it.
            self.random_loss = self.random_loss.min(self.recent_loss);
        }
        let count = if queueing || cruising && loss > self.random_loss + EXCESS_LOSS {
            f64::from(delivered) / (1.0 - self.random_loss)
        } else {
            // The link took everything.  Do not trust that without limit: a
            // link may also drop what is too much without queueing it.
            ((due - due_before) as f64)
                .min(2.0 * f64::from(delivered))
                .max(f64::from(delivered))
        };
        let rate = count / now.saturating_sub(since).as_secs_f64();
        // What was sent before the queue showed says little about the link now.
        // Nor does a low rate if the sender was too late to send more.
        let held_down = self.was_late(now, LATE_LIFETIME)
            && loss < EXCESS_LOSS
            && self
                .rates
                .front()
                .is_some_and(|&(_, best, _)| rate < best * HELD_DOWN);
        while queueing && !held_down && self.rates.front().is_some_and(|&(.., full)| !full) {
            self.rates.pop_front();
        }
        while self.rates.back().is_some_and(|&(_, r, _)| r <= rate) {
            self.rates.pop_back();
        }
        self.rates.push_back((now, rate, queueing));
        // A lower rate only shows that the link is slower if it is also full.
        // Otherwise the sender had less to send.
        while queueing
            && !held_down
            && self.rates.len() > 1
            && now.saturating_sub(self.rates[0].0) > interval * 10
        {
            self.rates.pop_front();
        }
        // Without a queue nothing expires; keep what can still matter.
        self.rates.truncate(64);
    }
}

/// How long a receiver may take to answer a coded packet.
pub(crate) const FEEDBACK_DELAY: Duration = Duration::from_millis(10);
/// Wait for an answer while the round-trip time is unknown.
pub(crate) const INITIAL_WAIT: Duration = Duration::from_millis(100);
/// Longest wait for an answer.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(1);
/// What the [`Pacer`] should put down to the receiver rather than to a queue.
/// Less than [`FEEDBACK_DELAY`], which few reports use up: taking all of it into
/// account hides queues that are shorter.
const REPORT_DELAY: Duration = Duration::from_millis(5);

/// The packets that were sent.
struct Sent {
    /// The latest source symbols, when they were sent, and how many packets had been
    /// sent by then.
    sources: VecDeque<(SourceSymbolId, Duration, u64)>,
    /// When the latest packet was sent.
    last: Duration,
    /// Packets sent.
    count: u64,
}

impl Sent {
    fn new(now: Duration) -> Self {
        Self {
            sources: VecDeque::new(),
            last: now,
            count: 0,
        }
    }

    fn on_send(&mut self, source: Option<SourceSymbolId>, now: Duration) {
        self.last = now;
        self.count += 1;
        if let Some(id) = source {
            if self.sources.len() >= MAX_TIMED {
                self.sources.pop_front();
            }
            self.sources.push_back((id, now, self.count));
        }
    }

    fn find(&self, id: SourceSymbolId) -> Option<(Duration, u64)> {
        let index = self.sources.binary_search_by_key(&id, |&(id, ..)| id);
        let (_, at, nr) = self.sources[index.ok()?];
        Some((at, nr))
    }
}

/// Packets timed at most.
pub(crate) const MAX_TIMED: usize = 2048;

/// How the packets get to one receiver.
#[derive(Clone)]
struct Receiver {
    /// Symbols before this one were acknowledged or overtaken by one that was.
    next: SourceSymbolId,
    /// Shortest time from sending a symbol to its acknowledgment.  Not an
    /// average: a symbol that was lost and recovered later takes far longer.
    min_rtt: Option<Duration>,
    /// How many packets had been sent when the newest one that the receiver
    /// reacted to was.  All later ones may be in flight.
    settled: u64,
    /// Times in a row that no feedback came while too much was in flight.
    stalls: u32,
    /// Whether others were there before.
    late: bool,
    /// Without one, this only keeps track of the packets.
    pacer: Option<Pacer>,
    /// Since when its link has been known to take less than [`PacedGroup::set_min_rate`].
    slow_since: Option<Duration>,
    /// When packets last queued on the way to it.
    queued_at: Option<Duration>,
    /// When it last held up a packet because of its rate.
    limited_at: Option<Duration>,
    /// How long it has to keep up before it counts again, should it be left out.
    trial: Duration,
}

impl Receiver {
    fn new(pacer: Option<Pacer>) -> Self {
        Self {
            next: 0,
            min_rtt: None,
            settled: 0,
            stalls: 0,
            late: false,
            pacer,
            slow_since: None,
            queued_at: None,
            limited_at: None,
            trial: MIN_TRIAL,
        }
    }

    fn on_feedback(
        &mut self,
        sent: &Sent,
        feedback: &FeedbackPacket,
        missing: usize,
        now: Duration,
    ) {
        self.stalls = 0;
        // The newest symbol received is the one that was in flight last.
        let mut rtt = None;
        let high = feedback.acked_ids().last();
        if let Some(high) = high.or(feedback.first_src_id.checked_sub(1)) {
            if high >= self.next {
                self.next = high.saturating_add(1);
                if let Some((at, nr)) = sent.find(high) {
                    rtt = Some(now.saturating_sub(at));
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
        if missing == 0 {
            self.settled = sent.count;
        }
        if let Ok(delivered) = feedback.cci.as_slice().try_into() {
            let delivered = u32::from_be_bytes(delivered);
            pacer.on_feedback(now, delivered, rtt, self.settled, sent.count);
        }
    }

    /// If too much is in flight, when to go on without having heard from the
    /// receiver.  It may report late, and its report may get lost.
    fn blocked_until(&self, sent: &Sent) -> Option<Duration> {
        let pacer = self.pacer.as_ref()?;
        if ((sent.count - self.settled) as f64) < pacer.max_in_flight() {
            return None;
        }
        let wait = pacer
            .smoothed_rtt()
            .map_or(INITIAL_WAIT, |rtt| rtt * 2 + 2 * FEEDBACK_DELAY);
        Some(sent.last + (wait * (1 << self.stalls.min(4))).min(MAX_WAIT))
    }

    fn next_send(&self, sent: &Sent) -> Duration {
        let paced = self.pacer.as_ref().map_or(sent.last, Pacer::next_send);
        self.blocked_until(sent).map_or(paced, |at| at.max(paced))
    }

    /// When the next packet may be sent, if not now, and whether that is because of
    /// the rate.
    fn wait(
        &mut self,
        sent: &Sent,
        now: Duration,
        min_pause: Duration,
    ) -> Option<(Duration, bool)> {
        if let Some(at) = self.blocked_until(sent) {
            if at > now {
                return Some((at, false));
            }
            // Whatever was in flight has arrived or is lost.
            self.settled = sent.count;
            self.stalls += 1;
        }
        let at = self.pacer.as_ref()?.next_send();
        if at <= now || at < now + min_pause {
            return None;
        }
        Some((at, true))
    }

    fn is_measured(&self) -> bool {
        self.pacer.as_ref().is_some_and(|p| p.bandwidth().is_some())
    }

    /// Notice whether the link takes less than `min_rate`.  A low estimate alone may
    /// only mean that there was little to send, or that another receiver held up the
    /// sender.  So it takes packets that queue.  A machine that is busy for a moment looks
    /// the same, so that is forgotten unless this one holds up the sender or packets queue
    /// again.
    fn compare_with(&mut self, min_rate: f64, now: Duration) {
        let Some(pacer) = &self.pacer else {
            return;
        };
        if pacer.queueing {
            self.queued_at = Some(now);
        }
        let (fast, full) = (
            pacer.bandwidth().is_none_or(|rate| rate >= min_rate),
            pacer.is_full(),
        );
        if fast || !self.has_queued(now) && !self.has_limited(now) {
            self.slow_since = None;
        } else if full {
            self.slow_since.get_or_insert(now);
        }
    }

    /// Whether it seems to take more than what is being sent.  With a slow link that all
    /// share, packets queue on the way to each.
    fn has_room(&self, now: Duration) -> bool {
        self.stalls < MAX_STALLS
            && self.is_measured()
            && self.slow_since.is_none()
            && !self.has_queued(now)
    }

    /// Whether packets have queued on the way to it lately.
    fn has_queued(&self, now: Duration) -> bool {
        let lately = |at| now.saturating_sub(at) < self.slow_time();
        self.queued_at.is_some_and(lately)
    }

    /// Whether it has held up a packet because of its rate lately.
    fn has_limited(&self, now: Duration) -> bool {
        let lately = |at| now.saturating_sub(at) < self.slow_time();
        self.limited_at.is_some_and(lately)
    }

    /// How long it takes to tell that a link is too slow.
    fn slow_time(&self) -> Duration {
        let rtt = self.pacer.as_ref().and_then(Pacer::smoothed_rtt);
        SLOW_FOR.max(rtt.unwrap_or_default() * SLOW_ROUND_TRIPS)
    }

    /// Whether it has held up the sender for so long that it should be left out.
    fn is_too_slow(&self, now: Duration) -> bool {
        let Some(pacer) = &self.pacer else {
            return false;
        };
        self.has_limited(now)
            && pacer.is_full()
            && self
                .slow_since
                .is_some_and(|at| now.saturating_sub(at) >= self.slow_time())
    }
}

/// Paces the packets of an [`Encoder`](crate::Encoder) to one receiver, for
/// applications with their own I/O.
///
/// Before sending a packet, wait until [`may_send`](Self::may_send) agrees,
/// which it does at [`next_send`](Self::next_send) at the latest.  Report each
/// packet with [`on_send`](Self::on_send), and each feedback packet with
/// [`on_feedback`](Self::on_feedback).
///
/// The feedback has to carry the number of packets received, as that of
/// [`Decoder`](crate::Decoder) does.
///
/// If several receivers get the same packets, use a [`PacedGroup`].
pub struct PacedPath {
    sent: Sent,
    receiver: Receiver,
}

impl PacedPath {
    pub fn new(now: Duration) -> Self {
        Self {
            sent: Sent::new(now),
            receiver: Receiver::new(Some(Pacer::new(now, REPORT_DELAY))),
        }
    }

    /// A packet is being sent: this source symbol, or a coded packet.
    pub fn on_send(&mut self, source: Option<SourceSymbolId>, now: Duration) {
        self.sent.on_send(source, now);
        if let Some(pacer) = &mut self.receiver.pacer {
            pacer.on_send(now);
        }
    }

    /// Call this after the encoder has processed the feedback.  `window` is the
    /// number of symbols that are still not acknowledged
    /// ([`Encoder::window_size`](crate::Encoder::window_size)).
    pub fn on_feedback(&mut self, feedback: &FeedbackPacket, window: usize, now: Duration) {
        self.receiver.on_feedback(&self.sent, feedback, window, now);
    }

    /// When the next packet may be sent.  This may be in the past, and feedback
    /// may make it earlier.
    pub fn next_send(&self) -> Duration {
        self.receiver.next_send(&self.sent)
    }

    /// Whether a packet may be sent now.
    pub fn may_send(&mut self, now: Duration) -> bool {
        let wait = self.receiver.wait(&self.sent, now, Duration::ZERO);
        if let (Some((_, true)), Some(pacer)) = (wait, &mut self.receiver.pacer) {
            pacer.on_wait();
        }
        wait.is_none()
    }
}

/// Times in a row that a receiver may fail to answer before a [`PacedGroup`] goes on
/// without it.
const MAX_STALLS: u32 = 2;
/// How long a receiver has to be slower than [`PacedGroup::set_min_rate`] to be left
/// out, and how many round trips at least: a full [`CYCLE`], and as much again.
const SLOW_FOR: Duration = Duration::from_secs(1);
const SLOW_ROUND_TRIPS: u32 = 16;
/// How long one that was left out has to keep up before it counts again.  Doubles each
/// time that it turns out to be too slow after all.
const MIN_TRIAL: Duration = Duration::from_secs(1);
const MAX_TRIAL: Duration = Duration::from_secs(64);
/// How long to leave out nobody if the others were not any faster without one.  Doubles
/// each time.
const MIN_KEEP: Duration = Duration::from_secs(8);
const MAX_KEEP: Duration = Duration::from_secs(256);

/// A receiver that is too slow for the others.
struct LeftOut {
    /// Only keeps track of the packets.
    receiver: Receiver,
    /// Fraction of packets that it lost without congestion.
    usual_loss: f64,
    /// The time, the packets it had received and those due, at the first report of the
    /// current trial.
    from: Option<(Duration, u32, u64)>,
}

impl LeftOut {
    /// The packets sent per second, if it has kept up with them for long enough.
    fn keeps_up(&mut self, sent: &Sent, feedback: &FeedbackPacket, now: Duration) -> Option<f64> {
        self.receiver.on_feedback(sent, feedback, 1, now);
        let delivered = feedback.cci.as_slice().try_into().ok()?;
        let (delivered, due) = (u32::from_be_bytes(delivered), self.receiver.settled);
        let &mut (since, delivered_before, due_before) =
            self.from.get_or_insert((now, delivered, due));
        let due_since = due - due_before;
        let time = now.saturating_sub(since);
        if time < self.receiver.trial || due_since < PROBE_PACKETS {
            return None;
        }
        self.from = Some((now, delivered, due));
        // Feedback may be reordered.
        let delivered = f64::from((delivered.wrapping_sub(delivered_before) as i32).max(0));
        let loss = 1.0 - delivered / due_since as f64;
        (loss <= self.usual_loss + EXCESS_LOSS).then_some(due_since as f64 / time.as_secs_f64())
    }
}

/// Paces packets that all go to several receivers, as with multicast, for
/// applications with their own I/O.
///
/// Used like a [`PacedPath`], but told which receiver each feedback packet comes from.
/// It measures the way to each of them by itself, and sends no faster than the slowest
/// one takes.  So one on a very slow link slows down all others, unless there is a
/// [minimum](Self::set_min_rate).
///
/// Receivers need not be announced.  One that stops answering while others go on
/// holds up the packets two times, for a few round trips in all, and is then ignored
/// until it is heard from again.  The encoder still waits for it:
/// [`Silence`](crate::silence::Silence) tells when to remove it there.
pub struct PacedGroup {
    sent: Sent,
    /// Stands for those expected at the start that have not been heard from, and for all
    /// while there are none in `receivers`.
    unknown: Option<Receiver>,
    /// See [`Self::expect_receivers`].
    expected: usize,
    receivers: BTreeMap<ReceiverId, Receiver>,
    /// Those that are too slow.  None if there are no `receivers`.
    left_out: BTreeMap<ReceiverId, LeftOut>,
    /// See [`Self::set_min_rate`].
    min_rate: f64,
    /// Leave out nobody before, as it did not help the last time, and how long to wait
    /// after the next time.
    keep_until: Duration,
    keep_for: Duration,
    pacing: bool,
}

fn all_mut<'a>(
    unknown: &'a mut Option<Receiver>,
    receivers: &'a mut BTreeMap<ReceiverId, Receiver>,
) -> impl Iterator<Item = &'a mut Receiver> {
    unknown.iter_mut().chain(receivers.values_mut())
}

impl PacedGroup {
    pub fn new(now: Duration) -> Self {
        let mut group = Self::unpaced(now);
        group.set_pacing(true, now);
        group
    }

    /// Permits everything at any time.
    pub(crate) fn unpaced(now: Duration) -> Self {
        Self {
            sent: Sent::new(now),
            unknown: Some(Receiver::new(None)),
            expected: 0,
            receivers: BTreeMap::new(),
            left_out: BTreeMap::new(),
            min_rate: 0.0,
            keep_until: Duration::ZERO,
            keep_for: MIN_KEEP,
            pacing: false,
        }
    }

    pub(crate) fn set_pacing(&mut self, on: bool, now: Duration) {
        self.pacing = on;
        for receiver in all_mut(&mut self.unknown, &mut self.receivers) {
            receiver.pacer = on.then(|| Pacer::joining(now, REPORT_DELAY));
        }
        if let Some(receiver) = &mut self.unknown {
            receiver.pacer = on.then(|| Pacer::new(now, REPORT_DELAY));
        }
    }

    /// Send no more than a few packets at first until `count` receivers have been heard
    /// from, or the others do not seem to come (default: 0, for not waiting).  Call this
    /// before the first packet, like
    /// [`Encoder::expect_receivers`](crate::Encoder::expect_receivers).
    ///
    /// Without this, the rate rises as soon as the nearest one has answered, and may be too
    /// high for the link of another by the time that one is heard from.
    pub fn expect_receivers(&mut self, count: usize) {
        self.expected = count;
        self.stop_expecting();
    }

    fn stop_expecting(&mut self) {
        if !self.receivers.is_empty() && self.receivers.len() >= self.expected {
            self.unknown = None;
        }
    }

    /// Leave out receivers whose links take fewer packets per second than this, repair
    /// included, instead of slowing down to them (default: 0, for never).
    ///
    /// They still get the packets if these are sent to all, as with multicast, but lose
    /// what their links cannot take, and nothing is repaired for them.  The encoder must
    /// not count them either, so handle feedback like this:
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use delp::pace::PacedGroup;
    /// # use delp::policy::{AllAckPolicy, ConstantFecRate, NoCongestionControl, ReceiverId};
    /// # use delp::wire::feedback::FeedbackPacket;
    /// # type Encoder = delp::Encoder<AllAckPolicy, NoCongestionControl, ConstantFecRate>;
    /// fn on_feedback(
    ///     encoder: &mut Encoder,
    ///     group: &mut PacedGroup,
    ///     from: ReceiverId,
    ///     feedback: &FeedbackPacket,
    ///     now: Duration,
    /// ) {
    ///     if !group.admits(from, feedback, now) {
    ///         return;
    ///     }
    ///     encoder.handle_feedback(from, feedback);
    ///     group.on_feedback(from, feedback, encoder.unacknowledged_by(from), now);
    ///     if let Some(slow) = group.leave_out_slowest(now) {
    ///         encoder.remove_receiver(slow);
    ///     }
    /// }
    /// ```
    ///
    /// A receiver is left out once its link has been full at a lower rate for a second,
    /// or 16 round trips if that is longer, and holds up the sender.  It counts again
    /// once it has received nearly everything for a second; if it then turns out to be
    /// too slow again, for twice as long the next time, and so on.  At least one that seems
    /// to take more has to be left: if none does, for example because they share a slow
    /// link, the slowest one sets the pace as usual.  If one kept up only because the
    /// others were not any faster without it, nobody is left out for a while.
    pub fn set_min_rate(&mut self, packets_per_second: f64) {
        if packets_per_second < self.min_rate {
            // They may be fast enough now, and count again from their next feedback on.
            self.left_out.clear();
        }
        self.min_rate = packets_per_second;
    }

    /// Whether the encoder and [`Self::on_feedback`] are to be given this feedback.  Not if
    /// the receiver is left out because of [`Self::set_min_rate`] and this does not show
    /// that it keeps up by now.
    pub fn admits(&mut self, from: ReceiverId, feedback: &FeedbackPacket, now: Duration) -> bool {
        let Some(slow) = self.left_out.get_mut(&from) else {
            return true;
        };
        let Some(rate) = slow.keeps_up(&self.sent, feedback, now) else {
            return false;
        };
        if rate < self.min_rate {
            self.keep_until = now + self.keep_for;
            self.keep_for = (self.keep_for * 2).min(MAX_KEEP);
        }
        let trial = (slow.receiver.trial * 2).min(MAX_TRIAL);
        self.left_out.remove(&from);
        let receiver = Receiver {
            late: true,
            trial,
            ..Receiver::new(Some(Pacer::joining(now, REPORT_DELAY)))
        };
        self.receivers.insert(from, receiver);
        true
    }

    /// Leave out the slowest receiver if it is too slow: see [`Self::set_min_rate`].
    /// Returns which one that was, for
    /// [`Encoder::remove_receiver`](crate::Encoder::remove_receiver).  If the encoder still
    /// [expects](crate::Encoder::expect_receivers) others, it has to expect one less.
    pub fn leave_out_slowest(&mut self, now: Duration) -> Option<ReceiverId> {
        let mut others = self.receivers.values();
        if now < self.keep_until || !others.any(|r| r.has_room(now)) {
            return None;
        }
        let too_slow = self.receivers.iter().filter(|(_, r)| r.is_too_slow(now));
        let rates = too_slow.filter_map(|(&id, r)| Some((id, r.pacer.as_ref()?.bandwidth()?)));
        let (id, _) = rates.min_by(|(_, a), (_, b)| a.total_cmp(b))?;
        let mut receiver = self.receivers.remove(&id)?;
        let pacer = receiver.pacer.take();
        let slow = LeftOut {
            receiver,
            usual_loss: pacer.map_or(0.0, |p| p.random_loss),
            from: None,
        };
        self.left_out.insert(id, slow);
        self.expected = self.expected.saturating_sub(1);
        self.stop_expecting();
        Some(id)
    }

    /// Receivers that are left out at the moment because of [`Self::set_min_rate`].
    pub fn left_out(&self) -> impl Iterator<Item = ReceiverId> + '_ {
        self.left_out.keys().copied()
    }

    /// A packet is being sent: this source symbol, or a coded packet.
    pub fn on_send(&mut self, source: Option<SourceSymbolId>, now: Duration) {
        self.sent.on_send(source, now);
        if !self.pacing {
            return;
        }
        let step = self.common_step();
        for receiver in all_mut(&mut self.unknown, &mut self.receivers) {
            if let Some(pacer) = &mut receiver.pacer {
                pacer.on_send_in_step(now, step);
            }
        }
    }

    /// If each receiver probed for more bandwidth when it likes, the others would hold
    /// it down, and one of them would always be making up for a probe.  So all
    /// follow the slowest one.
    fn common_step(&self) -> Option<usize> {
        if self.receivers.len() < 2 {
            return None;
        }
        let pacers = self.receivers.values().filter(|r| r.stalls < MAX_STALLS);
        let cruising = pacers.filter_map(|r| {
            let pacer = r.pacer.as_ref()?;
            match pacer.phase {
                Phase::Cruise { step } => Some((pacer.bandwidth()?, step)),
                _ => None,
            }
        });
        let slowest = cruising.min_by(|(a, _), (b, _)| a.total_cmp(b));
        slowest.map(|(_, step)| step)
    }

    /// Call this after the encoder has processed the feedback of the receiver `from`.
    /// `missing` is the number of symbols that this one has not acknowledged
    /// ([`Encoder::unacknowledged_by`](crate::Encoder::unacknowledged_by)).
    pub fn on_feedback(
        &mut self,
        from: ReceiverId,
        feedback: &FeedbackPacket,
        missing: usize,
        now: Duration,
    ) {
        let (unknown, pacing) = (&self.unknown, self.pacing);
        let receiver = self.receivers.entry(from).or_insert_with(|| {
            // Those expected have been there from the start, and so has the first one.
            unknown.clone().unwrap_or_else(|| Receiver {
                late: true,
                ..Receiver::new(pacing.then(|| Pacer::joining(now, REPORT_DELAY)))
            })
        });
        receiver.on_feedback(&self.sent, feedback, missing, now);
        receiver.compare_with(self.min_rate, now);
        self.stop_expecting();
    }

    /// Take a receiver out of account that has left.  Returns `false` if nothing was
    /// heard from such a receiver.  If it comes back, it is a new one.
    pub fn remove_receiver(&mut self, receiver: ReceiverId) -> bool {
        if self.left_out.remove(&receiver).is_some() {
            return true;
        }
        let known = self.receivers.remove(&receiver).is_some();
        if known && self.receivers.is_empty() {
            // Better slow ones than none.
            self.left_out.clear();
            let pacer = Pacer::joining(self.sent.last, REPORT_DELAY);
            let mut unknown = Receiver::new(self.pacing.then_some(pacer));
            unknown.settled = self.sent.count;
            self.unknown = Some(unknown);
        }
        known
    }

    /// Receivers that feedback has come from, except those that were removed or are left
    /// out.
    pub fn receiver_ids(&self) -> impl Iterator<Item = ReceiverId> + '_ {
        self.receivers.keys().copied()
    }

    /// Whether receivers that do not answer, and late ones too new to know how fast their
    /// links are, are to be ignored because there are others.
    fn ignores(&self) -> (bool, bool) {
        let mut answering = self.receivers.values().filter(|r| r.stalls < MAX_STALLS);
        let measured = answering.clone().any(Receiver::is_measured);
        (answering.next().is_some(), measured)
    }

    fn counts(receiver: &Receiver, ignores: (bool, bool)) -> bool {
        let (silent, new) = ignores;
        !(silent && receiver.stalls >= MAX_STALLS
            || new && receiver.late && !receiver.is_measured())
    }

    /// When the next packet may be sent.  This may be in the past, and feedback
    /// may make it earlier.
    pub fn next_send(&self) -> Duration {
        let ignores = self.ignores();
        let receivers = self.unknown.iter().chain(self.receivers.values());
        let counting = receivers.filter(|r| Self::counts(r, ignores));
        let times = counting.map(|r| r.next_send(&self.sent));
        times.max().unwrap_or(self.sent.last)
    }

    /// Whether a packet may be sent now.
    pub fn may_send(&mut self, now: Duration) -> bool {
        self.wait(now, Duration::ZERO).is_none()
    }

    /// When to send the next packet, if not now.  Pacing does not ask for waits
    /// shorter than `min_pause`.
    pub(crate) fn wait(&mut self, now: Duration, min_pause: Duration) -> Option<Duration> {
        if !self.pacing {
            return None;
        }
        let ignores = self.ignores();
        // The latest time, whether it is because of the rate, and whose it is.
        let mut latest: Option<(Duration, bool, usize)> = None;
        for (index, receiver) in all_mut(&mut self.unknown, &mut self.receivers).enumerate() {
            if Self::counts(receiver, ignores) {
                let wait = receiver.wait(&self.sent, now, min_pause);
                latest = latest.max(wait.map(|(at, by_rate)| (at, by_rate, index)));
            }
        }
        let (at, by_rate, limiting) = latest?;
        for (index, receiver) in all_mut(&mut self.unknown, &mut self.receivers).enumerate() {
            let ready = receiver.next_send(&self.sent) <= now;
            if index == limiting && by_rate {
                receiver.limited_at = Some(now);
            }
            let Some(pacer) = &mut receiver.pacer else {
                continue;
            };
            if index != limiting {
                pacer.held_up |= ready;
                // If another one holds up the packet, that is no late timer.
                pacer.waiting = false;
            } else if by_rate {
                pacer.on_wait();
            }
        }
        Some(at)
    }
}

/// What only the async transport asks for.
#[cfg(feature = "async")]
impl PacedGroup {
    pub(crate) fn is_pacing(&self) -> bool {
        self.pacing
    }

    /// When the latest packet was sent.
    pub(crate) fn last_send(&self) -> Duration {
        self.sent.last
    }

    /// Shortest round trip to this receiver.
    pub(crate) fn min_rtt_to(&self, receiver: ReceiverId) -> Option<Duration> {
        self.receivers.get(&receiver)?.min_rtt
    }

    /// Shortest round trip to any receiver.
    pub(crate) fn shortest_rtt(&self) -> Option<Duration> {
        self.receivers.values().filter_map(|r| r.min_rtt).min()
    }

    /// Shortest round trip to the receiver that is farthest away, of those that answer.
    pub(crate) fn longest_rtt(&self) -> Option<Duration> {
        let (silent, _) = self.ignores();
        let receivers = self.receivers.values();
        let answering = receivers.filter(|r| !silent || r.stalls < MAX_STALLS);
        answering.filter_map(|r| r.min_rtt).max()
    }

    /// Source symbols sent after `time` that this receiver has not reacted to.
    pub(crate) fn sources_since(&self, receiver: ReceiverId, time: Duration) -> usize {
        let next = self.receivers.get(&receiver).map_or(0, |r| r.next);
        let latest = self.sent.sources.iter().rev();
        latest
            .take_while(|&&(id, at, _)| id >= next && at > time)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Send over a link with a queue in virtual time.  Returns the fraction of
    /// the link used, the fraction dropped by the queue and the mean queueing
    /// delay, all measured after the first second.
    fn link(rate: f64, rtt_ms: u64, queue: f64, loss: f64) -> (f64, f64, Duration) {
        let t0 = Duration::ZERO;
        let step = Duration::from_micros(100);
        let rtt = Duration::from_millis(rtt_ms);
        let mut pacer = Pacer::new(t0, Duration::from_millis(5));
        let mut free_at = t0;
        let mut arrivals: VecDeque<(Duration, Duration, u64)> = VecDeque::new();
        let (mut sent, mut confirmed, mut received) = (0u64, 0u64, 0u32);
        let (mut offered, mut dropped, mut passed) = (0u32, 0u32, 0u32);
        let mut waited = Duration::ZERO;
        let mut rng = 1u32;
        let end = t0 + Duration::from_secs(6);
        let mut now = t0;
        while now < end {
            now += step;
            while arrivals.front().is_some_and(|a| a.0 <= now) {
                let (_, sent_at, nr) = arrivals.pop_front().unwrap();
                received += 1;
                if received % 4 == 0 {
                    confirmed = nr;
                    pacer.on_feedback(now, received, Some(now - sent_at), confirmed, sent);
                }
            }
            while pacer.next_send() <= now && ((sent - confirmed) as f64) < pacer.max_in_flight() {
                pacer.on_send(now);
                sent += 1;
                let counts = now - t0 > Duration::from_secs(1);
                let wait = free_at.saturating_sub(now);
                offered += u32::from(counts);
                if wait.as_secs_f64() * rate >= queue {
                    dropped += u32::from(counts);
                    continue;
                }
                free_at = free_at.max(now) + Duration::from_secs_f64(1.0 / rate);
                if counts {
                    passed += 1;
                    waited += wait;
                }
                rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if f64::from(rng >> 8) / f64::from(1u32 << 24) >= loss {
                    arrivals.push_back((free_at + rtt, now, sent));
                }
            }
        }
        (
            f64::from(passed) / (rate * 5.0),
            f64::from(dropped) / f64::from(offered),
            waited / passed.max(1),
        )
    }

    #[test]
    fn fills_the_link_without_filling_the_queue() {
        for (rate, rtt, queue, loss) in [
            (1200.0, 50, 64.0, 0.0),
            (1200.0, 50, 64.0, 0.1),
            (1200.0, 50, 64.0, 0.4),
            (6000.0, 50, 300.0, 0.01),
            (1200.0, 200, 250.0, 0.0),
            (250.0, 20, 50.0, 0.0),
        ] {
            let (used, dropped, waited) = link(rate, rtt, queue, loss);
            let case = format!(
                "{rate}/s {rtt}ms q={queue} loss={loss}: {used:.2} {dropped:.3} {waited:?}"
            );
            println!("{case}");
            assert!(used > 0.8, "{case}");
            // With this much random loss, congestion is harder to make out.
            let (max_dropped, max_queue) = if loss > 0.3 { (0.1, 0.75) } else { (0.05, 0.5) };
            assert!(dropped < max_dropped, "{case}");
            assert!(waited.as_secs_f64() * rate < queue * max_queue, "{case}");
        }
    }

    /// A sender with little to send does not wait to send a few packets in a
    /// row, although it has never shown how fast the link is.
    #[test]
    fn lets_a_slow_sender_repair_at_once() {
        let t0 = Duration::ZERO;
        let ms = Duration::from_millis;
        let mut pacer = Pacer::new(t0, ms(5));
        let (mut waiting, mut on_the_way) = (VecDeque::new(), VecDeque::new());
        let (mut sent, mut due) = (0u64, 0u64);
        let mut held_up = Duration::ZERO;
        for step in 0..100_000u32 {
            let now = t0 + ms(1) * step / 10;
            // One packet every 10 ms, and three more with every fifth.
            if step % 100 == 0 {
                let n = if step % 500 == 0 { 4 } else { 1 };
                waiting.extend([now; 4].into_iter().take(n));
            }
            while on_the_way.front().is_some_and(|&at| now - at >= ms(50)) {
                let at = on_the_way.pop_front().unwrap();
                due += 1;
                pacer.on_feedback(now, due as u32, Some(now - at), due, sent);
            }
            while !waiting.is_empty() && pacer.next_send() <= now {
                held_up += now - waiting.pop_front().unwrap();
                pacer.on_send(now);
                on_the_way.push_back(now);
                sent += 1;
            }
        }
        println!("{sent} packets held up for {held_up:?}");
        assert!(held_up / (sent as u32) < ms(1) / 2, "{held_up:?}");
    }

    /// A flow in [`share`].
    enum Flow {
        Paced(Box<Pacer>),
        /// A model of TCP: a window that grows until a packet is lost.
        Tcp {
            cubic: bool,
            cwnd: f64,
            slow_start: bool,
            max: f64,
            reduced_at: Duration,
            /// Losses up to this packet belong to the same event.
            recover: u64,
        },
    }

    struct State {
        flow: Flow,
        start: Duration,
        sent: u64,
        settled: u64,
        received: u32,
        delivered: u32,
        last_send: Duration,
        stalled_until: Duration,
        /// (time the sender hears of it, sent at, number, lost)
        events: VecDeque<(Duration, Duration, u64, bool)>,
    }

    struct Share {
        /// Fraction of the link each flow used.
        used: Vec<f64>,
        dropped: f64,
        queue: f64,
    }

    /// Flows that share one queue, in virtual time.  `kinds` has a kind and a
    /// start in seconds for each.  Measured over the last two thirds.
    fn share(rate: f64, rtt_ms: u64, queue: f64, secs: u64, kinds: &[(char, u64)]) -> Share {
        share_busy(rate, rtt_ms, queue, secs, kinds, (0.0, Duration::ZERO))
    }

    /// The same on a busy machine: this many times per second, and for up to
    /// this long, a paced flow does nothing.
    fn share_busy(
        rate: f64,
        rtt_ms: u64,
        queue: f64,
        secs: u64,
        kinds: &[(char, u64)],
        stall: (f64, Duration),
    ) -> Share {
        let mut rng = 1u32;
        let mut random = || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f64::from(rng >> 8) / f64::from(1u32 << 24)
        };
        let t0 = Duration::ZERO;
        let rtt = Duration::from_millis(rtt_ms);
        let mut flows: Vec<State> = kinds
            .iter()
            .map(|&(kind, at)| {
                let start = t0 + Duration::from_secs(at);
                State {
                    flow: match kind {
                        'p' => Flow::Paced(Box::new(Pacer::new(start, Duration::from_millis(5)))),
                        _ => Flow::Tcp {
                            cubic: kind == 'c',
                            cwnd: 10.0,
                            slow_start: true,
                            max: 0.0,
                            reduced_at: start,
                            recover: 0,
                        },
                    },
                    start,
                    sent: 0,
                    settled: 0,
                    received: 0,
                    delivered: 0,
                    last_send: start,
                    stalled_until: start,
                    events: VecDeque::new(),
                }
            })
            .collect();
        let mut free_at = t0;
        let (mut offered, mut dropped, mut waited) = (0u32, 0u32, 0.0);
        let from = t0 + Duration::from_secs(secs) / 3;
        let end = t0 + Duration::from_secs(secs);
        let mut now = t0;
        while now < end {
            now += Duration::from_micros(100);
            for f in &mut flows {
                if stall.0 > 0.0 && random() < stall.0 / 10_000.0 {
                    f.stalled_until = now + stall.1.mul_f64(random());
                }
            }
            for f in &mut flows {
                while f.stalled_until <= now && f.events.front().is_some_and(|e| e.0 <= now) {
                    let (_, sent_at, nr, lost) = f.events.pop_front().unwrap();
                    let took = now - sent_at;
                    f.received += u32::from(!lost);
                    f.delivered += u32::from(!lost && now >= from);
                    match &mut f.flow {
                        Flow::Paced(p) => {
                            if !lost && f.received % 4 == 0 {
                                f.settled = nr;
                                p.on_feedback(now, f.received, Some(took), nr, f.sent);
                            }
                        }
                        Flow::Tcp {
                            cubic,
                            cwnd,
                            slow_start,
                            max,
                            reduced_at,
                            recover,
                        } => {
                            f.settled = nr;
                            if lost {
                                if nr > *recover {
                                    *recover = f.sent;
                                    *slow_start = false;
                                    *max = *cwnd;
                                    *cwnd = (*cwnd * if *cubic { 0.7 } else { 0.5 }).max(2.0);
                                    *reduced_at = now;
                                }
                            } else if *slow_start {
                                *cwnd += 1.0;
                            } else if *cubic {
                                let t = (now - *reduced_at).as_secs_f64();
                                let k = (*max * 0.3 / 0.4).cbrt();
                                let target = 0.4 * (t + took.as_secs_f64() - k).powi(3) + *max;
                                // No slower than Reno would be.
                                let reno = *max * 0.7 + 0.53 * t / took.as_secs_f64();
                                let target = target.max(reno).min(*cwnd * 1.5);
                                *cwnd += ((target - *cwnd) / *cwnd).max(0.01 / *cwnd);
                            } else {
                                *cwnd += 1.0 / *cwnd;
                            }
                        }
                    }
                }
            }
            // Take turns, so that no flow always finds the free place first.
            for turn in 0..flows.len() {
                let i = (turn + (now - t0).as_micros() as usize / 100) % flows.len();
                let f = &mut flows[i];
                if now < f.start || now < f.stalled_until {
                    continue;
                }
                loop {
                    let in_flight = (f.sent - f.settled) as f64;
                    match &mut f.flow {
                        Flow::Paced(p) => {
                            if in_flight >= p.max_in_flight() {
                                let wait = p
                                    .smoothed_rtt()
                                    .map_or(100, |rtt| 2 * rtt.as_millis() as u64 + 20);
                                if now < f.last_send + Duration::from_millis(wait) {
                                    break;
                                }
                                f.settled = f.sent;
                            }
                            if p.next_send() > now {
                                p.on_wait();
                                break;
                            }
                            p.on_send(now);
                            f.last_send = now;
                        }
                        Flow::Tcp { cwnd, .. } => {
                            if in_flight >= *cwnd {
                                break;
                            }
                        }
                    }
                    f.sent += 1;
                    let wait = free_at.saturating_sub(now);
                    let lost = wait.as_secs_f64() * rate >= queue;
                    if now >= from {
                        offered += 1;
                        dropped += u32::from(lost);
                        waited += wait.as_secs_f64() * rate;
                    }
                    if !lost {
                        free_at = free_at.max(now) + Duration::from_secs_f64(1.0 / rate);
                    }
                    f.events.push_back((free_at + rtt, now, f.sent, lost));
                }
            }
        }
        let measured = (end - from).as_secs_f64();
        Share {
            used: flows
                .iter()
                .map(|f| f64::from(f.delivered) / (rate * measured))
                .collect(),
            dropped: f64::from(dropped) / f64::from(offered.max(1)),
            queue: waited / f64::from(offered.max(1)),
        }
    }

    const LINKS: [(f64, u64, f64); 5] = [
        (1200.0, 50, 16.0),
        (1200.0, 50, 64.0),
        (1200.0, 50, 250.0),
        (6000.0, 50, 300.0),
        // So short a queue that its delay hardly shows.
        (6000.0, 20, 60.0),
    ];

    /// Sends for longer than a round-trip time is remembered.
    #[test]
    fn shares_a_link_evenly_with_its_own_kind() {
        let together = [('p', 0); 4];
        let one_by_one = [('p', 0), ('p', 3), ('p', 6), ('p', 9)];
        for (rate, rtt, queue) in LINKS {
            for flows in [&together[..1], &together[..2], &together, &one_by_one] {
                let r = share(rate, rtt, queue, 60, flows);
                let case = format!(
                    "{rate}/s {rtt}ms q={queue}: {:.2?} dropped {:.3} queue {:.0}",
                    r.used, r.dropped, r.queue
                );
                println!("{case}");
                let even = 1.0 / flows.len() as f64;
                assert!(r.used.iter().all(|&u| u > even * 0.7), "{case}");
                assert!(r.used.iter().sum::<f64>() > 0.9, "{case}");
                assert!(r.dropped < 0.05, "{case}");
            }
        }
    }

    /// Each of them has only two to four packets on the way at a time.
    #[test]
    fn several_senders_do_not_flood_a_slow_link() {
        for (rate, rtt, queue) in [(1000.0, 17, 12.0), (1300.0, 8, 41.0), (1000.0, 20, 49.0)] {
            let flows: Vec<_> = (0..5).map(|i| ('p', i)).collect();
            let r = share(rate, rtt, queue, 60, &flows);
            let case = format!(
                "{rate}/s {rtt}ms q={queue}: {:.2?} dropped {:.3}",
                r.used, r.dropped
            );
            println!("{case}");
            assert!(r.dropped < 0.15, "{case}");
            assert!(r.used.iter().sum::<f64>() > 0.9, "{case}");
        }
    }

    /// It may get less than its share next to TCP, which fills the queue, but
    /// must not take the link away from it.
    #[test]
    fn leaves_room_for_tcp() {
        for (rate, rtt, queue) in LINKS {
            for flows in [
                [('r', 0), ('p', 5)],
                [('p', 0), ('r', 5)],
                [('c', 0), ('p', 5)],
                [('p', 0), ('c', 5)],
            ] {
                let r = share(rate, rtt, queue, 60, &flows);
                let tcp = usize::from(flows[0].0 == 'p');
                let case = format!(
                    "{rate}/s {rtt}ms q={queue}: {} got {:.2}, paced {:.2}, dropped {:.3}",
                    if flows[tcp].0 == 'c' { "CUBIC" } else { "Reno" },
                    r.used[tcp],
                    r.used[1 - tcp],
                    r.dropped
                );
                println!("{case}");
                assert!(r.used[tcp] > 0.12, "{case}");
                assert!(r.dropped < 0.05, "{case}");
            }
        }
    }

    /// Two programs on a busy machine, in virtual time: whenever one of them has
    /// something to do, it gets to it late.  `stall` is the chance of that and
    /// the longest it takes, until `busy_until`.  Returns the fraction of the link
    /// used per half second, and the fraction dropped by the queue.
    fn busy(
        (rate, rtt_ms, queue): (f64, u64, f64),
        stall: (f64, Duration),
        busy_until: Duration,
        seed: u32,
    ) -> (Vec<f64>, f64) {
        let one_way = Duration::from_millis(rtt_ms) / 2;
        let mut rng = seed;
        let mut random = || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f64::from(rng >> 8) / f64::from(1u32 << 24)
        };
        let mut wake = |at: Duration| {
            if at < busy_until && random() < stall.0 {
                at + stall.1.mul_f64(random())
            } else {
                at
            }
        };
        let mut pacer = Pacer::new(Duration::ZERO, REPORT_DELAY);
        // (arrives, sent at, number) and (arrives, sent at, number, received)
        let mut data: VecDeque<(Duration, Duration, u64)> = VecDeque::new();
        let mut reports: VecDeque<(Duration, Duration, u64, u32)> = VecDeque::new();
        let (mut sender_runs, mut receiver_runs) = (None, None);
        let (mut sent, mut settled, mut received, mut dropped) = (0u64, 0u64, 0u32, 0u32);
        let mut free_at = Duration::ZERO;
        let mut used = Vec::new();
        let mut now = Duration::ZERO;
        while now < Duration::from_secs(8) {
            now += Duration::from_micros(100);
            if now.as_micros() % 500_000 == 0 {
                used.push(-f64::from(received));
            }
            if receiver_runs.is_none() && data.front().is_some_and(|p| p.0 <= now) {
                receiver_runs = Some(wake(now));
            }
            if receiver_runs.is_some_and(|at| at <= now) {
                receiver_runs = None;
                while data.front().is_some_and(|p| p.0 <= now) {
                    let (_, at, nr) = data.pop_front().unwrap();
                    received += 1;
                    if received % 4 == 0 {
                        reports.push_back((now + one_way, at, nr, received));
                    }
                }
            }
            let open = ((sent - settled) as f64) < pacer.max_in_flight();
            let due = open && pacer.next_send() <= now;
            if sender_runs.is_none() && (due || reports.front().is_some_and(|r| r.0 <= now)) {
                sender_runs = Some(wake(now));
            }
            if sender_runs.is_none_or(|at| at > now) {
                continue;
            }
            sender_runs = None;
            while reports.front().is_some_and(|r| r.0 <= now) {
                let (_, at, nr, received) = reports.pop_front().unwrap();
                settled = nr;
                pacer.on_feedback(now, received, Some(now - at), nr, sent);
            }
            while ((sent - settled) as f64) < pacer.max_in_flight() {
                if pacer.next_send() > now {
                    pacer.on_wait();
                    break;
                }
                pacer.on_send(now);
                sent += 1;
                if free_at.saturating_sub(now).as_secs_f64() * rate >= queue {
                    dropped += 1;
                    continue;
                }
                free_at = free_at.max(now) + Duration::from_secs_f64(1.0 / rate);
                data.push_back((free_at + one_way, now, sent));
            }
        }
        let mut before = 0.0;
        for u in &mut used {
            let total = -*u;
            *u = (total - before) / (rate / 2.0);
            before = total;
        }
        (used, f64::from(dropped) / sent as f64)
    }

    /// Each case is the mean of several runs, with the fractions of the link
    /// used while the machine is busy and in the two seconds after that.
    #[test]
    fn late_timers_do_not_keep_the_sender_slow() {
        for link in LINKS {
            for (chance, ms) in [(0.1, 20), (0.5, 10), (0.5, 20)] {
                let (mut during, mut after, mut dropped) = (0.0, 0.0, 0.0);
                for seed in 1..=20 {
                    let stall = (chance, Duration::from_millis(ms));
                    let (used, lost) = busy(link, stall, Duration::from_secs(4), seed * 7919);
                    during += used[2..8].iter().sum::<f64>() / 6.0 / 20.0;
                    after += used[8..12].iter().sum::<f64>() / 4.0 / 20.0;
                    dropped += lost / 20.0;
                }
                let case = format!(
                    "{link:?} {chance} {ms}ms: busy {during:.2} after {after:.2} dropped {dropped:.3}"
                );
                println!("{case}");
                assert!(during > 0.35, "{case}");
                assert!(after > 0.7, "{case}");
                assert!(dropped < 0.1, "{case}");
            }
        }
    }

    /// Catching up must not make them flood the link together.
    #[test]
    fn late_timers_do_not_flood_a_shared_link() {
        for (rate, rtt, queue) in LINKS {
            for n in [2, 4] {
                let flows: Vec<_> = (0..n).map(|i| ('p', i)).collect();
                let stall = (5.0, Duration::from_millis(20));
                let r = share_busy(rate, rtt, queue, 40, &flows, stall);
                let case = format!(
                    "{rate}/s {rtt}ms q={queue}: {:.2?} dropped {:.3}",
                    r.used, r.dropped
                );
                println!("{case}");
                assert!(r.used.iter().sum::<f64>() > 0.8, "{case}");
                assert!(r.dropped < 0.1, "{case}");
            }
        }
    }

    /// Only a packet that had to wait makes up for lost time, not one that came
    /// late.
    #[test]
    fn a_pause_for_lack_of_data_is_not_a_late_timer() {
        let ms = Duration::from_millis;
        let burst = |wait_again: bool| {
            let mut pacer = Pacer::new(Duration::ZERO, REPORT_DELAY);
            pacer.on_send(Duration::ZERO);
            pacer.on_feedback(ms(50), 1, Some(ms(50)), 1, 1);
            pacer.on_feedback(ms(100), 100, Some(ms(50)), 100, 100);
            // Waits, and is sent in time.
            pacer.on_wait();
            pacer.on_send(pacer.next_send().max(ms(100)));
            if wait_again {
                pacer.on_wait();
            }
            let now = pacer.next_send() + ms(500);
            let mut sent = 0;
            while pacer.next_send() <= now {
                pacer.on_send(now);
                sent += 1;
            }
            sent
        };
        let (idle, late) = (burst(false), burst(true));
        println!("{idle} at once after a pause, {late} after a late timer");
        assert!(late >= 3 * idle, "{idle} {late}");
    }

    /// The senders of the async transport and the C interface only ask this.
    #[test]
    fn a_paced_path_notices_late_timers() {
        let ms = Duration::from_millis;
        let mut path = PacedPath::new(Duration::ZERO);
        path.receiver.pacer.as_mut().unwrap().next_send = ms(10);
        assert!(!path.may_send(ms(5)));
        path.on_send(None, ms(30));
        assert_eq!(path.receiver.pacer.as_ref().unwrap().late_at, Some(ms(30)));
        // Nothing waited for this one.
        assert!(path.may_send(ms(500)));
        path.on_send(None, ms(500));
        let pacer = path.receiver.pacer.as_ref().unwrap();
        assert_eq!(
            (pacer.late_at, pacer.idle_at),
            (Some(ms(30)), Some(ms(500)))
        );
    }
}
