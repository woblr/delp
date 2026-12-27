//! Real `delp tunnel` processes with two links between them, each of which may fail.

mod common;

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;

/// So that only the second link can help, and no new session.
const PATIENCE: [&str; 2] = ["--timeout-secs", "300"];

fn patient_serve(bind: SocketAddr, key: &str) -> Tunnel {
    let args = [&["serve"][..], &PATIENCE].concat();
    tunnel(&args, [("--bind", bind), ("--forward", service())], key)
}

/// Send a datagram every 10 ms for `time` while `events` happen, and return the
/// longest time without an answer.  Fails if one is lost for good.
fn longest_silence(socket: &UdpSocket, time: Duration, events: impl FnOnce() + Send) -> Duration {
    let n = time.as_millis() as u32 / 10;
    let from = socket.try_clone().unwrap();
    from.set_read_timeout(Some(LIMIT)).unwrap();
    std::thread::scope(|s| {
        s.spawn(events);
        let answers = s.spawn(move || {
            let mut buf = [0; 100];
            let mut seen = vec![false; n as usize];
            let mut last = Instant::now();
            let mut longest = Duration::ZERO;
            while seen.contains(&false) {
                let len = from.recv(&mut buf).expect("lost for good");
                // Late answers to `ask` are longer.
                let Ok(i) = buf[2..len].try_into().map(u32::from_be_bytes) else {
                    continue;
                };
                seen[i as usize] = true;
                longest = longest.max(last.elapsed());
                last = Instant::now();
            }
            longest
        });
        for i in 0..n {
            socket.send(&i.to_be_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        answers.join().unwrap()
    })
}

/// Wait until packets take both links.
fn wait_for_both(counts: [&Arc<Count>; 2]) {
    let start = Instant::now();
    let back = |count: &Arc<Count>| count.back.load(Ordering::Relaxed);
    let before = counts.map(back);
    while counts.iter().zip(before).any(|(c, n)| back(c) < n + 3) {
        assert!(start.elapsed() < LIMIT, "a link is not used");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The links are down for 3 s, one after the other, which a single one would show
/// as a silence of 3 s.
#[test]
fn goes_on_when_either_link_fails() {
    let key = keygen("tunnel_links.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, first_up, first_count) = switched_link(far, true);
    let (second, second_up, second_count) = switched_link(far, true);
    let _connect = connect_two(near, [first, second], &PATIENCE, &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    wait_for_both([&first_count, &second_count]);

    let silence = longest_silence(&socket, Duration::from_secs(8), || {
        for up in [first_up, second_up] {
            std::thread::sleep(Duration::from_millis(500));
            up.store(false, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(3));
            up.store(true, Ordering::Relaxed);
        }
    });
    println!("longest silence: {silence:?}");
    assert!(silence < Duration::from_millis(1500), "{silence:?}");
}

/// The first link does not work when the tunnel is started, and the second one
/// fails once it does.
#[test]
fn begins_over_the_second_link_if_the_first_is_down() {
    let key = keygen("tunnel_second_first.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, first_up, first_count) = switched_link(far, false);
    let (second, second_up, second_count) = switched_link(far, true);
    let _connect = connect_two(near, [first, second], &PATIENCE, &key);
    let socket = program(near);
    let port = ask(&socket, b"one", LIMIT).expect("no answer over the second link");

    first_up.store(true, Ordering::Relaxed);
    wait_for_both([&first_count, &second_count]);
    second_up.store(false, Ordering::Relaxed);
    let same = ask(&socket, b"two", LIMIT).expect("no answer over the first link");
    assert_eq!(port, same, "the service should not notice");
}

/// Each end decides for what it sends.
#[test]
fn duplicates_take_both_links() {
    let key = keygen("tunnel_duplicate.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, _, first_count) = switched_link(far, true);
    let (second, _, second_count) = switched_link(far, true);
    let _connect = connect_two(near, [first, second], &["--duplicate"], &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    let counts = [&first_count, &second_count];
    wait_for_both(counts);

    let there = || counts.map(|count| count.there.load(Ordering::Relaxed));
    let before = there();
    longest_silence(&socket, Duration::from_secs(2), || {});
    let after = there();
    for i in 0..2 {
        let packets = after[i] - before[i];
        assert!(packets >= 190, "{packets} packets over link {i}");
    }
}

/// About half of the datagrams take each link, and all take one if the other fails.
#[test]
fn balance_uses_both_links() {
    let key = keygen("tunnel_balance.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, first_up, first_count) = switched_link(far, true);
    let (second, _, second_count) = switched_link(far, true);
    let _connect = connect_two(near, [first, second], &["--balance"], &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    let counts = [&first_count, &second_count];
    wait_for_both(counts);

    let there = || counts.map(|count| count.there.load(Ordering::Relaxed));
    let before = there();
    longest_silence(&socket, Duration::from_secs(2), || {});
    let after = there();
    for i in 0..2 {
        let packets = after[i] - before[i];
        assert!(packets >= 60, "{packets} packets over link {i}");
    }
    first_up.store(false, Ordering::Relaxed);
    ask(&socket, b"still there", LIMIT).expect("no answer over the second link");
}

/// By the name of an interface.  Needs no privileges since Linux 5.7.
#[cfg(target_os = "linux")]
#[test]
fn a_link_can_be_tied_to_an_interface() {
    let key = keygen("tunnel_interface.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, _, first_count) = switched_link(far, true);
    let (second, _, second_count) = switched_link(far, true);
    let extra = ["--second-link", "lo"];
    let _connect = connect_two(near, [first, second], &extra, &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    wait_for_both([&first_count, &second_count]);
}

/// The interface of the second link may appear later.
#[test]
fn a_missing_second_link_does_no_harm() {
    let key = keygen("tunnel_missing.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, _, _) = switched_link(far, true);
    let (second, _, second_count) = switched_link(far, true);
    // Reserved for documentation, so no interface has it.
    let extra = ["--second-link", "192.0.2.1"];
    let _connect = connect_two(near, [first, second], &extra, &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    longest_silence(&socket, Duration::from_secs(1), || {});
    assert_eq!(second_count.there.load(Ordering::Relaxed), 0);
}

/// Both links are down for long enough to try a new session, which would not have
/// what was sent meanwhile, and only the second one comes back.
#[test]
fn loses_nothing_if_only_the_second_link_comes_back() {
    let key = keygen("tunnel_both_down.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = patient_serve(far, &key);
    let (first, first_up, first_count) = switched_link(far, true);
    let (second, second_up, second_count) = switched_link(far, true);
    let _connect = connect_two(near, [first, second], &PATIENCE, &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    wait_for_both([&first_count, &second_count]);

    let silence = longest_silence(&socket, Duration::from_secs(4), || {
        std::thread::sleep(Duration::from_millis(300));
        first_up.store(false, Ordering::Relaxed);
        second_up.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(2310));
        second_up.store(true, Ordering::Relaxed);
    });
    assert!(silence > Duration::from_secs(2), "{silence:?}");
}
