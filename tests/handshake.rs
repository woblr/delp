//! Sessions whose ends learn each other's parameters when they connect.
#![cfg(feature = "async")]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use delp::config::{Field, MatrixStrategy};
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{DelpSession, TransportError};
use delp::wire::HelloPacket;
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

use common::free_addr;

const LIMIT: Duration = Duration::from_secs(10);

type Session =
    DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>;

fn payload(size: usize, id: u32) -> Bytes {
    (0..size).map(|i| (id as usize * 7 + i) as u8).collect()
}

/// Returns the addresses at which `a` and `b` reach each other.  Datagrams for
/// which `lose(from_a, index, data)` holds are lost, counted for each direction.
async fn link(
    a: SocketAddr,
    b: SocketAddr,
    mut lose: impl FnMut(bool, usize, &[u8]) -> bool + Send + 'static,
) -> (SocketAddr, SocketAddr) {
    let to_b = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let to_a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addrs = (to_b.local_addr().unwrap(), to_a.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut buf_a, mut buf_b) = ([0u8; 4096], [0u8; 4096]);
        let mut count = [0usize; 2];
        loop {
            let (from_a, raw) = tokio::select! {
                Ok((n, _)) = to_b.recv_from(&mut buf_a) => (true, &buf_a[..n]),
                Ok((n, _)) = to_a.recv_from(&mut buf_b) => (false, &buf_b[..n]),
            };
            let index = count[usize::from(from_a)];
            count[usize::from(from_a)] += 1;
            if !lose(from_a, index, raw) {
                // `a` sees everything come from the address it sends to.
                let _ = if from_a {
                    to_a.send_to(raw, b).await
                } else {
                    to_b.send_to(raw, a).await
                };
            }
        }
    });
    addrs
}

/// Send and receive `n` symbols of the given sizes at the same time.
async fn exchange(session: Session, n: u32, size: usize, peer_size: usize) {
    let (mut tx, mut rx) = session.split();
    let (done, received) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        for i in 0..n {
            let got = timeout(LIMIT, rx.recv_source()).await;
            let got = got.unwrap_or_else(|_| panic!("symbol {i} never came"));
            assert_eq!(got.unwrap(), (i, payload(peer_size, i)));
        }
        // Keep acknowledging for the peer's tail, until the test ends.
        let _ = done.send(());
        while rx.recv_source().await.is_ok() {}
    });
    for i in 0..n {
        tx.recv_feedback().await.unwrap();
        tx.send_source(payload(size, i)).await.unwrap();
    }
    assert!(tx.flush(LIMIT).await.unwrap());
    received.await.unwrap();
}

/// Nothing but the addresses is agreed on beforehand.
#[tokio::test]
async fn ends_with_different_parameters_understand_each_other() {
    let (a, b) = (free_addr(), free_addr());
    let one = SessionBuilder::new().symbol_size(1000);
    let other = SessionBuilder::new()
        .symbol_size(33)
        .field(Field::Gf2_4)
        .window_capacity(100);
    let (one, other) = tokio::join!(one.connect(a, b, LIMIT), other.connect(b, a, LIMIT));
    tokio::join!(
        exchange(one.unwrap(), 80, 1000, 33),
        exchange(other.unwrap(), 80, 33, 1000)
    );
}

/// Loses 40 % both ways, handshake included, and one end starts later.
#[tokio::test]
async fn handshake_survives_loss() {
    let mut runs = Vec::new();
    for seed in 1..=20u64 {
        runs.push(tokio::spawn(async move {
            let (a, b) = (free_addr(), free_addr());
            let mut rng = seed;
            let (to_b, to_a) = link(a, b, move |_, _, _| {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                (rng >> 33) % 5 < 2
            })
            .await;
            let one = SessionBuilder::new()
                .symbol_size(200)
                .strategy(MatrixStrategy::Cauchy);
            let other = SessionBuilder::new().symbol_size(64);
            // Each uses its session as soon as it has it.
            tokio::join!(
                async {
                    let session = one.connect(a, to_b, LIMIT).await.unwrap();
                    exchange(session, 100, 200, 64).await;
                },
                async {
                    sleep(Duration::from_millis(seed * 5)).await;
                    let session = other.connect(b, to_a, LIMIT).await.unwrap();
                    exchange(session, 100, 64, 200).await;
                }
            );
        }));
    }
    for run in runs {
        run.await.unwrap();
    }
}

/// `b` connects although the only announcement of `a` that it would have needed
/// is lost, whether `a` then sends, receives or both.
#[tokio::test]
async fn session_answers_a_peer_that_is_still_connecting() {
    for (sends, receives) in [(true, false), (false, true), (true, true)] {
        let (a, b) = (free_addr(), free_addr());
        // Until `a` has shown that it knows `b`, once.
        let mut lost = 0;
        let (to_b, to_a) = link(a, b, move |from_a, _, raw| {
            let answer = HelloPacket::parse(raw).is_ok_and(|h| h.peer_nonce != 0);
            let lose = from_a && answer && lost < 2;
            lost += usize::from(lose);
            lose
        })
        .await;
        let new = || SessionBuilder::new().symbol_size(50);
        let connecting = tokio::spawn(new().connect(b, to_a, LIMIT));
        let session = new().connect(a, to_b, LIMIT).await.unwrap();
        let (mut tx, mut rx) = session.split();
        let sending = tokio::spawn(async move {
            if sends {
                tx.send_source(payload(50, 0)).await.unwrap();
                tx.flush(LIMIT).await.unwrap();
            }
        });
        let receiving = tokio::spawn(async move {
            if receives {
                while rx.recv_source().await.is_ok() {}
            }
        });
        let peer = timeout(LIMIT, connecting).await.unwrap().unwrap();
        let mut peer = peer.unwrap_or_else(|e| panic!("sends {sends} receives {receives}: {e}"));
        if sends {
            // Including what came during the handshake.
            let got = timeout(LIMIT, peer.receiver_mut().recv_source()).await;
            assert_eq!(got.unwrap().unwrap(), (0, payload(50, 0)));
            let _ = timeout(Duration::from_millis(50), peer.receiver_mut().recv_source()).await;
        }
        sending.await.unwrap();
        receiving.abort();
    }
}

async fn assert_times_out(local: SocketAddr, remote: SocketAddr) -> String {
    const SHORT: Duration = Duration::from_millis(300);
    let start = Instant::now();
    let result = timeout(LIMIT, SessionBuilder::new().connect(local, remote, SHORT)).await;
    assert!(start.elapsed() >= SHORT);
    match result.expect("hangs") {
        Err(TransportError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut => e.to_string(),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected"),
    }
}

#[tokio::test]
async fn gives_up_without_a_peer() {
    let (a, nobody) = (free_addr(), free_addr());
    let error = assert_times_out(a, nobody).await;
    assert!(error.contains("no handshake"), "{error}");
}

/// Packets that make no sense, or do not come from the peer, do not count.
#[tokio::test]
async fn ignores_strangers_and_nonsense() {
    let a = free_addr();
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hello = HelloPacket {
        nonce: 1,
        peer_nonce: 0,
        symbol_size: 100,
        window: 10,
        field: Field::Gf2_8,
        confirmed: false,
        takes_trimmed: true,
        takes_shared: true,
        takes_links: true,
    };
    let mut unknown_field = hello.serialise();
    unknown_field[16] = 16;
    let remote = peer.local_addr().unwrap();
    let noise = tokio::spawn(async move {
        loop {
            sleep(Duration::from_millis(5)).await;
            stranger.send_to(&hello.serialise(), a).await.unwrap();
            peer.send_to(&unknown_field, a).await.unwrap();
            peer.send_to(b"nonsense", a).await.unwrap();
        }
    });
    let error = assert_times_out(a, remote).await;
    assert!(error.contains("cannot use the parameters"), "{error}");
    noise.abort();
}

/// The IDs of a new session start over, which an old one at the other end would
/// take for repetitions.  Better not to connect at all.
#[tokio::test]
async fn does_not_connect_to_an_old_session() {
    let (a, b) = (free_addr(), free_addr());
    let new = || SessionBuilder::new().symbol_size(50);
    let (old, first) = tokio::join!(new().connect(a, b, LIMIT), new().connect(b, a, LIMIT));
    drop(first.unwrap());
    let mut old = old.unwrap();
    let receiving =
        tokio::spawn(async move { while old.receiver_mut().recv_source().await.is_ok() {} });
    assert_times_out(b, a).await;
    receiving.abort();
    let _ = receiving.await;
    // Once that one starts over as well, all is fine.
    let (one, other) = tokio::join!(new().connect(a, b, LIMIT), new().connect(b, a, LIMIT));
    tokio::join!(
        exchange(one.unwrap(), 5, 50, 50),
        exchange(other.unwrap(), 5, 50, 50)
    );
}

/// Short messages make short packets, if both ends can deal with that.
#[tokio::test]
async fn trims_packets_for_a_peer_that_takes_them() {
    let (a, b) = (free_addr(), free_addr());
    let (sizes, mut sent) = tokio::sync::mpsc::unbounded_channel();
    let (to_b, to_a) = link(a, b, move |from_a, _, raw| {
        // Source packets.
        if from_a && raw[3] == 0 {
            sizes.send(raw.len()).unwrap();
        }
        false
    })
    .await;
    let (one, other) = tokio::join!(
        SessionBuilder::new().trim(true).connect(a, to_b, LIMIT),
        SessionBuilder::new().connect(b, to_a, LIMIT)
    );
    let (mut one, mut other) = (one.unwrap(), other.unwrap());
    for len in [0, 1, 500, 1022] {
        let message: Vec<u8> = (0..len).map(|i| i as u8 | 1).collect();
        one.sender_mut().send_message(&message).await.unwrap();
        let got = timeout(LIMIT, other.receiver_mut().recv_message()).await;
        assert!(got.unwrap().unwrap() == message);
        // The header, 8 bytes, and that of the message, which itself ends in a
        // zero if the message is empty.
        let expected = if len == 0 { 8 + 1 } else { 8 + 2 + len };
        assert_eq!(sent.recv().await.unwrap(), expected);
    }
}

/// The first two packets that a version which announces these abilities gets after
/// the handshake.
async fn sent_to_a_peer_that(takes_trimmed: bool, takes_shared: bool) -> [Vec<u8>; 2] {
    let a = free_addr();
    let old = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let remote = old.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut packets = Vec::new();
        while packets.len() < 2 {
            let (n, from) = old.recv_from(&mut buf).await.unwrap();
            let Ok(hello) = HelloPacket::parse(&buf[..n]) else {
                packets.push(buf[..n].to_vec());
                continue;
            };
            let answer = HelloPacket {
                nonce: 1,
                peer_nonce: hello.nonce,
                confirmed: true,
                takes_trimmed,
                takes_shared,
                ..hello
            };
            old.send_to(&answer.serialise(), from).await.unwrap();
        }
        packets
    });
    let session = SessionBuilder::new().trim(true).connect(a, remote, LIMIT);
    let mut session = session.await.unwrap();
    let sender = session.sender_mut();
    let symbols = sender.send_messages(&["short", "too"]).await.unwrap();
    assert_eq!(symbols, if takes_shared { 1 } else { 2 });
    sender.send_message(b"last").await.unwrap();
    let packets = timeout(LIMIT, peer).await.unwrap().unwrap();
    packets.try_into().unwrap()
}

/// Earlier versions would drop trimmed packets, and only find the first message in
/// a symbol that several share.
#[tokio::test]
async fn sends_what_the_peer_can_read() {
    let [first, second] = sent_to_a_peer_that(false, false).await;
    assert_eq!((first.len(), second.len()), (8 + 1024, 8 + 1024));
    let [first, second] = sent_to_a_peer_that(true, false).await;
    assert_eq!((&first[10..], &second[10..]), (&b"short"[..], &b"too"[..]));
    let [first, second] = sent_to_a_peer_that(true, true).await;
    assert_eq!(first[10..], *b"short\xc0\x03too");
    assert_eq!(second[10..], *b"last");
}
