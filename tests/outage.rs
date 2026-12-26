//! Streams go on after a moment in which the system could not send anything.
#![cfg(all(feature = "async", target_os = "linux"))]

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use delp::codec::decoder::Decoder;
use delp::codec::encoder::Encoder;
use delp::config::{DecoderConfig, EncoderConfig};
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::{FecReceiver, FecSender};

const SIZE: usize = 100;
const N: u32 = 200;

/// The broadcast address of the loopback interface.  Linux only sends there while
/// the socket has `SO_BROADCAST`, which stands for the network here.
async fn pair() -> (
    FecSender<AnyAckPolicy, NoCongestionControl, HybridFecRate>,
    FecReceiver<LossAwareFeedbackPolicy>,
) {
    let theirs = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let port = theirs.local_addr().unwrap().port();
    let ours = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = ours.local_addr().unwrap();
    let enc_cfg = EncoderConfig::builder(SIZE)
        .window_capacity(128)
        .build()
        .unwrap();
    let dec_cfg = DecoderConfig::builder(SIZE).build().unwrap();
    let encoder = Encoder::new(
        enc_cfg,
        AnyAckPolicy,
        NoCongestionControl,
        HybridFecRate::default(),
    );
    let decoder = Decoder::new(dec_cfg, LossAwareFeedbackPolicy::default());
    (
        FecSender::new(encoder, Arc::new(ours), ([127, 255, 255, 255], port).into()),
        FecReceiver::new(decoder, Arc::new(theirs), addr),
    )
}

#[tokio::test]
async fn nothing_is_lost_for_good_when_sending_fails_for_a_moment() {
    let (mut tx, mut rx) = pair().await;
    let sending = async {
        for i in 0..N {
            // 20 symbols and their repair packets.
            tx.socket().set_broadcast(!(80..100).contains(&i)).unwrap();
            let mut data = i.to_be_bytes().to_vec();
            data.resize(SIZE, 0);
            tx.send_source(Bytes::from(data)).await.unwrap();
            tx.recv_feedback().await.unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(tx.unsent() >= 20, "{} not sent", tx.unsent());
        // Also while a flush is under way.
        tx.socket().set_broadcast(false).unwrap();
        tx.send_source(Bytes::from(vec![255; SIZE])).await.unwrap();
        assert!(!tx.flush(Duration::from_millis(100)).await.unwrap());
        tx.socket().set_broadcast(true).unwrap();
        assert!(tx.flush(Duration::from_secs(10)).await.unwrap());
    };
    let receiving = async {
        for i in 0..=N {
            let (id, data) = rx.recv_source().await.unwrap();
            assert_eq!(id, i);
            let first = u32::from_be_bytes(data[..4].try_into().unwrap());
            assert_eq!(first, if i < N { i } else { u32::MAX });
        }
        // The sender waits for the last acknowledgement.
        rx.recv_source().await.unwrap();
    };
    timeout(Duration::from_secs(20), async {
        tokio::select! {
            () = sending => {}
            () = receiving => unreachable!(),
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_address_that_never_worked_is_an_error() {
    let (mut tx, _rx) = pair().await;
    let data = Bytes::from(vec![0; SIZE]);
    assert!(tx.send_source(data).await.is_err());
    assert_eq!(tx.unsent(), 0);
}
