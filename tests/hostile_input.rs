//! The decoder faces the open network: no datagram may panic it, make it
//! allocate without bound, or make it deliver wrong data.

use bytes::Bytes;
use delp::codec::{DecoderEvent, DefaultDecoder, DefaultEncoder, EncoderOutput};
use delp::config::{BackpressureMode, DecoderConfig, EncoderConfig, Field, MatrixStrategy};
use delp::wire::DelpPacket;
use proptest::prelude::*;

const SYM: usize = 16;

fn sym(i: u32) -> Vec<u8> {
    (0..SYM as u32)
        .map(|b| (i.wrapping_mul(2_654_435_761) >> (b % 24)) as u8 ^ b as u8)
        .collect()
}

fn feed(dec: &mut DefaultDecoder, raw: &[u8]) -> Vec<DecoderEvent> {
    match DelpPacket::parse(raw) {
        Ok(DelpPacket::Source(p)) => dec.handle_source(&p).unwrap_or_default(),
        Ok(DelpPacket::Coded(p)) => dec.handle_coded(&p).unwrap_or_default(),
        Ok(DelpPacket::Feedback(p)) => {
            p.acked_ids().for_each(drop);
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

fn stream(
    n: u32,
    window: usize,
    field: Field,
    strategy: MatrixStrategy,
    altc: bool,
) -> Vec<Vec<u8>> {
    let mut enc = DefaultEncoder::with_defaults(
        EncoderConfig::builder(SYM)
            .window_capacity(window)
            .field(field)
            .matrix_strategy(strategy)
            .fec_rate(1, 1)
            .backpressure(BackpressureMode::EvictOldest)
            .build()
            .unwrap(),
    );
    let mut out = Vec::new();
    for i in 0..n {
        let mut pkts = enc.submit_source(Bytes::from(sym(i))).unwrap();
        if altc {
            pkts.extend(enc.generate_coded_recent(3).unwrap());
        }
        out.extend(pkts.into_iter().map(|p| match p {
            EncoderOutput::Source(b) | EncoderOutput::Coded(b) => b,
        }));
    }
    out
}

fn code() -> impl Strategy<Value = (Field, MatrixStrategy, usize)> {
    prop_oneof![
        Just((Field::Gf2_8, MatrixStrategy::Vandermonde, 12)),
        Just((Field::Gf2_8, MatrixStrategy::Cauchy, 12)),
        Just((Field::Gf2_4, MatrixStrategy::Vandermonde, 12)),
        Just((Field::Gf2_4, MatrixStrategy::Cauchy, 7)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn random_bytes_never_panic(pkts in prop::collection::vec(
        (0u8..4, prop::collection::vec(any::<u8>(), 0..80)), 0..20,
    )) {
        let mut dec = DefaultDecoder::with_defaults(DecoderConfig::builder(SYM).build().unwrap());
        for (ty, mut raw) in pkts {
            // Get past the version and type checks most of the time.
            if raw.len() >= 4 {
                raw[0] = 0x10 | (raw[0] & 0x0F);
                raw[3] = ty;
            }
            feed(&mut dec, &raw);
        }
    }

    #[test]
    fn mutated_packets_never_panic(
        edits in prop::collection::vec((any::<prop::sample::Index>(), 0usize..40, any::<u8>()), 1..40),
        cut in 0usize..60,
    ) {
        let mut pkts = stream(20, 8, Field::Gf2_8, MatrixStrategy::Cauchy, true);
        for (which, at, value) in edits {
            let p = which.get_mut(&mut pkts);
            let at = at % p.len();
            p[at] = value;
        }
        let mut dec = DefaultDecoder::with_defaults(DecoderConfig::builder(SYM).build().unwrap());
        for p in &pkts {
            feed(&mut dec, p);
            feed(&mut dec, &p[..cut.min(p.len())]);
        }
    }

    /// With `max_wait`, no symbol that arrived is held back for longer, and
    /// what is given up on is reported like any other loss.
    #[test]
    fn max_wait_bounds_the_time_symbols_are_held(
        (field, strategy, window) in code(),
        max_wait in 0u64..40,
        lost in prop::collection::vec(prop::bool::weighted(0.3), 120),
        delays in prop::collection::vec(0u64..12, 120),
    ) {
        use std::collections::HashMap;
        use std::time::Duration;

        let mut arrivals: Vec<(u64, Vec<u8>)> = stream(60, window, field, strategy, false)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !lost[*i])
            .map(|(i, p)| (i as u64 + delays[i], p))
            .collect();
        arrivals.sort_by_key(|a| a.0);

        let cfg = DecoderConfig::builder(SYM).field(field).max_wait(Duration::from_secs(max_wait));
        let mut dec = DefaultDecoder::with_defaults(cfg.build().unwrap());
        let mut arrived = HashMap::new();
        let mut expected = 0u32;
        let mut arrivals = arrivals.into_iter().peekable();
        loop {
            let deadline = dec.next_deadline().map(|d| d.as_secs());
            let packet = arrivals.next_if(|a| deadline.is_none_or(|d| a.0 <= d));
            let (now, events) = match (packet, deadline) {
                (Some((now, p)), _) => {
                    dec.set_time(Duration::from_secs(now));
                    if let Ok(DelpPacket::Source(p)) = DelpPacket::parse(&p) {
                        arrived.entry(p.source_symbol_id).or_insert(now);
                    }
                    (now, feed(&mut dec, &p))
                }
                (None, Some(now)) => {
                    let events = dec.handle_timeout(Duration::from_secs(now));
                    prop_assert!(!events.is_empty(), "nothing was due");
                    (now, events)
                }
                (None, None) => break,
            };
            for ev in events {
                match ev {
                    DecoderEvent::SourceReady { id, data } => {
                        prop_assert_eq!(id, expected);
                        prop_assert_eq!(&data[..], &sym(id)[..], "symbol {} corrupt", id);
                        if let Some(at) = arrived.get(&id) {
                            prop_assert!(now - at <= max_wait, "{} was held for {}", id, now - at);
                        }
                        expected += 1;
                    }
                    DecoderEvent::UnrecoverableGap { first_missing, count } => {
                        prop_assert_eq!(first_missing, expected);
                        prop_assert!(count > 0);
                        expected += count;
                    }
                    DecoderEvent::SendFeedback(_) => {}
                }
            }
        }
        // Nothing that arrived is left behind.
        prop_assert!(arrived.keys().all(|&id| id < expected));
    }

    /// Unordered delivery is the same as ordered delivery but for the time: every
    /// symbol comes once, those that arrive come at once, and the same ones are
    /// reported missing.  The sender cannot tell the difference.
    #[test]
    fn unordered_delivers_the_same_symbols_at_once(
        (field, strategy, window) in code(),
        max_wait in prop::option::of(0u64..40),
        lost in prop::collection::vec(prop::bool::weighted(0.3), 120),
        delays in prop::collection::vec(0u64..12, 120),
    ) {
        use std::collections::BTreeSet;
        use std::time::Duration;

        let mut arrivals: Vec<(u64, Vec<u8>)> = stream(60, window, field, strategy, false)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !lost[*i])
            .map(|(i, p)| (i as u64 + delays[i], p))
            .collect();
        arrivals.sort_by_key(|a| a.0);

        let decoder = |unordered| {
            let mut cfg = DecoderConfig::builder(SYM).field(field).unordered(unordered);
            if let Some(s) = max_wait {
                cfg = cfg.max_wait(Duration::from_secs(s));
            }
            DefaultDecoder::with_defaults(cfg.build().unwrap())
        };
        let (mut ordered, mut unordered) = (decoder(false), decoder(true));
        let (mut in_order, mut delivered) = (BTreeSet::new(), BTreeSet::new());
        let (mut gaps, mut same_gaps) = (Vec::new(), Vec::new());
        let mut by_themselves = 0;
        for (now, p) in &arrivals {
            let source = match DelpPacket::parse(p) {
                Ok(DelpPacket::Source(p)) => Some(p.source_symbol_id),
                _ => None,
            };
            let missing = source.filter(|&id| {
                id >= unordered.next_delivery_id() && !delivered.contains(&id)
            });
            ordered.set_time(Duration::from_secs(*now));
            unordered.set_time(Duration::from_secs(*now));
            let (mut feedback, mut same_feedback) = (Vec::new(), Vec::new());
            for ev in feed(&mut ordered, p) {
                match ev {
                    DecoderEvent::SourceReady { id, .. } => { in_order.insert(id); }
                    DecoderEvent::UnrecoverableGap { first_missing, count } => {
                        gaps.extend(first_missing..first_missing + count);
                    }
                    DecoderEvent::SendFeedback(raw) => feedback.push(raw),
                }
            }
            for ev in feed(&mut unordered, p) {
                match ev {
                    DecoderEvent::SourceReady { id, data } => {
                        prop_assert_eq!(&data[..], &sym(id)[..], "symbol {} corrupt", id);
                        prop_assert!(!same_gaps.contains(&id), "{} was given up on", id);
                        prop_assert!(delivered.insert(id), "{} came twice", id);
                    }
                    DecoderEvent::UnrecoverableGap { first_missing, count } => {
                        same_gaps.extend(first_missing..first_missing + count);
                    }
                    DecoderEvent::SendFeedback(raw) => same_feedback.push(raw),
                }
            }
            prop_assert_eq!(feedback, same_feedback);
            prop_assert!(missing.is_none_or(|id| delivered.contains(&id)));
            by_themselves += u64::from(missing.is_some());
            prop_assert_eq!(ordered.next_delivery_id(), unordered.next_delivery_id());
            prop_assert_eq!(ordered.next_deadline(), unordered.next_deadline());
            prop_assert!(in_order.is_subset(&delivered));
        }
        prop_assert_eq!(&gaps, &same_gaps);
        let next = ordered.next_delivery_id();
        prop_assert!(delivered.range(..next).eq(&in_order));
        prop_assert!(gaps.iter().all(|id| !delivered.contains(id)));

        let stats = unordered.stats();
        prop_assert_eq!(stats, ordered.stats());
        prop_assert_eq!(stats.received, by_themselves);
        prop_assert_eq!(stats.received + stats.recovered, delivered.len() as u64);
        prop_assert_eq!(stats.recovery_times.count(), stats.recovered);
        prop_assert_eq!(stats.lost, gaps.len() as u64);
        prop_assert_eq!(stats.source_packets + stats.coded_packets, arrivals.len() as u64);
    }

    /// Whatever the network does to valid packets, what is delivered is
    /// correct and ascending, and every ID is delivered or reported missing.
    #[test]
    fn loss_reordering_and_duplication_never_corrupt(
        (field, strategy, window) in code(),
        altc in any::<bool>(),
        loss in 0u32..60,
        jitter in 0u64..12,
        seed in any::<u64>(),
    ) {
        let mut rng = seed | 1;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng >> 16
        };
        let mut arrivals: Vec<(u64, Vec<u8>)> = Vec::new();
        for (t, p) in stream(60, window, field, strategy, altc).into_iter().enumerate() {
            if next() % 100 < loss as u64 {
                continue;
            }
            if next() % 10 == 0 {
                arrivals.push((t as u64 + next() % (jitter + 1), p.clone()));
            }
            arrivals.push((t as u64 + next() % (jitter + 1), p));
        }
        arrivals.sort_by_key(|a| a.0);

        let mut dec = DefaultDecoder::with_defaults(
            DecoderConfig::builder(SYM).field(field).build().unwrap(),
        );
        let mut expected = 0u32;
        for (_, p) in &arrivals {
            for ev in feed(&mut dec, p) {
                match ev {
                    DecoderEvent::SourceReady { id, data } => {
                        prop_assert_eq!(id, expected);
                        prop_assert_eq!(&data[..], &sym(id)[..], "symbol {} corrupt", id);
                        expected += 1;
                    }
                    DecoderEvent::UnrecoverableGap { first_missing, count } => {
                        prop_assert_eq!(first_missing, expected);
                        expected += count;
                    }
                    DecoderEvent::SendFeedback(_) => {}
                }
            }
        }
    }
}
