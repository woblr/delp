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

#[cfg(feature = "async")]
mod transport {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use delp::codec::decoder::Decoder;
    use delp::config::DecoderConfig;
    use delp::policy::defaults::LossAwareFeedbackPolicy;
    use delp::transport::{FecReceiver, FecSender};
    use tokio::net::UdpSocket;
    use tokio::time::{sleep, timeout};

    use super::*;

    async fn bind() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
    }

    /// Stands in for a multicast group: what comes to the group's address goes to
    /// each receiver, except for a different packet in five for each, and their
    /// feedback comes from addresses of their own.
    ///
    /// Returns the number of feedback packets sent before the sender was done.
    async fn repair_different_losses(gather: Option<Duration>) -> usize {
        const RECEIVERS: usize = 3;
        const SYMBOLS: u32 = 300;
        let feedback = Arc::new(AtomicUsize::new(0));

        let (socket, group) = (bind().await, bind().await);
        let (to_sender, group_addr) = (socket.local_addr().unwrap(), group.local_addr().unwrap());
        let mut members = Vec::new();
        let mut receivers = Vec::new();
        for number in 0..RECEIVERS {
            let (member, inbox) = (bind().await, bind().await);
            let mut config = DecoderConfig::builder(SYM);
            let mut policy = LossAwareFeedbackPolicy::default();
            if let Some(wait) = gather {
                config = config.gather_feedback(wait, number as u64);
                policy = LossAwareFeedbackPolicy::new(32, 32);
            }
            let decoder = Decoder::new(config.build().unwrap(), policy);
            members.push((Arc::clone(&member), inbox.local_addr().unwrap()));
            let mut receiver = FecReceiver::new(decoder, inbox, member.local_addr().unwrap());
            let feedback = Arc::clone(&feedback);
            tokio::spawn(async move {
                let mut buf = [0; 2048];
                while let Ok((n, _)) = member.recv_from(&mut buf).await {
                    feedback.fetch_add(1, Ordering::Relaxed);
                    let _ = member.send_to(&buf[..n], to_sender).await;
                }
            });
            receivers.push(tokio::spawn(async move {
                for id in 0..SYMBOLS {
                    let (got, data) = receiver.recv_source().await.unwrap();
                    assert_eq!((got, data), (id, payload(id)));
                }
                // Answers until the sender knows.
                let _ = timeout(Duration::from_secs(1), receiver.recv_source()).await;
            }));
        }
        tokio::spawn(async move {
            let mut buf = [0; 2048];
            let mut count = 0;
            while let Ok((n, _)) = group.recv_from(&mut buf).await {
                for (i, (member, inbox)) in members.iter().enumerate() {
                    if (count + i) % 5 != 0 {
                        let _ = member.send_to(&buf[..n], inbox).await;
                    }
                }
                count += 1;
            }
        });

        let mut sender = FecSender::new(encoder(BackpressureMode::Reject), socket, group_addr);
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
        let feedback = feedback.load(Ordering::Relaxed);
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
