//! Runs two real `delp tunnel` processes with a lossy link between them.

mod common;

use std::collections::HashSet;
use std::net::UdpSocket;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::*;

/// 20 % loss each way would leave 64 % of the answers.
#[test]
fn repairs_the_traffic_of_two_programs() {
    let key = keygen("tunnel_two.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = serve(far, service(), &key);
    let _connect = connect(near, lossy_link(far, 20), &key);

    let programs = [program(near), program(near)];
    let ports = [0, 1].map(|i| {
        let first = [b"hello ", &[i as u8][..]].concat();
        ask(&programs[i], &first, LIMIT).expect("no answer")
    });
    assert_ne!(ports[0], ports[1]);

    const N: u32 = 400;
    let content = |program: usize, i: u32| {
        // Empty ones, and some that do not fit into one packet.
        let len = [0, 1, 50, 700, 1349, 1350, 5000][i as usize % 7];
        let mut data = [&[program as u8][..], &i.to_be_bytes()].concat();
        data.resize(5 + len, i as u8);
        data
    };
    let answers: Vec<_> = (0..2)
        .map(|p| {
            let socket = programs[p].try_clone().unwrap();
            let port = ports[p];
            std::thread::spawn(move || {
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut seen = HashSet::new();
                let mut buf = [0; 65_536];
                while seen.len() < N as usize {
                    let Ok(n) = socket.recv(&mut buf) else { break };
                    // Late answers to `ask` are shorter or of another kind.
                    if buf[2..n].starts_with(b"hello") {
                        continue;
                    }
                    assert_eq!(buf[..2], port.to_be_bytes());
                    let i = u32::from_be_bytes(buf[3..7].try_into().unwrap());
                    assert!(buf[2..n] == content(p, i), "datagram {i} changed");
                    assert!(seen.insert(i), "datagram {i} came twice");
                }
                seen.len()
            })
        })
        .collect();
    for i in 0..N {
        for (p, socket) in programs.iter().enumerate() {
            socket.send(&content(p, i)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    for answers in answers {
        let n = answers.join().unwrap();
        assert!(n >= N as usize * 98 / 100, "{n} of {N} answered");
    }
}

/// Nothing follows a question that could repair it, or its answer.
#[test]
fn repairs_single_datagrams() {
    let key = keygen("tunnel_single.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = serve(far, service(), &key);
    let _connect = connect(near, lossy_link(far, 30), &key);
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    std::thread::sleep(Duration::from_millis(500));

    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = [0; 100];
    for i in 0..30u8 {
        socket.send(&[i]).unwrap();
        loop {
            let n = socket
                .recv(&mut buf)
                .unwrap_or_else(|e| panic!("question {i}: {e}"));
            if buf[2..n] == [i] {
                break;
            }
            assert_eq!(&buf[2..n], b"hello");
        }
    }
    // An empty datagram is one, too.
    socket.send(&[]).unwrap();
    assert_eq!(socket.recv(&mut buf).unwrap(), 2);
}

/// As on a link that is full because of the tunnel itself: repairing all that is
/// lost would take more than twice the packets.
#[test]
fn does_not_flood_the_link_with_repair() {
    let key = keygen("tunnel_flood.key");
    let (near, far) = (free_addr(), free_addr());
    // Only answers the first question, as the packets counted below include
    // those that acknowledge answers.
    let service = UdpSocket::bind("127.0.0.1:0").unwrap();
    let (link, packets) = counting_link(far, 60);
    // At this loss, nothing may be heard for 2 s, and the tunnel sends nothing
    // while it connects anew.
    let patience = ["--timeout-secs", "10"];
    let _serve = tunnel(
        &[&["serve"][..], &patience].concat(),
        [
            ("--bind", far),
            ("--forward", service.local_addr().unwrap()),
        ],
        &key,
    );
    let _connect = tunnel(
        &[&["connect"][..], &patience].concat(),
        [("--listen", near), ("--peer", link)],
        &key,
    );
    std::thread::spawn(move || {
        let mut buf = [0; 2000];
        let (n, from) = service.recv_from(&mut buf[2..]).unwrap();
        service.send_to(&buf[..n + 2], from).unwrap();
        while service.recv(&mut buf).is_ok() {}
    });
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");

    const N: u32 = 1000;
    let before = packets.there.load(Ordering::Relaxed);
    for _ in 0..N {
        socket.send(&[1; 200]).unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    // The tunnel may be behind on a busy machine.
    let start = Instant::now();
    while packets.there.load(Ordering::Relaxed) - before < N && start.elapsed() < LIMIT {
        std::thread::sleep(Duration::from_millis(10));
    }
    let sent = packets.there.load(Ordering::Relaxed) - before;
    assert!((N..N * 17 / 10).contains(&sent), "{sent} packets for {N}");
}

/// The next datagram comes before the tunnel takes this for a pause.  Most of the
/// packets in between need no answer of their own.
#[test]
fn fills_gaps_between_datagrams() {
    let key = keygen("tunnel_gaps.key");
    let key = key.as_str();
    let packets_per_datagram = |kbps: &str, percent: u64| {
        let (near, far) = (free_addr(), free_addr());
        let service = UdpSocket::bind("127.0.0.1:0").unwrap();
        let _serve = serve(far, service.local_addr().unwrap(), key);
        let (link, packets) = counting_link(far, percent);
        let _connect = tunnel(
            &["connect", "--gap-kbps", kbps],
            [("--listen", near), ("--peer", link)],
            key,
        );
        // Only the first question is answered, as the answers would have to be
        // acknowledged with more packets.
        std::thread::spawn(move || {
            let mut buf = [0; 2000];
            let (n, from) = service.recv_from(&mut buf[2..]).unwrap();
            service.send_to(&buf[..n + 2], from).unwrap();
            while service.recv(&mut buf).is_ok() {}
        });
        let socket = program(near);
        ask(&socket, b"hello", LIMIT).expect("no answer");

        const N: u32 = 200;
        let count = || [&packets.there, &packets.back].map(|n| n.load(Ordering::Relaxed));
        let before = count();
        for _ in 0..N {
            socket.send(&[1; 100]).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let after = count();
        [0, 1].map(|i| f64::from(after[i] - before[i]) / f64::from(N))
    };
    let ([filled, _], [not_filled, _], [_, answers]) = std::thread::scope(|s| {
        let filled = s.spawn(|| packets_per_datagram("128", 10));
        // Losses are answered at once, so there should be few.
        let calm = s.spawn(|| packets_per_datagram("128", 3));
        let not_filled = packets_per_datagram("0", 10);
        (filled.join().unwrap(), not_filled, calm.join().unwrap())
    });
    println!("{filled} and {not_filled} packets per datagram, {answers} answers");
    assert!(filled > 1.75 && filled > not_filled + 0.4);
    // More than 0.8 if each packet that fills a gap is answered.
    assert!(answers < 0.7);
}

/// How many get together depends on the machine, so this sends many at a time.
#[test]
fn datagrams_that_wait_share_packets() {
    let key = keygen("tunnel_share.key");
    let key = key.as_str();
    const N: u32 = 1000;
    let packets = |extra: &[&str]| {
        let (near, far) = (free_addr(), free_addr());
        let _serve = serve(far, service(), key);
        let (link, packets) = counting_link(far, 0);
        let _connect = tunnel(
            &[&["connect"][..], extra].concat(),
            [("--listen", near), ("--peer", link)],
            key,
        );
        let socket = program(near);
        ask(&socket, b"hello", LIMIT).expect("no answer");
        std::thread::sleep(Duration::from_millis(200));

        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let before = packets.there.load(Ordering::Relaxed);
        let mut seen = HashSet::new();
        let mut buf = [0; 100];
        for i in 0..N {
            socket
                .send(&[&i.to_be_bytes()[..], &[7; 36]].concat())
                .unwrap();
            if i % 50 != 49 {
                continue;
            }
            while seen.len() <= i as usize {
                let n = socket.recv(&mut buf).expect("lost without a reason");
                if &buf[2..n] == b"hello" {
                    continue;
                }
                assert_eq!((n, &buf[6..n]), (42, &[7; 36][..]));
                assert!(seen.insert(buf[2..6].to_vec()));
            }
        }
        packets.there.load(Ordering::Relaxed) - before
    };
    let (shared, separate) = (packets(&[]), packets(&["--no-sharing"]));
    println!("{shared} and {separate} packets for {N} datagrams");
    assert!(separate >= N);
    assert!(shared < N * 2 / 3);
}

#[test]
fn either_end_may_be_restarted() {
    let key = keygen("tunnel_restart.key");
    let (near, far) = (free_addr(), free_addr());
    let service = service();
    let link = lossy_link(far, 5);
    // The end that connects may be the first to run.
    let connecting = connect(near, link, &key);
    let serving = serve(far, service, &key);
    let socket = program(near);
    let port = ask(&socket, b"one", LIMIT).expect("no answer");

    drop(connecting);
    let _connecting = connect(near, link, &key);
    let other = ask(&socket, b"two", LIMIT).expect("no answer after a restart");
    // Never mistaken for a flow from before.
    assert_ne!(port, other);

    drop(serving);
    let _serving = serve(far, service, &key);
    ask(&socket, b"three", LIMIT).expect("no answer after the other's restart");
}

/// The timeout would be over long after the test has given up.
#[test]
fn does_not_wait_for_the_timeout_to_connect_anew() {
    let key = keygen("tunnel_anew.key");
    let patience = ["--timeout-secs", "300"];
    let (near, far) = (free_addr(), free_addr());
    let service = service();
    let serving = || {
        let args = [&["serve"][..], &patience].concat();
        tunnel(&args, [("--bind", far), ("--forward", service)], &key)
    };
    let (link, forget) = nat(far);
    let first = serving();
    let _connect = tunnel(
        &[&["connect"][..], &patience].concat(),
        [("--listen", near), ("--peer", link)],
        &key,
    );
    let socket = program(near);
    let port = ask(&socket, b"one", LIMIT).expect("no answer");

    // The session goes on, or a new one begins if this takes too long.
    forget.store(true, Ordering::Relaxed);
    let same = ask(&socket, b"two", LIMIT).expect("no answer after a change of address");
    assert!(!forget.load(Ordering::Relaxed));
    assert_eq!(port, same, "the service should not notice");

    drop(first);
    let _second = serving();
    ask(&socket, b"three", LIMIT).expect("no answer after a restart");
}

#[test]
fn needs_the_same_key() {
    let (near, far) = (free_addr(), free_addr());
    let _serve = serve(far, service(), &keygen("tunnel_one.key"));
    let _connect = connect(near, far, &keygen("tunnel_other.key"));
    assert_eq!(ask(&program(near), b"hello", Duration::from_secs(2)), None);
}

#[test]
fn says_what_is_wrong() {
    let key = keygen("tunnel_args.key");
    let held = UdpSocket::bind("127.0.0.1:0").unwrap();
    let taken = held.local_addr().unwrap().to_string();
    let run = |args: &[&str]| {
        let forward = ["tunnel", "serve", "--forward", "127.0.0.1:9"];
        output(Command::new(BIN).args(forward).args(args))
    };
    let bind = ["--bind", &taken, "--key-file", &key];
    let cases: [(&[&str], &str); 5] = [
        (&["--symbol-size", "10"], "--symbol-size"),
        (&["--window", "2041"], "--window"),
        (&["--max-overhead=-1"], "--max-overhead"),
        (&["--timeout-secs", "0"], "--timeout-secs"),
        (&["--window", "64"], "opening the tunnel's socket"),
    ];
    for (extra, why) in cases {
        let out = run(&[&bind[..], extra].concat());
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(why), "{error}");
    }
    // A tunnel that anyone could use is not on offer.
    let out = run(&["--bind", &taken]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
