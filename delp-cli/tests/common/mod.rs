//! Real `delp tunnel` processes, links between them, and programs that use them.
#![allow(dead_code)] // Not every test program uses all of it.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const BIN: &str = env!("CARGO_BIN_EXE_delp");
/// Only reached if something hangs, also on a busy machine.
pub const LIMIT: Duration = Duration::from_secs(30);

/// Held while a process is started and while [`free_addr`] tries out a port.  On
/// macOS a new process may inherit a socket that another thread is opening at
/// that moment, and the port would stay taken for as long as the process runs.
static STARTING: Mutex<()> = Mutex::new(());

pub fn spawn(command: &mut Command) -> Child {
    let _guard = STARTING.lock().unwrap();
    command.spawn().unwrap()
}

pub fn output(command: &mut Command) -> Output {
    let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    spawn(command).wait_with_output().unwrap()
}

/// Ends the process with the test.
pub struct Tunnel(Child);

impl From<Child> for Tunnel {
    fn from(child: Child) -> Self {
        Self(child)
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn tunnel(args: &[&str], addrs: [(&str, SocketAddr); 2], key: &str) -> Tunnel {
    let mut command = Command::new(BIN);
    command.arg("tunnel").args(args).args(["--key-file", key]);
    if !args.contains(&"--timeout-secs") {
        command.args(["--timeout-secs", "2"]);
    }
    for (flag, addr) in addrs {
        command.arg(flag).arg(addr.to_string());
    }
    Tunnel(spawn(command.stdout(Stdio::null())))
}

/// An end that connects over two links.
pub fn connect_two(
    listen: SocketAddr,
    links: [SocketAddr; 2],
    extra: &[&str],
    key: &str,
) -> Tunnel {
    let second = links[1].to_string();
    let args = [&["connect", "--second-peer", &second][..], extra].concat();
    tunnel(&args, [("--listen", listen), ("--peer", links[0])], key)
}

pub fn connect(listen: SocketAddr, peer: SocketAddr, key: &str) -> Tunnel {
    tunnel(&["connect"], [("--listen", listen), ("--peer", peer)], key)
}

pub fn serve(bind: SocketAddr, forward: SocketAddr, key: &str) -> Tunnel {
    tunnel(&["serve"], [("--bind", bind), ("--forward", forward)], key)
}

pub fn keygen(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&path);
    let out = output(Command::new(BIN).arg("keygen").arg(&path));
    assert!(out.status.success(), "{out:?}");
    path.into_os_string().into_string().unwrap()
}

/// An address for a process that is started later: below the ports that the
/// system hands out, which might give it to another socket in the meantime.
pub fn free_addr() -> SocketAddr {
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
pub fn lossy_link(dest: SocketAddr, percent: u64) -> SocketAddr {
    counting_link(dest, percent).0
}

/// Packets that a link was given.
#[derive(Default)]
pub struct Count {
    /// On their way to the destination, also those that are lost.
    pub there: AtomicU32,
    pub back: AtomicU32,
}

/// Also counts the packets.
pub fn counting_link(dest: SocketAddr, percent: u64) -> (SocketAddr, Arc<Count>) {
    let count = Arc::new(Count::default());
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
                counter.there.fetch_add(1, Ordering::Relaxed);
            } else {
                counter.back.fetch_add(1, Ordering::Relaxed);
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

/// A link to `dest` with a one-way delay of 10 ms that works while the flag is set.
/// Like a NAT, it has a socket of its own for each address that sends to it, so that
/// sessions that one end begins over the same link do not get in each other's way.
pub fn switched_link(dest: SocketAddr, up: bool) -> (SocketAddr, Arc<AtomicBool>, Arc<Count>) {
    let up = Arc::new(AtomicBool::new(up));
    let count = Arc::new(Count::default());
    let inside = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = inside.local_addr().unwrap();
    let (tx, rx) = mpsc::channel::<(Instant, Arc<UdpSocket>, SocketAddr, Vec<u8>)>();
    std::thread::spawn(move || {
        for (at, socket, to, raw) in rx {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = socket.send_to(&raw, to);
        }
    });
    let (works, counter) = (up.clone(), count.clone());
    let pass = move |raw: &[u8], socket: &Arc<UdpSocket>, to: SocketAddr| {
        let there = to == dest;
        let count = if there { &counter.there } else { &counter.back };
        count.fetch_add(1, Ordering::Relaxed);
        if works.load(Ordering::Relaxed) {
            let at = Instant::now() + Duration::from_millis(10);
            let _ = tx.send((at, socket.clone(), to, raw.to_vec()));
        }
    };
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        let mut outside = HashMap::new();
        loop {
            let Ok((n, from)) = inside.recv_from(&mut buf) else {
                continue;
            };
            let socket = outside.entry(from).or_insert_with(|| {
                let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                let (back, inside, pass) = (socket.clone(), inside.clone(), pass.clone());
                std::thread::spawn(move || {
                    let mut buf = [0; 65_536];
                    loop {
                        // Fails on some systems if nobody listens at `dest`.
                        if let Ok((n, _)) = back.recv_from(&mut buf) {
                            pass(&buf[..n], &inside, from);
                        }
                    }
                });
                socket
            });
            pass(&buf[..n], socket, dest);
        }
    });
    (addr, up, count)
}

/// A link to `dest` through a NAT, with a socket of its own for each address that
/// sends to it.  Once told to forget them, it goes on with other ones, but what
/// comes to the old ones still gets through.
pub fn nat(dest: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
    let forget = Arc::new(AtomicBool::new(false));
    let told = forget.clone();
    let inside = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = inside.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 65_536];
        let mut outside = HashMap::new();
        loop {
            let Ok((n, from)) = inside.recv_from(&mut buf) else {
                continue;
            };
            if told.swap(false, Ordering::Relaxed) {
                outside.clear();
            }
            let socket = outside.entry(from).or_insert_with(|| {
                let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                let (back, inside) = (socket.clone(), inside.clone());
                std::thread::spawn(move || {
                    let mut buf = [0; 65_536];
                    loop {
                        // Fails on some systems if nobody listens at `dest`.
                        if let Ok((n, _)) = back.recv_from(&mut buf) {
                            let _ = inside.send_to(&buf[..n], from);
                        }
                    }
                });
                socket
            });
            let _ = socket.send_to(&buf[..n], dest);
        }
    });
    (addr, forget)
}

/// Answers each datagram with the port it came from, followed by the datagram.
pub fn service() -> SocketAddr {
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

pub fn program(tunnel: SocketAddr) -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.connect(tunnel).unwrap();
    socket
}

/// Send `datagram` until an answer to it comes, as the tunnel may not be there
/// yet.  Returns the port that the service saw.
pub fn ask(socket: &UdpSocket, datagram: &[u8], limit: Duration) -> Option<u16> {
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
