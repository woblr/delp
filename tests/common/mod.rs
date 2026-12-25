use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};

/// An address for a socket that is opened later.
///
/// Not one the system picks: it might give the same port to another socket in
/// the meantime.  These are below the ranges that Linux and macOS pick from, and
/// each is handed out only once.
pub fn free_addr() -> SocketAddr {
    const FIRST: u16 = 20_000;
    const COUNT: u16 = 12_000;
    static NEXT: AtomicU16 = AtomicU16::new(0);
    // Other test programs may be running.
    let offset = (std::process::id() * 97 % u32::from(COUNT)) as u16;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(n < COUNT, "no free port");
        let addr = SocketAddr::from(([127, 0, 0, 1], FIRST + (offset + n) % COUNT));
        if UdpSocket::bind(addr).is_ok() {
            return addr;
        }
    }
}
