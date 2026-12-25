//! Many sessions over one socket.
#![cfg(feature = "secure")]

mod common;

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{DelpSession, Listener, TransportError};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout, Instant};

use common::free_addr;

/// Only reached if something hangs, also on a busy machine.
const LIMIT: Duration = Duration::from_secs(30);
const SHORT: Duration = Duration::from_millis(300);
const KEY: [u8; 32] = [42; 32];

type Session =
    DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>;

fn builder() -> SessionBuilder {
    SessionBuilder::new().symbol_size(200).key(KEY)
}

async fn listen() -> (Listener, SocketAddr) {
    let addr = free_addr();
    let listener = builder().listen(addr).await.unwrap();
    assert_eq!(listener.local_addr().unwrap(), addr);
    (listener, addr)
}

async fn accept(listener: &mut Listener) -> Session {
    timeout(LIMIT, listener.accept()).await.unwrap().unwrap()
}

async fn call(from: SocketAddr, to: SocketAddr) -> Session {
    builder().connect(from, to, LIMIT).await.unwrap()
}

fn is_reset<T>(result: Result<T, TransportError>) -> bool {
    matches!(result, Err(TransportError::Io(e)) if e.kind() == ErrorKind::ConnectionReset)
}

/// Send everything back until the session ends.
async fn echo(session: Session) {
    let (mut tx, mut rx) = session.split();
    let (queue, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let receive = async {
        while let Ok(message) = rx.recv_message().await {
            queue.send(message).unwrap();
        }
    };
    let send = async {
        loop {
            // Repair the end while there is nothing to send.
            let message = tokio::select! {
                biased;
                message = messages.recv() => message.unwrap(),
                _ = async { let _ = tx.flush(LIMIT).await; std::future::pending::<()>().await } => unreachable!(),
            };
            tx.send_message(&message).await.unwrap();
        }
    };
    tokio::select! {
        () = receive => {}
        () = send => {}
    }
}

/// Have `n` messages sent back, which differ for each `who`.
async fn exchange(session: &mut Option<Session>, who: u32, n: u32) {
    let (mut tx, mut rx) = session.take().unwrap().split();
    let message = |i: u32| {
        let mut m = [who.to_be_bytes(), i.to_be_bytes()].concat();
        m.resize(8 + (i as usize * 37) % 700, who as u8);
        m
    };
    let send = async {
        for i in 0..n {
            tx.send_message(&message(i)).await.unwrap();
            sleep(Duration::from_millis(1)).await;
        }
        assert!(tx.flush(LIMIT).await.unwrap());
        std::future::pending::<()>().await
    };
    let receive = async {
        for i in 0..n {
            let got = timeout(LIMIT, rx.recv_message()).await;
            let got = got.unwrap_or_else(|_| panic!("message {i} of {who} never came"));
            assert!(got.unwrap() == message(i), "message {i} of {who}");
        }
    };
    tokio::select! {
        () = send => {}
        () = receive => {}
    }
}

/// A link to `dest` for one peer that loses a quarter of the packets.
async fn lossy_link(dest: SocketAddr, seed: u64) -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut rng, mut peer, mut buf) = (seed, None, [0; 4096]);
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            if from != dest {
                peer = Some(from);
            }
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            if (rng >> 33) % 4 > 0 {
                let to = if from == dest { peer.unwrap() } else { dest };
                let _ = socket.send_to(&buf[..n], to).await;
            }
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn tells_when_the_other_end_does_not_answer_any_more() {
    let (mut listener, addr) = listen().await;
    let session = call(free_addr(), addr).await;
    let server = tokio::spawn(echo(accept(&mut listener).await));
    let (mut tx, mut rx) = session.split();
    let contact = tx.contact();
    let reader = tokio::spawn(async move { while rx.recv_message().await.is_ok() {} });

    tx.send_message(b"are you there?").await.unwrap();
    assert!(tx.flush(LIMIT).await.unwrap());
    assert!(contact.quiet() < LIMIT);
    // Only what the other end answers counts as unanswered.
    let start = Instant::now();
    while contact.unanswered().is_some() {
        assert!(start.elapsed() < LIMIT);
        sleep(Duration::from_millis(1)).await;
    }

    server.abort();
    let _ = server.await;
    tx.send_message(b"and now?").await.unwrap();
    assert!(!tx.flush(SHORT).await.unwrap());
    let time = contact.unanswered().expect("nobody can have answered");
    assert!(time <= contact.quiet() && contact.quiet() >= SHORT);
    // Not even what anyone else sends to this end.
    let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = tx.socket().local_addr().unwrap();
    stranger.send_to(&[0x10, 0, 3, 4, 0, 0], to).await.unwrap();
    sleep(SHORT).await;
    assert!(contact.unanswered() > Some(time));
    reader.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_many_peers_over_lossy_links() {
    let (mut listener, addr) = listen().await;
    let server = tokio::spawn(async move {
        loop {
            tokio::spawn(echo(listener.accept().await.unwrap()));
        }
    });
    let mut peers = Vec::new();
    for who in 1..=12u32 {
        peers.push(tokio::spawn(async move {
            let link = lossy_link(addr, u64::from(who)).await;
            let mut session = Some(call(free_addr(), link).await);
            exchange(&mut session, who, 100).await;
        }));
    }
    for peer in peers {
        peer.await.unwrap();
    }
    server.abort();
}

/// More at the same moment than one end accepts candidates for in `accept`.
#[tokio::test(flavor = "multi_thread")]
async fn many_may_call_at_once() {
    let (mut listener, addr) = listen().await;
    let mut calls = Vec::new();
    for _ in 0..60 {
        calls.push(tokio::spawn(call(free_addr(), addr)));
    }
    let mut accepted = Vec::new();
    for _ in 0..60 {
        accepted.push(accept(&mut listener).await);
    }
    let mut remotes: Vec<_> = accepted.iter().map(|s| s.sender().remote()).collect();
    remotes.sort_unstable();
    remotes.dedup();
    assert_eq!(remotes.len(), 60);
    // Each belongs to the peer that it says.
    for call in calls {
        let mut peer = call.await.unwrap();
        let message = peer.receiver().socket().local_addr().unwrap().to_string();
        peer.sender_mut()
            .send_message(message.as_bytes())
            .await
            .unwrap();
        let session = accepted
            .iter_mut()
            .find(|s| s.sender().remote().to_string() == message)
            .unwrap();
        let got = timeout(LIMIT, session.receiver_mut().recv_message()).await;
        assert_eq!(got.unwrap().unwrap(), message.as_bytes());
    }
}

#[tokio::test]
async fn a_peer_that_starts_over_ends_its_old_session() {
    let (mut listener, addr) = listen().await;
    let (from, bystander) = (free_addr(), free_addr());
    let other = call(bystander, addr).await;
    let mut other_served = accept(&mut listener).await;
    let first = call(from, addr).await;
    let (mut old_tx, mut old_rx) = accept(&mut listener).await.split();
    assert!(timeout(SHORT, old_rx.recv_message()).await.is_err());

    drop(first);
    let start = Instant::now();
    let mut second = call(from, addr).await;
    let mut served = accept(&mut listener).await;
    assert!(is_reset(
        timeout(LIMIT, old_rx.recv_message()).await.unwrap()
    ));
    assert!(is_reset(old_tx.recv_feedback().await));
    assert!(is_reset(
        timeout(LIMIT, old_tx.wait_feedback()).await.unwrap()
    ));
    assert!(start.elapsed() < LIMIT / 2);

    second.sender_mut().send_message(b"new").await.unwrap();
    let got = timeout(LIMIT, served.receiver_mut().recv_message()).await;
    assert_eq!(&got.unwrap().unwrap()[..], b"new");
    // Dropping the old one does not take the new one with it.
    drop((old_tx, old_rx));
    second.sender_mut().send_message(b"more").await.unwrap();
    let got = timeout(LIMIT, served.receiver_mut().recv_message()).await;
    assert_eq!(&got.unwrap().unwrap()[..], b"more");

    let mut other = other;
    other.sender_mut().send_message(b"still").await.unwrap();
    let got = timeout(LIMIT, other_served.receiver_mut().recv_message()).await;
    assert_eq!(&got.unwrap().unwrap()[..], b"still");
}

/// Someone who can send from the peer's address, but does not have the key.
#[tokio::test]
async fn recordings_do_not_end_a_session() {
    let (mut listener, addr) = listen().await;
    // Passes on what the peer sends, and records it.
    let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let link = relay.local_addr().unwrap();
    let (replay, mut replays) = tokio::sync::mpsc::channel::<()>(1);
    tokio::spawn(async move {
        let (mut peer, mut log, mut buf) = (None, Vec::new(), [0; 4096]);
        loop {
            tokio::select! {
                Ok((n, from)) = relay.recv_from(&mut buf) => {
                    let to = if from == addr { peer } else {
                        peer = Some(from);
                        log.push(buf[..n].to_vec());
                        Some(addr)
                    };
                    let _ = relay.send_to(&buf[..n], to.unwrap()).await;
                }
                Some(()) = replays.recv() => {
                    for raw in &log {
                        let _ = relay.send_to(raw, addr).await;
                    }
                }
            }
        }
    });
    let mut old = call(free_addr(), link).await;
    let old_served = accept(&mut listener).await;
    old.sender_mut().send_message(b"old").await.unwrap();
    drop((old, old_served));

    let mut peer = call(free_addr(), link).await;
    let mut served = accept(&mut listener).await;
    for i in 0..5u8 {
        // Handshakes and data, of the old session and this one.
        replay.send(()).await.unwrap();
        sleep(Duration::from_millis(20)).await;
        peer.sender_mut().send_message(&[i]).await.unwrap();
        let got = timeout(LIMIT, served.receiver_mut().recv_message()).await;
        assert_eq!(&got.unwrap().unwrap()[..], [i]);
    }
    assert!(served.receiver().datagrams_rejected() > 0);
    assert!(timeout(SHORT, listener.accept()).await.is_err());
}

#[tokio::test]
async fn needs_a_key_and_says_who_has_another() {
    let result = SessionBuilder::new().listen(free_addr()).await;
    assert!(matches!(result, Err(TransportError::Io(e)) if e.kind() == ErrorKind::InvalidInput));

    let (mut listener, addr) = listen().await;
    assert_eq!(listener.take_refused(), None);
    let from = free_addr();
    let stranger = SessionBuilder::new().key([1; 32]);
    assert!(stranger.connect(from, addr, SHORT).await.is_err());
    let (who, why) = listener.take_refused().unwrap();
    assert_eq!(who, from);
    assert!(why.contains("another key"), "{why}");
    assert_eq!(listener.take_refused(), None);
    assert!(timeout(SHORT, listener.accept()).await.is_err());
}

/// Sessions go on without the listener, and the port is free after them.
#[tokio::test]
async fn sessions_outlive_the_listener() {
    let (mut listener, addr) = listen().await;
    let mut peer = call(free_addr(), addr).await;
    let mut served = accept(&mut listener).await;
    drop(listener);
    let late = builder().connect(free_addr(), addr, SHORT).await;
    assert!(late.is_err());

    peer.sender_mut().send_message(b"hello").await.unwrap();
    let got = timeout(LIMIT, served.receiver_mut().recv_message()).await;
    assert_eq!(&got.unwrap().unwrap()[..], b"hello");
    assert!(UdpSocket::bind(addr).await.is_err());
    drop(served);
    let start = Instant::now();
    while UdpSocket::bind(addr).await.is_err() {
        assert!(start.elapsed() < LIMIT, "the port is still taken");
        sleep(Duration::from_millis(5)).await;
    }
}
