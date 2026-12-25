//! Sessions with a shared key, and someone in between who does not have it.
#![cfg(feature = "secure")]

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{DelpSession, TransportError};
use delp::wire::{DelpPacket, SourcePacket};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(300);
const KEY: [u8; 32] = [42; 32];

type Session =
    DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>;

async fn free_addr() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.local_addr().unwrap()
}

fn builder() -> SessionBuilder {
    SessionBuilder::new().symbol_size(200)
}

fn message(i: u32) -> Vec<u8> {
    let mut m = i.to_be_bytes().to_vec();
    m.extend_from_slice(&b"plain text ".repeat(i as usize % 60));
    m
}

type Log = Arc<Mutex<Vec<(bool, Vec<u8>)>>>;

/// The address at which `a` and `b` both reach the other end, and all that
/// passed.  For each datagram, `tamper(from_a, raw, log)` returns what to
/// deliver instead: whether to `a`, and the bytes.
async fn between(
    a: SocketAddr,
    b: SocketAddr,
    mut tamper: impl FnMut(bool, &[u8], &[(bool, Vec<u8>)]) -> Vec<(bool, Vec<u8>)> + Send + 'static,
) -> (SocketAddr, Log) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let log = Log::default();
    let seen = Arc::clone(&log);
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let raw = &buf[..n];
            let deliver = {
                let mut seen = seen.lock().unwrap();
                let deliver = tamper(from == a, raw, &seen);
                seen.push((from == a, raw.to_vec()));
                deliver
            };
            for (to_a, raw) in deliver {
                let _ = socket.send_to(&raw, if to_a { a } else { b }).await;
            }
        }
    });
    (addr, log)
}

fn forward(from_a: bool, raw: &[u8], _: &[(bool, Vec<u8>)]) -> Vec<(bool, Vec<u8>)> {
    vec![(!from_a, raw.to_vec())]
}

/// Send and receive `n` messages at the same time.  Returns the number of
/// datagrams this end rejected.
async fn exchange(session: Session, n: u32) -> u64 {
    let (mut tx, mut rx) = session.split();
    let (done, received) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        for i in 0..n {
            let got = timeout(LIMIT, rx.recv_message()).await;
            let got = got.unwrap_or_else(|_| panic!("message {i} never came"));
            assert!(got.unwrap() == message(i), "message {i}");
        }
        let _ = done.send(rx.datagrams_rejected());
        // Keep acknowledging for the peer's tail, until the test ends.
        while rx.recv_message().await.is_ok() {}
    });
    for i in 0..n {
        tx.send_message(&message(i)).await.unwrap();
    }
    assert!(tx.flush(LIMIT).await.unwrap());
    received.await.unwrap()
}

fn assert_refused(result: Result<Session, TransportError>, why: &str) {
    match result {
        Err(TransportError::Io(e)) if e.kind() == ErrorKind::TimedOut => {
            assert!(e.to_string().contains(why), "{e}")
        }
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected"),
    }
}

#[tokio::test]
async fn nothing_is_readable_on_the_way() {
    let (a, b) = (free_addr().await, free_addr().await);
    let (link, log) = between(a, b, forward).await;
    let (one, other) = tokio::join!(
        builder().key(KEY).connect(a, link, LIMIT),
        builder().key(KEY).connect(b, link, LIMIT)
    );
    let rejected = tokio::join!(exchange(one.unwrap(), 100), exchange(other.unwrap(), 100));
    assert_eq!(rejected, (0, 0));
    let log = log.lock().unwrap();
    assert!(log.len() > 400);
    for (_, raw) in log.iter() {
        assert!(DelpPacket::parse(raw).is_err());
        assert!(!raw.windows(5).any(|w| w == b"plain"));
    }
    let mut all: Vec<_> = log.iter().map(|(_, raw)| &raw[..]).collect();
    all.sort_unstable();
    all.dedup();
    // Only an announcement may be repeated, sealed anew.
    assert_eq!(all.len(), log.len());
}

/// Loses, damages, repeats, reflects and forges packets, from the first one on.
#[tokio::test]
async fn an_attacker_cannot_do_more_than_drop_packets() {
    let mut runs = Vec::new();
    for seed in 1..=8u64 {
        runs.push(tokio::spawn(async move {
            let (a, b) = (free_addr().await, free_addr().await);
            let mut rng = seed;
            let mut random = move |n: usize| {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                (rng >> 33) as usize % n
            };
            let (link, _) = between(a, b, move |from_a, raw, log| {
                let mut out = Vec::new();
                if random(5) > 0 {
                    out.push((!from_a, raw.to_vec()));
                }
                match random(6) {
                    0 => {
                        let mut bad = raw.to_vec();
                        let i = random(bad.len());
                        bad[i] ^= 1 << random(8);
                        out.push((!from_a, bad));
                    }
                    1 => out.push((from_a, raw.to_vec())),
                    2 if !log.is_empty() => {
                        let (old_from_a, old) = &log[random(log.len())];
                        out.push((!old_from_a, old.clone()));
                    }
                    3 => {
                        let id = random(1000) as u32;
                        out.push((
                            !from_a,
                            SourcePacket::serialise(id, &[0xbb; 200], &[], None),
                        ));
                    }
                    _ => {}
                }
                out
            })
            .await;
            let (one, other) = tokio::join!(
                builder().key(KEY).connect(a, link, LIMIT),
                builder().key(KEY).connect(b, link, LIMIT)
            );
            let rejected = tokio::join!(exchange(one.unwrap(), 150), exchange(other.unwrap(), 150));
            assert!(rejected.0 > 0 && rejected.1 > 0, "{rejected:?}");
        }));
    }
    for run in runs {
        run.await.unwrap();
    }
}

#[tokio::test]
async fn needs_the_same_key_at_both_ends() {
    let mut other_key = KEY;
    other_key[31] ^= 1;
    for (key, why) in [(Some(other_key), "another key"), (None, "requires a key")] {
        let (a, b) = (free_addr().await, free_addr().await);
        let other = match key {
            Some(key) => builder().key(key),
            None => builder(),
        };
        let (one, other) = tokio::join!(
            builder().key(KEY).connect(a, b, SHORT),
            other.connect(b, a, SHORT)
        );
        assert_refused(one, "another key or none");
        assert_refused(other, why);
    }
}

/// Someone who has recorded a whole session cannot pass for one of its ends.
#[tokio::test]
async fn a_recorded_session_is_of_no_use() {
    let (a, b) = (free_addr().await, free_addr().await);
    let (link, log) = between(a, b, forward).await;
    let (one, other) = tokio::join!(
        builder().key(KEY).connect(a, link, LIMIT),
        builder().key(KEY).connect(b, link, LIMIT)
    );
    tokio::join!(exchange(one.unwrap(), 20), exchange(other.unwrap(), 20));

    let recorded = log.lock().unwrap().clone();
    let victim = free_addr().await;
    let mallory = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = mallory.local_addr().unwrap();
    let replay = tokio::spawn(async move {
        loop {
            for (_, raw) in &recorded {
                let _ = mallory.send_to(raw, victim).await;
                tokio::time::sleep(Duration::from_micros(50)).await;
            }
        }
    });
    let result = builder().key(KEY).connect(victim, address, SHORT).await;
    assert_refused(result, "no handshake");
    replay.abort();
}

/// An end is not its own peer.
#[tokio::test]
async fn an_echo_is_not_a_peer() {
    let victim = free_addr().await;
    let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = echo.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok((n, from)) = echo.recv_from(&mut buf).await {
            let _ = echo.send_to(&buf[..n], from).await;
        }
    });
    let result = builder().key(KEY).connect(victim, address, SHORT).await;
    assert_refused(result, "no handshake");
    let result = builder().connect(victim, address, SHORT).await;
    assert_refused(result, "no handshake");
}

/// Rather than running without protection.
#[tokio::test]
async fn a_key_without_a_handshake_is_an_error() {
    let (a, b) = (free_addr().await, free_addr().await);
    for error in [
        builder().key(KEY).build(a, b).await.err(),
        builder().key(KEY).build_adaptive(a, b).await.err(),
    ] {
        assert!(
            matches!(error, Some(TransportError::Io(e)) if e.kind() == ErrorKind::InvalidInput)
        );
    }
}
