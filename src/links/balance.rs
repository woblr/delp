//! [`Balance`] — spreads symbols over two links for as long as both are good.

use alloc::collections::VecDeque;
use core::time::Duration;

use crate::policy::SourceSymbolId;
use crate::wire::FeedbackPacket;

/// A symbol that is not acknowledged yet.
#[derive(Debug)]
struct Sent {
    id: SourceSymbolId,
    at: Duration,
    second: bool,
    /// Should have been acknowledged by now.
    lost: bool,
    /// How much later symbols that arrived before it over the other link were sent.
    overtaken: Duration,
}

/// What is known about one link.
#[derive(Debug, Default)]
struct Link {
    /// Fraction of the symbols lost of late.
    loss: f64,
    /// Shortest time from sending a symbol to its acknowledgement, in this period of
    /// `Balance::MEMORY` and the one before.
    rtt: Option<Duration>,
    /// The same in this period alone, and when it began.
    recent: Option<Duration>,
    since: Duration,
    /// Mean of `Sent::overtaken` of the latest symbols that arrived.
    lag: Duration,
    /// When the latest lost symbol was sent, until a later one arrives.
    failed: Option<Duration>,
    /// When the latest symbol was sent, and how many took the other link since then.
    tried: Duration,
    skipped: u32,
}

impl Link {
    fn on_time(&mut self, time: Duration, now: Duration) {
        if now.saturating_sub(self.since) > Balance::MEMORY {
            self.rtt = self.recent.take();
            self.since = now;
        }
        let least = |before: Option<Duration>| Some(before.map_or(time, |b| b.min(time)));
        self.recent = least(self.recent);
        self.rtt = least(self.rtt);
    }

    fn count(&mut self, lost: bool) {
        self.loss += (f64::from(u8::from(lost)) - self.loss) / 64.0;
    }

    fn is_slower_than(&self, other: &Self) -> bool {
        let (Some(this), Some(other)) = (self.rtt, other.rtt) else {
            return false;
        };
        // The receiver holds some acknowledgements back, which may be those of one link
        // time and again.  If the way does not take longer, nothing is overtaken.
        let gap = this.saturating_sub(other);
        gap > other / 4 + Duration::from_millis(5) && self.lag > gap / 8
    }

    fn loses_more_than(&self, other: &Self) -> bool {
        self.loss > 3.0 * other.loss + 0.05
    }
}

/// Symbols take the links in turn.  If only one of them is any good, they take that
/// one, except for a few that show when the other one is good again.
#[derive(Debug, Default)]
pub(super) struct Balance {
    sent: VecDeque<Sent>,
    links: [Link; 2],
}

impl Balance {
    /// Symbols remembered at most.
    const MAX_SENT: usize = 2048;
    const MEMORY: Duration = Duration::from_secs(2);
    /// Shortest time between two symbols that try a link which is left out, and
    /// fewest symbols over the other one between them.
    const PAUSE: Duration = Duration::from_millis(20);
    const SKIP: u32 = 8;
    /// The same time for one that is slower and has not lost anything: what takes it
    /// comes late, and passes for lost until then.
    const SLOWER_PAUSE: Duration = Duration::from_millis(200);

    /// The one link to use, or `None` for both.
    fn only(&self) -> Option<bool> {
        let [first, second] = &self.links;
        match (first.failed, second.failed) {
            (None, Some(_)) => return Some(false),
            (Some(_), None) => return Some(true),
            // Either may be the first to work again.
            (Some(_), Some(_)) => return None,
            (None, None) => {}
        }
        if first.is_slower_than(second) {
            Some(true)
        } else if second.is_slower_than(first) {
            Some(false)
        } else if first.loses_more_than(second) {
            Some(true)
        } else if second.loses_more_than(first) {
            Some(false)
        } else {
            None
        }
    }

    /// Whether the symbol takes the second link.  `last` if the one before it did.
    pub(super) fn symbol(&mut self, id: SourceSymbolId, last: bool, now: Duration) -> bool {
        let second = match self.only() {
            None => !last,
            Some(best) => {
                let (best_link, other) = (self.link(best), self.link(!best));
                let pause = if other.failed.is_none() && other.is_slower_than(best_link) {
                    Self::SLOWER_PAUSE
                } else {
                    Self::PAUSE
                };
                let try_other =
                    other.skipped >= Self::SKIP && now.saturating_sub(other.tried) >= pause;
                best != try_other
            }
        };
        self.links[usize::from(!second)].skipped += 1;
        let link = &mut self.links[usize::from(second)];
        link.skipped = 0;
        link.tried = now;
        if self.sent.len() >= Self::MAX_SENT {
            self.sent.pop_front();
        }
        self.sent.push_back(Sent {
            id,
            at: now,
            second,
            lost: false,
            overtaken: Duration::ZERO,
        });
        second
    }

    /// Whether a coded packet takes the second link.  `last` if the latest symbol did.
    pub(super) fn coded(&self, last: bool) -> bool {
        self.only().unwrap_or(!last)
    }

    pub(super) fn forget(&mut self) {
        self.sent.clear();
    }

    /// `high` is the highest symbol that has arrived.  Returns whether a link has
    /// failed that was fine before.
    pub(super) fn on_feedback(
        &mut self,
        feedback: &FeedbackPacket,
        high: SourceSymbolId,
        now: Duration,
    ) -> bool {
        let mut failed = false;
        let known = self.sent.partition_point(|sent| sent.id <= high);
        let mut missing = VecDeque::new();
        // When the latest symbol that has arrived over each link was sent.
        let mut newest = [Duration::ZERO; 2];
        for sent in self.sent.range(..known) {
            if sent.id < feedback.first_src_id || feedback.is_acked(sent.id) {
                newest[usize::from(sent.second)] = sent.at;
            }
        }
        for mut sent in self.sent.drain(..known) {
            let time = now.saturating_sub(sent.at);
            let other_rtt = self.links[usize::from(!sent.second)].rtt;
            let link = &mut self.links[usize::from(sent.second)];
            if sent.id < feedback.first_src_id || feedback.is_acked(sent.id) {
                link.on_time(time, now);
                // Otherwise it was repaired, or the link has become slower.  The
                // next ones will tell.
                if !sent.lost {
                    link.lag = (link.lag * 7 + sent.overtaken) / 8;
                    link.count(false);
                    link.failed = link.failed.filter(|&at| at >= sent.at);
                }
                continue;
            }
            // It may only have been overtaken.
            let due = link.rtt.or(other_rtt).unwrap_or(super::FIRST_PATIENCE);
            if !sent.lost && time > due + due / 4 {
                sent.lost = true;
                link.count(true);
                failed |= link.failed.is_none();
                link.failed = link.failed.max(Some(sent.at));
            }
            let overtaken = newest[usize::from(!sent.second)].saturating_sub(sent.at);
            sent.overtaken = sent.overtaken.max(overtaken);
            missing.push_back(sent);
        }
        while let Some(sent) = missing.pop_back() {
            self.sent.push_front(sent);
        }
        failed
    }

    fn link(&self, second: bool) -> &Link {
        &self.links[usize::from(second)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Two links and a receiver that reports every symbol that arrives, and what it
    /// is missing, as soon as it can.  One symbol per ms.
    struct Net {
        balance: Balance,
        now: u64,
        last: bool,
        arriving: Vec<(u64, u32)>,
        arrived: Vec<bool>,
        failures: u32,
    }

    impl Net {
        fn new() -> Self {
            Self {
                balance: Balance::default(),
                now: 0,
                last: true,
                arriving: Vec::new(),
                arrived: Vec::new(),
                failures: 0,
            }
        }

        /// Sends for `time` ms over links with these round-trip times, `None` if they
        /// do not work.  Lost symbols are never repaired.  Returns how many took each.
        fn run(&mut self, time: u64, rtt: [Option<u64>; 2]) -> [u32; 2] {
            let mut taken = [0; 2];
            for _ in 0..time {
                self.now += 1;
                let now = self.now;
                let ids: Vec<u32> = self
                    .arriving
                    .iter()
                    .filter(|(at, _)| *at <= now)
                    .map(|&(_, id)| id)
                    .collect();
                self.arriving.retain(|(at, _)| *at > now);
                for id in ids {
                    self.arrived[id as usize] = true;
                    let high = self.arrived.iter().rposition(|&a| a).unwrap();
                    // As far back as feedback goes.
                    let first = (0..=high)
                        .find(|&i| !self.arrived[i] && i + 200 > high)
                        .unwrap_or(high + 1);
                    let above: Vec<u32> = (first..=high)
                        .filter(|&i| self.arrived[i])
                        .map(|i| i as u32)
                        .collect();
                    let feedback = FeedbackPacket::build(first as u32, 0, 0, 0.0, &above);
                    let failed = self.balance.on_feedback(&feedback, high as u32, ms(now));
                    self.failures += u32::from(failed);
                }
                let id = self.arrived.len() as u32;
                self.arrived.push(false);
                self.last = self.balance.symbol(id, self.last, ms(now));
                taken[usize::from(self.last)] += 1;
                if let Some(rtt) = rtt[usize::from(self.last)] {
                    self.arriving.push((now + rtt, id));
                }
            }
            taken
        }
    }

    #[test]
    fn good_links_take_turns() {
        let mut net = Net::new();
        assert_eq!(net.run(1000, [Some(50), Some(50)]), [500, 500]);
        assert_eq!(net.failures, 0);
        let mut net = Net::new();
        assert_eq!(net.run(2000, [Some(50), Some(60)]), [1000, 1000]);
        assert_eq!(net.failures, 0);
        // Repair takes the one that the latest symbol did not take.
        assert!(net.balance.coded(false) && !net.balance.coded(true));
    }

    /// Acknowledgements that are held back must not make a link look slower, as it
    /// would then get too few symbols to show that it is not.
    #[test]
    fn late_acknowledgements_do_not_make_a_link_slower() {
        let mut balance = Balance::default();
        let mut last = true;
        for id in 0..100 {
            // Both take 20 ms, and every other symbol is acknowledged at once.
            let at = u64::from(id) * 20;
            last = balance.symbol(id, last, ms(at));
            assert_eq!(last, id % 2 == 1);
            if id % 2 == 1 {
                let feedback = FeedbackPacket::build(id + 1, 0, 0, 0.0, &[]);
                balance.on_feedback(&feedback, id, ms(at + 20));
            }
        }
        assert!(balance.links[0].rtt > balance.links[1].rtt);
    }

    #[test]
    fn a_failed_link_is_only_tried_until_it_works() {
        for dead in [0, 1] {
            let mut net = Net::new();
            net.run(500, [Some(50); 2]);
            let mut rtt = [Some(50); 2];
            rtt[dead] = None;
            // Until the first loss can be known, half of them take it.
            let taken = net.run(1000, rtt)[dead];
            assert!((60..90).contains(&taken), "{taken}");
            assert_eq!(net.failures, 1);
            assert_eq!(net.balance.coded(true), dead == 0);
            assert_eq!(net.balance.coded(false), dead == 0);
            // Learns within a try and a round trip that it works, and then uses it
            // again once the losses are forgotten.
            net.run(6000, [Some(50); 2]);
            assert_eq!(net.run(100, [Some(50); 2]), [50, 50]);
        }
    }

    /// Also from the beginning, when nothing is known about it.
    #[test]
    fn a_link_that_never_works_is_left_out() {
        let mut net = Net::new();
        net.run(200, [Some(50), None]);
        let taken = net.run(1000, [Some(50), None]);
        assert!(taken[1] <= 50, "{taken:?}");
    }

    #[test]
    fn a_much_slower_link_is_hardly_used() {
        let mut net = Net::new();
        net.run(500, [Some(50), Some(120)]);
        let taken = net.run(1000, [Some(50), Some(120)]);
        assert!(taken[1] <= 5, "{taken:?}");
        // It is used at once if the other one fails.
        net.run(200, [None, Some(120)]);
        assert!(net.run(100, [None, Some(120)])[1] >= 90);
    }

    /// All of its symbols seem lost at first, which must not go on forever.
    #[test]
    fn a_link_that_becomes_slower_is_not_taken_for_a_failed_one() {
        let mut net = Net::new();
        net.run(1000, [Some(50); 2]);
        net.run(6000, [Some(100); 2]);
        assert_eq!(net.run(1000, [Some(100); 2]), [500, 500]);
        // And back again.
        net.run(1000, [Some(50); 2]);
        assert_eq!(net.run(1000, [Some(50); 2]), [500, 500]);
    }

    #[test]
    fn a_link_that_loses_much_more_is_hardly_used() {
        let mut net = Net::new();
        net.run(500, [Some(50); 2]);
        for _ in 0..20 {
            net.run(30, [Some(50), None]);
            net.run(70, [Some(50); 2]);
        }
        let mut second = 0;
        for _ in 0..10 {
            second += net.run(30, [Some(50), None])[1];
            second += net.run(70, [Some(50); 2])[1];
        }
        assert!(second < 150, "{second} of 1000");
    }
}
