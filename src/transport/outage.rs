//! Errors of a socket that mean no more than that a datagram got lost.

use std::io::{Error, ErrorKind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Whether a datagram that could not be sent for this reason is just lost, and the
/// next one may get through: the network is down for a moment or changes, the queue
/// of the interface is full, or something on the way said that it cannot deliver.
///
/// Also `true` for errors that may last, as the system does not tell them apart: an
/// address that cannot be reached at all, or a firewall that forbids it.  The
/// sessions of this library only ignore them once something could be sent.
pub fn is_temporary(e: &Error) -> bool {
    is_unreachable(e)
        || matches!(
            e.kind(),
            ErrorKind::NetworkUnreachable
                | ErrorKind::NetworkDown
                | ErrorKind::HostUnreachable
                // No interface has a suitable address at the moment.
                | ErrorKind::AddrNotAvailable
                // Linux reports packets that its firewall drops, also because it
                // cannot track any more connections.
                | ErrorKind::PermissionDenied
        )
        || e.raw_os_error()
            .is_some_and(|code| OTHER_CODES.contains(&code))
}

/// ENOBUFS and EHOSTDOWN, which have no `ErrorKind`.
#[cfg(any(target_os = "linux", target_os = "android"))]
const OTHER_CODES: [i32; 2] = [105, 112];
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const OTHER_CODES: [i32; 2] = [55, 64];
#[cfg(windows)]
const OTHER_CODES: [i32; 2] = [10055, 10064];
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    windows
)))]
const OTHER_CODES: [i32; 0] = [];

/// Some systems report that nobody listens at the other end, which only means
/// that it is not there yet.  Receiving may fail for that, too.
pub(super) fn is_unreachable(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset
    )
}

/// What became of the datagrams of a session so far.
#[derive(Default)]
pub(super) struct Outcomes {
    /// Whether the address can be reached in principle.
    any_sent: AtomicBool,
    unsent: AtomicU64,
}

impl Outcomes {
    /// `established` if the other end has answered already.  Returns the error
    /// unless the datagram, of `len` bytes, may count as lost on the way.
    pub(super) fn settle(
        &self,
        result: std::io::Result<usize>,
        len: usize,
        established: bool,
    ) -> std::io::Result<usize> {
        match result {
            Ok(n) => {
                if !self.any_sent.load(Ordering::Relaxed) {
                    self.any_sent.store(true, Ordering::Relaxed);
                }
                Ok(n)
            }
            Err(e)
                if is_temporary(&e) && (established || self.any_sent.load(Ordering::Relaxed)) =>
            {
                self.unsent.fetch_add(1, Ordering::Relaxed);
                Ok(len)
            }
            Err(e) => Err(e),
        }
    }

    /// A datagram could not be sent over one of two links, for whatever reason.
    pub(super) fn count_unsent(&self) {
        self.unsent.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn unsent(&self) -> u64 {
        self.unsent.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_bad_moment_from_a_bad_call() {
        for code in OTHER_CODES {
            assert!(is_temporary(&Error::from_raw_os_error(code)), "{code}");
        }
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        {
            // EMSGSIZE, EINVAL and EBADF.
            let too_long = if cfg!(target_os = "linux") { 90 } else { 40 };
            for code in [too_long, 22, 9] {
                assert!(!is_temporary(&Error::from_raw_os_error(code)), "{code}");
            }
        }
        assert!(!is_temporary(&ErrorKind::WouldBlock.into()));
    }
}
