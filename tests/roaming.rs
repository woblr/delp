//! Sessions with a key go on when the address of an end changes.
#![cfg(feature = "secure")]

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{DelpSession, SecureSocket};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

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

/// A NAT between clients, each of which has an address of its own to send to, and
/// `dest`, which sees them at any of the outside ports.
struct Nat {
    inside: Vec<SocketAddr>,
    outside: Vec<Arc<UdpSocket>>,
    /// The outside port of each client.
    ports: Arc<Vec<AtomicUsize>>,
    /// All that clients have sent.
    log: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Nat {
    async fn new(clients: usize, ports: usize, dest: SocketAddr) -> Self {
        let bind = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let mut nat = Self {
            inside: Vec::new(),
            outside: Vec::new(),
            ports: Arc::new((0..clients).map(AtomicUsize::new).collect()),
            log: Arc::default(),
        };
        for _ in 0..ports {
            nat.outside.push(bind().await);
        }
        let mut sockets = Vec::new();
        for _ in 0..clients {
            sockets.push((bind().await, Arc::new(Mutex::new(None))));
        }
        for (i, (socket, client)) in sockets.iter().cloned().enumerate() {
            nat.inside.push(socket.local_addr().unwrap());
            let (outside, ports, log) = (nat.outside.clone(), nat.ports.clone(), nat.log.clone());
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                    *client.lock().unwrap() = Some(from);
                    log.lock().unwrap().push(buf[..n].to_vec());
                    let port = ports[i].load(Ordering::Relaxed);
                    let _ = outside[port].send_to(&buf[..n], dest).await;
                }
            });
        }
        for (port, socket) in nat.outside.iter().cloned().enumerate() {
            let (sockets, ports) = (sockets.clone(), nat.ports.clone());
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                while let Ok((n, _)) = socket.recv_from(&mut buf).await {
                    // Dropped if it is nobody's any more.
                    let mut clients = ports.iter().zip(&sockets);
                    let client = clients.find(|(p, _)| p.load(Ordering::Relaxed) == port);
                    if let Some((_, (inside, client))) = client {
                        let to = client.lock().unwrap().unwrap();
                        let _ = inside.send_to(&buf[..n], to).await;
                    }
                }
            });
        }
        nat
    }

    fn move_to(&self, client: usize, port: usize) {
        self.ports[client].store(port, Ordering::Relaxed);
    }

    fn port(&self, i: usize) -> SocketAddr {
        self.outside[i].local_addr().unwrap()
    }
}

async fn send(from: &mut Session, to: &mut Session, message: &[u8]) {
    from.sender_mut().send_message(message).await.unwrap();
    let got = timeout(LIMIT, to.receiver_mut().recv_message()).await;
    assert_eq!(&got.expect("nothing came").unwrap()[..], message);
}

/// Something each way, first from the end that has moved.
async fn exchange(moved: &mut Session, other: &mut Session, message: &str) {
    send(moved, other, format!("{message} there").as_bytes()).await;
    send(other, moved, format!("{message} back").as_bytes()).await;
}

#[tokio::test]
async fn a_listener_finds_the_session_of_a_new_address() {
    let addr = free_addr();
    let mut listener = builder().listen(addr).await.unwrap();
    let nat = Nat::new(2, 4, addr).await;
    let mut peers = Vec::new();
    for link in &nat.inside {
        let peer = builder().connect(free_addr(), *link, LIMIT).await.unwrap();
        peers.push((peer, listener.accept().await.unwrap()));
    }
    for (i, (peer, served)) in peers.iter_mut().enumerate() {
        exchange(peer, served, "before").await;
        assert_eq!(served.sender().remote(), nat.port(i));
    }
    // To new ports, to each other's, and so on.
    for (round, ports) in [[2, 1], [2, 3], [3, 2], [0, 1], [1, 0]].iter().enumerate() {
        nat.move_to(0, ports[0]);
        nat.move_to(1, ports[1]);
        for (i, (peer, served)) in peers.iter_mut().enumerate() {
            exchange(peer, served, &format!("round {round}, peer {i}")).await;
            assert_eq!(served.sender().remote(), nat.port(ports[i]));
            assert_eq!(served.receiver().encoder_addr(), nat.port(ports[i]));
        }
    }
    assert!(timeout(SHORT, listener.accept()).await.is_err());
}

/// Many sessions whose counters are all about the same.
#[tokio::test]
async fn is_found_among_many() {
    const N: usize = 40;
    let addr = free_addr();
    let mut listener = builder().listen(addr).await.unwrap();
    let nat = Nat::new(N, 2 * N, addr).await;
    let mut peers = Vec::new();
    for link in &nat.inside {
        let peer = builder().connect(free_addr(), *link, LIMIT).await.unwrap();
        peers.push((peer, listener.accept().await.unwrap()));
    }
    for i in 0..N {
        nat.move_to(i, N + i);
    }
    for (i, (peer, served)) in peers.iter_mut().enumerate() {
        exchange(peer, served, &i.to_string()).await;
        assert_eq!(served.sender().remote(), nat.port(N + i));
    }
}

/// Only something new shows where the peer is.
#[tokio::test]
async fn recordings_do_not_move_a_session() {
    let addr = free_addr();
    let mut listener = builder().listen(addr).await.unwrap();
    let nat = Nat::new(1, 1, addr).await;
    let mut peer = builder()
        .connect(free_addr(), nat.inside[0], LIMIT)
        .await
        .unwrap();
    let mut served = listener.accept().await.unwrap();
    let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for i in 0..5 {
        exchange(&mut peer, &mut served, &i.to_string()).await;
        let log = nat.log.lock().unwrap().clone();
        for raw in log {
            stranger.send_to(&raw, addr).await.unwrap();
            // Not genuine, but with a counter that comes next.
            let mut forged = raw;
            if let Some(last) = forged.get_mut(11) {
                *last = last.wrapping_add(1);
            }
            stranger.send_to(&forged, addr).await.unwrap();
        }
        sleep(Duration::from_millis(20)).await;
        send(&mut served, &mut peer, b"still here").await;
        assert_eq!(served.sender().remote(), nat.port(0));
    }
}

/// Without a listener, each end reads its own socket.
#[tokio::test]
async fn both_ends_of_a_single_session_follow() {
    let addr = free_addr();
    let nat = Nat::new(1, 2, addr).await;
    let (peer, served) = tokio::join!(
        builder().connect(free_addr(), nat.inside[0], LIMIT),
        builder().accept(addr, LIMIT),
    );
    let (mut peer, mut served) = (peer.unwrap(), served.unwrap());
    exchange(&mut peer, &mut served, "before").await;
    nat.move_to(0, 1);
    exchange(&mut peer, &mut served, "after").await;
    assert_eq!(served.sender().remote(), nat.port(1));
}

#[tokio::test]
async fn a_secure_socket_follows() {
    let addr = free_addr();
    let nat = Nat::new(1, 2, addr).await;
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (peer, served) = tokio::join!(
        SecureSocket::connect(socket, nat.inside[0], &KEY, LIMIT),
        SecureSocket::accept(UdpSocket::bind(addr).await.unwrap(), &KEY, LIMIT),
    );
    let (mut peer, mut served) = (peer.unwrap(), served.unwrap());
    let mut buf = [0; 100];
    for port in [0, 1, 0] {
        nat.move_to(0, port);
        peer.send(b"there").await.unwrap();
        let n = timeout(LIMIT, served.recv(&mut buf)).await.unwrap();
        assert_eq!(&buf[..n.unwrap()], b"there");
        assert_eq!(served.remote(), nat.port(port));
        served.send(b"back").await.unwrap();
        let n = timeout(LIMIT, peer.recv(&mut buf)).await.unwrap();
        assert_eq!(&buf[..n.unwrap()], b"back");
    }
}
