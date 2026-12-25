//! The end of a stream, which no redundancy follows by itself.
#![cfg(feature = "async")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use delp::codec::decoder::Decoder;
use delp::config::{DecoderConfig, EncoderConfig};
use delp::policy::defaults::{ConstantFeedbackPolicy, HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, FeedbackPolicy, NoCongestionControl};
use delp::transport::{FecReceiver, FecSender, SinkSender};
use delp::{Encoder, EncoderOutput};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

const SYM: usize = 64;
const LIMIT: Duration = Duration::from_secs(10);

type HybridEncoder = Encoder<AnyAckPolicy, NoCongestionControl, HybridFecRate>;

fn encoder() -> HybridEncoder {
    let cfg = EncoderConfig::builder(SYM)
        .window_capacity(128)
        .build()
        .unwrap();
    Encoder::new(
        cfg,
        AnyAckPolicy,
        NoCongestionControl,
        HybridFecRate::default(),
    )
}

fn payload(id: u32) -> Bytes {
    Bytes::from(vec![id as u8; SYM])
}

async fn bind() -> Arc<UdpSocket> {
    Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
}

/// A link that loses the data packets, counted from 0, and the feedback packets
/// for which `lose(is_feedback, index)` holds.
struct Link {
    addr: SocketAddr,
    data_packets: Arc<AtomicUsize>,
}

async fn link(
    tx: SocketAddr,
    rx: SocketAddr,
    mut lose: impl FnMut(bool, usize) -> bool + Send + 'static,
) -> Link {
    let socket = bind().await;
    let addr = socket.local_addr().unwrap();
    let data_packets = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&data_packets);
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut feedback_packets = 0;
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let is_feedback = from == rx;
            let index = if is_feedback {
                feedback_packets += 1;
                feedback_packets - 1
            } else {
                count.fetch_add(1, Ordering::SeqCst)
            };
            if !lose(is_feedback, index) {
                let to = if is_feedback { tx } else { rx };
                let _ = socket.send_to(&buf[..n], to).await;
            }
        }
    });
    Link { addr, data_packets }
}

/// Receives symbols `0..n` in order, then reports that and goes on to
/// acknowledge until the test ends.
fn receive<P: FeedbackPolicy + Unpin>(mut rx: FecReceiver<P>, n: u32) -> oneshot::Receiver<()> {
    let (done, complete) = oneshot::channel();
    tokio::spawn(async move {
        for i in 0..n {
            let got = timeout(LIMIT, rx.recv_source()).await;
            let got = got.unwrap_or_else(|_| panic!("symbol {i} never came"));
            assert_eq!(got.unwrap(), (i, payload(i)));
        }
        let _ = done.send(());
        while rx.recv_source().await.is_ok() {}
    });
    complete
}

fn receiver(socket: Arc<UdpSocket>, peer: SocketAddr) -> FecReceiver<LossAwareFeedbackPolicy> {
    let cfg = DecoderConfig::builder(SYM).build().unwrap();
    FecReceiver::new(
        Decoder::new(cfg, LossAwareFeedbackPolicy::default()),
        socket,
        peer,
    )
}

#[tokio::test]
async fn flush_repairs_a_lost_tail() {
    const N: u32 = 20;
    // How many of the last symbols are lost, up to the whole stream.
    for tail in [1, 5, N] {
        let (tx_sock, rx_sock) = (bind().await, bind().await);
        let rx_addr = rx_sock.local_addr().unwrap();
        let lost = (N - tail) as usize..N as usize;
        let link = link(tx_sock.local_addr().unwrap(), rx_addr, move |fb, i| {
            !fb && lost.contains(&i)
        })
        .await;

        let mut tx = FecSender::new(encoder(), tx_sock, link.addr);
        let receiving = receive(receiver(rx_sock, link.addr), N);
        for i in 0..N {
            tx.send_source(payload(i)).await.unwrap();
        }
        assert!(tx.flush(LIMIT).await.unwrap(), "tail of {tail}");
        assert_eq!(tx.encoder().window_size(), 0);
        receiving.await.unwrap();
    }
}

/// The receiver reports the loss when the third symbol arrives, and nothing is
/// sent after that one that could carry the repair along.
#[tokio::test]
async fn feedback_is_answered_between_symbols() {
    let (tx_sock, rx_sock) = (bind().await, bind().await);
    let rx_addr = rx_sock.local_addr().unwrap();
    let link = link(tx_sock.local_addr().unwrap(), rx_addr, |fb, i| {
        !fb && i == 1
    })
    .await;

    let mut tx = FecSender::new(encoder(), tx_sock, link.addr);
    let mut receiving = receive(receiver(rx_sock, link.addr), 3);
    for i in 0..3 {
        tx.send_source(payload(i)).await.unwrap();
    }
    let sent = tx.bytes_sent();
    assert!(sent > 3 * SYM as u64);
    tokio::select! {
        res = &mut receiving => res.unwrap(),
        res = tx.answer_feedback(LIMIT) => panic!("not repaired: {res:?}"),
    }
    assert!(tx.bytes_sent() > sent);

    // Ends in time, and sends no more than was asked for.
    tx.answer_feedback(Duration::from_millis(100))
        .await
        .unwrap();
    let packets = link.data_packets.load(Ordering::SeqCst);
    assert!((4..=7).contains(&packets), "{packets} packets");
}

/// Loses a third of everything, in both directions, including the repair.
#[tokio::test]
async fn flush_survives_loss_both_ways() {
    const N: u32 = 100;
    for seed in 1..=8u64 {
        let (tx_sock, rx_sock) = (bind().await, bind().await);
        let rx_addr = rx_sock.local_addr().unwrap();
        let mut rng = seed;
        let link = link(tx_sock.local_addr().unwrap(), rx_addr, move |_, _| {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            (rng >> 33) % 3 == 0
        })
        .await;

        let mut tx = FecSender::new(encoder(), tx_sock, link.addr);
        let receiving = receive(receiver(rx_sock, link.addr), N);
        for i in 0..N {
            tx.recv_feedback().await.unwrap();
            tx.send_source(payload(i)).await.unwrap();
        }
        assert!(tx.flush(LIMIT).await.unwrap(), "seed {seed}");
        receiving.await.unwrap();
    }
}

/// One coded packet and its answer are all it takes when nothing is lost, even
/// if the feedback policy would have stayed silent.
#[tokio::test]
async fn flush_is_cheap_on_a_clean_link() {
    let (tx_sock, rx_sock) = (bind().await, bind().await);
    let rx_addr = rx_sock.local_addr().unwrap();
    let link = link(tx_sock.local_addr().unwrap(), rx_addr, |_, _| false).await;

    let mut tx = FecSender::new(encoder(), tx_sock, link.addr);
    let cfg = DecoderConfig::builder(SYM).build().unwrap();
    let decoder = Decoder::new(cfg, ConstantFeedbackPolicy::new(1_000_000));
    let receiving = receive(FecReceiver::new(decoder, rx_sock, link.addr), 10);
    for i in 0..10 {
        tx.send_source(payload(i)).await.unwrap();
    }
    assert!(tx.flush(LIMIT).await.unwrap());
    // Allows for a probe in case the machine is busy.
    let sent = link.data_packets.load(Ordering::SeqCst);
    assert!((11..=13).contains(&sent), "{sent} packets");

    // Nothing left to do.
    assert!(tx.flush(Duration::ZERO).await.unwrap());
    receiving.await.unwrap();
}

#[tokio::test]
async fn flush_gives_up_on_a_silent_peer() {
    const SHORT: Duration = Duration::from_millis(300);
    let (tx_sock, silent) = (bind().await, bind().await);
    let mut tx = FecSender::new(encoder(), tx_sock, silent.local_addr().unwrap());
    tx.send_source(payload(0)).await.unwrap();

    let start = Instant::now();
    let done = timeout(LIMIT, tx.flush(SHORT)).await.expect("hangs");
    assert!(!done.unwrap());
    assert!(start.elapsed() >= SHORT);
    assert_eq!(tx.encoder().window_size(), 1);

    let mut buf = [0u8; 2048];
    let mut packets = 0;
    while silent.try_recv_from(&mut buf).is_ok() {
        packets += 1;
    }
    assert!((2..=17).contains(&packets), "{packets} packets");
}

#[tokio::test]
async fn closing_the_sink_repairs_the_tail() {
    use futures_util::SinkExt;

    const N: u32 = 20;
    let (tx_sock, rx_sock) = (bind().await, bind().await);
    let rx_addr = rx_sock.local_addr().unwrap();
    let link = link(tx_sock.local_addr().unwrap(), rx_addr, |fb, i| {
        !fb && (15..20).contains(&i)
    })
    .await;

    let mut sink = SinkSender::new(encoder(), tx_sock, link.addr).close_timeout(LIMIT);
    let receiving = receive(receiver(rx_sock, link.addr), N);
    for i in 0..N {
        sink.send(payload(i)).await.unwrap();
    }
    sink.close().await.unwrap();
    assert_eq!(sink.inner().encoder().window_size(), 0);
    receiving.await.unwrap();
}

/// Without a coded packet to answer, feedback is up to the policy alone.
#[tokio::test]
async fn feedback_delay_can_be_turned_off() {
    for (delay, answered) in [(Some(Duration::from_millis(1)), true), (None, false)] {
        let (tx_sock, rx_sock) = (bind().await, bind().await);
        let rx_addr = rx_sock.local_addr().unwrap();
        let tx_addr = tx_sock.local_addr().unwrap();
        let mut tx = FecSender::new(encoder(), tx_sock, rx_addr);
        let mut rx = receiver(rx_sock, tx_addr).feedback_delay(delay);
        tx.send_source(payload(0)).await.unwrap();
        tx.send_coded().await.unwrap();
        let receiving = tokio::spawn(async move { while rx.recv_source().await.is_ok() {} });
        sleep(Duration::from_millis(200)).await;
        assert_eq!(tx.recv_feedback().await.unwrap() > 0, answered);
        receiving.abort();
    }
}

/// Without [`FecReceiver::calm_feedback_interval`], all of these are answered at
/// once.
#[tokio::test]
async fn coded_packets_are_answered_together_while_nothing_is_missing() {
    use Packet::*;
    const INTERVAL: Duration = Duration::from_secs(2);
    let (tx_sock, rx_sock) = (bind().await, bind().await);
    let rx_addr = rx_sock.local_addr().unwrap();
    let cfg = DecoderConfig::builder(SYM).build().unwrap();
    // Leaves all feedback to the receiver.
    let decoder = Decoder::new(cfg, ConstantFeedbackPolicy::new(1_000_000));
    let mut rx = FecReceiver::new(decoder, rx_sock, tx_sock.local_addr().unwrap())
        .calm_feedback_interval(INTERVAL);
    let receiving = tokio::spawn(async move { while rx.recv_source().await.is_ok() {} });

    let mut enc = encoder();
    let mut buf = [0u8; 2048];
    for (packets, at_once) in [
        // Nothing has been reported yet.
        (&[Source, Coded][..], true),
        (&[Source, Coded], false),
        // The sender may be waiting, and may go on like that.
        (&[Source, Coded, Coded], true),
        (&[Source, Coded], true),
        (&[Source, Coded], false),
        // One packet cannot repair two symbols.
        (&[Lost, Lost, Source, Coded], true),
    ] {
        let start = Instant::now();
        for packet in packets {
            let raw = match packet {
                Coded => enc.generate_coded().unwrap().unwrap(),
                Source | Lost => {
                    let id = enc.next_source_id();
                    enc.submit_source(payload(id)).unwrap().remove(0)
                }
            };
            let (EncoderOutput::Source(raw) | EncoderOutput::Coded(raw)) = raw;
            if !matches!(packet, Lost) {
                tx_sock.send_to(&raw, rx_addr).await.unwrap();
            }
        }
        let answer = timeout(LIMIT, tx_sock.recv_from(&mut buf)).await;
        answer.expect("no answer").unwrap();
        let time = start.elapsed();
        assert_eq!(time < INTERVAL / 2, at_once, "{packets:?}: {time:?}");
    }
    receiving.abort();
}

#[derive(Debug)]
enum Packet {
    Source,
    Coded,
    /// A source packet that does not arrive.
    Lost,
}
