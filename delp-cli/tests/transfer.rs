//! Runs the real `delp` binary: `send` and `recv` over loopback UDP.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_delp");
const TIME_LIMIT: Duration = Duration::from_secs(30);

/// A link that carries `rate` packets per second, queues at most `queue` of
/// them and drops the rest, with a one-way delay of `delay`.
#[derive(Clone, Copy)]
struct Link {
    rate: f64,
    queue: f64,
    delay: Duration,
}

/// Packets that entered a [`Link`], and how many of them its queue dropped.
#[derive(Default)]
struct Traffic {
    offered: AtomicU32,
    dropped: AtomicU32,
}

/// Put `link` in front of `dest`; returns the address to send to.  The threads
/// end with the test process.
fn emulate(link: Link, dest: SocketAddr) -> (SocketAddr, Arc<Traffic>) {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = front.local_addr().unwrap();
    let traffic = Arc::new(Traffic::default());
    let (client_tx, client_rx) = mpsc::channel::<SocketAddr>();

    let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
    let (input, output, stats) = (front.clone(), back.clone(), traffic.clone());
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        let mut free_at = Instant::now();
        let mut known = false;
        while let Ok((n, from)) = input.recv_from(&mut buf) {
            if !known {
                known = client_tx.send(from).is_ok();
            }
            let now = Instant::now();
            let wait = free_at.saturating_duration_since(now);
            stats.offered.fetch_add(1, Ordering::Relaxed);
            if wait.as_secs_f64() * link.rate >= link.queue {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            free_at = free_at.max(now) + Duration::from_secs_f64(1.0 / link.rate);
            let _ = tx.send((free_at + link.delay, buf[..n].to_vec()));
        }
    });
    std::thread::spawn(move || {
        for (at, data) in rx {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = output.send_to(&data, dest);
        }
    });

    let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        while let Ok((n, _)) = back.recv_from(&mut buf) {
            let _ = tx.send((Instant::now() + link.delay, buf[..n].to_vec()));
        }
    });
    std::thread::spawn(move || {
        let Ok(client) = client_rx.recv() else { return };
        for (at, data) in rx {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = front.send_to(&data, client);
        }
    });
    (addr, traffic)
}

/// Transfer `data`; returns both outputs and the path `recv` was to write.
fn transfer(name: &str, data: &[u8], send_args: &[&str]) -> (Output, Output, PathBuf) {
    transfer_via(name, data, send_args, &[], |dest| dest)
}

/// Like [`transfer`], but send to the address `via` returns for the receiver's.
fn transfer_via(
    name: &str,
    data: &[u8],
    send_args: &[&str],
    recv_args: &[&str],
    via: impl FnOnce(SocketAddr) -> SocketAddr,
) -> (Output, Output, PathBuf) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let input = dir.join(format!("{name}.in"));
    let output = dir.join(format!("{name}.out"));
    std::fs::write(&input, data).unwrap();
    let _ = std::fs::remove_file(&output);

    let mut recv = Command::new(BIN)
        .args(["recv", "--bind", "127.0.0.1:0", "--timeout-secs", "10"])
        .arg("--output")
        .arg(&output)
        .args(recv_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // "delp recv  listening on 127.0.0.1:PORT → ..."
    let mut stdout = BufReader::new(recv.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let dest = line
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap_or_else(|| panic!("no address in {line:?}"));
    let dest = via(dest.parse().unwrap()).to_string();

    let mut send = Command::new(BIN)
        .args(["send", "--dest", &dest])
        .arg("--file")
        .arg(&input)
        .args(send_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A transfer that never ends must fail the test, not block it.
    let start = Instant::now();
    while send.try_wait().unwrap().is_none() {
        if start.elapsed() > TIME_LIMIT {
            let _ = (send.kill(), recv.kill());
            panic!("{name}: not finished after {TIME_LIMIT:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let send = send.wait_with_output().unwrap();
    // Keep the pipe open until recv is done printing.
    std::io::copy(&mut stdout, &mut std::io::sink()).unwrap();
    (send, recv.wait_with_output().unwrap(), output)
}

fn data(len: usize) -> Vec<u8> {
    let mut x = 1u32;
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect()
}

fn assert_transfers(name: &str, len: usize, send_args: &[&str]) {
    let data = data(len);
    let (send, recv, output) = transfer(name, &data, send_args);
    assert!(send.status.success(), "{send:?}");
    assert!(recv.status.success(), "{recv:?}");
    assert!(std::fs::read(output).unwrap() == data, "contents differ");
}

#[test]
fn lossy_transfer_vandermonde() {
    let args = ["--fec", "1:1", "--window", "64", "--loss-rate", "0.1"];
    assert_transfers("vandermonde", 300_001, &args);
}

#[test]
fn lossy_transfer_cauchy_per_receiver() {
    let mut args = vec!["--fec", "1:1", "--window", "64", "--loss-rate", "0.1"];
    args.extend(["--strategy", "cauchy", "--altc", "per-receiver"]);
    assert_transfers("per_receiver", 300_001, &args);
}

#[test]
fn lossy_transfer_altc_recent() {
    let mut args = vec!["--fec", "1:1", "--window", "64", "--loss-rate", "0.1"];
    args.extend(["--altc", "recent", "--altc-recent", "8"]);
    assert_transfers("recent", 300_001, &args);
}

#[test]
fn empty_file() {
    assert_transfers("empty", 0, &[]);
}

/// What redundancy does not cover must be repaired after feedback.
#[test]
fn lossy_transfer_without_proactive_redundancy() {
    let args = ["--fec", "0:1", "--window", "16", "--loss-rate", "0.3"];
    assert_transfers("no_fec", 300_000, &args);
}

#[test]
fn heavy_loss_adaptive() {
    assert_transfers("heavy", 200_000, &["--loss-rate", "0.6"]);
}

/// If nothing gets through, both sides must say so, and `recv` must not leave
/// a damaged file behind.
#[test]
fn incomplete_transfer_writes_nothing() {
    let args = ["--loss-rate", "1.0", "--timeout-secs", "1"];
    let (send, recv, output) = transfer("incomplete", &data(200_000), &args);
    assert!(!send.status.success());
    assert!(!recv.status.success());
    assert!(!output.exists());
}

#[test]
fn bad_arguments_are_errors_not_panics() {
    for args in [
        ["--symbol-size", "0"],
        ["--symbol-size", "65535"],
        ["--window", "2041"],
    ] {
        let out = Command::new(BIN)
            .args(["send", "--dest", "127.0.0.1:9", "--file", file!()])
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    }
}

#[test]
fn lossy_transfer_with_a_wide_window() {
    let args = ["--window", "2040", "--loss-rate", "0.2"];
    assert_transfers("wide", 4_000_000, &args);
}

/// Loss alone must not make the sender slow down until it stops.
#[test]
fn extreme_loss_does_not_stall() {
    let start = std::time::Instant::now();
    assert_transfers(
        "extreme",
        500_000,
        &["--loss-rate", "0.7", "--window", "128"],
    );
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

/// A link must be used well, not flooded: a sender that ignores the bottleneck
/// loses most packets to its queue and may never finish.
fn assert_uses_link_well(name: &str, link: Link, len: usize, limit: Duration) {
    let data = data(len);
    let mut traffic = None;
    let start = Instant::now();
    let args = ["--timeout-secs", "20"];
    let (send, recv, output) = transfer_via(name, &data, &args, &[], |dest| {
        let (addr, t) = emulate(link, dest);
        traffic = Some(t);
        addr
    });
    let elapsed = start.elapsed();
    assert!(send.status.success(), "{send:?}");
    assert!(recv.status.success(), "{recv:?}");
    assert!(std::fs::read(output).unwrap() == data, "contents differ");

    let traffic = traffic.unwrap();
    let offered = traffic.offered.load(Ordering::Relaxed);
    let dropped = traffic.dropped.load(Ordering::Relaxed);
    println!("{elapsed:?}, {dropped} of {offered} packets dropped");
    assert!(elapsed < limit, "{elapsed:?}");
    assert!(
        dropped * 100 < offered * 15,
        "{dropped} of {offered} dropped"
    );
}

#[test]
fn slow_link_is_not_flooded() {
    let link = Link {
        rate: 1200.0,
        queue: 64.0,
        delay: Duration::from_millis(25),
    };
    // 1.2 s at best
    assert_uses_link_well("slow_link", link, 1_500_000, Duration::from_secs(6));
}

/// Faster than timers can pace packet by packet.
#[test]
fn fast_link_is_not_flooded() {
    let link = Link {
        rate: 20_000.0,
        queue: 400.0,
        delay: Duration::from_millis(5),
    };
    // 1 s at best
    assert_uses_link_well("fast_link", link, 20_000_000, Duration::from_secs(15));
}

/// Create a key file with `delp keygen`.
fn keygen(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&path);
    let out = Command::new(BIN).arg("keygen").arg(&path).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    path.into_os_string().into_string().unwrap()
}

#[test]
fn encrypted_transfer() {
    let key = keygen("encrypted.key");
    let text = b"nobody else can read this. ".repeat(20_000);
    let mut send_args = vec!["--key-file", &key, "--loss-rate", "0.2"];
    send_args.extend(["--symbol-size", "1000"]);
    let link = Link {
        rate: 20_000.0,
        queue: 500.0,
        delay: Duration::from_millis(5),
    };
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let (send, recv, output) = transfer_via(
        "encrypted",
        &text,
        &send_args,
        &["--key-file", &key],
        // What passes here is what an observer would see.
        |dest| emulate(link, tap(dest, log)).0,
    );
    assert!(send.status.success(), "{send:?}");
    assert!(recv.status.success(), "{recv:?}");
    assert!(std::fs::read(output).unwrap() == text, "contents differ");
    let seen = seen.lock().unwrap();
    assert!(seen.len() > 400);
    for raw in seen.iter() {
        assert!(!raw.windows(6).any(|w| w == b"nobody"));
        assert!(raw[3] != 0xFF && raw[3] > 3, "not sealed: {:?}", &raw[..4]);
    }
}

/// Forwards everything to `dest`, and the answers back, and keeps a copy of
/// both.  Returns the address to send to.
fn tap(dest: SocketAddr, log: Arc<std::sync::Mutex<Vec<Vec<u8>>>>) -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        let mut client = None;
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            log.lock().unwrap().push(buf[..n].to_vec());
            let to = if from == dest {
                client
            } else {
                client = Some(from);
                Some(dest)
            };
            if let Some(to) = to {
                let _ = socket.send_to(&buf[..n], to);
            }
        }
    });
    addr
}

#[test]
fn largest_symbols_fit_with_encryption() {
    let key = keygen("largest.key");
    let args = ["--key-file", &key, "--symbol-size", "8000"];
    let data = data(300_000);
    let (send, recv, output) =
        transfer_via("largest", &data, &args, &["--key-file", &key], |dest| dest);
    assert!(send.status.success(), "{send:?}");
    assert!(recv.status.success(), "{recv:?}");
    assert!(std::fs::read(output).unwrap() == data, "contents differ");
}

/// With different keys, or a key at one end only, nothing is transferred.
#[test]
fn both_ends_need_the_same_key() {
    let (key, other) = (keygen("one.key"), keygen("other.key"));
    for (i, (send_key, recv_key)) in [
        (Some(&key), Some(&other)),
        (Some(&key), None),
        (None, Some(&key)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut send_args = vec!["--timeout-secs", "1"];
        let mut recv_args = Vec::new();
        if let Some(key) = send_key {
            send_args.extend(["--key-file", key]);
        }
        if let Some(key) = recv_key {
            recv_args.extend(["--key-file", key.as_str()]);
        }
        let (send, recv, output) = transfer_via(
            &format!("keys{i}"),
            &data(10_000),
            &send_args,
            &recv_args,
            |dest| dest,
        );
        assert_eq!(send.status.code(), Some(1), "{send:?}");
        assert_eq!(recv.status.code(), Some(1), "{recv:?}");
        let error = String::from_utf8_lossy(&send.stderr);
        assert!(
            error.contains("key") || error.contains("handshake"),
            "{error}"
        );
        assert!(!output.exists());
    }
}

#[test]
fn key_files() {
    let key = keygen("file.key");
    let text = std::fs::read_to_string(&key).unwrap();
    assert_eq!(text.trim().len(), 64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Never replaces a key.
    let out = Command::new(BIN).args(["keygen", &key]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(&key).unwrap(), text);

    for bad in [
        "",
        "1234",
        &"g".repeat(64),
        &"ü".repeat(32),
        &"a".repeat(65),
    ] {
        std::fs::write(&key, bad).unwrap();
        let out = Command::new(BIN)
            .args(["send", "--dest", "127.0.0.1:9", "--file", &key])
            .args(["--key-file", &key])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{bad}: {out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("is not a key"), "{error}");
        assert!(bad.is_empty() || !error.contains(bad), "shows the key");
    }
}
