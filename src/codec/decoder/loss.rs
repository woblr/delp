//! Tells symbols that are lost from those that are only late.

use alloc::collections::BTreeMap;
use core::time::Duration;

use crate::policy::SourceSymbolId;

/// Estimates the channel loss rate from gaps in the source ID sequence.
///
/// Coded packets are left out: their IDs wrap, so a lost one leaves no trace.
///
/// Where packets overtake each other, a gap does not mean a loss.  How long the
/// late ones took to come tells how long to wait: until it is no longer much more
/// likely that a symbol still comes than that it is lost.  Without reordering that
/// is at once.
#[derive(Debug, Default)]
pub(super) struct LossTracker {
    received: u64,
    /// Symbols that have arrived or are taken for lost.
    expected: u64,
    /// One past the highest source ID seen.
    next_expected: SourceSymbolId,
    /// Symbols that may still come, and when a later one arrived first.
    waiting: BTreeMap<SourceSymbolId, Duration>,
    /// The same for those taken for lost not long ago.
    lost: BTreeMap<SourceSymbolId, Duration>,
    lateness: Lateness,
    /// How long to wait for a symbol.
    patience: Duration,
}

impl LossTracker {
    /// Once this many symbols are accounted for, all counters are halved so
    /// that the estimate follows the current state of the channel.
    const WINDOW: u64 = 1024;
    /// Longest jump in the ID sequence counted as loss.
    const MAX_GAP: u32 = 1000;
    /// How much more likely.  One repair packet too many costs little compared to
    /// one that is sent too late.
    const ODDS: u64 = 16;
    /// Symbols later than this are not recognised as late.
    const MEMORY: Duration = Duration::from_secs(2);

    /// A source packet has arrived.  Without a clock, `now` is always the same,
    /// and symbols are never waited for.
    pub fn on_source(&mut self, id: SourceSymbolId, now: Duration) {
        let next = id.saturating_add(1);
        if next > self.next_expected {
            let first = self.next_expected.max(id.saturating_sub(Self::MAX_GAP - 1));
            self.waiting.extend((first..id).map(|id| (id, now)));
            self.next_expected = next;
            self.expected += 1;
            self.received += 1;
        } else if let Some(since) = self.waiting.remove(&id) {
            self.expected += 1;
            self.received += 1;
            self.on_late(now.saturating_sub(since));
        } else if let Some(since) = self.lost.remove(&id) {
            self.received += 1;
            self.on_late(now.saturating_sub(since));
        }
        self.settle(now);
        if self.expected >= Self::WINDOW {
            self.expected /= 2;
            self.received /= 2;
            self.lateness.halve();
            self.update_patience();
        }
    }

    /// Take symbols for lost that have not come for too long as of `now`.
    pub fn settle(&mut self, now: Duration) {
        // Those with higher IDs were overtaken later, if not at the same time.
        while let Some(first) = self.waiting.first_entry() {
            if now.saturating_sub(*first.get()) < self.patience {
                break;
            }
            let (id, since) = first.remove_entry();
            self.lost.insert(id, since);
            self.expected += 1;
            self.update_patience();
        }
        while let Some(first) = self.lost.first_entry() {
            if now.saturating_sub(*first.get()) < Self::MEMORY
                && self.next_expected - *first.key() <= 2 * Self::MAX_GAP
            {
                break;
            }
            first.remove();
        }
    }

    pub fn loss_rate(&self) -> f64 {
        if self.expected == 0 {
            return 0.0;
        }
        self.lost() as f64 / self.expected as f64
    }

    /// Symbols that are not here but may still come, in ascending order, and when
    /// each will be taken for lost.
    pub fn waiting(&self) -> impl Iterator<Item = (SourceSymbolId, Duration)> + '_ {
        let until = |(&id, since): (&_, &Duration)| (id, since.saturating_add(self.patience));
        self.waiting.iter().map(until)
    }

    /// How long symbols after this one have been arriving without it.  Not much more
    /// than [`Self::MEMORY`] is remembered.
    pub fn missing_for(&self, id: SourceSymbolId, now: Duration) -> Duration {
        match self.waiting.get(&id).or_else(|| self.lost.get(&id)) {
            Some(&since) => now.saturating_sub(since),
            None if id < self.next_expected => Self::MEMORY,
            None => Duration::ZERO,
        }
    }

    fn lost(&self) -> u64 {
        self.expected.saturating_sub(self.received)
    }

    fn on_late(&mut self, by: Duration) {
        self.lateness.add(by);
        self.update_patience();
    }

    fn update_patience(&mut self) {
        // One more, so that a few stragglers do not hold up repair.
        let count = Self::ODDS * (self.lost() + 1);
        self.patience = self.lateness.exceeded_by(count);
    }
}

/// How late symbols came, counted in ranges of time.
#[derive(Debug)]
struct Lateness([u16; Self::RANGES]);

impl Default for Lateness {
    fn default() -> Self {
        Self([0; Self::RANGES])
    }
}

impl Lateness {
    /// Four for each power of two, in microseconds, up to 4 s.
    const RANGES: usize = 88;

    fn add(&mut self, by: Duration) {
        let us = by.as_micros().min(u128::from(u32::MAX)) as u32;
        // Nothing to wait for.
        if us == 0 {
            return;
        }
        let log = us.ilog2() as usize;
        let quarter = ((u64::from(us) << 2) >> log) as usize & 3;
        let range = (4 * log + quarter).min(Self::RANGES - 1);
        self.0[range] = self.0[range].saturating_add(1);
    }

    /// The end of a range.
    fn end(range: usize) -> Duration {
        let us = ((5 + range as u64 % 4) << (range / 4)).div_ceil(4);
        Duration::from_micros(us)
    }

    /// The shortest time that at most `count` symbols exceeded.
    fn exceeded_by(&self, count: u64) -> Duration {
        let mut later = 0;
        for (range, &n) in self.0.iter().enumerate().rev() {
            later += u64::from(n);
            if later > count {
                return Self::end(range);
            }
        }
        Duration::ZERO
    }

    fn halve(&mut self) {
        for n in &mut self.0 {
            *n /= 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn ranges_contain_what_is_counted_in_them() {
        for us in (1..5000).chain([1 << 20, 3_999_999]) {
            let mut lateness = Lateness::default();
            lateness.add(Duration::from_micros(us));
            let end = lateness.exceeded_by(0).as_micros() as u64;
            assert!(us <= end && end <= us + us / 4 + 1, "{us} µs, end {end} µs");
            assert_eq!(lateness.exceeded_by(1), Duration::ZERO);
        }
        let mut lateness = Lateness::default();
        lateness.add(Duration::ZERO);
        assert_eq!(lateness.exceeded_by(0), Duration::ZERO);
        lateness.add(Duration::MAX);
        assert!(lateness.exceeded_by(0) >= Duration::from_secs(4));
    }

    /// As it was before there was a clock.
    #[test]
    fn without_reordering_a_gap_is_a_loss_at_once() {
        let mut loss = LossTracker::default();
        for id in (0..500).filter(|id| id % 10 != 5) {
            loss.on_source(id, id * MS);
            assert_eq!(loss.waiting().count(), 0);
        }
        assert!((loss.loss_rate() - 0.1).abs() < 0.01);
    }

    /// Every fourth symbol comes 6 ms late, and one in `lost` of the others not
    /// at all.
    fn reordered(lost: u32) -> LossTracker {
        let mut loss = LossTracker::default();
        for t in 0..5000 {
            if t % 4 != 0 && t % lost != 1 {
                loss.on_source(t, t * MS);
            }
            if t % 4 == 2 && t >= 6 {
                loss.on_source(t - 6, t * MS);
            }
        }
        loss
    }

    #[test]
    fn late_symbols_are_not_lost() {
        let loss = reordered(u32::MAX);
        // Halving the counters rounds.
        assert!(loss.lost() <= 1);
        let waiting: Vec<_> = loss.waiting().map(|(id, _)| id).collect();
        assert_eq!(waiting, [4996]);
    }

    #[test]
    fn lost_symbols_are_still_noticed() {
        let mut loss = reordered(500);
        assert!((0.0005..0.006).contains(&loss.loss_rate()));
        let (id, until) = loss.waiting().last().unwrap();
        let since = Duration::from_millis(u64::from(id) + 1);
        assert!((5 * MS..=7 * MS).contains(&(until - since)));
        loss.settle(until - MS / 10);
        assert!(loss.waiting().any(|(other, _)| other == id));
        loss.settle(until);
        assert_eq!(loss.waiting().count(), 0);
    }

    /// Once packets arrive in order again.
    #[test]
    fn patience_does_not_last() {
        let mut loss = reordered(u32::MAX);
        assert!(loss.patience > Duration::ZERO);
        for id in 5000..20_000 {
            loss.on_source(id, id * MS);
        }
        assert_eq!(loss.patience, Duration::ZERO);
    }

    #[test]
    fn hostile_ids_do_not_take_up_memory() {
        let mut loss = LossTracker::default();
        for i in 1..5000u32 {
            loss.on_source(i.wrapping_mul(0x9E37_79B9), i * MS);
            loss.on_source(i * 800_000, i * MS);
            assert!(loss.waiting.len() + loss.lost.len() <= 5000);
        }
        loss.on_source(u32::MAX, Duration::MAX);
    }
}
