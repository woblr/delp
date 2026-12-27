//! What `delp tunnel --stats-secs` prints.

mod common;

use std::io::{BufRead, BufReader};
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
