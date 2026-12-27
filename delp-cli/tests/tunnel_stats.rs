//! What `delp tunnel --stats-secs` prints.

mod common;

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::*;

/// The number in front of or behind `word`.
fn number(line: &str, word: &str, behind: bool) -> f64 {
    let words: Vec<_> = line.split([' ', ',']).filter(|w| !w.is_empty()).collect();
    let at = words.iter().position(|w| *w == word).expect(line);
    let at = if behind { at + 1 } else { at - 1 };
    words[at].parse().expect(line)
}

/// 20 % loss each way.
#[test]
fn shows_that_losses_are_repaired() {
    let key = keygen("tunnel_stats.key");
    let (near, far) = (free_addr(), free_addr());
    let _serve = serve(far, service(), &key);
    let mut command = Command::new(BIN);
    command
        .args(["tunnel", "connect", "--stats-secs", "1", "--key-file", &key])
        .args(["--listen", &near.to_string()])
        .args(["--peer", &lossy_link(far, 20).to_string()])
        .stdout(Stdio::piped());
    let mut child = spawn(&mut command);
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let _connect = Tunnel::from(child);

    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    std::thread::spawn(move || loop {
        let _ = socket.send(&[1; 100]);
        std::thread::sleep(Duration::from_millis(5));
    });
    let start = Instant::now();
    for line in lines.map(Result::unwrap) {
        assert!(start.elapsed() < LIMIT, "nothing about repair");
        if !line.contains(" | ") {
            continue;
        }
        let (sent, received) = line.split_once(" | ").unwrap();
        let recovered = number(received, "recovered", false);
        let good = number(sent, "sent", true) > 0.0
            && number(sent, "repair", false) > 0.0
            && number(sent, "loses", true) > 5.0
            && number(sent, "trip", true) >= 20.0
            && number(received, "received", true) > recovered
            && recovered > 0.0
            && number(received, "within", true) >= 0.0;
        if good {
            return;
        }
    }
    panic!("the tunnel has ended");
}

/// Of two links, only the first one loses something, and each end says so.
#[test]
fn shows_which_of_two_links_loses_packets() {
    let key = keygen("tunnel_link_stats.key");
    let (near, far) = (free_addr(), free_addr());
    let (first, second) = (lossy_link(far, 30), lossy_link(far, 0));
    let start = |end: &str, addrs: &[(&str, SocketAddr)]| {
        let mut command = Command::new(BIN);
        command.args(["tunnel", end, "--stats-secs", "1", "--key-file", &key]);
        // Both links get enough packets to tell.
        command.arg("--duplicate");
        for (flag, addr) in addrs {
            command.arg(flag).arg(addr.to_string());
        }
        let mut child = spawn(command.stdout(Stdio::piped()));
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        (Tunnel::from(child), lines)
    };
    let (_serve, served) = start("serve", &[("--bind", far), ("--forward", service())]);
    let links = [
        ("--listen", near),
        ("--peer", first),
        ("--second-peer", second),
    ];
    let (_connect, connected) = start("connect", &links);

    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");
    std::thread::spawn(move || loop {
        let _ = socket.send(&[1; 100]);
        std::thread::sleep(Duration::from_millis(5));
    });
    // Both are read to the end of the test, as the processes fail if they cannot print.
    let mut ends = [(connected, true), (served, false)];
    for (lines, connects) in &mut ends {
        let start = Instant::now();
        let mut good = [false; 2];
        for line in lines.by_ref().map(Result::unwrap) {
            assert!(start.elapsed() < LIMIT, "nothing about the links");
            let Some((name, rest)) = line.split_once(" link: ") else {
                continue;
            };
            let i = usize::from(name.ends_with("second"));
            let measured = rest.contains("round trip");
            assert!(*connects || !measured, "{line}");
            // The percentage in front of "% lost", unless nothing is known yet.
            let losses: Vec<f64> = rest
                .split(" % lost")
                .filter_map(|part| part.rsplit(' ').next()?.parse().ok())
                .collect();
            let all_in = |range: std::ops::Range<f64>| {
                losses.len() == 2 && losses.iter().all(|loss| range.contains(loss))
            };
            for (kind, range) in [15.0..45.0, 0.0..5.0].into_iter().enumerate() {
                // The serving end may call the other one the first, if the session began
                // over that.
                good[kind] |= all_in(range) && (!*connects || kind == i && measured);
            }
            if good == [true; 2] {
                break;
            }
        }
        assert_eq!(good, [true; 2]);
    }
}
