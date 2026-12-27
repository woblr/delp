//! Tells a receiver that has left from one that nobody can reach just now.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::time::Duration;

use crate::policy::ReceiverId;

/// Finds receivers that no longer answer coded packets while others do, for
/// applications with their own I/O.  `FecSender::forget_silent_after` does this for the
/// async transport.
///
/// With [`AllAckPolicy`](crate::AllAckPolicy) and
/// [`BackpressureMode::Reject`](crate::BackpressureMode::Reject), a receiver that leaves
/// without a word otherwise holds up the others for good as soon as the window is full.
///
/// Only the time in which others answer coded packets counts, and at least 16 answers.
/// So nobody is taken for gone because the sender itself was cut off for a while or had
/// nothing to say, nor the only receiver there is, nor one that was never heard from.
/// The receivers have to answer coded packets even if they have nothing new to report,
/// with [`Decoder::report`](crate::Decoder::report).
///
/// ```
/// # use core::time::Duration;
/// # use delp::policy::{AllAckPolicy, ConstantFecRate, NoCongestionControl, ReceiverId};
/// # use delp::silence::Silence;
/// # use delp::wire::feedback::FeedbackPacket;
/// # type Encoder = delp::Encoder<AllAckPolicy, NoCongestionControl, ConstantFecRate>;
/// // For each coded packet that is sent, call `silence.on_ask()`.
/// fn on_feedback(
///     encoder: &mut Encoder,
///     silence: &mut Silence,
///     from: ReceiverId,
///     feedback: &FeedbackPacket,
///     now: Duration,
/// ) {
///     encoder.handle_feedback(from, feedback);
///     for gone in silence.on_feedback(from, now) {
///         encoder.remove_receiver(gone);
///     }
/// }
/// ```
#[derive(Debug)]
pub struct Silence {
    limit: Duration,
    clock: Duration,
    /// When the clock was last set, in real time.
    set_at: Duration,
    /// Whether a coded packet was sent since then.
    asked: bool,
    /// What the clock showed when each receiver was last heard from.
    heard: BTreeMap<ReceiverId, Duration>,
}

impl Silence {
    /// Answers it takes at least until a receiver is taken for gone.
    const MIN_ANSWERS: u32 = 16;

    /// `limit` should be as long as the longest outage of a single receiver to get over,
    /// and several times the longest round trip plus the time that receivers take to
    /// answer.  One that comes back later is counted again from its next feedback on, but
    /// may have missed symbols for good.
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            clock: Duration::ZERO,
            set_at: Duration::ZERO,
            asked: false,
            heard: BTreeMap::new(),
        }
    }

    /// A coded packet was sent, which every receiver answers.
    pub fn on_ask(&mut self) {
        self.asked = true;
    }

    /// Feedback has come from this receiver.  Returns those that have been silent for
    /// too long, and forgets them.
    pub fn on_feedback(&mut self, from: ReceiverId, now: Duration) -> Vec<ReceiverId> {
        if self.asked {
            self.asked = false;
            // A longer time says no more than that one question was answered.
            let since = now.saturating_sub(self.set_at);
            self.clock += since.min(self.limit / Self::MIN_ANSWERS);
            self.set_at = now;
        }
        self.heard.insert(from, self.clock);
        let is_gone = |heard: Duration| heard < self.clock && self.clock - heard >= self.limit;
        let gone = self.heard.iter().filter(|(_, &heard)| is_gone(heard));
        let gone: Vec<_> = gone.map(|(&id, _)| id).collect();
        for id in &gone {
            self.heard.remove(id);
        }
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Receivers 1 and 2 have answered at 0 ms; from then on only 1 does, every `step`.
    /// Returns when 2 is found to be gone.
    fn gone_after(step: Duration, asks: bool) -> Option<Duration> {
        let mut silence = Silence::new(800 * MS);
        for id in [1, 2] {
            assert!(silence.on_feedback(id, Duration::ZERO).is_empty());
        }
        (1..=1000).map(|n| step * n).find(|&now| {
            if asks {
                silence.on_ask();
            }
            let gone = silence.on_feedback(1, now);
            assert!(gone.is_empty() || gone == [2]);
            !gone.is_empty()
        })
    }

    #[test]
    fn one_that_is_silent_while_another_answers_is_gone() {
        assert_eq!(gone_after(10 * MS, true), Some(800 * MS));
        // 16 answers.
        assert_eq!(gone_after(1000 * MS, true), Some(16_000 * MS));
        // Nothing asked it to say anything.
        assert_eq!(gone_after(10 * MS, false), None);
    }

    #[test]
    fn silence_of_all_says_nothing_about_one() {
        let mut silence = Silence::new(800 * MS);
        for id in [1, 2, 3] {
            assert!(silence.on_feedback(id, id as u32 * MS).is_empty());
        }
        // Ten seconds of unanswered questions, then all are back, one by one.
        silence.on_ask();
        for (id, at) in [(3, 10_000), (1, 10_020), (3, 10_040), (2, 10_060)] {
            silence.on_ask();
            assert!(silence.on_feedback(id, at * MS).is_empty());
        }
    }

    /// Nobody else could tell whether it has left.
    #[test]
    fn the_only_one_is_never_gone() {
        let mut silence = Silence::new(Duration::ZERO);
        for n in 0..100 {
            silence.on_ask();
            assert!(silence.on_feedback(1, n * 1000 * MS).is_empty());
        }
    }
}
