//! [`Monitor`] — what a session has sent, received and repaired.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::codec::decoder::DecoderStats;
#[cfg(feature = "secure")]
use crate::wire::LinkCounts;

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
    /// What went over the link that the session began with, and over the second one.
    /// The latter is all zero if there never was one.
    pub links: [LinkStats; 2],
}

/// What one of the links of a session has carried and lost.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct LinkStats {
    /// From this end to the other.
    pub sent: LinkTraffic,
    /// From the other end to this one.
    pub received: LinkTraffic,
    /// How long the latest answer to a sign of life took.  `None` before that, with
    /// only one link, and at the end that has not added the second one.
    pub rtt: Option<Duration>,
}

/// Datagrams of all kinds in one direction over one link, also acknowledgments and
/// signs of life, but not the handshake.
///
/// With two links the ends tell each other what they have counted, at least twice a
/// second over each link that works.  [`Self::loss_since`] makes use of that.  If the
/// session has only one link or the other end is an earlier version, `compared` stays 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LinkTraffic {
    /// Datagrams that this end has sent, or received.
    pub datagrams: u64,
    /// Bytes in them, without IP and UDP headers.
    pub bytes: u64,
    /// Datagrams that had been sent when the two ends last compared their counts.
    pub compared: u64,
    /// How many of these had arrived.
    pub arrived: u64,
}

impl LinkTraffic {
    /// The fraction of the datagrams that the link has lost since `earlier`, before
    /// repair.  `None` if the ends have not compared their counts since then, as they
    /// cannot while the link does not work; what it loses meanwhile counts as soon as
    /// it works again.
    pub fn loss_since(&self, earlier: &Self) -> Option<f64> {
        let sent = self.compared.saturating_sub(earlier.compared);
        let arrived = self.arrived.saturating_sub(earlier.arrived);
        // Some may have been on their way when the ends compared last.
        (sent > 0).then(|| sent.saturating_sub(arrived) as f64 / sent as f64)
    }

    fn count(&mut self, bytes: usize) {
        self.datagrams += 1;
        self.bytes += bytes as u64;
    }

    /// Ignores counts that later ones have overtaken.
    #[cfg(feature = "secure")]
    fn compare(&mut self, sent: u64, arrived: u64) {
        if sent > self.compared {
            self.compared = sent;
            self.arrived = arrived;
        }
    }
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

    /// This end sends a datagram.  Returns what to tell the other one if it is about
    /// the link.
    #[cfg(feature = "secure")]
    pub(super) fn on_datagram(&self, second: bool, bytes: usize) -> LinkCounts {
        let link = &mut self.lock().links[usize::from(second)];
        link.sent.count(bytes);
        LinkCounts {
            sent: link.sent.datagrams,
            seen: link.received.compared,
            arrived: link.received.arrived,
        }
    }

    /// This end sends a datagram.
    #[cfg(not(feature = "secure"))]
    pub(super) fn on_datagram(&self, second: bool, bytes: usize) {
        self.lock().links[usize::from(second)].sent.count(bytes);
    }

    pub(super) fn on_arrival(&self, second: bool, bytes: usize) {
        let link = &mut self.lock().links[usize::from(second)];
        link.received.count(bytes);
    }

    /// The datagram that has just arrived is about the link.
    #[cfg(feature = "secure")]
    pub(super) fn on_link(&self, second: bool, counts: Option<LinkCounts>, rtt: Option<Duration>) {
        let link = &mut self.lock().links[usize::from(second)];
        link.rtt = rtt.or(link.rtt);
        if let Some(counts) = counts {
            let here = link.received.datagrams;
            link.received.compare(counts.sent, here);
            link.sent.compare(counts.seen, counts.arrived);
        }
    }

    pub(super) fn on_received(&self, stats: DecoderStats) {
        self.lock().received = stats;
    }

    fn lock(&self) -> MutexGuard<'_, SessionStats> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(all(test, feature = "secure"))]
mod tests {
    use super::*;

    /// One end sends `n` datagrams, of which the other gets `arrive`, and then a sign
    /// of life, which arrives and is answered if `answered`.
    fn exchange(ends: [&Monitor; 2], n: u32, arrive: u32, answered: bool) {
        for i in 0..n {
            ends[0].on_datagram(true, 100);
            if i < arrive {
                ends[1].on_arrival(true, 100);
            }
        }
        for (from, to, arrives) in [(0, 1, true), (1, 0, answered)] {
            let counts = ends[from].on_datagram(true, 60);
            if arrives {
                ends[to].on_arrival(true, 60);
                ends[to].on_link(true, Some(counts), None);
            }
        }
    }

    #[test]
    fn both_ends_learn_what_a_link_loses() {
        let (near, far) = (Monitor::default(), Monitor::default());
        let start = near.stats().links[1];
        assert_eq!(start.sent.loss_since(&start.sent), None);
        exchange([&near, &far], 99, 79, true);
        let first = near.stats().links[1];
        assert_eq!((first.sent.datagrams, first.sent.bytes), (100, 9960));
        assert_eq!(first.sent.loss_since(&start.sent), Some(0.2));
        assert_eq!(first.received.loss_since(&start.received), Some(0.0));

        // The answer is lost, so this end does not know yet.
        exchange([&near, &far], 99, 49, false);
        let second = near.stats().links[1];
        assert_eq!(second.sent.loss_since(&first.sent), None);
        let got = far.stats().links[1].received;
        assert_eq!((got.compared, got.arrived), (200, 130));

        // Then it learns about both periods, and that an answer was lost.
        exchange([&near, &far], 99, 99, true);
        let third = near.stats().links[1];
        assert_eq!(third.sent.loss_since(&first.sent), Some(0.25));
        assert_eq!(third.received.loss_since(&first.received), Some(0.5));
        assert_eq!(near.stats().links[0], LinkStats::default());
    }

    #[test]
    fn overtaken_and_impossible_counts_do_no_harm() {
        let monitor = Monitor::default();
        let told = |sent, seen, arrived| {
            let counts = LinkCounts {
                sent,
                seen,
                arrived,
            };
            monitor.on_link(false, Some(counts), None);
            monitor.stats().links[0]
        };
        let before = told(10, 10, 8);
        assert_eq!(told(9, 9, 1), before);
        // More than were sent, as some were on their way at first.
        let after = told(u64::MAX, u64::MAX, u64::MAX);
        assert_eq!(after.sent.loss_since(&before.sent), Some(0.0));
        assert_eq!(before.sent.loss_since(&after.sent), None);
        // An earlier version counts nothing.
        monitor.on_link(false, None, Some(Duration::from_millis(5)));
        assert_eq!(monitor.stats().links[0].sent, after.sent);
    }
}
