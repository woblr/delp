//! `PacedPath` with an encoder and a decoder, in virtual time.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use delp::pace::PacedPath;
use delp::wire::feedback::FeedbackPacket;
use delp::wire::DelpPacket;
use delp::{
    AnyAckPolicy, Decoder, DecoderConfig, DecoderEvent, Encoder, EncoderConfig, EncoderOutput,
    HybridFecRate, LossAwareFeedbackPolicy, NoCongestionControl,
};

const MS: Duration = Duration::from_millis(1);
const ONE_WAY: Duration = Duration::from_millis(25);
const SYMBOLS: u32 = 1000;

fn arrived(link: &mut VecDeque<(Duration, Vec<u8>)>, now: Duration) -> Option<Vec<u8>> {
    link.front().filter(|(at, _)| *at <= now)?;
    link.pop_front().map(|(_, raw)| raw)
}

/// Send a symbol every `every` over a link that is fast but loses packets.
/// Returns the mean time from handing one in to its delivery.
fn stream(every: Duration, loss: f64, seed: u32, paced: bool) -> Duration {
    let mut encoder = Encoder::new(
        EncoderConfig::builder(16)
            .window_capacity(128)
            .build()
            .unwrap(),
        AnyAckPolicy,
        NoCongestionControl,
        HybridFecRate::default(),
    );
    let mut decoder = Decoder::new(
        DecoderConfig::builder(16).build().unwrap(),
        LossAwareFeedbackPolicy::default(),
    );
    let mut rng = seed;
    let mut lost = || {
        rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(rng >> 8) / f64::from(1u32 << 24) < loss
    };
    let t0 = Duration::ZERO;
    let mut path = PacedPath::new(t0);
    let mut waiting = VecDeque::new();
    let (mut forward, mut back) = (VecDeque::new(), VecDeque::new());
    let (mut submitted, mut delivered) = (0, 0);
    let mut latency = Duration::ZERO;
    let mut now = t0;
    while delivered < SYMBOLS {
        now += MS;
        assert!(now - t0 < 4 * every * SYMBOLS, "stuck after {delivered}");
        while let Some(raw) = arrived(&mut back, now) {
            let feedback = FeedbackPacket::parse(&raw).unwrap();
            encoder.handle_feedback(0, &feedback);
            path.on_feedback(&feedback, encoder.window_size(), now);
        }
        // Goes on until the last ones are repaired.
        if now >= t0 + every * submitted {
            let id = encoder.next_source_id();
            for packet in encoder.submit_source(Bytes::from(vec![7; 16])).unwrap() {
                waiting.push_back(match packet {
                    EncoderOutput::Source(raw) => (Some(id), raw),
                    EncoderOutput::Coded(raw) => (None, raw),
                });
            }
            submitted += 1;
        }
        while !waiting.is_empty() && (!paced || path.may_send(now)) {
            let (source, raw) = waiting.pop_front().unwrap();
            path.on_send(source, now);
            if !lost() {
                forward.push_back((now + ONE_WAY, raw));
            }
        }
        while let Some(raw) = arrived(&mut forward, now) {
            let events = match DelpPacket::parse(&raw).unwrap() {
                DelpPacket::Source(packet) => decoder.handle_source(&packet).unwrap(),
                DelpPacket::Coded(packet) => decoder.handle_coded(&packet).unwrap(),
                DelpPacket::Feedback(_) => unreachable!(),
            };
            for event in events {
                match event {
                    DecoderEvent::SourceReady { id, .. } => {
                        latency += now - (t0 + every * id);
                        delivered += 1;
                    }
                    DecoderEvent::SendFeedback(raw) if !lost() => {
                        back.push_back((now + ONE_WAY, raw));
                    }
                    _ => {}
                }
            }
        }
    }
    latency / delivered
}

/// The receiver often reports a packet only when later ones arrive, and the
/// sender never shows how fast the link is.  Neither must hold up repair.
#[test]
fn slow_streams_are_not_delayed() {
    for (every, loss) in [(10, 0.0), (10, 0.05), (30, 0.05), (30, 0.1), (30, 0.2)] {
        let mean = |paced| {
            let runs = (1..=5).map(|seed| stream(every * MS, loss, seed, paced));
            runs.sum::<Duration>() / 5
        };
        let (without, with) = (mean(false), mean(true));
        println!("every {every} ms, loss {loss}: {without:?} -> {with:?}");
        assert!(with < without * 23 / 20, "{without:?} -> {with:?}");
    }
}

/// Without any feedback it goes on, but ever more slowly.
#[test]
fn silence_slows_it_down() {
    let t0 = Duration::ZERO;
    let mut path = PacedPath::new(t0);
    let mut now = t0;
    let mut sent = 0;
    while path.may_send(now) {
        path.on_send(Some(sent), now);
        sent += 1;
        assert!(sent < 1000);
    }
    let mut waits = Vec::new();
    for _ in 0..6 {
        let at = path.next_send();
        assert!(!path.may_send(at - MS / 1000));
        assert!(path.may_send(at));
        waits.push((at - now).as_millis());
        now = at;
        while path.may_send(now) {
            path.on_send(None, now);
        }
    }
    assert_eq!(waits, [100, 200, 400, 800, 1000, 1000]);
}

/// No caller should let that happen, but it must not end in a panic.
#[test]
fn time_that_goes_back_does_no_harm() {
    let mut path = PacedPath::new(1000 * MS);
    let mut decoder = Decoder::new(
        DecoderConfig::builder(16).build().unwrap(),
        LossAwareFeedbackPolicy::default(),
    );
    let mut encoder = Encoder::new(
        EncoderConfig::builder(16).build().unwrap(),
        AnyAckPolicy,
        NoCongestionControl,
        HybridFecRate::default(),
    );
    for i in 0..2000 {
        // Forward by 20 ms and back by 19 in turn, and once by almost all of it.
        let now = match i {
            1000 => MS,
            _ => (1000 + i / 2 + 20 * (i % 2)) * MS,
        };
        let id = encoder.next_source_id();
        for packet in encoder.submit_source(Bytes::from(vec![7; 16])).unwrap() {
            if let EncoderOutput::Source(raw) = packet {
                path.may_send(now);
                path.on_send(Some(id), now);
                let DelpPacket::Source(packet) = DelpPacket::parse(&raw).unwrap() else {
                    unreachable!()
                };
                decoder.handle_source(&packet).unwrap();
            }
        }
        if i % 4 == 0 {
            let feedback = decoder.feedback();
            let feedback = FeedbackPacket::parse(&feedback).unwrap();
            encoder.handle_feedback(0, &feedback);
            let earlier = now.saturating_sub(30 * MS);
            path.on_feedback(&feedback, encoder.window_size(), earlier);
        }
    }
    // Nor does it stop sending.
    let at = path.next_send();
    assert!(at < 3100 * MS, "{at:?}");
    assert!(path.may_send(at));
}
