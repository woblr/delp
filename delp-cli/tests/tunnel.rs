//! Runs two real `delp tunnel` processes with a lossy link between them.

use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_delp");
/// Only reached if something hangs, also on a busy machine.
const LIMIT: Duration = Duration::from_secs(30);

/// Held while a process is started and while [`free_addr`] tries out a port.  On
/// macOS a new process may inherit a socket that another thread is opening at
/// that moment, and the port would stay taken for as long as the process runs.
static STARTING: Mutex<()> = Mutex::new(());

fn spawn(command: &mut Command) -> Child {
    let _guard = STARTING.lock().unwrap();
    command.spawn().unwrap()
}

fn output(command: &mut Command) -> Output {
    let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    spawn(command).wait_with_output().unwrap()
}

/// Ends the process with the test.
struct Tunnel(Child);

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn tunnel(args: &[&str], addrs: [(&str, SocketAddr); 2], key: &str) -> Tunnel {
    let mut command = Command::new(BIN);
    command.arg("tunnel").args(args).args(["--key-file", key]);
    command.args(["--timeout-secs", "2"]);
    for (flag, addr) in addrs {
        command.arg(flag).arg(addr.to_string());
    }
    Tunnel(spawn(command.stdout(Stdio::null())))
}

fn connect(listen: SocketAddr, peer: SocketAddr, key: &str) -> Tunnel {
    tunnel(&["connect"], [("--listen", listen), ("--peer", peer)], key)
}

fn serve(bind: SocketAddr, forward: SocketAddr, key: &str) -> Tunnel {
    tunnel(&["serve"], [("--bind", bind), ("--forward", forward)], key)
}

fn keygen(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&path);
    let out = output(Command::new(BIN).arg("keygen").arg(&path));
    assert!(out.status.success(), "{out:?}");
    path.into_os_string().into_string().unwrap()
}

/// An address for a process that is started later: below the ports that the
/// system hands out, which might give it to another socket in the meantime.
fn free_addr() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let offset = std::process::id() * 97;
    loop {
        let port = 10_000 + (offset + NEXT.fetch_add(1, Ordering::Relaxed)) % 9_000;
        let addr = SocketAddr::from(([127, 0, 0, 1], port as u16));
        let _guard = STARTING.lock().unwrap();
        if UdpSocket::bind(addr).is_ok() {
            return addr;
        }
    }
}

/// A link to `dest` with a one-way delay of 10 ms that loses `percent` of the
/// packets in each direction.  Its threads end with the test process.
fn lossy_link(dest: SocketAddr, percent: u64) -> SocketAddr {
    counting_link(dest, percent).0
}

/// Also counts the packets on their way to `dest`.
fn counting_link(dest: SocketAddr, percent: u64) -> (SocketAddr, Arc<AtomicU32>) {
    let count = Arc::new(AtomicU32::new(0));
    let counter = count.clone();
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = socket.local_addr().unwrap();
    let (tx, rx) = mpsc::channel::<(Instant, SocketAddr, Vec<u8>)>();
    let output = socket.clone();
    std::thread::spawn(move || {
        for (at, to, raw) in rx {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = output.send_to(&raw, to);
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        let mut client = None;
        let mut rng = 1u64;
        loop {
            // Fails on some systems if nobody listens at `dest` yet.
            let Ok((n, from)) = socket.recv_from(&mut buf) else {
                continue;
            };
            if from != dest {
                client = Some(from);
                counter.fetch_add(1, Ordering::Relaxed);
            }
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            if (rng >> 33) % 100 < percent {
                continue;
            }
            let to = if from == dest { client } else { Some(dest) };
            if let Some(to) = to {
                let at = Instant::now() + Duration::from_millis(10);
                let _ = tx.send((at, to, buf[..n].to_vec()));
            }
        }
    });
    (addr, count)
}

/// Answers each datagram with the port it came from, followed by the datagram.
fn service() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf[2..]) else {
                continue;
            };
            buf[..2].copy_from_slice(&from.port().to_be_bytes());
            let _ = socket.send_to(&buf[..n + 2], from);
        }
    });
    addr
}

fn program(tunnel: SocketAddr) -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.connect(tunnel).unwrap();
    socket
}

/// Send `datagram` until an answer to it comes, as the tunnel may not be there
/// yet.  Returns the port that the service saw.
fn ask(socket: &UdpSocket, datagram: &[u8], limit: Duration) -> Option<u16> {
    let start = Instant::now();
    let mut buf = [0; 65_536];
    let pause = Duration::from_millis(200);
    socket.set_read_timeout(Some(pause)).unwrap();
    while start.elapsed() < limit {
        let _ = socket.send(datagram);
        match socket.recv(&mut buf) {
            Ok(n) if &buf[2..n] == datagram => return Some(u16::from_be_bytes([buf[0], buf[1]])),
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    None
}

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
    let _serve = serve(far, service.local_addr().unwrap(), &key);
    let (link, packets) = counting_link(far, 60);
    let _connect = connect(near, link, &key);
    std::thread::spawn(move || {
        let mut buf = [0; 2000];
        let (n, from) = service.recv_from(&mut buf[2..]).unwrap();
        service.send_to(&buf[..n + 2], from).unwrap();
        while service.recv(&mut buf).is_ok() {}
    });
    let socket = program(near);
    ask(&socket, b"hello", LIMIT).expect("no answer");

    const N: u32 = 1000;
    let before = packets.load(Ordering::Relaxed);
    for _ in 0..N {
        socket.send(&[1; 200]).unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    let sent = packets.load(Ordering::Relaxed) - before;
    assert!((N..N * 17 / 10).contains(&sent), "{sent} packets for {N}");
}

/// The next datagram comes before the tunnel takes this for a pause.
#[test]
fn fills_gaps_between_datagrams() {
    let key = keygen("tunnel_gaps.key");
    let key = key.as_str();
    let packets_per_datagram = |kbps: &str| {
        let (near, far) = (free_addr(), free_addr());
        let service = UdpSocket::bind("127.0.0.1:0").unwrap();
        let _serve = serve(far, service.local_addr().unwrap(), key);
        let (link, packets) = counting_link(far, 10);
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
        let before = packets.load(Ordering::Relaxed);
        for _ in 0..N {
            socket.send(&[1; 100]).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        f64::from(packets.load(Ordering::Relaxed) - before) / f64::from(N)
    };
    let (filled, not_filled) = std::thread::scope(|s| {
        let filled = s.spawn(|| packets_per_datagram("128"));
        let not_filled = packets_per_datagram("0");
        (filled.join().unwrap(), not_filled)
    });
    println!("{filled} and {not_filled} packets per datagram");
    assert!(filled > 1.75 && filled > not_filled + 0.4);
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
