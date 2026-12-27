//! [`TwoLinks`] — which of two links between the same ends each packet takes.

mod balance;

use alloc::collections::VecDeque;
use core::time::Duration;

use crate::policy::SourceSymbolId;
use crate::wire::FeedbackPacket;
use balance::Balance;

/// How long to wait for an acknowledgement before anything was acknowledged.
const FIRST_PATIENCE: Duration = Duration::from_secs(1);

/// How a sender uses two links, for example Wi-Fi and a mobile network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Spread {
    /// Symbols take one link until one of them is lost or nothing is heard of them,
    /// and then the other.  Coded packets take the link that symbols do not take,
    /// unless symbols have just left it.  Takes hardly more packets than a single
    /// link.
    #[default]
    Switch,
    /// Symbols take the links in turn while both are good.  Once one of them loses
    /// something, is much slower or loses much more than the other, they take that
    /// one, except for a few that show when both are good again.  A burst of losses
    /// then only takes half of the symbols, for about as many packets as with
    /// `Switch`.  If the links are not equally fast, it prefers the faster one, which
    /// can take more packets when that one loses more.
    Balance,
    /// Every packet takes both links.  Loses the least, for twice the packets.
    Duplicate,
}

/// The way of one packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    First,
    Second,
    Both,
}

impl Via {
    fn one(second: bool) -> Self {
        if second {
            Self::Second
        } else {
            Self::First
        }
    }
}

/// Chooses between two links to one receiver.
///
/// Ask [`symbol`](Self::symbol) or [`coded`](Self::coded) for the way of each packet
/// that is about to be sent, and report each feedback packet with
/// [`on_feedback`](Self::on_feedback).  The receiver should send its feedback over
/// both links, as it is small and the sender depends on it.
///
/// There is no I/O in here, and the time is that of any clock that only goes
/// forward.  `DelpSession::add_link` in the async transport does all of this by
/// itself.
#[derive(Debug)]
pub struct TwoLinks {
    spread: Spread,
    /// Symbols take the second link.
    on_second: bool,
    /// Coded packets take the same link as symbols until then, as the other one
    /// has just failed.
    avoid_until: Duration,
    /// Symbols sent over the present link that are not acknowledged, and when.
    sent: VecDeque<(SourceSymbolId, Duration)>,
    /// Shortest time from sending a symbol to its acknowledgement.
    min_rtt: Option<Duration>,
    /// How long acknowledgements take at most, including the time that the
    /// receiver waits before it sends one.  Forgets slowly.
    answer_time: Option<Duration>,
    /// When `answer_time` was last updated.
    learned: Duration,
    /// Decides with [`Spread::Balance`].
    balance: Balance,
    /// How often a link has given cause for doubt.
    doubts: u32,
}

impl Default for TwoLinks {
    fn default() -> Self {
        Self::new(Spread::default())
    }
}

impl TwoLinks {
    /// Symbols remembered at most.  Without feedback nothing else removes them.
    const MAX_TIMED: usize = 2048;
    /// In the order of the time after which `answer_time` is forgotten.
    const MEMORY: Duration = Duration::from_secs(10);
    /// Longest time for which coded packets avoid a link after it was silent.
    const MAX_AVOID: Duration = Duration::from_millis(200);
    /// Time between symbols from which they count as far apart.
    const FAR_APART: Duration = Duration::from_millis(8);
    const MIN_PATIENCE: Duration = Duration::from_millis(20);

    pub fn new(spread: Spread) -> Self {
        Self {
            spread,
            on_second: false,
            avoid_until: Duration::ZERO,
            sent: VecDeque::new(),
            min_rtt: None,
            answer_time: None,
            learned: Duration::ZERO,
            balance: Balance::default(),
            doubts: 0,
        }
    }

    pub fn spread(&self) -> Spread {
        self.spread
    }

    /// Whether symbols take the second link at present.  With [`Spread::Balance`],
    /// whether the latest one did.
    pub fn on_second(&self) -> bool {
        self.on_second
    }

    /// Changes whenever a link has lost something or was silent, so that it may have
    /// failed.
    #[cfg(feature = "async")]
    pub(crate) fn doubts(&self) -> u32 {
        self.doubts
    }

    /// Call this when packets are sent without asking, for example as only one link
    /// is there.  What is on its way then says nothing about the links.
    pub fn forget(&mut self) {
        self.sent.clear();
        self.balance.forget();
    }

    /// The way of symbol `id`, which is sent now.
    pub fn symbol(&mut self, id: SourceSymbolId, now: Duration) -> Via {
        match self.spread {
            Spread::Duplicate => return Via::Both,
            Spread::Balance => {
                self.on_second = self.balance.symbol(id, self.on_second, now);
                return Via::one(self.on_second);
            }
            Spread::Switch => {}
        }
        let waiting = self.sent.front().map(|&(_, at)| now.saturating_sub(at));
        if let Some(time) = waiting.filter(|&time| time > self.patience()) {
            // The other link may just be slower, so be more patient next time.
            self.answer_time = Some((time + time / 4).min(FIRST_PATIENCE));
            // Symbols that are far apart have their repair sent between them, which
            // is worth more on a link of its own.
            if time < Self::FAR_APART * self.sent.len() as u32 {
                self.avoid_until = now + (self.patience() * 2).min(Self::MAX_AVOID);
            }
            self.switch();
        }
        if self.sent.len() >= Self::MAX_TIMED {
            self.sent.pop_front();
        }
        self.sent.push_back((id, now));
        Via::one(self.on_second)
    }

    /// The way of a coded packet that is sent now.
    pub fn coded(&self, now: Duration) -> Via {
        match self.spread {
            Spread::Duplicate => Via::Both,
            Spread::Balance => Via::one(self.balance.coded(self.on_second)),
            Spread::Switch => Via::one(self.on_second != (now >= self.avoid_until)),
        }
    }

    /// Learn from the acknowledgements which link loses packets.
    pub fn on_feedback(&mut self, feedback: &FeedbackPacket, now: Duration) {
        let high = feedback.acked_ids().last();
        let Some(high) = high.or(feedback.first_src_id.checked_sub(1)) else {
            return;
        };
        if self.spread == Spread::Balance {
            if self.balance.on_feedback(feedback, high, now) {
                self.doubts = self.doubts.wrapping_add(1);
            }
            return;
        }
        let known = self.sent.partition_point(|&(id, _)| id <= high);
        let Some(&(newest, newest_at)) = known.checked_sub(1).and_then(|i| self.sent.get(i)) else {
            return;
        };
        let oldest_at = self.sent[0].1;
        let mut missing = VecDeque::new();
        for (id, at) in self.sent.drain(..known) {
            if id >= feedback.first_src_id && !feedback.is_acked(id) {
                missing.push_back((id, at));
            }
        }
        if newest == high {
            let rtt = now.saturating_sub(newest_at);
            self.min_rtt = Some(self.min_rtt.map_or(rtt, |min| min.min(rtt)));
        }
        if missing.is_empty() {
            let time = now.saturating_sub(oldest_at);
            // Not by the number of reports: the receiver sends many while it misses
            // something, and few afterwards.
            let elapsed = now.saturating_sub(self.learned);
            self.learned = now;
            let kept = Self::MEMORY.saturating_sub(elapsed).as_secs_f64();
            let before = self.answer_time.unwrap_or_default();
            let before = before.mul_f64(kept / Self::MEMORY.as_secs_f64());
            // More than that is more likely to be a pause of the sender.
            self.answer_time = Some(time.max(before).min(FIRST_PATIENCE));
            return;
        }
        // One that was only overtaken may still come.
        let late = self.min_rtt.unwrap_or_default() / 8;
        if missing.iter().any(|&(_, at)| at + late < newest_at) {
            self.switch();
            return;
        }
        while let Some(symbol) = missing.pop_back() {
            self.sent.push_front(symbol);
        }
    }

    /// How long to wait for the acknowledgement of a symbol.
    fn patience(&self) -> Duration {
        self.answer_time.map_or(FIRST_PATIENCE, |time| {
            (time + time / 8).max(Self::MIN_PATIENCE)
        })
    }

    fn switch(&mut self) {
        self.on_second = !self.on_second;
        self.doubts = self.doubts.wrapping_add(1);
        // What was sent before says nothing about the other link.
        self.sent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Everything below `first` has arrived, and what is in `above`.
    fn feedback(first: u32, above: &[u32]) -> FeedbackPacket {
        FeedbackPacket::build(first, 0, 0, 0.0, above)
    }

    /// Has sent symbols 0 to 99 over the first link, one per millisecond, and learned
    /// that acknowledgements take up to 60 ms.  It is 160 ms now.
    fn settled() -> TwoLinks {
        let mut links = TwoLinks::default();
        for id in 0..100 {
            assert_eq!(links.symbol(id, ms(id.into())), Via::First);
            assert_eq!(links.coded(ms(id.into())), Via::Second);
        }
        for i in 1..=10 {
            links.on_feedback(&feedback(10 * i, &[]), ms(u64::from(i) * 10 + 50));
        }
        links
    }

    #[test]
    fn a_loss_changes_the_link() {
        let mut links = settled();
        for id in 100..120 {
            assert_eq!(links.symbol(id, ms(id.into())), Via::First);
        }
        // Too close together to tell a loss from a detour.
        links.on_feedback(&feedback(105, &[106]), ms(170));
        assert!(!links.on_second());
        links.on_feedback(&feedback(105, &[106, 119]), ms(171));
        assert!(links.on_second());
        assert_eq!(links.symbol(120, ms(172)), Via::Second);
        // The other link has not failed altogether.
        assert_eq!(links.coded(ms(172)), Via::First);
        // Those before say nothing about this one.
        links.on_feedback(&feedback(105, &[106, 118, 119]), ms(173));
        assert!(links.on_second());
    }

    #[test]
    fn silence_changes_the_link_for_everything() {
        let mut links = settled();
        for id in 100..160 {
            assert_eq!(links.symbol(id, ms(u64::from(id) + 100)), Via::First);
        }
        assert_eq!(links.symbol(160, ms(275)), Via::Second);
        assert_eq!(links.coded(ms(275)), Via::Second);
        assert_eq!(links.coded(ms(1000)), Via::First);
    }

    /// A slower one takes longer to answer, which is no reason to leave it.
    #[test]
    fn silence_teaches_patience() {
        let mut links = settled();
        let mut changes = Vec::new();
        for (id, now) in (100..).zip(200..5000) {
            let before = links.on_second();
            links.symbol(id, ms(now));
            if links.on_second() != before {
                changes.push(now);
            }
        }
        let gaps: Vec<_> = changes.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.len() > 3 && gaps.windows(2).all(|w| w[0] <= w[1]));
        assert!(links.patience() <= ms(1125));
    }

    #[test]
    fn where_symbols_are_sparse_repair_keeps_its_own_link() {
        let mut links = settled();
        for id in 100..104 {
            links.symbol(id, ms(200 + u64::from(id - 100) * 30));
        }
        assert!(links.on_second());
        assert_eq!(links.coded(ms(290)), Via::First);
    }

    #[test]
    fn what_was_sent_without_asking_is_forgotten() {
        let mut links = settled();
        links.symbol(100, ms(200));
        links.forget();
        assert_eq!(links.symbol(500, ms(9000)), Via::First);
    }

    #[test]
    fn duplicates_take_both() {
        let mut links = TwoLinks::new(Spread::Duplicate);
        assert_eq!(links.symbol(0, ms(0)), Via::Both);
        assert_eq!(links.symbol(1, ms(9000)), Via::Both);
        assert_eq!(links.coded(ms(9000)), Via::Both);
    }
}
