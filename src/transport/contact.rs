//! [`Contact`] — whether the other end of a session is still there.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

/// Tells how long nothing has come from the other end of a session, and whether it
/// still gets what is sent to it.
///
/// Made by [`FecSender::contact`](super::FecSender::contact).  It can be cloned
/// and used while the halves of the session are busy elsewhere, for example to
/// begin a new session as soon as this one seems to be dead.  Only counts what the
/// halves have read, so both, or a [`Listener`](super::Listener), must be running.
///
/// If the ends share a key, only datagrams that the other end sealed count.
/// Without one, any from anywhere does.
#[derive(Debug, Clone)]
pub struct Contact(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    epoch: Instant,
    /// Microseconds since `epoch`.
    heard: AtomicU64,
    /// The same, for feedback.
    answered: AtomicU64,
    /// The same, plus one.  0 if nothing is waiting for an answer.
    asked: AtomicU64,
}

impl Contact {
    pub(super) fn new() -> Self {
        Self(Arc::new(Inner {
            epoch: Instant::now(),
            heard: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            asked: AtomicU64::new(0),
        }))
    }

    fn now(&self) -> u64 {
        self.0.epoch.elapsed().as_micros() as u64
    }

    fn since(&self, micros: u64) -> Duration {
        Duration::from_micros(self.now().saturating_sub(micros))
    }

    /// A datagram has come from the other end.  Only feedback shows that this
    /// end can reach the other one, too.
    pub(super) fn on_heard(&self, is_feedback: bool) {
        let now = self.now();
        self.0.heard.store(now, Ordering::Relaxed);
        if is_feedback {
            self.0.answered.store(now, Ordering::Relaxed);
            self.0.asked.store(0, Ordering::Relaxed);
        }
    }

    /// Something was sent that the other end answers at once.
    pub(super) fn on_ask(&self) {
        if self.0.asked.load(Ordering::Relaxed) == 0 {
            self.0.asked.store(self.now() + 1, Ordering::Relaxed);
        }
    }

    /// How long ago the last datagram came, or the session began.
    ///
    /// This may just mean that the other end had nothing to say.
    pub fn quiet(&self) -> Duration {
        self.since(self.0.heard.load(Ordering::Relaxed))
    }

    /// How long ago the last feedback came, or the session began.
    ///
    /// Without losses, feedback may be rare: see [`Self::unanswered`].
    pub fn since_answer(&self) -> Duration {
        self.since(self.0.answered.load(Ordering::Relaxed))
    }

    /// How long ago the first coded packet was sent since the last feedback came,
    /// `None` if there was no such packet.
    ///
    /// [`FecReceiver`](super::FecReceiver) answers each coded packet within 10 ms
    /// by default, or a little later with
    /// [`calm_feedback_interval`](super::FecReceiver::calm_feedback_interval), so if this takes much longer than a round trip, either end is
    /// cut off, or the other one has been restarted.  Packets get lost, too: keep
    /// sending some before drawing conclusions.
    pub fn unanswered(&self) -> Option<Duration> {
        let asked = self.0.asked.load(Ordering::Relaxed).checked_sub(1)?;
        Some(self.since(asked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn counts_from_the_first_question() {
        let contact = Contact::new();
        let ms = Duration::from_millis;
        assert_eq!(contact.unanswered(), None);
        contact.on_ask();
        advance(ms(30)).await;
        contact.on_ask();
        advance(ms(20)).await;
        assert_eq!(contact.unanswered(), Some(ms(50)));
        assert_eq!(contact.quiet(), ms(50));

        // Data does not show that the other end gets anything.
        contact.clone().on_heard(false);
        assert_eq!(contact.quiet(), ms(0));
        assert_eq!(contact.since_answer(), ms(50));
        assert_eq!(contact.unanswered(), Some(ms(50)));

        contact.clone().on_heard(true);
        advance(ms(5)).await;
        assert_eq!(contact.unanswered(), None);
        assert_eq!(contact.quiet(), ms(5));
        contact.on_ask();
        advance(ms(5)).await;
        assert_eq!(contact.unanswered(), Some(ms(5)));
        assert_eq!(contact.quiet(), ms(10));
        assert_eq!(contact.since_answer(), ms(10));
    }
}
