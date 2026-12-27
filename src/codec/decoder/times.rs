//! Times counted in ranges, for how late symbols come and how long repair takes.

use core::fmt;
use core::time::Duration;

/// Four for each power of two, in microseconds, up to 4 s.
pub(super) const RANGES: usize = 88;

/// The range that `time` is in.  `None` if it is less than a microsecond.
pub(super) fn range(time: Duration) -> Option<usize> {
    let us = time.as_micros().min(u128::from(u32::MAX)) as u32;
    let log = us.checked_ilog2()? as usize;
    let quarter = ((u64::from(us) << 2) >> log) as usize & 3;
    Some((4 * log + quarter).min(RANGES - 1))
}

/// The end of a range.
pub(super) fn end(range: usize) -> Duration {
    let us = ((5 + range as u64 % 4) << (range / 4)).div_ceil(4);
    Duration::from_micros(us)
}

/// For how long recovered symbols were missing, as part of
/// [`DecoderStats`](super::DecoderStats).
///
/// Counts them in ranges of time whose ends are at most a quarter apart, so what it
/// says is up to a quarter off, and always on the side of too long.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RecoveryTimes {
    /// Those that were there before any later symbol was.
    at_once: u32,
    /// There are fewer than 2³² symbols in a session.
    ranges: [u32; RANGES],
}

impl Default for RecoveryTimes {
    fn default() -> Self {
        Self {
            at_once: 0,
            ranges: [0; RANGES],
        }
    }
}

impl RecoveryTimes {
    pub(super) fn add(&mut self, time: Duration) {
        let count = match range(time) {
            Some(range) => &mut self.ranges[range],
            None => &mut self.at_once,
        };
        *count = count.saturating_add(1);
    }

    /// Recovered symbols.
    pub fn count(&self) -> u64 {
        self.counts().map(|(_, n)| u64::from(n)).sum()
    }

    /// The time within which this fraction of the recovered symbols was there, such as
    /// 0.99.  `None` if there are none.
    pub fn quantile(&self, fraction: f64) -> Option<Duration> {
        let wanted = fraction * self.count() as f64;
        let mut sum = 0;
        let mut last = None;
        for (end, n) in self.counts().filter(|&(_, n)| n > 0) {
            sum += u64::from(n);
            last = Some(end);
            if sum as f64 >= wanted {
                break;
            }
        }
        last
    }

    /// How many were recovered within `limit`.  Some that took more than four fifths
    /// of it may be left out.
    pub fn within(&self, limit: Duration) -> u64 {
        let within = self.counts().take_while(|&(end, _)| end <= limit);
        within.map(|(_, n)| u64::from(n)).sum()
    }

    /// Only those that were added since `earlier`, which has to be of the same decoder.
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        let mut new = *self;
        new.at_once = new.at_once.saturating_sub(earlier.at_once);
        for (n, before) in new.ranges.iter_mut().zip(&earlier.ranges) {
            *n = n.saturating_sub(*before);
        }
        new
    }

    /// The end of each range and how many are in it, in ascending order.
    fn counts(&self) -> impl Iterator<Item = (Duration, u32)> + '_ {
        let ranges = self.ranges.iter().enumerate();
        core::iter::once((Duration::ZERO, self.at_once)).chain(ranges.map(|(i, &n)| (end(i), n)))
    }
}

/// The ranges that are not empty, by their ends.
impl fmt::Debug for RecoveryTimes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.counts().filter(|&(_, n)| n > 0))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn quantiles_are_at_most_a_quarter_too_long() {
        let mut times = RecoveryTimes::default();
        assert_eq!(times.quantile(0.5), None);
        for i in 1..=1000 {
            times.add(i * MS);
        }
        assert_eq!(times.count(), 1000);
        for (fraction, exact) in [(0.0, 1), (0.5, 500), (0.9, 900), (0.99, 990), (1.0, 1000)] {
            let time = times.quantile(fraction).unwrap();
            let exact = exact * MS;
            assert!(
                exact <= time && time <= exact * 5 / 4,
                "{fraction}: {time:?}"
            );
        }
        for limit in [1, 10, 100, 333, 1000] {
            let within = times.within(limit * MS);
            let exact = u64::from(limit);
            assert!(
                exact * 4 / 5 <= within + 1 && within <= exact,
                "{limit}: {within}"
            );
        }
        assert_eq!(times.within(2000 * MS), 1000);
    }

    #[test]
    fn those_that_nothing_waited_for_count_as_zero() {
        let mut times = RecoveryTimes::default();
        times.add(Duration::ZERO);
        times.add(Duration::ZERO);
        times.add(Duration::MAX);
        assert_eq!(times.quantile(0.5), Some(Duration::ZERO));
        assert_eq!(times.within(Duration::ZERO), 2);
        assert!(times.quantile(1.0).unwrap() >= Duration::from_secs(4));
        assert_eq!(times.count(), 3);
    }

    #[test]
    fn a_period_is_told_from_what_came_before() {
        let mut times = RecoveryTimes::default();
        (0..100).for_each(|_| times.add(500 * MS));
        let before = times;
        assert_eq!(times.since(&before), RecoveryTimes::default());
        times.add(20 * MS);
        times.add(Duration::ZERO);
        let new = times.since(&before);
        assert_eq!((new.count(), new.within(25 * MS)), (2, 2));
    }
}
