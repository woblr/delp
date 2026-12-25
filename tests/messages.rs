//! Messages of any length over a session that loses packets.
#![cfg(feature = "async")]

use std::net::SocketAddr;
use std::time::Duration;

use delp::transport::session::SessionBuilder;
use delp::BackpressureMode;
use tokio::net::UdpSocket;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

async fn free_addr() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.local_addr().unwrap()
}

/// The address at which `a` and `b` both reach the other end.  Loses the given
/// percentage of the packets both ways.
async fn lossy_link(a: SocketAddr, b: SocketAddr, percent: u64, seed: u64) -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut rng = seed;
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            if (rng >> 33) % 100 >= percent {
                let to = if from == a { b } else { a };
                let _ = socket.send_to(&buf[..n], to).await;
            }
        }
    });
    addr
}

/// Tells its number, and is of a length that depends on it.
fn message(i: u32) -> Vec<u8> {
    let len = [4, 5, 197, 198, 199, 1000, 60_000][i as usize % 7];
    let mut m = i.to_be_bytes().to_vec();
    m.extend((4..len).map(|k| (k as u32 * 7 + i) as u8));
    m
}

/// Includes messages of more than two windows.
#[tokio::test]
async fn all_messages_arrive_despite_loss() {
    const N: u32 = 35;
    for seed in 1..=4 {
        let (a, b) = (free_addr().await, free_addr().await);
        let link = lossy_link(a, b, 30, seed).await;
        let builder = || SessionBuilder::new().symbol_size(200);
        let (one, other) = tokio::join!(
            builder().connect(a, link, LIMIT),
            builder().connect(b, link, LIMIT)
        );
        let (mut tx, _rx) = one.unwrap().split();
        let (_tx, mut rx) = other.unwrap().split();
        let sending = tokio::spawn(async move {
            tx.send_message(b"").await.unwrap();
            for i in 0..N {
                tx.send_message(&message(i)).await.unwrap();
            }
            assert!(tx.flush(LIMIT).await.unwrap());
        });
        let first = timeout(LIMIT, rx.recv_message()).await;
        assert!(first.unwrap().unwrap().is_empty());
        for i in 0..N {
            let got = timeout(LIMIT, rx.recv_message()).await;
            let got = got.unwrap_or_else(|_| panic!("seed {seed}: message {i} never came"));
            assert!(got.unwrap() == message(i), "seed {seed}: message {i}");
        }
        tokio::select! {
            res = sending => res.unwrap(),
            _ = rx.recv_message() => panic!("one too many"),
        }
    }
}

/// With `EvictOldest` and no time for repair some symbols are lost for good.
/// The messages that do arrive are intact and in order.
#[tokio::test]
async fn messages_with_lost_symbols_are_left_out() {
    const N: u32 = 400;
    let (a, b) = (free_addr().await, free_addr().await);
    let link = lossy_link(a, b, 20, 1).await;
    let builder = || {
        SessionBuilder::new()
            .symbol_size(200)
            .window_capacity(4)
            .fec_rate(1, 8)
            .backpressure(BackpressureMode::EvictOldest)
    };
    let mut tx = builder().build(a, link).await.unwrap();
    let mut rx = builder().build(b, link).await.unwrap();
    let small = |i| message(i / 6 * 7 + i % 6);
    let number = |m: &[u8]| {
        let n = u32::from_be_bytes(m[..4].try_into().unwrap());
        n / 7 * 6 + n % 7
    };
    let sending = tokio::spawn(async move {
        for i in 0..N {
            tx.sender_mut().send_message(&small(i)).await.unwrap();
            if i % 8 == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        let _ = tx.sender_mut().flush(Duration::from_millis(500)).await;
    });
    let mut got = Vec::new();
    while let Ok(m) = timeout(Duration::from_secs(1), rx.receiver_mut().recv_message()).await {
        let m = m.unwrap();
        let i = number(&m);
        assert!(m == small(i), "message {i}");
        assert!(got.last().is_none_or(|&last| last < i), "{i} after {got:?}");
        got.push(i);
    }
    sending.await.unwrap();
    let lost = rx.receiver().symbols_lost();
    println!("{} of {N} messages, {lost} symbols lost", got.len());
    assert!(lost > 0);
    assert!((N as usize / 4..N as usize).contains(&got.len()));
}
