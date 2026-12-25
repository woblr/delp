//! Congestion control by pacing, after the ideas of BBR.
//!
//! Loss says little about congestion when the point of the code is to live with
//! loss.  So this measures how fast packets arrive at the receiver and how
//! short the round trip can be, and keeps the sending rate near the former and
//! the amount in flight near the product of both.
//!
//! Unlike BBR it takes a growing round-trip time as the only sign that the link
//! is full.  Without a queue, packets that do not arrive were lost for other
//! reasons, and slowing down would not save them.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How fast to probe for bandwidth at the start.
const STARTUP_GAIN: f64 = 2.0;
/// One step per round trip: probe for more, drain what that queued, cruise.
const CYCLE: [f64; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];
/// Packets in flight that are always allowed.  Covers the packets the receiver
/// takes in before it reports.
const MIN_IN_FLIGHT: f64 = 32.0;
/// Gain while packets are queueing, to let the queue drain.
const QUEUE_GAIN: f64 = 0.85;
/// The rate never drops below this many packets per round trip.
const MIN_PER_ROUND_TRIP: f64 = 4.0;
const MIN_RTT_LIFETIME: Duration = Duration::from_secs(10);
/// Shortest time over which a delivery rate is measured.
const MIN_INTERVAL: Duration = Duration::from_millis(5);
/// Round trips to look at to tell a queue from single late reports.
const RTT_SAMPLES: usize = 8;
/// How far a late timer may lag behind the pacing schedule and catch up.
const CATCH_UP: Duration = Duration::from_millis(2);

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
}

/// Decides when the next packet may be sent.
///
/// [`FecSender::pacing`](super::FecSender::pacing) does all of this by itself.
/// Use a `Pacer` directly when you drive an [`Encoder`](crate::Encoder) with
/// your own I/O: send when [`next_send`](Self::next_send) has passed and fewer
/// than [`max_in_flight`](Self::max_in_flight) packets are on their way, and
/// report every packet sent and every feedback packet received.
pub struct Pacer {
    /// How long the receiver may hold back a report.
    report_delay: Duration,
    phase: Phase,
    phase_since: Instant,
    /// `(time, packets delivered, packets due by then)`, the first at least a
    /// round trip old.
    progress: VecDeque<(Instant, u32, u64)>,
    recent_rtts: VecDeque<Duration>,
    /// Estimates of the bandwidth in packets per second, descending.
    /// The flag tells those measured while the link was full.
    rates: VecDeque<(Instant, f64, bool)>,
    /// Fraction of packets lost while there is no queue.
    random_loss: f64,
    /// Whether packets are waiting in a queue somewhere.
    queueing: bool,
    min_rtt: Option<(Instant, Duration)>,
    smoothed_rtt: Option<Duration>,
    next_send: Instant,
}

impl Pacer {
    /// `report_delay` is how long the receiver usually waits at most after a
    /// packet before it sends feedback.  Queueing for less time than that goes
    /// unnoticed.
    pub fn new(now: Instant, report_delay: Duration) -> Self {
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
            queueing: false,
            min_rtt: None,
            smoothed_rtt: None,
            next_send: now,
        }
    }

    /// Shortest round trip in the last ten seconds.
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

    /// Packets that fill the link without queueing.
    pub fn link_capacity(&self) -> Option<f64> {
        Some(self.bandwidth()? * self.min_rtt()?.as_secs_f64())
    }

    /// Packets that may be in flight at once.
    pub fn max_in_flight(&self) -> f64 {
        self.link_capacity()
            .map_or(MIN_IN_FLIGHT, |c| 2.0 * c + MIN_IN_FLIGHT)
    }

    fn gain(&self) -> f64 {
        match self.phase {
            Phase::Startup { .. } => STARTUP_GAIN,
            Phase::Drain => 1.0 / STARTUP_GAIN,
            Phase::Cruise { .. } if self.queueing => QUEUE_GAIN,
            Phase::Cruise { step } => CYCLE[step],
        }
    }

    /// When the next packet may be sent.
    pub fn next_send(&self) -> Instant {
        self.next_send
    }

    /// A packet is being sent.
    pub fn on_send(&mut self, now: Instant) {
        let Some(bandwidth) = self.bandwidth() else {
            return;
        };
        let gap = Duration::from_secs_f64((1.0 / (bandwidth * self.gain())).min(0.1));
        let earliest = now.checked_sub(CATCH_UP).unwrap_or(now);
        self.next_send = self.next_send.max(earliest) + gap;
    }

    /// `delivered` counts all packets the receiver got so far, modulo 2³².  The
    /// decoder puts it into the feedback as 4 big-endian bytes of CCI.
    ///
    /// `rtt` is the age of the newest packet this feedback confirms, `due`
    /// the number of packets sent up to and including that one, and `sent` the
    /// number of all packets sent.
    pub fn on_feedback(
        &mut self,
        now: Instant,
        delivered: u32,
        rtt: Option<Duration>,
        due: u64,
        sent: u64,
    ) {
        if let Some(rtt) = rtt {
            if self
                .min_rtt
                .is_none_or(|(at, min)| rtt <= min || now - at > MIN_RTT_LIFETIME)
            {
                self.min_rtt = Some((now, rtt));
            }
            self.recent_rtts.push_back(rtt);
            if self.recent_rtts.len() > RTT_SAMPLES {
                self.recent_rtts.pop_front();
            }
            self.smoothed_rtt = Some(self.smoothed_rtt.map_or(rtt, |s| (s * 7 + rtt) / 8));
        }
        let Some(min_rtt) = self.min_rtt() else {
            return;
        };

        self.measure(now, delivered, due, min_rtt);

        let round_over = now - self.phase_since >= min_rtt;
        let bandwidth = self.bandwidth().unwrap_or(0.0);
        let next = match self.phase {
            Phase::Startup { best, stalled } if round_over => {
                if bandwidth >= best * 1.25 {
                    Phase::Startup {
                        best: bandwidth,
                        stalled: 0,
                    }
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
            Phase::Drain if now - self.phase_since >= 4 * min_rtt => Phase::Cruise { step: 2 },
            Phase::Cruise { step } if round_over => Phase::Cruise {
                step: (step + 1) % CYCLE.len(),
            },
            _ => return,
        };
        self.phase = next;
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

    fn measure(&mut self, now: Instant, delivered: u32, due: u64, min_rtt: Duration) {
        let queueing = self.detect_queue(min_rtt);
        self.queueing = queueing;
        let interval = min_rtt.max(MIN_INTERVAL);
        self.progress.push_back((now, delivered, due));
        while self
            .progress
            .get(1)
            .is_some_and(|&(at, ..)| now - at >= interval)
        {
            self.progress.pop_front();
        }
        let (since, delivered_before, due_before) = self.progress[0];
        if now - since < interval {
            return;
        }
        // Feedback may be reordered.
        let delivered = delivered.wrapping_sub(delivered_before) as i32;
        if delivered <= 0 {
            return;
        }
        let ratio = f64::from(delivered) / ((due - due_before) as f64).max(1.0);
        if !queueing && matches!(self.phase, Phase::Cruise { .. }) {
            self.random_loss += ((1.0 - ratio).clamp(0.0, 0.9) - self.random_loss) / 16.0;
        }
        let count = if queueing {
            f64::from(delivered) / (1.0 - self.random_loss)
        } else {
            // The link took everything.  Do not trust that without limit: a
            // link may also drop what is too much without queueing it.
            ((due - due_before) as f64)
                .min(2.0 * f64::from(delivered))
                .max(f64::from(delivered))
        };
        let rate = count / (now - since).as_secs_f64();
        // What was sent before the queue showed says little about the link now.
        while queueing && self.rates.front().is_some_and(|&(.., full)| !full) {
            self.rates.pop_front();
        }
        while self.rates.back().is_some_and(|&(_, r, _)| r <= rate) {
            self.rates.pop_back();
        }
        self.rates.push_back((now, rate, queueing));
        // A lower rate only shows that the link is slower if it is also full.
        // Otherwise the sender had less to send.
        while queueing && self.rates.len() > 1 && now - self.rates[0].0 > interval * 10 {
            self.rates.pop_front();
        }
        // Without a queue nothing expires; keep what can still matter.
        self.rates.truncate(64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Send over a link with a queue in virtual time.  Returns the fraction of
    /// the link used, the fraction dropped by the queue and the mean queueing
    /// delay, all measured after the first second.
    fn link(rate: f64, rtt_ms: u64, queue: f64, loss: f64) -> (f64, f64, Duration) {
        let t0 = Instant::now();
        let step = Duration::from_micros(100);
        let rtt = Duration::from_millis(rtt_ms);
        let mut pacer = Pacer::new(t0, Duration::from_millis(5));
        let mut free_at = t0;
        let mut arrivals: VecDeque<(Instant, Instant, u64)> = VecDeque::new();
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
                let wait = free_at.saturating_duration_since(now);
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
}
