//! Puts off feedback, so that one packet says what several would have.

use core::time::Duration;

/// Decides when a receiver that waits before it reports does so.
///
/// Most of what is missing for a moment is repaired by a coded packet that is
/// already on its way.  With many receivers the reports on it add up to more packets
/// than the data takes.
#[derive(Debug)]
pub(super) struct Gather {
    /// Longest wait while something is missing.
    max: Duration,
    random: u64,
    /// When to report if something is still missing by then.
    if_missing: Option<Duration>,
    /// When to report in any case.
    anyway: Option<Duration>,
    /// The sender has not been told of this receiver yet.
    unknown: bool,
}

impl Gather {
    /// Multiples of `max` after which a report is sent in any case: between this and
    /// twice as much.
    const PUT_OFF: u32 = 4;

    pub fn new(max: Duration, seed: u64) -> Self {
        Self {
            max,
            random: seed,
            if_missing: None,
            anyway: None,
            unknown: true,
        }
    }

    /// A report is wanted, and it would take `needed` coded packets to recover all
    /// that is missing.  The more it takes the sooner, because the redundancy sent
    /// anyway will not be enough.
    ///
    /// The first report must not wait: until then the sender does not keep symbols for
    /// this receiver.
    pub fn request(&mut self, needed: u32, now: Duration) {
        if self.unknown {
            self.anyway = Some(now);
            return;
        }
        if self.anyway.is_none() {
            let least = self.max.saturating_mul(Self::PUT_OFF);
            let wait = least.saturating_add(self.up_to(least));
            self.anyway = Some(now.saturating_add(wait));
        }
        if needed > 0 && self.if_missing.is_none() {
            let wait = self.up_to(self.max / needed);
            self.if_missing = Some(now.saturating_add(wait));
        }
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        [self.if_missing, self.anyway].into_iter().flatten().min()
    }

    /// Whether to report now.
    pub fn is_due(&mut self, missing: bool, now: Duration) -> bool {
        if self.anyway.is_some_and(|at| at <= now) {
            return true;
        }
        self.if_missing.take_if(|at| *at <= now).is_some() && missing
    }

    /// A report was sent.
    pub fn on_report(&mut self) {
        self.if_missing = None;
        self.anyway = None;
        self.unknown = false;
    }

    /// A random time, so that receivers do not all report at once.
    fn up_to(&mut self, limit: Duration) -> Duration {
        // SplitMix64.
        self.random = self.random.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.random;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let limit = u64::try_from(limit.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(((u128::from(limit) * u128::from(z)) >> 64) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn waits_as_long_as_it_should() {
        let mut earliest = [Duration::MAX; 5];
        let mut latest = [Duration::ZERO; 5];
        for seed in 0..1000 {
            for needed in 0..5 {
                let mut gather = Gather::new(12 * MS, seed);
                gather.on_report();
                gather.request(needed, 100 * MS);
                let wait = gather.next_deadline().unwrap() - 100 * MS;
                let i = needed as usize;
                earliest[i] = earliest[i].min(wait);
                latest[i] = latest[i].max(wait);
            }
        }
        assert!(earliest[0] >= 48 * MS && earliest[0] < 49 * MS);
        assert!(latest[0] > 95 * MS && latest[0] <= 96 * MS);
        for needed in 1..5 {
            let most = 12 * MS / needed;
            let i = needed as usize;
            assert!(earliest[i] < most / 50, "{needed}: {earliest:?}");
            assert!(
                latest[i] <= most && latest[i] > most * 49 / 50,
                "{needed}: {latest:?}"
            );
        }
    }

    /// However often what was missing is repaired in time.
    #[test]
    fn puts_off_a_report_but_not_for_ever() {
        let mut gather = Gather::new(10 * MS, 1);
        assert!(!gather.is_due(true, Duration::ZERO));
        gather.request(0, Duration::ZERO);
        assert!(gather.is_due(false, Duration::ZERO));
        gather.on_report();
        let mut reports = Vec::new();
        for now in (0..1000).map(|i| i * MS) {
            if now.as_millis() % 20 == 0 {
                gather.request(1, now);
            }
            if gather.is_due(false, now) {
                gather.on_report();
                reports.push(now);
            }
        }
        assert!((9..=25).contains(&reports.len()), "{reports:?}");

        gather.request(1, 1000 * MS);
        assert!(gather.is_due(true, 1010 * MS));
    }

    #[test]
    fn extreme_waits_do_not_overflow() {
        let mut gather = Gather::new(Duration::MAX, 1);
        gather.on_report();
        gather.request(1, Duration::MAX);
        assert_eq!(gather.next_deadline(), Some(Duration::MAX));
        let mut gather = Gather::new(Duration::ZERO, 1);
        gather.on_report();
        gather.request(3, MS);
        assert!(gather.is_due(true, MS));
    }
}
