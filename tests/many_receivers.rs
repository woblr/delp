//! One sender whose packets reach several receivers, as with multicast.

use bytes::Bytes;
use delp::config::{BackpressureMode, EncoderConfig};
use delp::policy::defaults::HybridFecRate;
use delp::policy::{AllAckPolicy, NoCongestionControl, ReceiverId};
use delp::wire::FeedbackPacket;
use delp::{DelpError, Encoder, EncoderOutput};

const SYM: usize = 64;
const WINDOW: usize = 128;

type SharedEncoder = Encoder<AllAckPolicy, NoCongestionControl, HybridFecRate>;

fn encoder(backpressure: BackpressureMode) -> SharedEncoder {
    let config = EncoderConfig::builder(SYM)
        .window_capacity(WINDOW)
        .backpressure(backpressure)
        .build()
        .unwrap();
    let rate = HybridFecRate::new(1.0, 0.0, 1.0);
    Encoder::new(config, AllAckPolicy, NoCongestionControl, rate)
}

fn payload(id: u32) -> Bytes {
    Bytes::from(vec![id as u8; SYM])
}

/// Everything below `next` has arrived.
fn all_well(encoder: &mut SharedEncoder, from: ReceiverId, next: u32) {
    encoder.handle_feedback(from, &FeedbackPacket::build(next, 0, 0, 0.0, &[]));
}

fn coded(packets: &[EncoderOutput]) -> usize {
    let coded = |p: &&EncoderOutput| matches!(p, EncoderOutput::Coded(_));
    packets.iter().filter(coded).count()
}

/// Sends the symbols `from..to`, which receiver 1 reports to have received, and
/// returns the number of coded packets.
fn send(encoder: &mut SharedEncoder, from: u32, to: u32) -> usize {
    let mut sent = 0;
    for id in from..to {
        sent += coded(&encoder.submit_source(payload(id)).unwrap());
        all_well(encoder, 1, id + 1);
    }
    sent
}

/// One that has left must not cost redundancy for ever, nor keep symbols in the
/// window.  The same goes for an address that a receiver no longer has.
#[test]
fn silent_receivers_are_forgotten() {
    let mut encoder = encoder(BackpressureMode::EvictOldest);
    encoder.submit_source(payload(0)).unwrap();
    encoder.handle_feedback(2, &FeedbackPacket::build(0, 0, 0, 0.5, &[]));
    all_well(&mut encoder, 1, 1);
    assert_eq!(encoder.loss_rate(), 0.5);
    assert_eq!(encoder.window_size(), 1);

    let limit = 4 * WINDOW as u32;
    let sent = send(&mut encoder, 1, limit + 1);
    assert!((200..300).contains(&sent), "{sent}");
    assert_eq!(encoder.receiver_ids().collect::<Vec<_>>(), [1, 2]);
    assert_eq!(encoder.window_size(), WINDOW);

    assert!(send(&mut encoder, limit + 1, limit + 2) <= 1);
    assert_eq!(encoder.receiver_ids().collect::<Vec<_>>(), [1]);
    assert_eq!((encoder.loss_rate(), encoder.window_size()), (0.0, 0));
    assert_eq!(send(&mut encoder, limit + 2, limit + 100), 0);

    // It was not gone after all.
    encoder.submit_source(payload(0)).unwrap();
    let packet = FeedbackPacket::build(limit + 100, 0, 0, 0.25, &[]);
    encoder.handle_feedback(2, &packet);
    all_well(&mut encoder, 1, limit + 101);
    assert_eq!((encoder.loss_rate(), encoder.window_size()), (0.25, 1));
}

/// A single receiver that is not heard from for long is still the only one.
#[test]
fn the_only_receiver_is_not_forgotten() {
    let mut encoder = encoder(BackpressureMode::EvictOldest);
    encoder.submit_source(payload(0)).unwrap();
    encoder.handle_feedback(7, &FeedbackPacket::build(0, 0, 0, 0.5, &[]));
    for id in 1..2000 {
        encoder.submit_source(payload(id)).unwrap();
    }
    assert_eq!(encoder.loss_rate(), 0.5);
    all_well(&mut encoder, 7, 2000);
    assert_eq!(encoder.receiver_ids().collect::<Vec<_>>(), [7]);
    assert_eq!(encoder.window_size(), 0);
}

/// With a full window nothing is sent, so silence does not tell who has left.
#[test]
fn removing_a_receiver_opens_a_full_window() {
    let mut encoder = encoder(BackpressureMode::Reject);
    encoder.submit_source(payload(0)).unwrap();
    encoder.handle_feedback(2, &FeedbackPacket::build(0, 0, 0, 0.5, &[]));
    send(&mut encoder, 1, WINDOW as u32);
    let refused = encoder.submit_source(payload(0));
    assert!(matches!(refused, Err(DelpError::WindowFull { .. })));

    assert!(!encoder.remove_receiver(3));
    assert!(encoder.submit_source(payload(0)).is_err());
    assert!(encoder.remove_receiver(2));
    assert!(!encoder.remove_receiver(2));
    assert_eq!((encoder.loss_rate(), encoder.window_size()), (0.0, 0));
    assert_eq!(coded(&encoder.submit_source(payload(0)).unwrap()), 0);
}

/// What the first receivers have is kept for those not heard from yet.
#[test]
fn symbols_wait_for_expected_receivers() {
    let mut encoder = encoder(BackpressureMode::Reject);
    encoder.expect_receivers(3);
    for id in 0..10 {
        encoder.submit_source(payload(id)).unwrap();
        all_well(&mut encoder, 1, id + 1);
    }
    assert_eq!(encoder.window_size(), 10);
    assert_eq!(encoder.unacknowledged_by(1), 0);
    // It lost all but the last two.
    encoder.handle_feedback(2, &FeedbackPacket::build(0, 8, 0, 0.5, &[8, 9]));
    assert_eq!(encoder.window_size(), 10);
    assert_eq!(encoder.unacknowledged_by(2), 8);
    assert_eq!(encoder.unacknowledged_by(3), 10);

    all_well(&mut encoder, 3, 9);
    assert_eq!(encoder.window_size(), 9);
    all_well(&mut encoder, 2, 10);
    assert_eq!(encoder.window_size(), 1);

    // One that leaves later is not waited for again.
    assert!(encoder.remove_receiver(3));
    assert_eq!(encoder.window_size(), 0);
    encoder.submit_source(payload(10)).unwrap();
    all_well(&mut encoder, 1, 11);
    all_well(&mut encoder, 2, 11);
    assert_eq!(encoder.window_size(), 0);
}

/// One that never comes can be given up on.
#[test]
fn fewer_receivers_can_be_expected_later() {
    let mut encoder = encoder(BackpressureMode::Reject);
    encoder.expect_receivers(2);
    send(&mut encoder, 0, WINDOW as u32);
    assert!(encoder.submit_source(payload(0)).is_err());
    encoder.expect_receivers(1);
    assert_eq!(encoder.window_size(), 0);
}

/// Receivers not heard from may be older versions that cannot read them.
#[test]
fn compact_lists_wait_for_expected_receivers() {
    let mut encoder = encoder(BackpressureMode::Reject);
    encoder.expect_receivers(2);
    let mut is_compact = |from: Option<ReceiverId>| {
        encoder.submit_source(payload(0)).unwrap();
        if let Some(from) = from {
            let mut packet = FeedbackPacket::build(0, 0, 0, 0.0, &[]);
            packet.compact_ids = true;
            encoder.handle_feedback(from, &packet);
        }
        // With gaps, as the short form is only used where it saves something.
        let cover: Vec<u32> = (0..encoder.next_source_id()).step_by(3).collect();
        let Some(EncoderOutput::Coded(raw)) = encoder.generate_coded_targeted(&cover).unwrap()
        else {
            panic!("no coded packet");
        };
        raw.len()
    };
    for _ in 0..60 {
        is_compact(None);
    }
    let one = is_compact(Some(1));
    let both = is_compact(Some(2));
    assert!(both < one, "{one} and {both} bytes");
}

#[cfg(feature = "async")]
mod transport {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use delp::codec::decoder::Decoder;
    use delp::config::DecoderConfig;
    use delp::policy::defaults::{ConstantFecRate, LossAwareFeedbackPolicy};
    use delp::transport::{FecReceiver, FecSender, SinkSender};
    use futures_util::SinkExt;
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;
    use tokio::time::{sleep, sleep_until, timeout, Instant};

    use super::*;

    async fn bind() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
    }

    /// Stands in for a multicast group: what comes to its address goes to each
    /// receiver, unless that one loses it, and their feedback comes from addresses of
    /// their own.
    struct Group {
        addr: SocketAddr,
        /// The socket of each receiver, and where it sends feedback.
        members: Vec<(Arc<UdpSocket>, SocketAddr)>,
        /// Packets from the sender, and from all receivers.
        data: Arc<AtomicUsize>,
        feedback: Arc<AtomicUsize>,
    }

    /// Pass on what comes in to `to`, except for the packets that `lose` returns
    /// `true` for, `delay` later.
    fn relay(
        from: Arc<UdpSocket>,
        to: Vec<(Arc<UdpSocket>, SocketAddr)>,
        delay: Duration,
        count: Arc<AtomicUsize>,
        mut lose: impl FnMut(usize, usize) -> bool + Send + 'static,
    ) {
        let (queue, mut due) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut buf = [0; 2048];
            while let Ok((n, _)) = from.recv_from(&mut buf).await {
                let index = count.fetch_add(1, Ordering::Relaxed);
                let _ = queue.send((Instant::now() + delay, index, buf[..n].to_vec()));
            }
        });
        tokio::spawn(async move {
            while let Some((at, index, raw)) = due.recv().await {
                sleep_until(at).await;
                for (number, (socket, addr)) in to.iter().enumerate() {
                    if !lose(number, index) {
                        let _ = socket.send_to(&raw, addr).await;
                    }
                }
            }
        });
    }

    fn random_losses(loss: f64, seed: u64) -> impl FnMut() -> bool + Send {
        let mut rng = seed;
        move || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((rng >> 33) as f64) < loss * (1u64 << 31) as f64
        }
    }

    /// `lose` is called with the numbers of the receiver and of the packet.
    async fn group(
        sender: SocketAddr,
        receivers: usize,
        delay: Duration,
        lose: impl FnMut(usize, usize) -> bool + Send + 'static,
    ) -> Group {
        group_with_lossy_feedback(sender, receivers, delay, lose, 0.0).await
    }

    /// The same, losing this fraction of the feedback.
    async fn group_with_lossy_feedback(
        sender: SocketAddr,
        receivers: usize,
        delay: Duration,
        lose: impl FnMut(usize, usize) -> bool + Send + 'static,
        feedback_loss: f64,
    ) -> Group {
        let (data, feedback) = (Arc::default(), Arc::<AtomicUsize>::default());
        let mut members = Vec::new();
        let mut inboxes = Vec::new();
        for number in 0..receivers {
            let (member, inbox) = (bind().await, bind().await);
            inboxes.push((Arc::clone(&member), inbox.local_addr().unwrap()));
            members.push((inbox, member.local_addr().unwrap()));
            let back = vec![(Arc::clone(&member), sender)];
            let mut lost = random_losses(feedback_loss, 1000 + number as u64);
            relay(member, back, delay, Arc::clone(&feedback), move |_, _| {
                lost()
            });
        }
        let socket = bind().await;
        let addr = socket.local_addr().unwrap();
        relay(socket, inboxes, delay, Arc::clone(&data), lose);
        Group {
            addr,
            members,
            data,
            feedback,
        }
    }

    /// Returns the number of feedback packets sent before the sender was done.
    async fn repair_different_losses(gather: Option<Duration>) -> usize {
        const RECEIVERS: usize = 3;
        const SYMBOLS: u32 = 300;

        let socket = bind().await;
        let lose = |receiver, packet| (packet + receiver) % 5 == 0;
        let to_sender = socket.local_addr().unwrap();
        let group = group(to_sender, RECEIVERS, Duration::ZERO, lose).await;
        let mut receivers = Vec::new();
        for (number, (inbox, member)) in group.members.into_iter().enumerate() {
            let mut config = DecoderConfig::builder(SYM);
            let mut policy = LossAwareFeedbackPolicy::default();
            if let Some(wait) = gather {
                config = config.gather_feedback(wait, number as u64);
                policy = LossAwareFeedbackPolicy::new(32, 32);
            }
            let decoder = Decoder::new(config.build().unwrap(), policy);
            let mut receiver = FecReceiver::new(decoder, inbox, member);
            receivers.push(tokio::spawn(async move {
                for id in 0..SYMBOLS {
                    let (got, data) = receiver.recv_source().await.unwrap();
                    assert_eq!((got, data), (id, payload(id)));
                }
                // Answers until the sender knows.
                let _ = timeout(Duration::from_secs(1), receiver.recv_source()).await;
            }));
        }

        let mut sender = FecSender::new(encoder(BackpressureMode::Reject), socket, group.addr);
        for id in 0..SYMBOLS {
            while sender.encoder().window_size() == WINDOW {
                sender.send_coded().await.unwrap();
                let _ = timeout(Duration::from_millis(20), sender.wait_feedback()).await;
            }
            sender.send_source(payload(id)).await.unwrap();
            sleep(Duration::from_millis(1)).await;
            sender.recv_feedback().await.unwrap();
        }
        assert_eq!(sender.encoder().receiver_ids().count(), RECEIVERS);
        let feedback = group.feedback.load(Ordering::Relaxed);
        // Whoever is done stops answering, and must not hold up the others.
        for mut receiver in receivers {
            loop {
                tokio::select! {
                    res = &mut receiver => break res.unwrap(),
                    res = sender.flush(Duration::from_millis(100)) => { res.unwrap(); }
                }
                sleep(Duration::from_millis(5)).await;
            }
        }
        feedback
    }

    /// Receivers that go on answering, and how many symbols each has got so far.
    fn receive(members: Vec<(Arc<UdpSocket>, SocketAddr)>) -> Vec<Arc<AtomicUsize>> {
        let start = |(inbox, member)| {
            let config = DecoderConfig::builder(SYM).build().unwrap();
            let decoder = Decoder::new(config, LossAwareFeedbackPolicy::default());
            let mut receiver = FecReceiver::new(decoder, inbox, member);
            let got = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&got);
            tokio::spawn(async move {
                while let Ok((id, data)) = receiver.recv_source().await {
                    assert_eq!(data, payload(id));
                    count.fetch_add(1, Ordering::Relaxed);
                }
            });
            got
        };
        members.into_iter().map(start).collect()
    }

    /// What the sender knows of the receivers when the stream begins.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Known {
        Nothing,
        /// See [`Encoder::expect_receivers`].
        Number,
        /// It has heard from all of them.
        All,
    }

    #[derive(Debug)]
    struct Flushed {
        /// Receivers that did not get everything.
        incomplete: usize,
        /// Packets that `flush` took, and the time.
        packets: usize,
        time: Duration,
    }

    /// Repair the end of a stream that each receiver misses other symbols of.
    async fn flush_different_losses(
        receivers: usize,
        loss: f64,
        delay_ms: u64,
        known: Known,
        seed: u64,
    ) -> Flushed {
        const SYMBOLS: usize = 100;
        let socket = bind().await;
        let mut lost = random_losses(loss, seed);
        let lose = move |_, packet| {
            let lost = lost();
            // They have to get the first two to make themselves known.
            let kept = known == Known::All && packet < 2;
            !kept && lost
        };
        let to_sender = socket.local_addr().unwrap();
        let delay = Duration::from_millis(delay_ms);
        let group = group(to_sender, receivers, delay, lose).await;
        let got = receive(group.members);

        // Leaves all repair to `flush`.
        let config = EncoderConfig::builder(SYM).window_capacity(WINDOW);
        let config = config.build().unwrap();
        let rate = ConstantFecRate::disabled();
        let mut encoder = Encoder::new(config, AllAckPolicy, NoCongestionControl, rate);
        if known == Known::Number {
            encoder.expect_receivers(receivers);
        }
        let mut sender = FecSender::new(encoder, socket, group.addr);
        for id in 0..SYMBOLS as u32 {
            sender.send_source(payload(id)).await.unwrap();
            if id == 0 && known == Known::All {
                sender.send_coded().await.unwrap();
                while sender.encoder().receiver_ids().count() < receivers {
                    sender.wait_feedback().await.unwrap();
                }
            }
            sleep(Duration::from_millis(1)).await;
            sender.recv_feedback().await.unwrap();
        }
        let sent = sender.bytes_sent();
        let start = Instant::now();
        assert!(sender.flush(Duration::from_secs(20)).await.unwrap());
        let time = start.elapsed();
        assert!(sender.bytes_sent() > sent);
        sleep(Duration::from_millis(10)).await;
        let complete = |got: &&Arc<AtomicUsize>| got.load(Ordering::Relaxed) == SYMBOLS;
        Flushed {
            incomplete: receivers - got.iter().filter(complete).count(),
            packets: group.data.load(Ordering::Relaxed) - SYMBOLS,
            time,
        }
    }

    /// Runs at the same time for each seed.
    async fn flush_with_seeds(receivers: usize, loss: f64, known: Known) -> Vec<Flushed> {
        let runs = (1..=10)
            .map(|seed| tokio::spawn(flush_different_losses(receivers, loss, 25, known, seed)));
        let mut flushed = Vec::new();
        for run in runs.collect::<Vec<_>>() {
            flushed.push(run.await.unwrap());
        }
        flushed
    }

    /// One coded packet makes up for a different loss at each receiver, so that
    /// `flush` needs hardly more of them than for one.
    #[tokio::test]
    async fn flush_sends_what_the_neediest_receiver_needs() {
        let runs = flush_with_seeds(16, 0.02, Known::All).await;
        assert!(runs.iter().all(|r| r.incomplete == 0), "{runs:?}");
        let packets: usize = runs.iter().map(|r| r.packets).sum();
        assert!(packets < 40 * runs.len(), "{runs:?}");
    }

    /// Each of them loses something before the sender has heard from all.
    #[tokio::test]
    async fn expected_receivers_get_the_beginning() {
        let runs = flush_with_seeds(4, 0.1, Known::Number).await;
        assert!(runs.iter().all(|r| r.incomplete == 0), "{runs:?}");
    }

    #[derive(Debug)]
    struct Streamed {
        time: Duration,
        /// Between two symbols.
        longest_gap: Duration,
        repaired: bool,
        /// Receivers that the sender still knows of.
        known: usize,
    }

    /// Sends this many symbols, one per ms if the window permits, and repairs the end.
    async fn stream(
        mut sender: FecSender<AllAckPolicy, NoCongestionControl, HybridFecRate>,
        symbols: u32,
    ) -> Streamed {
        let start = Instant::now();
        let (mut last, mut longest_gap) = (start, Duration::ZERO);
        for id in 0..symbols {
            sender.recv_feedback().await.unwrap();
            while sender.encoder().window_size() == WINDOW {
                sender.send_coded().await.unwrap();
                let _ = timeout(Duration::from_millis(20), sender.wait_feedback()).await;
            }
            sender.send_source(payload(id)).await.unwrap();
            longest_gap = longest_gap.max(last.elapsed());
            last = Instant::now();
            sleep(Duration::from_millis(1)).await;
        }
        let repaired = sender.flush(Duration::from_secs(5)).await.unwrap();
        Streamed {
            time: start.elapsed(),
            longest_gap,
            repaired,
            known: sender.encoder().receiver_ids().count(),
        }
    }

    /// Without a word, while the window can fill up.
    #[tokio::test]
    async fn one_that_leaves_does_not_stop_the_others() {
        const SYMBOLS: u32 = 1000;
        const LIMIT: Duration = Duration::from_millis(400);
        for sink in [false, true] {
            let socket = bind().await;
            let lose = |receiver, packet| receiver == 2 && packet >= 300;
            let to_sender = socket.local_addr().unwrap();
            let group = group(to_sender, 3, Duration::from_millis(5), lose).await;
            let got = receive(group.members);
            let mut encoder = encoder(BackpressureMode::Reject);
            encoder.expect_receivers(3);
            let sending = async {
                if sink {
                    let mut sink =
                        SinkSender::new(encoder, socket, group.addr).forget_silent_after(LIMIT);
                    for id in 0..SYMBOLS {
                        sink.send(payload(id)).await.unwrap();
                    }
                    sink.close().await.unwrap();
                    let encoder = sink.inner().encoder();
                    (encoder.window_size() == 0, encoder.receiver_ids().count())
                } else {
                    let sender =
                        FecSender::new(encoder, socket, group.addr).forget_silent_after(LIMIT);
                    let sent = stream(sender, SYMBOLS).await;
                    (sent.repaired, sent.known)
                }
            };
            let sent = timeout(Duration::from_secs(20), sending).await;
            assert_eq!(sent.expect("held up"), (true, 2), "sink: {sink}");
            sleep(Duration::from_millis(50)).await;
            let got: Vec<_> = got.iter().map(|n| n.load(Ordering::Relaxed)).collect();
            assert_eq!(got[..2], [SYMBOLS as usize; 2], "sink: {sink}");
            assert!(got[2] <= 300, "{got:?}");
        }
    }

    /// Nobody has left if the sender was cut off from all of them, for much longer than
    /// it would wait for one.
    #[tokio::test]
    async fn an_outage_of_all_removes_nobody() {
        const SYMBOLS: u32 = 600;
        let socket = bind().await;
        let start = Instant::now();
        let lose = move |_, _| (300..1800).contains(&start.elapsed().as_millis());
        let to_sender = socket.local_addr().unwrap();
        let group = group(to_sender, 3, Duration::from_millis(5), lose).await;
        let got = receive(group.members);
        let mut encoder = encoder(BackpressureMode::Reject);
        encoder.expect_receivers(3);
        let sender = FecSender::new(encoder, socket, group.addr)
            .forget_silent_after(Duration::from_millis(400));
        let sent = timeout(Duration::from_secs(20), stream(sender, SYMBOLS)).await;
        let sent = sent.expect("held up");
        assert!(sent.time > Duration::from_millis(1800), "{sent:?}");
        assert!(sent.repaired && sent.known == 3, "{sent:?}");
        sleep(Duration::from_millis(50)).await;
        let all = |n: &Arc<AtomicUsize>| n.load(Ordering::Relaxed) == SYMBOLS as usize;
        assert!(got.iter().all(all), "{got:?}");
    }

    /// How long one receiver of four that has left holds up the others, and how many of
    /// those were wrongly taken for gone and so missed something.  25 ms one way, losses in
    /// both directions.
    /// `cargo test --release --test many_receivers measure_leaving -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "a measurement"]
    async fn measure_leaving() {
        const RECEIVERS: usize = 4;
        const SYMBOLS: u32 = 2000;
        const RUNS: u64 = 10;
        /// Returns the longest gap unless it was held up for good, and how many that stayed did
        /// not get everything.
        async fn run(limit: Option<Duration>, loss: f64, seed: u64) -> (Option<Duration>, usize) {
            let socket = bind().await;
            let mut lost = random_losses(loss, seed);
            let lose = move |receiver, packet| lost() || receiver == 0 && packet >= 500;
            let to_sender = socket.local_addr().unwrap();
            let delay = Duration::from_millis(25);
            let group = group_with_lossy_feedback(to_sender, RECEIVERS, delay, lose, loss).await;
            let got = receive(group.members);
            let mut encoder = encoder(BackpressureMode::Reject);
            encoder.expect_receivers(RECEIVERS);
            let mut sender = FecSender::new(encoder, socket, group.addr);
            if let Some(limit) = limit {
                sender = sender.forget_silent_after(limit);
            }
            let sent = timeout(Duration::from_secs(12), stream(sender, SYMBOLS)).await;
            sleep(Duration::from_millis(100)).await;
            let short = |n: &&Arc<AtomicUsize>| n.load(Ordering::Relaxed) < SYMBOLS as usize;
            let incomplete = got[1..].iter().filter(short).count();
            (sent.ok().map(|sent| sent.longest_gap), incomplete)
        }
        let limits = [250, 500, 1000].map(|ms| Some(Duration::from_millis(ms)));
        let mut cases = vec![(None, 0.0)];
        for limit in limits {
            cases.extend([0.0, 0.1, 0.3, 0.5].map(|loss| (limit, loss)));
        }
        // Some at the same time, but not so many that they get in each other's way.
        for cases in cases.chunks(2) {
            let start = |&(limit, loss)| {
                let runs = (1..=RUNS).map(|seed| tokio::spawn(run(limit, loss, seed)));
                (limit, loss, runs.collect::<Vec<_>>())
            };
            for (limit, loss, runs) in cases.iter().map(start).collect::<Vec<_>>() {
                let (mut gaps, mut incomplete) = (Vec::new(), 0);
                for run in runs {
                    let (gap, short) = run.await.unwrap();
                    gaps.extend(gap.map(|gap| gap.as_millis()));
                    incomplete += short;
                }
                gaps.sort_unstable();
                println!(
                    "limit {limit:?}, {loss} lost: {} of {RUNS} done, held up for {:?} ms (median), \
                     {:?} ms (longest), {incomplete} of those that stayed incomplete",
                    gaps.len(),
                    gaps.get(gaps.len() / 2),
                    gaps.last(),
                );
            }
        }
    }

    /// `cargo test --release --test many_receivers measure -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "a measurement"]
    async fn measure_flush() {
        const RUNS: u64 = 20;
        let cases = [
            (1, 0.1),
            (2, 0.1),
            (4, 0.1),
            (4, 0.3),
            (16, 0.02),
            (16, 0.1),
        ];
        for known in [Known::All, Known::Nothing, Known::Number] {
            for (receivers, loss) in cases {
                let mut runs = Vec::new();
                for seed in 1..=RUNS {
                    runs.push(flush_different_losses(receivers, loss, 25, known, seed).await);
                }
                let packets = runs.iter().map(|r| r.packets).sum::<usize>() as f64 / RUNS as f64;
                let incomplete = runs.iter().filter(|r| r.incomplete > 0).count();
                let mut times: Vec<_> = runs.iter().map(|r| r.time.as_millis()).collect();
                times.sort_unstable();
                println!(
                    "{known:?} known, {receivers} receivers, {loss} lost: {packets:.1} packets, \
                     median {} ms, longest {} ms, {incomplete} of {RUNS} runs incomplete",
                    times[times.len() / 2],
                    times[times.len() - 1]
                );
            }
        }
    }

    /// It gets whole messages from where it joined on, without anything having to be
    /// repaired for it, also if a coded packet is the first that it sees.
    #[tokio::test]
    async fn a_receiver_can_join_later() {
        const BEFORE: u32 = 200;
        const AFTER: u32 = 50;
        // Three symbols each.
        let message = |n: u32| vec![n as u8; 2 * SYM];
        for unordered in [false, true] {
            let socket = bind().await;
            let to_sender = socket.local_addr().unwrap();
            let joined = Arc::new(AtomicUsize::new(usize::MAX));
            let from = Arc::clone(&joined);
            let lose =
                move |receiver, packet| receiver == 1 && packet < from.load(Ordering::Relaxed);
            let group = group(to_sender, 2, Duration::ZERO, lose).await;
            let mut inboxes = group.members.into_iter().map(|(inbox, member)| {
                let config = DecoderConfig::builder(SYM)
                    .join_late(true)
                    .unordered(unordered)
                    .build()
                    .unwrap();
                let decoder = Decoder::new(config, LossAwareFeedbackPolicy::default());
                FecReceiver::new(decoder, inbox, member)
            });
            let (mut first, mut second) = (inboxes.next().unwrap(), inboxes.next().unwrap());
            tokio::spawn(async move { while first.recv_message().await.is_ok() {} });

            let mut sender = FecSender::new(encoder(BackpressureMode::Reject), socket, group.addr);
            for n in 0..BEFORE {
                sender.send_message(&message(n)).await.unwrap();
                sleep(Duration::from_millis(1)).await;
                sender.recv_feedback().await.unwrap();
            }
            assert!(sender.flush(Duration::from_secs(10)).await.unwrap());
            assert_eq!(sender.encoder().receiver_ids().count(), 1);

            let receiving = tokio::spawn(async move {
                let mut got = Vec::new();
                while got.len() < AFTER as usize {
                    got.push(second.recv_message().await.unwrap());
                }
                // Answers until the sender knows.
                let _ = timeout(Duration::from_secs(1), second.recv_message()).await;
                (got, second.symbols_lost())
            });
            // It misses the symbols of the next message, but not the coded packet after
            // them.  That tells it nothing, and an answer would ask for everything.
            let stats = sender.monitor().stats().sent;
            let sent = (stats.symbols + stats.coded_packets) as usize;
            joined.store(sent + 3, Ordering::Relaxed);
            for n in 0..=AFTER {
                sender.send_message(&message(n)).await.unwrap();
                sender.send_coded().await.unwrap();
                sleep(Duration::from_millis(20)).await;
                sender.recv_feedback().await.unwrap();
                let known = sender.encoder().receiver_ids().count();
                assert_eq!(known, if n == 0 { 1 } else { 2 });
            }
            assert_eq!(sender.encoder().loss_rate(), 0.0);
            assert!(sender.flush(Duration::from_secs(10)).await.unwrap());
            let (got, lost) = receiving.await.unwrap();
            let expected: Vec<_> = (1..=AFTER).map(message).collect();
            assert_eq!(got, expected);
            assert_eq!(lost, 0);
        }
    }

    #[tokio::test]
    async fn one_sender_repairs_different_losses() {
        let mut feedback = Vec::new();
        for gather in [None, Some(Duration::from_millis(10))] {
            let run = timeout(Duration::from_secs(60), repair_different_losses(gather));
            feedback.push(run.await.expect("a receiver did not get everything"));
        }
        println!("feedback packets at once, and gathered: {feedback:?}");
        assert!(feedback[1] * 3 < feedback[0] * 2, "{feedback:?}");
    }
}
