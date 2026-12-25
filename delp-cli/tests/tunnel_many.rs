//! One `delp tunnel serve` for several other ends.  Not with the tests of a single
//! tunnel, which are sensitive to the load of so many processes at the same time.

mod common;

use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;

/// A link to `dest` that carries nothing while the flag is off.
fn breakable_link(dest: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
    let up = Arc::new(AtomicBool::new(true));
    let is_up = up.clone();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        let mut client = None;
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf) else {
                continue;
            };
            if from != dest {
                client = Some(from);
            }
            let to = if from == dest { client } else { Some(dest) };
            if let Some(to) = to.filter(|_| is_up.load(Ordering::Relaxed)) {
                let _ = socket.send_to(&buf[..n], to);
            }
        }
    });
    (addr, up)
}

/// Each through a link of its own, with 20 % loss each way.
#[test]
fn serves_many_ends_at_once() {
    let key = keygen("tunnel_many.key");
    let far = free_addr();
    let _serve = serve(far, service(), &key);
    let mut tunnels = Vec::new();
    let programs: Vec<_> = (0..6)
        .map(|_| {
            let near = free_addr();
            tunnels.push(connect(near, lossy_link(far, 20), &key));
            program(near)
        })
        .collect();
    let mut ports = HashSet::new();
    for (i, socket) in programs.iter().enumerate() {
        let port = ask(socket, &[b"hello ", &[i as u8][..]].concat(), LIMIT);
        assert!(ports.insert(port.expect("no answer")));
    }
    std::thread::sleep(Duration::from_millis(500));

    const N: usize = 200;
    for i in 0..N {
        for (p, socket) in programs.iter().enumerate() {
            socket.send(&[p as u8, i as u8, 7]).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    for (p, socket) in programs.iter().enumerate() {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut seen = HashSet::new();
        let mut buf = [0; 100];
        while seen.len() < N {
            let Ok(n) = socket.recv(&mut buf) else { break };
            if buf[2..n].starts_with(b"hello") {
                continue;
            }
            assert_eq!((n, buf[2], buf[4]), (5, p as u8, 7), "not for {p}");
            assert!(seen.insert(buf[3]));
        }
        assert!(seen.len() >= N * 98 / 100, "{} of {N} answered", seen.len());
    }
}

/// An end that connects anew goes on with the same flows, and the service must
/// not see them come from elsewhere.  Another end is not disturbed.
#[test]
fn flows_survive_a_new_session() {
    let key = keygen("tunnel_flows.key");
    let (near, other_near, far) = (free_addr(), free_addr(), free_addr());
    let _serve = serve(far, service(), &key);
    let (link, up) = breakable_link(far);
    let _connect = connect(near, link, &key);
    let _other = connect(other_near, far, &key);
    let (socket, other) = (program(near), program(other_near));
    let port = ask(&socket, b"one", LIMIT).expect("no answer");
    let other_port = ask(&other, b"other", LIMIT).expect("no answer");

    // Longer than the 2 s after which the ends give up.
    up.store(false, Ordering::Relaxed);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        assert_eq!(ask(&other, b"other", LIMIT), Some(other_port));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(ask(&socket, b"lost", Duration::from_millis(100)), None);
    up.store(true, Ordering::Relaxed);
    assert_eq!(ask(&socket, b"two", LIMIT), Some(port));
    assert_eq!(ask(&other, b"other", LIMIT), Some(other_port));
}
