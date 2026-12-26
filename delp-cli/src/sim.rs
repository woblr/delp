//! `delp sim` — run the codec over a simulated network in virtual time.
//!
//! The channel is a Gilbert-Elliott model: it alternates between a good state
//! that delivers everything and a bad state that loses everything, which gives
//! losses the burstiness real links have.  Nothing here depends on the wall
//! clock, so a given seed always produces the same result.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::Duration;

use anyhow::ensure;
use bytes::Bytes;

use delp::codec::{Decoder, DecoderEvent, Encoder, EncoderOutput};
use delp::config::{BackpressureMode, DecoderConfig, EncoderConfig, Field, MatrixStrategy};
use delp::policy::{FecRateController, FeedbackPolicy};
use delp::wire::{CommonHeader, DelpPacket};
use delp::{
    AnyAckPolicy, ConstantFecRate, ConstantFeedbackPolicy, HybridFecRate, LossAwareFeedbackPolicy,
    NoCongestionControl,
};

#[derive(Clone, Copy, Debug)]
pub enum Rate {
    /// Coded packets per source packets.
    Fixed(usize, usize),
    /// [`HybridFecRate`] with this margin.
    Hybrid(f64),
}

#[derive(Clone, Debug)]
pub struct Scenario {
    pub symbols: u32,
    pub symbol_size: usize,
    /// Fewest and most bytes of data in a symbol, uniformly distributed.  Zeros
    /// make up the rest.
    pub data: (usize, usize),
    /// Leave those zeros out of the packets.
    pub trim: bool,
    pub window: usize,
    pub field: Field,
    pub rate: Rate,
    /// Packets the receiver takes in per feedback packet it sends.
    pub feedback_every: u32,
    /// With [`LossAwareFeedbackPolicy`]: the period while symbols are missing.
    pub feedback_busy: Option<u32>,
    /// Send repair as soon as feedback asks for it, not with the next symbol.
    pub repair_at_once: bool,
    /// Send a coded packet once no symbol has followed the last one for this long
    /// on a link that loses packets.
    pub fill_gaps_us: Option<u64>,
    /// Average fraction of packets lost, in both directions.
    pub loss: f64,
    /// Mean number of consecutive packets lost.
    pub burst: f64,
    /// Time between source symbols, in microseconds.
    pub interval_us: u64,
    pub delay_us: u64,
    /// Extra delay per packet, uniform in `0..=jitter_us`; causes reordering.
    pub jitter_us: u64,
    /// Longest time the decoder holds a symbol back for a missing one.
    pub max_wait_us: Option<u64>,
    /// Deliver symbols as they come instead of in order.
    pub unordered: bool,
    pub seed: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub channel_lost: u64,
    pub sent: u64,
    /// Bytes of data, and of all packets that carry it or repair it.
    pub data_bytes: u64,
    pub sent_bytes: u64,
    pub source_sent: u64,
    /// Bytes in front of the payload of all coded packets, and of the one that
    /// has the most.
    pub coded_header_bytes: u64,
    pub max_coded_header: usize,
    pub feedback_sent: u64,
    pub symbols: u64,
    pub undelivered: u64,
    /// Submission-to-delivery time of each delivered symbol, ascending.
    pub latency_us: Vec<u64>,
}

impl Report {
    pub fn residual_loss(&self) -> f64 {
        self.undelivered as f64 / self.symbols.max(1) as f64
    }
    /// Fraction of symbols not delivered within `playout_us` of submission.
    pub fn unusable(&self, playout_us: u64) -> f64 {
        let in_time = self.latency_us.partition_point(|&l| l <= playout_us);
        1.0 - in_time as f64 / self.symbols.max(1) as f64
    }
    pub fn channel_loss(&self) -> f64 {
        self.channel_lost as f64 / self.sent.max(1) as f64
    }
    pub fn overhead(&self) -> f64 {
        (self.sent - self.source_sent) as f64 / self.source_sent.max(1) as f64
    }
    pub fn mean_coded_header(&self) -> f64 {
        self.coded_header_bytes as f64 / (self.sent - self.source_sent).max(1) as f64
    }
    pub fn mean_latency_ms(&self) -> f64 {
        let sum: u64 = self.latency_us.iter().sum();
        sum as f64 / self.latency_us.len().max(1) as f64 / 1000.0
    }
    pub fn latency_ms(&self, quantile: f64) -> f64 {
        let last = self.latency_us.len().saturating_sub(1);
        let i = (last as f64 * quantile).round() as usize;
        self.latency_us.get(i).copied().unwrap_or(0) as f64 / 1000.0
    }
    fn merge(&mut self, other: Report) {
        self.channel_lost += other.channel_lost;
        self.sent += other.sent;
        self.data_bytes += other.data_bytes;
        self.sent_bytes += other.sent_bytes;
        self.source_sent += other.source_sent;
        self.coded_header_bytes += other.coded_header_bytes;
        self.max_coded_header = self.max_coded_header.max(other.max_coded_header);
        self.feedback_sent += other.feedback_sent;
        self.symbols += other.symbols;
        self.undelivered += other.undelivered;
        self.latency_us.extend(other.latency_us);
    }
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Channel {
    rng: Rng,
    bad: bool,
    enter_bad: f64,
    leave_bad: f64,
    delay_us: u64,
    jitter_us: u64,
}

impl Channel {
    fn new(sc: &Scenario, seed: u64) -> Self {
        let mut rng = Rng(seed);
        let leave_bad = 1.0 / sc.burst;
        Self {
            bad: rng.unit() < sc.loss,
            rng,
            // Chosen so that the stationary probability of `bad` is `loss`.
            enter_bad: sc.loss * leave_bad / (1.0 - sc.loss),
            leave_bad,
            delay_us: sc.delay_us,
            jitter_us: sc.jitter_us,
        }
    }

    /// Arrival time of a packet sent at `now`, or `None` if it is lost.
    fn send(&mut self, now: u64) -> Option<u64> {
        let lost = self.bad;
        let flip = if self.bad {
            self.leave_bad
        } else {
            self.enter_bad
        };
        if self.rng.unit() < flip {
            self.bad = !self.bad;
        }
        let jitter = self.rng.next() % (self.jitter_us + 1);
        (!lost).then_some(now + self.delay_us + jitter)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Submit(u32),
    /// No symbol has followed the last one for a while.
    Gap,
    Data(Vec<u8>),
    Feedback(Vec<u8>),
    Deadline,
}

/// The symbol with this ID, and how much of it is data.
fn payload(sc: &Scenario, id: u32) -> (Bytes, usize) {
    let mut rng = Rng(u64::from(id));
    let (min, max) = sc.data;
    let len = min + (Rng(!u64::from(id)).unit() * (max - min + 1) as f64) as usize;
    let mut symbol: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
    symbol.resize(sc.symbol_size, 0);
    (symbol.into(), len)
}

/// Below this loss rate, gaps between symbols are not filled.
pub const GAP_MIN_LOSS: f64 = 0.005;

/// Mean burst length at which losses are independent of each other.
pub fn independent_burst(loss: f64) -> f64 {
    1.0 / (1.0 - loss)
}

pub fn simulate(sc: &Scenario, strategy: MatrixStrategy) -> anyhow::Result<Report> {
    match sc.rate {
        Rate::Fixed(n, d) => with_rate(sc, strategy, ConstantFecRate::new(n, d)),
        Rate::Hybrid(margin) => with_rate(sc, strategy, HybridFecRate::new(margin, 0.02, 1.0)),
    }
}

fn with_rate<F: FecRateController>(
    sc: &Scenario,
    strategy: MatrixStrategy,
    rate: F,
) -> anyhow::Result<Report> {
    match sc.feedback_busy {
        None => simulate_with(
            sc,
            strategy,
            rate,
            ConstantFeedbackPolicy::new(sc.feedback_every),
        ),
        Some(busy) => simulate_with(
            sc,
            strategy,
            rate,
            LossAwareFeedbackPolicy::new(busy, sc.feedback_every),
        ),
    }
}

fn simulate_with<F: FecRateController, P: FeedbackPolicy>(
    sc: &Scenario,
    strategy: MatrixStrategy,
    rate: F,
    feedback: P,
) -> anyhow::Result<Report> {
    ensure!((0.0..1.0).contains(&sc.loss), "--loss must be in 0.0..1.0");
    ensure!(
        sc.burst >= 1.0 && sc.loss / (1.0 - sc.loss) <= sc.burst,
        "--burst {} is too short for a loss rate of {}",
        sc.burst,
        sc.loss
    );

    ensure!(
        sc.data.0 <= sc.data.1 && sc.data.1 <= sc.symbol_size,
        "--data must be MIN:MAX with MIN <= MAX <= --symbol-size"
    );

    let mut enc = Encoder::new(
        EncoderConfig::builder(sc.symbol_size)
            .trim(sc.trim)
            .window_capacity(sc.window)
            .field(sc.field)
            .matrix_strategy(strategy)
            .backpressure(BackpressureMode::EvictOldest)
            .build()?,
        AnyAckPolicy,
        NoCongestionControl,
        rate,
    );
    let mut dec_cfg = DecoderConfig::builder(sc.symbol_size)
        .field(sc.field)
        .unordered(sc.unordered);
    if let Some(us) = sc.max_wait_us {
        dec_cfg = dec_cfg.max_wait(Duration::from_micros(us));
    }
    let mut dec = Decoder::new(dec_cfg.build()?, feedback);
    let mut forward = Channel::new(sc, sc.seed);
    let mut reverse = Channel::new(sc, !sc.seed);

    // The stream runs on past the measured symbols, so that the last of them
    // have the same chance of recovery as the rest.
    let total = sc.symbols + 4 * sc.window as u32;
    let mut events = BinaryHeap::new();
    let mut seq = 0u64;
    let mut push = |events: &mut BinaryHeap<_>, at: u64, ev: Event| {
        seq += 1;
        events.push(Reverse((at, seq, ev)));
    };
    push(&mut events, 0, Event::Submit(0));

    let mut report = Report {
        symbols: u64::from(sc.symbols),
        ..Report::default()
    };
    let mut deadline = None;
    while let Some(Reverse((now, _, ev))) = events.pop() {
        let time = Duration::from_micros(now);
        // What the encoder sends, if this is an event at its end.
        let sent = match &ev {
            Event::Submit(id) => {
                let id = *id;
                let (symbol, len) = payload(sc, id);
                report.data_bytes += len as u64;
                if id + 1 < total {
                    push(&mut events, now + sc.interval_us, Event::Submit(id + 1));
                }
                if let Some(gap) = sc.fill_gaps_us.filter(|&gap| gap < sc.interval_us) {
                    push(&mut events, now + gap, Event::Gap);
                }
                enc.submit_source(symbol)?
            }
            Event::Gap if enc.loss_rate() >= GAP_MIN_LOSS => {
                enc.generate_coded()?.into_iter().collect()
            }
            Event::Feedback(raw) => {
                if let DelpPacket::Feedback(p) = DelpPacket::parse(raw)? {
                    enc.handle_feedback(0, &p);
                }
                if sc.repair_at_once {
                    enc.generate_repair()?
                } else {
                    Vec::new()
                }
            }
            Event::Gap | Event::Data(_) | Event::Deadline => Vec::new(),
        };
        for out in sent {
            let raw = match out {
                EncoderOutput::Source(b) => {
                    report.source_sent += 1;
                    b
                }
                EncoderOutput::Coded(b) => {
                    let header = CommonHeader::parse(&b)?.hdr_len_bytes();
                    report.coded_header_bytes += header as u64;
                    report.max_coded_header = report.max_coded_header.max(header);
                    b
                }
            };
            report.sent += 1;
            report.sent_bytes += raw.len() as u64;
            match forward.send(now) {
                Some(at) => push(&mut events, at, Event::Data(raw)),
                None => report.channel_lost += 1,
            }
        }
        let decoded = match ev {
            Event::Submit(_) | Event::Gap | Event::Feedback(_) => continue,
            Event::Data(raw) => {
                dec.set_time(time);
                match DelpPacket::parse(&raw)? {
                    DelpPacket::Source(p) => dec.handle_source(&p)?,
                    DelpPacket::Coded(p) => dec.handle_coded(&p)?,
                    DelpPacket::Feedback(_) => unreachable!("only data goes forward"),
                }
            }
            Event::Deadline => dec.handle_timeout(time),
        };
        for ev in decoded {
            match ev {
                DecoderEvent::SourceReady { id, data } if id < sc.symbols => {
                    ensure!(
                        data == payload(sc, id).0,
                        "symbol {id} was delivered corrupted"
                    );
                    report.latency_us.push(now - u64::from(id) * sc.interval_us);
                }
                DecoderEvent::SendFeedback(raw) => {
                    report.feedback_sent += 1;
                    if let Some(at) = reverse.send(now) {
                        push(&mut events, at, Event::Feedback(raw));
                    }
                }
                _ => {}
            }
        }
        // One that is no longer current when it comes up does nothing.
        if dec.next_deadline() != deadline {
            deadline = dec.next_deadline();
            if let Some(at) = deadline {
                push(&mut events, at.as_micros() as u64, Event::Deadline);
            }
        }
    }
    report.undelivered = report.symbols - report.latency_us.len() as u64;
    report.latency_us.sort_unstable();
    Ok(report)
}

/// Combine `runs` simulations with consecutive seeds.
pub fn simulate_many(sc: &Scenario, strategy: MatrixStrategy, runs: u64) -> anyhow::Result<Report> {
    let mut total = Report::default();
    for i in 0..runs {
        let sc = Scenario {
            seed: sc.seed.wrapping_add(i),
            ..sc.clone()
        };
        total.merge(simulate(&sc, strategy)?);
    }
    total.latency_us.sort_unstable();
    Ok(total)
}

pub fn run(
    sc: &Scenario,
    strategies: &[crate::Strategy],
    runs: u64,
    playout_us: Option<u64>,
) -> anyhow::Result<()> {
    println!("delp sim");
    println!(
        "  symbols={}×{runs} window={} field={:?} rate={:?} loss={:.1}% burst={:.2} interval={}ms delay={}ms jitter={}ms\n",
        sc.symbols,
        sc.window,
        sc.field,
        sc.rate,
        sc.loss * 100.0,
        sc.burst,
        sc.interval_us as f64 / 1000.0,
        sc.delay_us as f64 / 1000.0,
        sc.jitter_us as f64 / 1000.0,
    );
    println!(
        "  strategy      channel loss  residual loss  overhead  feedback   latency mean / p50 / p99 / max"
    );
    for &s in strategies {
        let r = simulate_many(sc, s.into_delp(), runs)?;
        println!(
            "  {:<12}  {:>11.2}%  {:>12.4}%  {:>7.1}%  {:>7.1}%   {:.1} / {:.1} / {:.1} / {:.1} ms",
            format!("{s:?}"),
            r.channel_loss() * 100.0,
            r.residual_loss() * 100.0,
            r.overhead() * 100.0,
            r.feedback_sent as f64 / r.source_sent.max(1) as f64 * 100.0,
            r.mean_latency_ms(),
            r.latency_ms(0.5),
            r.latency_ms(0.99),
            r.latency_ms(1.0),
        );
        println!(
            "  {:<12}  {:.1} bytes of header per coded packet, {} at most",
            "",
            r.mean_coded_header(),
            r.max_coded_header,
        );
        if sc.data != (sc.symbol_size, sc.symbol_size) {
            println!(
                "  {:<12}  {:.1} bytes of data and {:.1} bytes sent per symbol",
                "",
                r.data_bytes as f64 / r.source_sent.max(1) as f64,
                r.sent_bytes as f64 / r.source_sent.max(1) as f64,
            );
        }
        if let Some(us) = playout_us {
            println!(
                "  {:<12}  {:.4}% lost or later than {} ms",
                "",
                r.unusable(us) * 100.0,
                us as f64 / 1000.0,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario() -> Scenario {
        Scenario {
            symbols: 3000,
            symbol_size: 32,
            data: (32, 32),
            trim: false,
            window: 32,
            field: Field::Gf2_8,
            rate: Rate::Fixed(1, 2),
            feedback_every: 16,
            feedback_busy: None,
            repair_at_once: false,
            fill_gaps_us: None,
            loss: 0.1,
            burst: 4.0,
            interval_us: 1000,
            delay_us: 20_000,
            jitter_us: 0,
            max_wait_us: None,
            unordered: false,
            seed: 1,
        }
    }

    #[test]
    fn channel_matches_its_parameters() {
        let mut ch = Channel::new(&scenario(), 7);
        let lost: Vec<bool> = (0..400_000).map(|t| ch.send(t).is_none()).collect();
        let losses = lost.iter().filter(|&&l| l).count() as f64;
        let bursts = lost.windows(2).filter(|w| !w[0] && w[1]).count() as f64;
        assert!((losses / lost.len() as f64 - 0.1).abs() < 0.01);
        assert!((losses / bursts - 4.0).abs() < 0.2);
    }

    #[test]
    fn clean_channel_adds_no_latency_and_loses_nothing() {
        let sc = Scenario {
            loss: 0.0,
            burst: 1.0,
            ..scenario()
        };
        let r = simulate(&sc, MatrixStrategy::Vandermonde).unwrap();
        assert_eq!(r.undelivered, 0);
        assert_eq!((r.latency_ms(0.0), r.latency_ms(1.0)), (20.0, 20.0));
    }

    #[test]
    fn same_seed_same_result() {
        let sc = Scenario {
            jitter_us: 5000,
            ..scenario()
        };
        let a = simulate(&sc, MatrixStrategy::Cauchy).unwrap();
        let b = simulate(&sc, MatrixStrategy::Cauchy).unwrap();
        assert_eq!(a.latency_us, b.latency_us);
        assert_eq!(a.undelivered, b.undelivered);
    }

    /// The same hybrid settings must be cheaper and faster than a fixed rate
    /// on one link, and still recover on a worse link where that rate fails.
    #[test]
    fn hybrid_rate_adapts_where_a_fixed_rate_does_not() {
        let run = |loss, rate| {
            let sc = Scenario {
                symbols: 10_000,
                window: 128,
                loss,
                burst: 5.0,
                rate,
                feedback_every: 32,
                feedback_busy: Some(4),
                ..scenario()
            };
            simulate_many(&sc, MatrixStrategy::Vandermonde, 5).unwrap()
        };
        let (fixed, hybrid) = (Rate::Fixed(1, 8), Rate::Hybrid(1.25));

        let (f, h) = (run(0.05, fixed), run(0.05, hybrid));
        assert!(h.overhead() < f.overhead());
        assert!(h.latency_ms(0.99) < f.latency_ms(0.99) / 2.0);

        let (f, h) = (run(0.1, fixed), run(0.1, hybrid));
        assert!(f.residual_loss() > 0.01);
        assert!(h.residual_loss() < 0.001);
    }

    /// Packets that overtake each other are not lost: no repair for them, and no
    /// flood of feedback.  Real losses are still repaired.
    #[test]
    fn reordering_is_not_mistaken_for_loss() {
        let run = |loss, jitter_us| {
            let sc = Scenario {
                symbols: 10_000,
                window: 128,
                loss,
                burst: 1.5,
                jitter_us,
                rate: Rate::Hybrid(1.25),
                feedback_every: 32,
                feedback_busy: Some(4),
                ..scenario()
            };
            simulate_many(&sc, MatrixStrategy::Vandermonde, 3).unwrap()
        };
        for jitter_us in [2_000, 20_000] {
            let r = run(0.0, jitter_us);
            assert!(r.overhead() < 0.035, "{} overhead", r.overhead());
            assert!(r.feedback_sent * 15 < r.source_sent);
            assert_eq!(r.undelivered, 0);
        }
        let r = run(0.005, 10_000);
        assert!(r.overhead() < 0.07, "{} overhead", r.overhead());
        assert_eq!(r.undelivered, 0);
        // Repair does not wait for longer than the jitter.
        let steady = run(0.005, 0);
        assert!(r.latency_ms(0.99) <= steady.latency_ms(0.99) + 10.0);
    }

    /// A player with a fixed delay cares about symbols that come in time, not
    /// about recovering every one of them.
    #[test]
    fn max_wait_loses_fewer_symbols_to_a_playout_deadline() {
        let run = |max_wait_us| {
            let sc = Scenario {
                symbols: 10_000,
                window: 128,
                burst: 5.0,
                rate: Rate::Fixed(1, 4),
                delay_us: 25_000,
                max_wait_us,
                ..scenario()
            };
            simulate_many(&sc, MatrixStrategy::Vandermonde, 5).unwrap()
        };
        let (without, with) = (run(None), run(Some(125_000)));
        assert_eq!(without.sent, with.sent);
        assert!(with.unusable(150_000) < without.unusable(150_000) / 2.0);
    }

    /// Repair that falls short costs a round trip more, which a deadline does
    /// not leave time for.  Sending exactly what is missing makes 0.37 % late.
    #[test]
    fn hybrid_repair_meets_a_deadline_despite_its_own_loss() {
        let sc = Scenario {
            symbols: 10_000,
            window: 128,
            burst: 5.0,
            rate: Rate::Hybrid(1.5),
            feedback_every: 32,
            feedback_busy: Some(4),
            delay_us: 25_000,
            max_wait_us: Some(125_000),
            ..scenario()
        };
        let r = simulate_many(&sc, MatrixStrategy::Vandermonde, 10).unwrap();
        let late = r.unusable(150_000);
        assert!(late < 0.0025, "{late}");
        assert!(r.overhead() < 0.27, "{}", r.overhead());
    }

    /// The same packets, but only the lost symbols are late.
    #[test]
    fn unordered_delivery_delays_lost_symbols_only() {
        let run = |unordered| {
            let sc = Scenario {
                window: 128,
                burst: 5.0,
                rate: Rate::Hybrid(1.25),
                feedback_every: 32,
                feedback_busy: Some(4),
                unordered,
                ..scenario()
            };
            simulate_many(&sc, MatrixStrategy::Vandermonde, 5).unwrap()
        };
        let (ordered, unordered) = (run(false), run(true));
        assert_eq!(ordered.sent, unordered.sent);
        assert_eq!(ordered.undelivered, unordered.undelivered);
        // The delay of the link is 20 ms, and 10 % are lost.
        assert_eq!(unordered.latency_ms(0.85), 20.0);
        assert!(ordered.latency_ms(0.85) > 40.0);
        assert!(unordered.unusable(50_000) < ordered.unusable(50_000) / 2.0);
    }

    /// 60 symbols per second, as games send them.  Repair is late because it waits
    /// for the next symbol, and because the loss is only noticed when one arrives.
    /// The jitter keeps feedback from always arriving just before a symbol is sent.
    #[test]
    fn sparse_symbols_need_repair_between_them() {
        let run = |burst, repair_at_once, fill_gaps_us| {
            let sc = Scenario {
                symbols: 10_000,
                window: 128,
                burst,
                rate: Rate::Hybrid(1.25),
                feedback_every: 32,
                feedback_busy: Some(4),
                interval_us: 16_667,
                delay_us: 25_000,
                jitter_us: 5000,
                unordered: true,
                repair_at_once,
                fill_gaps_us,
                ..scenario()
            };
            let r = simulate_many(&sc, MatrixStrategy::Vandermonde, 4).unwrap();
            (r.unusable(100_000), r.overhead())
        };
        let independent = independent_burst(0.1);
        let (late, overhead) = run(independent, false, None);
        let (late_at_once, overhead_at_once) = run(independent, true, None);
        println!("late: {late}, repair at once: {late_at_once}");
        assert!(late_at_once < late * 0.75);
        assert!((overhead_at_once - overhead).abs() < 0.02);

        let (late, _) = run(3.0, true, None);
        let (late_filled, _) = run(3.0, true, Some(8000));
        println!("late, in bursts: {late}, gaps filled: {late_filled}");
        assert!(late_filled < late / 2.5);
    }

    /// Leaving out the padding changes nothing but the size of the packets.
    #[test]
    fn trimming_saves_the_padding_and_nothing_else() {
        let run = |trim| {
            let sc = Scenario {
                symbol_size: 1200,
                data: (60, 200),
                trim,
                ..scenario()
            };
            simulate(&sc, MatrixStrategy::Vandermonde).unwrap()
        };
        let (full, trimmed) = (run(false), run(true));
        assert_eq!(full.latency_us, trimmed.latency_us);
        assert_eq!(full.undelivered, trimmed.undelivered);
        assert_eq!(full.sent, trimmed.sent);
        assert!(trimmed.sent_bytes < full.sent_bytes / 6);
    }

    #[test]
    fn redundancy_reduces_residual_loss() {
        let none = Scenario {
            rate: Rate::Fixed(0, 1),
            ..scenario()
        };
        let without = simulate(&none, MatrixStrategy::Vandermonde).unwrap();
        let with = simulate(&scenario(), MatrixStrategy::Vandermonde).unwrap();
        assert!(with.residual_loss() < without.residual_loss() / 5.0);
    }

    /// Recovery must not get worse.  At a fixed rate the packets lost depend on
    /// the seed only, so the limits can be close to what was measured.
    #[test]
    fn recovery_does_not_regress() {
        use Field::{Gf2_4, Gf2_8};
        use MatrixStrategy::{Cauchy, Vandermonde};
        // strategy, field, window, coded packets per source packet, loss, burst, jitter
        // in ms; most symbols that may stay undelivered, highest p99 latency in ms
        let cases = [
            (Vandermonde, Gf2_8, 32, (1, 2), 0.1, 4.0, 0, 28, 56.0),
            (Vandermonde, Gf2_8, 64, (1, 5), 0.05, 1.06, 0, 0, 34.0),
            (Vandermonde, Gf2_8, 64, (1, 3), 0.05, 3.0, 10, 0, 64.0),
            (Vandermonde, Gf2_8, 128, (1, 2), 0.2, 20.0, 0, 490, 455.0),
            (Cauchy, Gf2_8, 128, (1, 2), 0.2, 20.0, 0, 490, 455.0),
            (Vandermonde, Gf2_8, 512, (1, 4), 0.1, 40.0, 0, 340, 1780.0),
            (Vandermonde, Gf2_8, 1024, (1, 4), 0.1, 100.0, 0, 750, 2730.0),
            (Vandermonde, Gf2_4, 32, (1, 2), 0.1, 4.0, 0, 28, 56.0),
            (Vandermonde, Gf2_4, 128, (1, 2), 0.2, 20.0, 0, 490, 455.0),
        ];
        let results = std::thread::scope(|scope| {
            let runs = cases.map(
                |(strategy, field, window, (n, d), loss, burst, jitter_ms, ..)| {
                    scope.spawn(move || {
                        let sc = Scenario {
                            symbols: 10_000,
                            window,
                            field,
                            rate: Rate::Fixed(n, d),
                            loss,
                            burst,
                            jitter_us: jitter_ms * 1000,
                            ..scenario()
                        };
                        simulate_many(&sc, strategy, 2).unwrap()
                    })
                },
            );
            runs.map(|run| run.join().unwrap())
        });
        let mut worse = 0;
        for (case, r) in cases.iter().zip(results) {
            let (.., max_undelivered, max_p99) = *case;
            let p99 = r.latency_ms(0.99);
            println!("{case:?}: {} undelivered, p99 {p99} ms", r.undelivered);
            worse += u32::from(r.undelivered > max_undelivered || p99 > max_p99);
        }
        assert_eq!(worse, 0, "scenarios got worse, see the output above");
    }
}
