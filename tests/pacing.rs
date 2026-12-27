//! Sending over a link that is slower than the sender.
#![cfg(feature = "async")]

use std::net::{SocketAddr, UdpSocket as StdSocket};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use delp::codec::decoder::Decoder;
use delp::config::{BackpressureMode, DecoderConfig, EncoderConfig};
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AllAckPolicy, AnyAckPolicy, NoCongestionControl, WindowPolicy};
use delp::transport::{FecReceiver, FecSender, SinkSender};
use delp::Encoder;
use futures_util::SinkExt;
use tokio::net::UdpSocket;
use tokio::time::timeout;

const SYM: usize = 1000;

/// Carries `rate` packets per second towards the receiver, queues at most
/// `queue` of them and drops the rest.  Takes `delay` each way, and loses the
/// fraction `loss` of the packets both ways.
#[derive(Clone, Copy, Debug)]
struct Link {
    rate: f64,
    queue: f64,
    delay: Duration,
    loss: f64,
}

#[derive(Default)]
struct Traffic {
    offered: AtomicU32,
    dropped: AtomicU32,
}

/// Deliver datagrams in order, each at its time.
fn deliver(socket: Arc<StdSocket>, to: SocketAddr) -> mpsc::Sender<(Instant, Vec<u8>)> {
    let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        for (at, data) in rx {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = socket.send_to(&data, to);
        }
    });
    tx
}

/// Returns the address that stands for the other end on both sides.  The
/// threads end with the test process.
fn emulate(link: Link, sender: SocketAddr, receiver: SocketAddr) -> (SocketAddr, Arc<Traffic>) {
    let socket = Arc::new(StdSocket::bind("127.0.0.1:0").unwrap());
    let addr = socket.local_addr().unwrap();
    let traffic = Arc::new(Traffic::default());
    let stats = Arc::clone(&traffic);
    let forward = deliver(Arc::clone(&socket), receiver);
    let back = deliver(Arc::clone(&socket), sender);
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        let mut free_at = Instant::now();
        let mut rng = 1u64;
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            let now = Instant::now();
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let lost = (rng >> 33) as f64 / (1u64 << 31) as f64 <= link.loss;
            let data = buf[..n].to_vec();
            if from == receiver {
                if !lost {
                    let _ = back.send((now + link.delay, data));
                }
                continue;
            }
            let wait = free_at.saturating_duration_since(now);
            stats.offered.fetch_add(1, Ordering::Relaxed);
            if wait.as_secs_f64() * link.rate >= link.queue {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            free_at = free_at.max(now) + Duration::from_secs_f64(1.0 / link.rate);
            if !lost {
                let _ = forward.send((free_at + link.delay, data));
            }
        }
    });
    (addr, traffic)
}

fn encoder(
    window: usize,
    backpressure: BackpressureMode,
) -> Encoder<AnyAckPolicy, NoCongestionControl, HybridFecRate> {
    encoder_with(AnyAckPolicy, window, backpressure)
}

fn encoder_with<W: WindowPolicy>(
    policy: W,
    window: usize,
    backpressure: BackpressureMode,
) -> Encoder<W, NoCongestionControl, HybridFecRate> {
    let cfg = EncoderConfig::builder(SYM)
        .window_capacity(window)
        .backpressure(backpressure)
        .build()
        .unwrap();
    Encoder::new(cfg, policy, NoCongestionControl, HybridFecRate::default())
}

fn receiver(socket: Arc<UdpSocket>, peer: SocketAddr) -> FecReceiver<LossAwareFeedbackPolicy> {
    let cfg = DecoderConfig::builder(SYM).build().unwrap();
    FecReceiver::new(
        Decoder::new(cfg, LossAwareFeedbackPolicy::default()),
        socket,
        peer,
    )
}

fn payload(id: u32) -> Bytes {
    Bytes::from(vec![id as u8; SYM])
}

struct Outcome {
    /// Until the last symbol was delivered.
    elapsed: Duration,
    offered: u32,
    dropped: u32,
}

/// Send `n` symbols as fast as the sink takes them.
async fn transfer(link: Link, n: u32, window: usize) -> Outcome {
    let tx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let rx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let (addr, traffic) = emulate(
        link,
        tx_sock.local_addr().unwrap(),
        rx_sock.local_addr().unwrap(),
    );
    let encoder = encoder(window, BackpressureMode::Reject);
    let mut rx = receiver(rx_sock, addr);
    let start = Instant::now();
    let sending = tokio::spawn(async move {
        let mut sink = SinkSender::new(encoder, tx_sock, addr)
            .pacing(true)
            .close_timeout(Duration::from_secs(10));
        for i in 0..n {
            sink.send(payload(i)).await.unwrap();
        }
        sink.close().await.unwrap();
    });
    for i in 0..n {
        let got = timeout(Duration::from_secs(20), rx.recv_source()).await;
        let (id, data) = got
            .unwrap_or_else(|_| panic!("symbol {i} never came"))
            .unwrap();
        assert_eq!((id, data), (i, payload(i)));
    }
    let elapsed = start.elapsed();
    let _ = timeout(Duration::from_millis(300), rx.recv_source()).await;
    sending.abort();
    Outcome {
        elapsed,
        offered: traffic.offered.load(Ordering::Relaxed),
        dropped: traffic.dropped.load(Ordering::Relaxed),
    }
}

/// Without pacing, the second one does not finish: a window of 1024 symbols
/// goes out at once, and so does the repair for what the queue dropped.
#[tokio::test(flavor = "multi_thread")]
async fn slow_link_is_filled_but_not_flooded() {
    let link = Link {
        rate: 1200.0,
        queue: 64.0,
        delay: Duration::from_millis(25),
        loss: 0.0,
    };
    // 1.5 s at best.
    let (small, large) = tokio::join!(transfer(link, 1800, 128), transfer(link, 1800, 1024));
    for r in [small, large] {
        let (offered, dropped) = (r.offered, r.dropped);
        println!("{:?}, {dropped} of {offered} dropped", r.elapsed);
        assert!(r.elapsed < Duration::from_secs(4), "{:?}", r.elapsed);
        assert!(dropped * 10 < offered, "{dropped} of {offered} dropped");
    }
}

/// A stream that needs little of the link must not be held up, even if packets
/// get lost.
#[tokio::test(flavor = "multi_thread")]
async fn slow_stream_is_not_delayed() {
    let link = Link {
        rate: 20_000.0,
        queue: 1000.0,
        delay: Duration::from_millis(25),
        loss: 0.1,
    };
    let tx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let rx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let ends = (tx_sock.local_addr().unwrap(), rx_sock.local_addr().unwrap());
    let (addr, _) = emulate(link, ends.0, ends.1);
    let mut rx = receiver(rx_sock, addr);
    tokio::spawn(async move { while rx.recv_source().await.is_ok() {} });

    let mut tx = FecSender::new(encoder(128, BackpressureMode::Reject), tx_sock, addr).pacing(true);
    let mut held_up = Duration::ZERO;
    let mut longest = Duration::ZERO;
    for i in 0..500 {
        tokio::time::sleep(Duration::from_millis(3)).await;
        let start = Instant::now();
        tx.send_source(payload(i)).await.unwrap();
        held_up += start.elapsed();
        longest = longest.max(start.elapsed());
    }
    println!("held up for {held_up:?} in total, {longest:?} at most");
    assert!(held_up < Duration::from_secs(1), "{held_up:?}");
    assert!(tx.flush(Duration::from_secs(10)).await.unwrap());
}

/// Without feedback the sender slows down but does not stop.
#[tokio::test]
async fn silent_peer_does_not_block_the_sender() {
    let tx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let encoder = encoder(32, BackpressureMode::EvictOldest);
    let mut tx = FecSender::new(encoder, tx_sock, silent.local_addr().unwrap()).pacing(true);
    let start = Instant::now();
    let sending = async {
        for i in 0..100 {
            tx.send_source(payload(i)).await.unwrap();
        }
    };
    timeout(Duration::from_secs(10), sending).await.unwrap();
    assert!(start.elapsed() > Duration::from_millis(250));
}

/// On a busy machine both ends often get to run late.  Here something else
/// keeps their only thread for up to 20 ms again and again.
#[tokio::test]
async fn late_timers_do_not_make_the_sender_slow() {
    tokio::spawn(async {
        let mut rng = 1u64;
        loop {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            std::thread::sleep(Duration::from_micros((rng >> 33) % 20_000));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let link = Link {
        rate: 1200.0,
        queue: 300.0,
        delay: Duration::from_millis(25),
        loss: 0.0,
    };
    // 3 s at best.
    let r = transfer(link, 3600, 256).await;
    let (offered, dropped) = (r.offered, r.dropped);
    println!("{:?}, {dropped} of {offered} dropped", r.elapsed);
    assert!(r.elapsed < Duration::from_secs(6), "{:?}", r.elapsed);
    assert!(dropped * 10 < offered, "{dropped} of {offered} dropped");
}

/// Stands in for a multicast group: what comes to its address takes all of these links,
/// each to a receiver of its own that goes on answering.
async fn group(links: &[Link], sender: SocketAddr) -> (SocketAddr, Vec<Arc<Traffic>>) {
    let (mut addrs, mut traffic) = (Vec::new(), Vec::new());
    for &link in links {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (addr, stats) = emulate(link, sender, socket.local_addr().unwrap());
        let mut rx = receiver(socket, addr);
        tokio::spawn(async move { while rx.recv_source().await.is_ok() {} });
        addrs.push(addr);
        traffic.push(stats);
    }
    let socket = StdSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        while let Ok((n, _)) = socket.recv_from(&mut buf) {
            for addr in &addrs {
                let _ = socket.send_to(&buf[..n], addr);
            }
        }
    });
    (addr, traffic)
}

/// The reports of the fast receiver must not pass for those of the slow one.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_is_paced_to_its_slowest_receiver() {
    let slow = Link {
        rate: 1200.0,
        queue: 64.0,
        delay: Duration::from_millis(25),
        loss: 0.0,
    };
    let fast = Link {
        rate: 20_000.0,
        queue: 1000.0,
        delay: Duration::from_millis(5),
        loss: 0.0,
    };
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let (addr, traffic) = group(&[fast, slow], socket.local_addr().unwrap()).await;
    let mut encoder = encoder_with(AllAckPolicy, 1024, BackpressureMode::Reject);
    encoder.expect_receivers(2);
    let mut sink = SinkSender::new(encoder, socket, addr)
        .pacing(true)
        .close_timeout(Duration::from_secs(10));
    let start = Instant::now();
    let sending = async {
        for i in 0..1800 {
            sink.send(payload(i)).await.unwrap();
        }
        sink.close().await.unwrap();
    };
    let done = timeout(Duration::from_secs(20), sending).await;
    let offered = traffic[1].offered.load(Ordering::Relaxed);
    let dropped = traffic[1].dropped.load(Ordering::Relaxed);
    println!("{:?}, {dropped} of {offered} dropped", start.elapsed());
    done.expect("not done in time");
    assert_eq!(sink.inner().encoder().window_size(), 0);
    assert!(dropped * 10 < offered, "{dropped} of {offered} dropped");
}

/// The slow one of three receivers is left out, and the others still get everything.
#[tokio::test(flavor = "multi_thread")]
async fn a_minimum_rate_leaves_out_a_slow_receiver() {
    const SYMBOLS: u32 = 5000;
    let usual = Link {
        rate: 2000.0,
        queue: 100.0,
        delay: Duration::from_millis(10),
        loss: 0.0,
    };
    let slow = Link {
        rate: 200.0,
        queue: 32.0,
        ..usual
    };
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let (addr, _) = group(&[usual, slow, usual], socket.local_addr().unwrap()).await;
    let mut encoder = encoder_with(AllAckPolicy, 1024, BackpressureMode::Reject);
    encoder.expect_receivers(3);
    let mut sink = SinkSender::new(encoder, socket, addr)
        .pacing(true)
        .min_rate(500.0)
        .close_timeout(Duration::from_secs(10));
    let start = Instant::now();
    let sending = async {
        for i in 0..SYMBOLS {
            sink.send(payload(i)).await.unwrap();
        }
        sink.close().await.unwrap();
    };
    // The slow one alone would take 25 s.
    let done = timeout(Duration::from_secs(18), sending).await;
    println!("{:?}, {done:?}", start.elapsed());
    done.expect("held up by the slow one");
    assert_eq!(sink.inner().left_out(), 1);
    let encoder = sink.inner().encoder();
    assert_eq!(encoder.receiver_ids().count(), 2);
    assert_eq!(encoder.window_size(), 0);
}

/// What is still on its way to a receiver far away is not missing there.
#[tokio::test(flavor = "multi_thread")]
async fn flush_knows_who_is_far_away() {
    const SYMBOLS: u32 = 200;
    let far = Link {
        rate: 20_000.0,
        queue: 1000.0,
        delay: Duration::from_millis(100),
        loss: 0.0,
    };
    let near = Link {
        delay: Duration::from_millis(2),
        ..far
    };
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let (addr, traffic) = group(&[near, far], socket.local_addr().unwrap()).await;
    let mut encoder = encoder_with(AllAckPolicy, 1024, BackpressureMode::Reject);
    encoder.expect_receivers(2);
    let mut tx = FecSender::new(encoder, socket, addr);
    for i in 0..SYMBOLS {
        tx.send_source(payload(i)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        tx.recv_feedback().await.unwrap();
    }
    let sent = |t: &Traffic| t.offered.load(Ordering::Relaxed);
    let before = sent(&traffic[1]);
    assert!(tx.flush(Duration::from_secs(10)).await.unwrap());
    let repair = sent(&traffic[1]) - before;
    println!("{repair} repair packets");
    assert!(repair < 12, "{repair}");
}
