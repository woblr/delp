//! [`Monitor`] — what a session has sent, received and repaired.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::codec::decoder::DecoderStats;

/// Shows what a session has carried so far and how well repair works.
///
/// Made by [`DelpSession::monitor`](super::DelpSession::monitor), or by either half
/// on its own.  It can be cloned and read from anywhere while the halves are busy in
/// tasks of their own, for example to log it now and then.  The halves of one session
/// share one.
#[derive(Debug, Clone, Default)]
pub struct Monitor(Arc<Mutex<SessionStats>>);

/// A moment's view of a session, made by [`Monitor::stats`].
///
/// The counts begin with the session.  Subtract earlier ones to get those of a period.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct SessionStats {
    pub sent: SenderStats,
    pub received: DecoderStats,
}

/// What [`FecSender`](super::FecSender) has sent.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct SenderStats {
    /// Source symbols.
    pub symbols: u64,
    /// Coded packets.
    pub coded_packets: u64,
    /// Bytes in the datagrams with these, without IP and UDP headers.
    pub bytes: u64,
    /// Fraction of the symbols that the way to the receiver has lost lately, before
    /// repair, as the receiver reported it.
    pub loss_rate: f64,
    /// Shortest time from sending a symbol to its acknowledgment.  `None` before the
    /// first one.  Longer than the round trip of the link if the receiver never
    /// answered at once.
    pub min_rtt: Option<Duration>,
}

impl Monitor {
    /// The current numbers.
    pub fn stats(&self) -> SessionStats {
        *self.lock()
    }

    pub(super) fn on_send(&self, is_source: bool, bytes: usize) {
        let sent = &mut self.lock().sent;
        if is_source {
            sent.symbols += 1;
        } else {
            sent.coded_packets += 1;
        }
        sent.bytes += bytes as u64;
    }

    pub(super) fn on_feedback(&self, loss_rate: f64, min_rtt: Option<Duration>) {
        let sent = &mut self.lock().sent;
        sent.loss_rate = loss_rate;
        sent.min_rtt = min_rtt;
    }

    pub(super) fn on_received(&self, stats: DecoderStats) {
        self.lock().received = stats;
    }

    fn lock(&self) -> MutexGuard<'_, SessionStats> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
