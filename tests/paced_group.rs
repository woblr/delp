//! `PacedGroup` with one encoder and several decoders, in virtual time.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use delp::config::BackpressureMode;
use delp::pace::{PacedGroup, PacedPath};
use delp::policy::{AllAckPolicy, ReceiverId};
use delp::wire::feedback::FeedbackPacket;
use delp::wire::DelpPacket;
use delp::{
    Decoder, DecoderConfig, DecoderEvent, Encoder, EncoderConfig, EncoderOutput, HybridFecRate,
    LossAwareFeedbackPolicy, NoCongestionControl,
};

const MS: Duration = Duration::from_millis(1);
/// How often everything gets to run, and the sender may send one packet.
const STEP: Duration = Duration::from_micros(100);

/// Carries `rate` packets per second to one receiver, queues at most `queue` of them and
/// drops the rest.  Loses the fraction `loss` of what is left.
#[derive(Clone, Copy, Debug)]
struct Link {
    rate: f64,
    one_way: Duration,
    queue: f64,
    loss: f64,
    /// When the receiver comes and goes.
    from: Duration,
    until: Duration,
    /// From then on, `rate` is this.
    later: Option<(Duration, f64)>,
}

impl Link {
    fn rate(&self, now: Duration) -> f64 {
        match self.later {
            Some((from, rate)) if now >= from => rate,
            _ => self.rate,
        }
    }
}

fn link(rate: f64, one_way_ms: u32, queue: f64, loss: f64) -> Link {
    Link {
        rate,
        one_way: MS * one_way_ms,
        queue,
        loss,
        from: Duration::ZERO,
        until: Duration::MAX,
        later: None,
    }
}

struct Receiver {
    link: Link,
    decoder: Decoder<LossAwareFeedbackPolicy>,
    free_at: Duration,
    forward: VecDeque<(Duration, Vec<u8>)>,
    back: VecDeque<(Duration, Vec<u8>)>,
    offered: u32,
    dropped: u32,
    /// Symbols that arrived or were recovered, by the second in which they were.
    got: Vec<u32>,
}

/// Who decides when to send.
enum Pace {
    /// One path that takes the reports of all receivers for those of one.
    Mixed(PacedPath),
    Group(PacedGroup),
}

impl Pace {
    fn may_send(&mut self, now: Duration) -> bool {
        match self {
            Self::Mixed(path) => path.may_send(now),
            Self::Group(group) => group.may_send(now),
        }
    }

    fn on_send(&mut self, source: Option<u32>, now: Duration) {
        match self {
            Self::Mixed(path) => path.on_send(source, now),
            Self::Group(group) => group.on_send(source, now),
        }
    }
}

struct Outcome {
    /// Symbols sent for the first time in each second.
    symbols: Vec<u32>,
    /// Fraction of the packets that the queue of each receiver's link dropped.
    dropped: Vec<f64>,
    /// Symbols that each receiver got in each second.
    got: Vec<Vec<u32>>,
    /// Coded packets sent in each second.
    coded: Vec<u32>,
    /// Who was left out for being too slow, or came back, and when.
    changes: Vec<(Duration, ReceiverId, bool)>,
    pace: Pace,
}

impl Outcome {
    /// Symbols per second between these seconds.
    fn rate(&self, from: usize, to: usize) -> f64 {
        f64::from(self.symbols[from..to].iter().sum::<u32>()) / (to - from) as f64
    }

    fn most_dropped(&self) -> f64 {
        self.dropped.iter().copied().fold(0.0, f64::max)
    }
}

fn arrived(queue: &mut VecDeque<(Duration, Vec<u8>)>, now: Duration) -> Option<Vec<u8>> {
    queue.front().filter(|(at, _)| *at <= now)?;
    queue.pop_front().map(|(_, raw)| raw)
}

fn run(links: &[Link], shared: Option<Link>, pace: Pace, secs: u32, seed: u32) -> Outcome {
    run_app(links, shared, pace, secs, seed, |_| Duration::ZERO)
}

/// Sends as fast as `pace` permits, to all receivers at once, but waits for `pause` after
/// each symbol.  All packets pass through `shared` first, which only has a rate and a
/// queue.
fn run_app(
    links: &[Link],
    shared: Option<Link>,
    mut pace: Pace,
    secs: u32,
    seed: u32,
    pause: fn(Duration) -> Duration,
) -> Outcome {
    const WINDOW: usize = 1024;
    let mut encoder = Encoder::new(
        EncoderConfig::builder(16)
            .window_capacity(WINDOW)
            .backpressure(BackpressureMode::EvictOldest)
            .build()
            .unwrap(),
        AllAckPolicy,
        NoCongestionControl,
        HybridFecRate::default(),
    );
    let mut rng = seed;
    let mut lost = |loss: f64| {
        rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(rng >> 8) / f64::from(1u32 << 24) < loss
    };
    let mut receivers: Vec<Receiver> = links
        .iter()
        .map(|&link| {
            let config = DecoderConfig::builder(16)
                .unordered(true)
                .join_late(link.from > Duration::ZERO);
            Receiver {
                link,
                decoder: Decoder::new(config.build().unwrap(), LossAwareFeedbackPolicy::default()),
                free_at: Duration::ZERO,
                forward: VecDeque::new(),
                back: VecDeque::new(),
                offered: 0,
                dropped: 0,
                got: vec![0; secs as usize],
            }
        })
        .collect();
    let mut shared_free_at = Duration::ZERO;
    let mut shared_dropped = 0;
    let mut waiting: VecDeque<(Option<u32>, Vec<u8>)> = VecDeque::new();
    let mut symbols = vec![0; secs as usize];
    let mut coded = symbols.clone();
    let mut changes = Vec::new();
    let mut now = Duration::ZERO;
    let mut next_symbol = now;
    while now < Duration::from_secs(u64::from(secs)) {
        for (number, r) in receivers.iter_mut().enumerate() {
            while let Some(raw) = arrived(&mut r.back, now) {
                let feedback = FeedbackPacket::parse(&raw).unwrap();
                let id = number as ReceiverId;
                if let Pace::Group(group) = &mut pace {
                    let left_out = group.left_out().any(|slow| slow == id);
                    if !group.admits(id, &feedback, now) {
                        continue;
                    }
                    if left_out {
                        changes.push((now, id, true));
                    }
                }
                encoder.handle_feedback(id, &feedback);
                match &mut pace {
                    Pace::Mixed(path) => path.on_feedback(&feedback, encoder.window_size(), now),
                    Pace::Group(group) => {
                        let missing = encoder.unacknowledged_by(id);
                        group.on_feedback(id, &feedback, missing, now);
                        if let Some(slow) = group.leave_out_slowest(now) {
                            encoder.remove_receiver(slow);
                            changes.push((now, slow, false));
                        }
                    }
                }
            }
        }
        if (!waiting.is_empty() || next_symbol <= now) && pace.may_send(now) {
            if waiting.is_empty() {
                let id = encoder.next_source_id();
                for packet in encoder.submit_source(Bytes::from(vec![7; 16])).unwrap() {
                    waiting.push_back(match packet {
                        EncoderOutput::Source(raw) => (Some(id), raw),
                        EncoderOutput::Coded(raw) => (None, raw),
                    });
                }
                symbols[now.as_secs() as usize] += 1;
                next_symbol = now + pause(now);
            }
            let (source, raw) = waiting.pop_front().unwrap();
            pace.on_send(source, now);
            coded[now.as_secs() as usize] += u32::from(source.is_none());
            let mut start = now;
            let mut passes = true;
            if let Some(shared) = shared {
                let wait = shared_free_at.saturating_sub(now);
                passes = wait.as_secs_f64() * shared.rate < shared.queue;
                if passes {
                    let takes = Duration::from_secs_f64(1.0 / shared.rate);
                    shared_free_at = shared_free_at.max(now) + takes;
                    start = shared_free_at;
                } else {
                    shared_dropped += 1;
                }
            }
            for r in &mut receivers {
                if now < r.link.from || now >= r.link.until {
                    continue;
                }
                r.offered += 1;
                if !passes {
                    continue;
                }
                let wait = r.free_at.saturating_sub(start);
                let rate = r.link.rate(now);
                if wait.as_secs_f64() * rate >= r.link.queue {
                    r.dropped += 1;
                    continue;
                }
                r.free_at = r.free_at.max(start) + Duration::from_secs_f64(1.0 / rate);
                if !lost(r.link.loss) {
                    r.forward
                        .push_back((r.free_at + r.link.one_way, raw.clone()));
                }
            }
        }
        for r in &mut receivers {
            while let Some(raw) = arrived(&mut r.forward, now) {
                r.decoder.set_time(now);
                let events = match DelpPacket::parse(&raw).unwrap() {
                    DelpPacket::Source(packet) => r.decoder.handle_source(&packet).unwrap(),
                    DelpPacket::Coded(packet) => r.decoder.handle_coded(&packet).unwrap(),
                    DelpPacket::Feedback(_) => unreachable!(),
                };
                for event in events {
                    match event {
                        DecoderEvent::SendFeedback(raw) => {
                            if now < r.link.until && !lost(r.link.loss) {
                                r.back.push_back((now + r.link.one_way, raw));
                            }
                        }
                        DecoderEvent::SourceReady { .. } => r.got[now.as_secs() as usize] += 1,
                        DecoderEvent::UnrecoverableGap { .. } => {}
                    }
                }
            }
        }
        now += STEP;
    }
    Outcome {
        symbols,
        dropped: receivers
            .iter()
            .map(|r| f64::from(r.dropped + shared_dropped) / f64::from(r.offered.max(1)))
            .collect(),
        got: receivers.into_iter().map(|r| r.got).collect(),
        coded,
        changes,
        pace,
    }
}

fn group(expected: usize) -> Pace {
    let mut group = PacedGroup::new(Duration::ZERO);
    group.expect_receivers(expected);
    Pace::Group(group)
}

fn cases() -> Vec<(&'static str, Vec<Link>, Option<Link>)> {
    let fast = link(6000.0, 10, 300.0, 0.0);
    let slow = link(1200.0, 25, 64.0, 0.0);
    let lossy = |loss| link(1200.0, 25, 64.0, loss);
    let far = |ms| link(1200.0, ms, 64.0, 0.02);
    vec![
        ("one", vec![slow], None),
        ("one, 5 % loss", vec![lossy(0.05)], None),
        ("fast and slow", vec![fast, slow], None),
        ("slow and fast", vec![slow, fast], None),
        ("4 alike", vec![slow; 4], None),
        ("16 alike", vec![slow; 16], None),
        ("16 alike, 5 % loss", vec![lossy(0.05); 16], None),
        (
            "4 at 5, 20, 50, 100 ms",
            [5, 20, 50, 100].map(far).to_vec(),
            None,
        ),
        (
            "8 behind one slow link",
            vec![link(6000.0, 20, 300.0, 0.02); 8],
            Some(slow),
        ),
        ("one at 250/s", vec![link(250.0, 25, 32.0, 0.0)], None),
        (
            "one of 4 at 250/s",
            vec![slow, slow, slow, link(250.0, 25, 32.0, 0.0)],
            None,
        ),
    ]
}

fn run_group(links: &[Link], shared: Option<Link>, secs: u32) -> Outcome {
    let from_start = links.iter().filter(|l| l.from.is_zero()).count();
    run(links, shared, group(from_start), secs, 1)
}

/// One path for all took the reports of the fast ones for those of the slow one.
#[test]
fn the_slowest_receiver_sets_the_pace() {
    let fast = link(6000.0, 10, 300.0, 0.0);
    let slow = link(1200.0, 25, 64.0, 0.0);
    for links in [&[fast, slow][..], &[slow, fast], &[fast, fast, slow, fast]] {
        let r = run_group(links, None, 8);
        let (rate, dropped) = (r.rate(2, 8), r.most_dropped());
        println!(
            "{} receivers: {rate:.0}/s, {dropped:.3} dropped",
            links.len()
        );
        assert!(rate > 1000.0, "{rate}");
        assert!(dropped < 0.08, "{dropped}");
    }
}

/// Neither independent losses nor probing for bandwidth slow a group down.
#[test]
fn many_receivers_are_as_fast_as_one() {
    let lossy = link(1200.0, 25, 64.0, 0.02);
    let shared = link(1200.0, 0, 64.0, 0.0);
    let behind = link(6000.0, 25, 300.0, 0.02);
    for (links, shared) in [(vec![lossy; 8], None), (vec![behind; 8], Some(shared))] {
        let r = run_group(&links, shared, 8);
        let (rate, dropped) = (r.rate(2, 8), r.most_dropped());
        println!("{rate:.0}/s, {dropped:.3} dropped");
        assert!(rate > 960.0, "{rate}");
        assert!(dropped < 0.05, "{dropped}");
    }
}

/// While the farthest one holds up the start, the others learn nothing about their links and
/// must not take them for slow.
#[test]
fn a_receiver_far_away_does_not_make_the_others_slow() {
    let links = [5, 20, 50, 100].map(|ms| link(1200.0, ms, 64.0, 0.02));
    let r = run_group(&links, None, 8);
    println!("{:?}", r.symbols);
    assert!(r.rate(3, 8) > 960.0, "{:?}", r.symbols);
    assert!(r.most_dropped() < 0.05, "{}", r.most_dropped());
}

/// The rate must not rise before the slow one has been heard from, but not wait for ever
/// either.
#[test]
fn the_start_waits_for_expected_receivers() {
    let near = link(9000.0, 2, 500.0, 0.0);
    let far = link(1200.0, 50, 64.0, 0.0);
    let start = |expected| run(&[near, far], None, group(expected), 1, 1).most_dropped();
    let (alone, together) = (start(0), start(2));
    println!("{alone:.3} dropped in the first second, {together:.3} if both are expected");
    assert!(
        together < 0.2 && alone > 2.0 * together,
        "{alone} {together}"
    );

    let r = run(&[near], None, group(2), 3, 1);
    println!("{:?}", r.symbols);
    assert!(r.rate(1, 3) > 7000.0, "{:?}", r.symbols);
}

/// Without telling anyone.
#[test]
fn one_that_leaves_does_not_hold_up_the_others() {
    let stays = link(1200.0, 25, 64.0, 0.0);
    let leaves = Link {
        until: 4000 * MS,
        ..stays
    };
    let r = run_group(&[stays, leaves], None, 9);
    println!("{:?}", r.symbols);
    assert!(r.rate(3, 4) > 1000.0, "{:?}", r.symbols);
    assert!(r.rate(5, 9) > 1000.0, "{:?}", r.symbols);
}

#[test]
fn one_that_joins_is_measured_by_itself() {
    let fast = link(4000.0, 10, 200.0, 0.0);
    let later = |rate| Link {
        from: 4000 * MS,
        ..link(rate, 25, 100.0, 0.0)
    };
    // As fast: nothing changes.
    let r = run_group(&[fast, later(4000.0)], None, 9);
    println!("{:?}", r.symbols);
    assert!(r.rate(4, 9) > r.rate(3, 4) * 0.85, "{:?}", r.symbols);
    // Slower: the group follows.
    let r = run_group(&[fast, later(1200.0)], None, 9);
    println!("{:?}", r.symbols);
    assert!(r.rate(3, 4) > 3300.0, "{:?}", r.symbols);
    assert!((1000.0..1300.0).contains(&r.rate(6, 9)), "{:?}", r.symbols);
}

/// Silence of the only receiver slows the sender down, whether others were removed or not,
/// and after the last one was removed it is as in the beginning.
#[test]
fn a_silent_group_slows_down() {
    let feedback = |next: u32| {
        let mut packet = FeedbackPacket::build(next, 0, 0, 0.0, &[]);
        packet.cci = next.to_be_bytes().to_vec();
        packet
    };
    let mut group = PacedGroup::new(Duration::ZERO);
    let mut now = Duration::ZERO;
    let mut sent = 0;
    let mut send = |group: &mut PacedGroup, now: Duration| {
        let before = sent;
        while group.may_send(now) {
            group.on_send(Some(sent), now);
            sent += 1;
            assert!(sent < before + 1000, "nothing holds it up");
        }
        sent
    };
    let n = send(&mut group, now);
    now += 50 * MS;
    group.on_feedback(1, &feedback(n), 0, now);
    group.on_feedback(2, &feedback(n), 0, now);
    assert_eq!(group.receiver_ids().collect::<Vec<_>>(), [1, 2]);
    assert!(group.remove_receiver(1));
    assert!(!group.remove_receiver(1));
    assert!(group.remove_receiver(2));
    send(&mut group, now);
    let at = group.next_send();
    assert!(at >= now + 50 * MS, "{at:?} after {now:?}");
    assert!(!group.may_send(at - MS));
    assert!(group.may_send(at));
}

fn group_with_min_rate(expected: usize, min_rate: f64) -> Pace {
    let Pace::Group(mut group) = group(expected) else {
        unreachable!()
    };
    group.set_min_rate(min_rate);
    Pace::Group(group)
}

fn slow_link() -> Link {
    link(250.0, 25, 32.0, 0.0)
}

fn usual_link(loss: f64) -> Link {
    link(1200.0, 25, 64.0, loss)
}

/// The others go on at their speed and get everything, also if they lose a little.
#[test]
fn one_below_the_minimum_does_not_hold_up_the_others() {
    for loss in [0.0, 0.05] {
        let usual = usual_link(loss);
        let links = [usual, usual, slow_link()];
        let r = run(&links, None, group_with_min_rate(3, 600.0), 10, 1);
        println!("{:?}, {:?}", r.symbols, r.changes);
        assert!(r.rate(7, 10) > 1000.0, "{:?}", r.symbols);
        assert!(matches!(r.changes[..], [(_, 2, false)]), "{:?}", r.changes);
        let sent: u32 = r.symbols.iter().sum();
        let got = r.got.iter().map(|got| got.iter().sum::<u32>());
        let got: Vec<_> = got.collect();
        assert!(got[..2].iter().all(|n| n + 150 > sent), "{got:?} of {sent}");
        // Nobody repairs anything for the slow one.
        let coded: u32 = r.coded[7..].iter().sum();
        assert!(f64::from(coded) < 600.0, "{:?}", r.coded);
    }
    // One that is slow, but not that slow, still sets the pace.
    let links = [usual_link(0.0), slow_link()];
    let r = run(&links, None, group_with_min_rate(2, 200.0), 10, 1);
    assert!(r.changes.is_empty(), "{:?}", r.changes);
    assert!(r.rate(5, 10) < 260.0, "{:?}", r.symbols);
}

/// It gets everything again without the others noticing.
#[test]
fn one_that_was_left_out_comes_back() {
    let recovers = Link {
        later: Some((6000 * MS, 1200.0)),
        ..slow_link()
    };
    let links = [usual_link(0.0), usual_link(0.0), recovers];
    let r = run(&links, None, group_with_min_rate(3, 600.0), 12, 1);
    println!("{:?}, {:?}", r.symbols, r.changes);
    let [(_, 2, false), (back, 2, true)] = r.changes[..] else {
        panic!("{:?}", r.changes);
    };
    assert!(back < 9000 * MS, "{back:?}");
    assert!(r.rate(9, 12) > 1000.0, "{:?}", r.symbols);
    let sent: u32 = r.symbols[9..].iter().sum();
    let got: u32 = r.got[2][9..].iter().sum();
    assert!(got + 100 > sent, "{got} of {sent}");
    // It does not ask for what it missed before.
    let coded: u32 = r.coded[9..].iter().sum();
    assert!(coded < 150, "{:?}", r.coded);
}

/// Without one of them the others would be no faster.
#[test]
fn a_minimum_that_nobody_can_keep_changes_little() {
    let behind = link(6000.0, 20, 300.0, 0.02);
    let r = run(
        &[slow_link(); 4],
        None,
        group_with_min_rate(4, 600.0),
        10,
        1,
    );
    assert!(r.changes.is_empty(), "{:?}", r.changes);
    for seed in 1..=3 {
        let pace = group_with_min_rate(8, 600.0);
        let r = run(&[behind; 8], Some(slow_link()), pace, 10, seed);
        println!("{:?}, {:?}", r.symbols, r.changes);
        assert!(r.rate(2, 10) > 160.0, "{:?}", r.symbols);
        let left = r.changes.iter().filter(|(.., back)| !back).count();
        assert!(left <= 4, "{:?}", r.changes);
    }
}

/// Low rates say nothing about the links if there is little to send, nor just after that.
#[test]
fn a_sender_with_little_to_send_leaves_out_nobody() {
    let pause = |now: Duration| match now.as_secs() {
        0..4 => 10 * MS,
        _ => Duration::ZERO,
    };
    let links = [usual_link(0.02), usual_link(0.02), usual_link(0.0)];
    for seed in 1..=3 {
        let run = |min_rate| {
            let pace = group_with_min_rate(3, min_rate);
            run_app(&links, None, pace, 10, seed, pause)
        };
        let r = run(900.0);
        println!("{:?}, {:?}", r.symbols, r.changes);
        // The minimum was not reached for more than a second, although there was enough to
        // send by then.
        assert!(r.rate(5, 7) < 600.0, "{:?}", r.symbols);
        assert!(r.changes.is_empty(), "{:?}", r.changes);
        assert_eq!(r.symbols, run(0.0).symbols);
    }
}

/// When the last one that was fast enough has left, the slow ones count again.
#[test]
fn slow_receivers_are_better_than_none() {
    let links = [usual_link(0.0), slow_link()];
    let r = run(&links, None, group_with_min_rate(2, 600.0), 6, 1);
    let Pace::Group(mut group) = r.pace else {
        unreachable!()
    };
    let now = Duration::from_secs(6);
    let feedback = FeedbackPacket::build(1, 0, 0, 0.0, &[]);
    assert_eq!(group.left_out().collect::<Vec<_>>(), [1]);
    assert_eq!(group.receiver_ids().collect::<Vec<_>>(), [0]);
    assert!(!group.admits(1, &feedback, now));
    assert!(group.remove_receiver(0));
    assert_eq!(group.left_out().count(), 0);
    assert!(group.admits(1, &feedback, now));
}

/// So do those that a lower minimum may suit.
#[test]
fn a_lower_minimum_gives_all_another_chance() {
    let links = [usual_link(0.0), slow_link()];
    let r = run(&links, None, group_with_min_rate(2, 600.0), 6, 1);
    let Pace::Group(mut group) = r.pace else {
        unreachable!()
    };
    group.set_min_rate(700.0);
    assert_eq!(group.left_out().count(), 1);
    group.set_min_rate(100.0);
    assert_eq!(group.left_out().count(), 0);
}

/// What a minimum of 600 packets/s does, with ten seeds.
/// `cargo test --release --test paced_group measure_min_rate -- --ignored --nocapture`
#[test]
#[ignore = "measures"]
fn measure_min_rate() {
    const SECS: usize = 20;
    let (usual, slow) = (usual_link(0.0), slow_link());
    let recovers = Link {
        later: Some((8000 * MS, 1200.0)),
        ..slow
    };
    let gets_slow = Link {
        later: Some((5000 * MS, 250.0)),
        ..usual
    };
    let behind = link(6000.0, 20, 300.0, 0.02);
    let with = |last| vec![usual, usual, usual, last];
    let lossy = usual_link(0.05);
    let slow_and_lossy = Link { loss: 0.05, ..slow };
    let cases = [
        ("one of 4 at 250/s", with(slow), None),
        (
            "the same, 5 % loss",
            vec![lossy, lossy, lossy, slow_and_lossy],
            None,
        ),
        ("one of 4 at 250/s until 8 s", with(recovers), None),
        ("one of 4 at 250/s from 5 s", with(gets_slow), None),
        ("one of 4 at 550/s", with(link(550.0, 25, 64.0, 0.0)), None),
        ("one of 4 at 650/s", with(link(650.0, 25, 64.0, 0.0)), None),
        ("one of 4 with 30 % loss", with(usual_link(0.3)), None),
        ("4 at 250/s", vec![slow; 4], None),
        (
            "8 behind one at 250/s, 2 % loss",
            vec![behind; 8],
            Some(slow),
        ),
        ("8 at 1200/s, 2 % loss", vec![usual_link(0.02); 8], None),
    ];
    std::thread::scope(|scope| {
        let start = |(name, links, shared): (&'static str, Vec<Link>, Option<Link>)| {
            scope.spawn(move || {
                [0.0, 600.0].map(|min_rate| {
                    let mut sums = [0.0; 6];
                    for seed in 1..=10 {
                        let pace = group_with_min_rate(links.len(), min_rate);
                        let r = run(&links, shared, pace, SECS as u32, seed);
                        let got = |i: usize| f64::from(r.got[i].iter().sum::<u32>());
                        let end = |i: usize| f64::from(r.got[i][15..].iter().sum::<u32>()) / 5.0;
                        let left = r.changes.iter().filter(|(.., back)| !back).count();
                        let last = links.len() - 1;
                        let all = [
                            f64::from(r.symbols.iter().sum::<u32>()),
                            got(0),
                            got(last),
                            end(0),
                            end(last),
                            left as f64,
                        ];
                        sums.iter_mut()
                            .zip(all)
                            .for_each(|(sum, x)| *sum += x / 10.0);
                    }
                    let [sent, first, last, end_first, end_last, left] = sums;
                    format!(
                        "{name}, minimum {min_rate}: {sent:.0} symbols sent, {first:.0} got by the \
                         first, {last:.0} by the last, per second at the end {end_first:.0} and \
                         {end_last:.0}, left out {left:.1} times"
                    )
                })
            })
        };
        let cases: Vec<_> = cases.into_iter().map(start).collect();
        for case in cases {
            println!("{}", case.join().unwrap().join("\n"));
        }
    });
}

/// Prints a table.  `CASE` picks one line.
#[test]
#[ignore = "measures"]
fn measure() {
    let only: Option<usize> = std::env::var("CASE").ok().map(|c| c.parse().unwrap());
    for (index, (name, links, shared)) in cases().into_iter().enumerate() {
        if only.is_some_and(|only| only != index) {
            continue;
        }
        let rates = links.iter().chain(&shared).map(|l| l.rate);
        let slowest = rates.fold(f64::MAX, f64::min);
        let report = |pace: &dyn Fn() -> Pace| {
            let (mut used, mut dropped) = (0.0, 0.0);
            for seed in 1..=3 {
                let r = run(&links, shared, pace(), 15, seed);
                used += r.rate(2, 15) / slowest / 3.0 * 100.0;
                dropped += r.most_dropped() / 3.0 * 100.0;
            }
            println!("{name}: {used:.1} % symbols, {dropped:.1} % dropped");
        };
        report(&|| group(links.len()));
        report(&|| Pace::Mixed(PacedPath::new(Duration::ZERO)));
    }
}
