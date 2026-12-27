//! What a session tells about itself while its halves are busy.
#![cfg(feature = "async")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use delp::codec::decoder::Decoder;
use delp::config::{DecoderConfig, EncoderConfig};
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::{DelpSession, Monitor, SessionStats};
use delp::Encoder;
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

const SYM: usize = 64;
const N: u32 = 200;
const DELAY: Duration = Duration::from_millis(10);
/// Only reached if something hangs, also on a busy machine.
const LIMIT: Duration = Duration::from_secs(30);

type Session =
    DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>;

fn session(socket: UdpSocket, remote: SocketAddr) -> Session {
    let config = EncoderConfig::builder(SYM).window_capacity(256).build();
    let encoder = Encoder::new(
        config.unwrap(),
        AnyAckPolicy,
        NoCongestionControl,
        HybridFecRate::default(),
    );
    let config = DecoderConfig::builder(SYM).build().unwrap();
    let decoder = Decoder::new(config, LossAwareFeedbackPolicy::default());
    DelpSession::new(encoder, decoder, socket, remote)
}

/// Every tenth symbol is lost on its way from one end to the other.
#[tokio::test]
async fn both_halves_report_to_one_monitor() {
    let bind = || async { UdpSocket::bind("127.0.0.1:0").await.unwrap() };
    let (near, far, link) = (bind().await, bind().await, Arc::new(bind().await));
    let (near_addr, far_addr) = (near.local_addr().unwrap(), far.local_addr().unwrap());
    let link_addr = link.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok((n, from)) = link.recv_from(&mut buf).await {
            // The type of the packet, and the ID of a source symbol.
            let id = u32::from_be_bytes(buf[4..8].try_into().unwrap());
            if from == near_addr && buf[3] == 0 && id % 10 == 5 {
                continue;
            }
            let to = if from == near_addr {
                far_addr
            } else {
                near_addr
            };
            let (link, raw) = (Arc::clone(&link), buf[..n].to_vec());
            tokio::spawn(async move {
                sleep(DELAY).await;
                let _ = link.send_to(&raw, to).await;
            });
        }
    });

    let (sending, receiving) = (session(near, link_addr), session(far, link_addr));
    let monitors: [Monitor; 2] = [sending.monitor(), receiving.monitor()];
    assert_eq!(monitors[0].stats(), SessionStats::default());

    let (mut tx, mut near_rx) = sending.split();
    let (_far_tx, mut rx) = receiving.split();
    // Reads feedback, too, and passes it on.
    tokio::spawn(async move { while near_rx.recv_source().await.is_ok() {} });
    let received = tokio::spawn(async move {
        for i in 0..N {
            assert_eq!(rx.recv_source().await.unwrap().0, i);
        }
        // Goes on to acknowledge.
        tokio::spawn(async move { while rx.recv_source().await.is_ok() {} });
    });
    for _ in 0..N {
        tx.send_source(Bytes::from(vec![7; SYM])).await.unwrap();
        tx.answer_feedback(Duration::from_millis(2)).await.unwrap();
    }
    assert!(tx.flush(LIMIT).await.unwrap());
    timeout(LIMIT, received).await.unwrap().unwrap();

    let [sent, got] = monitors.map(|monitor| monitor.stats());
    assert_eq!(sent.sent.symbols, u64::from(N));
    assert_eq!(sent.sent.bytes, tx.bytes_sent());
    assert_eq!(sent.received, Default::default());
    let loss = sent.sent.loss_rate;
    assert!((0.05..0.15).contains(&loss), "{loss}");
    let rtt = sent.sent.min_rtt.unwrap();
    assert!((2 * DELAY..LIMIT).contains(&rtt), "{rtt:?}");

    let lost_by_link = u64::from(N / 10);
    let received = got.received;
    assert_eq!(received.received, u64::from(N) - lost_by_link);
    assert_eq!((received.recovered, received.lost), (lost_by_link, 0));
    assert!(received.recovery_time > Duration::ZERO);
    assert!((1..=sent.sent.coded_packets).contains(&received.coded_packets));
    assert_eq!(got.sent.symbols, 0);

    // The only link takes everything, and nobody compares counts.
    let link = sent.links[0];
    assert_eq!(
        link.sent.datagrams,
        sent.sent.symbols + sent.sent.coded_packets
    );
    assert_eq!(link.sent.bytes, sent.sent.bytes);
    assert!(link.received.datagrams > 0);
    assert_eq!(link.sent.loss_since(&Default::default()), None);
    assert_eq!(sent.links[1], Default::default());
}
