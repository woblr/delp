//! Regression tests: each of these failed (wrong data, lost data, or a panic)
//! before the behaviour it describes was fixed.

use bytes::Bytes;
use delp::codec::{DecoderEvent, DefaultDecoder, DefaultEncoder, EncoderOutput};
use delp::config::{BackpressureMode, DecoderConfig, EncoderConfig, Field, MAX_WINDOW};
use delp::wire::{
    coded::CodedPacket, ev::EncodingVector, feedback::FeedbackPacket, source::SourcePacket,
};
fn enc(w: usize) -> DefaultEncoder {
    DefaultEncoder::with_defaults(
        EncoderConfig::builder(16)
            .window_capacity(w)
            .fec_rate(0, 1)
            .backpressure(BackpressureMode::EvictOldest)
            .build()
            .unwrap(),
    )
}
fn dec() -> DefaultDecoder {
    DefaultDecoder::with_defaults(DecoderConfig::builder(16).build().unwrap())
}
fn sym(i: u32) -> Vec<u8> {
    (0..16).map(|b| (i * 31 + b * 7 + 1) as u8).collect()
}
fn raw(o: EncoderOutput) -> Vec<u8> {
    match o {
        EncoderOutput::Source(b) | EncoderOutput::Coded(b) => b,
    }
}
fn feed(d: &mut DefaultDecoder, p: &[u8]) -> Vec<(u32, Bytes)> {
    let ev = if p[3] == 0 {
        d.handle_source(&SourcePacket::parse(p).unwrap())
    } else {
        d.handle_coded(&CodedPacket::parse(p).unwrap())
    }
    .unwrap();
    ev.into_iter()
        .filter_map(|e| match e {
            DecoderEvent::SourceReady { id, data } => Some((id, data)),
            _ => None,
        })
        .collect()
}
fn src(e: &mut DefaultEncoder, i: u32) -> Vec<u8> {
    raw(e.submit_source(Bytes::from(sym(i))).unwrap().remove(0))
}
fn check(got: &[(u32, Bytes)], n: u32) {
    for (id, d) in got {
        assert_eq!(&d[..], &sym(*id)[..], "CORRUPT symbol {id}");
    }
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        (0..n).collect::<Vec<_>>()
    );
}
#[test]
fn late_source_is_row_pivot() {
    let (mut e, mut d) = (enc(8), dec());
    let s: Vec<_> = (0..2).map(|i| src(&mut e, i)).collect();
    let c = raw(e.generate_coded().unwrap().unwrap());
    let mut got = feed(&mut d, &c);
    got.extend(feed(&mut d, &s[0]));
    check(&got, 2);
}
#[test]
fn late_source_then_more_coded() {
    let (mut e, mut d) = (enc(8), dec());
    let s: Vec<_> = (0..2).map(|i| src(&mut e, i)).collect();
    let c = raw(e.generate_coded().unwrap().unwrap());
    let mut got = feed(&mut d, &c);
    got.extend(feed(&mut d, &s[0]));
    src(&mut e, 2);
    src(&mut e, 3);
    for _ in 0..3 {
        let c = raw(e.generate_coded().unwrap().unwrap());
        got.extend(feed(&mut d, &c));
    }
    check(&got, 4);
}
/// `NB_IDS` is one byte: a 256-symbol cover used to be sent as "0 IDs".
#[test]
fn largest_window_is_decodable_and_larger_is_rejected() {
    let (mut e, mut d) = (enc(255), dec());
    let s: Vec<_> = (0..255).map(|i| src(&mut e, i)).collect();
    let c = raw(e.generate_coded().unwrap().unwrap());
    let mut got = vec![];
    for (i, p) in s.iter().enumerate() {
        if i != 9 {
            got.extend(feed(&mut d, p));
        }
    }
    got.extend(feed(&mut d, &c));
    check(&got, 255);

    let with = |n| EncoderConfig::builder(16).window_capacity(n);
    assert!(with(MAX_WINDOW).build().is_ok());
    assert!(with(MAX_WINDOW + 1).build().is_err());
    assert!(with(255).field(Field::Gf2_4).build().is_ok());
    assert!(with(256).field(Field::Gf2_4).build().is_err());
    assert!(EncoderConfig::builder(16).build().is_ok());
}

#[test]
fn altc_recent_does_not_skip() {
    let (mut e, mut d) = (enc(8), dec());
    let s: Vec<_> = (0..6).map(|i| src(&mut e, i)).collect();
    let r = raw(e.generate_coded_recent(2).unwrap().unwrap());
    let c = raw(e.generate_coded().unwrap().unwrap());
    let mut got = vec![];
    for i in [0usize, 2, 3, 4, 5] {
        got.extend(feed(&mut d, &s[i]));
    }
    got.extend(feed(&mut d, &r));
    got.extend(feed(&mut d, &c));
    check(&got, 6);
}
#[test]
fn duplicate_cover_ids() {
    let (mut e, mut d) = (enc(8), dec());
    let s: Vec<_> = (0..3).map(|i| src(&mut e, i)).collect();
    let c = raw(e.generate_coded_targeted(&[2, 0, 1, 1]).unwrap().unwrap());
    let mut got = feed(&mut d, &s[0]);
    got.extend(feed(&mut d, &s[2]));
    got.extend(feed(&mut d, &c));
    check(&got, 3);
}
#[test]
fn received_symbols_survive_gap() {
    let (mut e, mut d) = (enc(2), dec());
    let s: Vec<_> = (0..6).map(|i| src(&mut e, i)).collect();
    let c = raw(e.generate_coded().unwrap().unwrap());
    let mut got = vec![];
    for i in [0usize, 2, 3, 4, 5] {
        got.extend(feed(&mut d, &s[i]));
    }
    got.extend(feed(&mut d, &c));
    assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), [0, 2, 3, 4, 5]);
}
#[test]
fn reorder_is_not_loss() {
    let (mut e, mut d) = (enc(8), dec());
    let s: Vec<_> = (0..6).map(|i| src(&mut e, i)).collect();
    for i in [1usize, 0, 3, 2, 5, 4] {
        feed(&mut d, &s[i]);
    }
    assert!(d.loss_rate() < 0.01, "loss {}", d.loss_rate());
}
#[test]
fn sack_longer_than_255_bytes() {
    let f = FeedbackPacket::build(0, 1, 0, 0.0, &[1, 5000]);
    let p = FeedbackPacket::parse(&f.serialise()).unwrap();
    assert!(p.is_acked(1));
}
#[test]
fn ev_zero_len() {
    let _ = EncodingVector::parse(&[0; 8], 0);
}
#[test]
fn ev_zero_ids_list() {
    let _ = EncodingVector::parse(&[2, 0x18, 0, 0, 0, 0, 0, 0], 0);
}
#[test]
fn ev_id_overflow() {
    let _ = EncodingVector::parse(&[2, 0x10, 9, 0, 255, 255, 255, 255], 0);
}
#[test]
fn coded_truncated_cci() {
    let _ = CodedPacket::parse(&[0x1c, 0, 1, 1]);
}

/// `DecoderConfig::feedback_every` used to be ignored.
#[test]
fn feedback_interval_is_honoured() {
    let mut d = DefaultDecoder::with_defaults(
        DecoderConfig::builder(16)
            .feedback_every(3)
            .build()
            .unwrap(),
    );
    let mut e = enc(8);
    let sent: Vec<bool> = (0..6)
        .map(|i| {
            let p = src(&mut e, i);
            let ev = d.handle_source(&SourcePacket::parse(&p).unwrap()).unwrap();
            ev.iter()
                .any(|e| matches!(e, DecoderEvent::SendFeedback(_)))
        })
        .collect();
    assert_eq!(sent, [false, false, true, false, false, true]);
}

/// One gap event per run of missing symbols, in order with the deliveries.
#[test]
fn gaps_are_reported_exactly() {
    let (mut e, mut d) = (enc(2), dec());
    let s: Vec<_> = (0..8).map(|i| src(&mut e, i)).collect();
    let c = raw(e.generate_coded().unwrap().unwrap()); // covers 6 and 7
    for i in [0usize, 3, 6, 7] {
        feed(&mut d, &s[i]);
    }
    let log: Vec<(u32, u32)> = d
        .handle_coded(&CodedPacket::parse(&c).unwrap())
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev {
            DecoderEvent::SourceReady { id, .. } => Some((id, 0)),
            DecoderEvent::UnrecoverableGap {
                first_missing,
                count,
            } => Some((first_missing, count)),
            _ => None,
        })
        .collect();
    assert_eq!(log, [(1, 2), (3, 0), (4, 2), (6, 0), (7, 0)]);
}

/// Policies used to be handed an empty window and a zero loss rate.
#[test]
fn policies_see_the_real_encoder_state() {
    use delp::policy::{EncoderState, FecRateController};
    use delp::{AnyAckPolicy, Encoder, NoCongestionControl};
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(Vec<u32>, f64)>>>;
    struct Spy(Seen);
    impl FecRateController for Spy {
        fn coded_packets_to_generate(&mut self, s: EncoderState<'_>) -> usize {
            self.0
                .lock()
                .unwrap()
                .push((s.window_ids.to_vec(), s.loss_rate));
            0
        }
        fn on_feedback(&mut self, _: EncoderState<'_>, _: f64, _: u32, _: u32) {}
    }

    let seen = Seen::default();
    let mut e = Encoder::new(
        EncoderConfig::builder(16).build().unwrap(),
        AnyAckPolicy,
        NoCongestionControl,
        Spy(seen.clone()),
    );
    e.submit_source(Bytes::from(sym(0))).unwrap();
    e.handle_feedback(0, &FeedbackPacket::build(1, 0, 0, 0.5, &[]));
    e.submit_source(Bytes::from(sym(1))).unwrap();
    assert_eq!(*seen.lock().unwrap(), [(vec![0], 0.0), (vec![1], 0.5)]);
}

/// Found by the `decoder` fuzz target.
#[test]
fn coded_id_zero_is_rejected() {
    let ev = EncodingVector::vandermonde(delp::Field::Gf2_8, 0, [0u32, 1].into_iter().collect());
    let p = CodedPacket::serialise(0, &ev, &[0; 16], &[], None);
    assert!(dec()
        .handle_coded(&CodedPacket::parse(&p).unwrap())
        .is_err());
}

/// Delivering ID `u32::MAX` would restart the delivery sequence at 0.
#[test]
fn last_source_id_does_not_wrap_delivery() {
    let mut d = dec();
    feed(
        &mut d,
        &SourcePacket::serialise(u32::MAX, &[1; 16], &[], None),
    );
    let before = d.next_delivery_id();
    feed(
        &mut d,
        &SourcePacket::serialise(u32::MAX, &[1; 16], &[], None),
    );
    assert!(before > 0 && d.next_delivery_id() >= before);
}

/// Feed a window-2 stream in which 0, 1 and 2 are lost, and log deliveries
/// `(id, 0)` and gaps `(first, count)`.
fn overlapping_equations(late_recovery: bool) -> Vec<(u32, u32)> {
    let cfg = DecoderConfig::builder(16).late_recovery(late_recovery);
    let (mut e, mut d) = (enc(2), DefaultDecoder::with_defaults(cfg.build().unwrap()));
    let mut log = vec![];
    for i in 0..4 {
        let s = src(&mut e, i);
        let mut pkts = vec![];
        if i == 3 {
            pkts.push(s);
        }
        if i > 0 {
            pkts.push(raw(e.generate_coded().unwrap().unwrap())); // covers i-1 and i
        }
        for p in pkts {
            let events = match delp::wire::DelpPacket::parse(&p).unwrap() {
                delp::wire::DelpPacket::Source(p) => d.handle_source(&p),
                delp::wire::DelpPacket::Coded(p) => d.handle_coded(&p),
                _ => unreachable!(),
            };
            for ev in events.unwrap() {
                match ev {
                    DecoderEvent::SourceReady { id, data } => {
                        assert_eq!(&data[..], &sym(id)[..]);
                        log.push((id, 0));
                    }
                    DecoderEvent::UnrecoverableGap {
                        first_missing,
                        count,
                    } => log.push((first_missing, count)),
                    DecoderEvent::SendFeedback(_) => {}
                }
            }
        }
    }
    log
}

/// Symbol 0 leaves the window while {0,1} and {1,2} are unsolved.  Once 3
/// arrives, {2,3} yields 2, then 1, then 0.
#[test]
fn evicted_symbols_are_recovered_from_earlier_equations() {
    assert_eq!(
        overlapping_equations(true),
        [(0, 0), (1, 0), (2, 0), (3, 0)]
    );
    assert_eq!(overlapping_equations(false)[0], (0, 1));
}

/// 1 and 3 are lost.  1 is given up on when it has held up 2 for `max_wait`,
/// while 3 still has time.  The equation {1,3} from before that must be kept:
/// the encoder does not know that 1 is no longer wanted, so the next coded
/// packet covers both again, and it takes the two together to solve 3.
#[test]
fn expired_symbols_do_not_cost_later_ones_their_equations() {
    use std::time::Duration;
    let ms = Duration::from_millis;

    let cfg = DecoderConfig::builder(16).max_wait(ms(10));
    let (mut e, mut d) = (enc(8), DefaultDecoder::with_defaults(cfg.build().unwrap()));
    assert_eq!(d.next_deadline(), None);
    let s: Vec<_> = (0..4).map(|i| src(&mut e, i)).collect();
    let coded = raw(e.generate_coded().unwrap().unwrap());
    let mut got = feed(&mut d, &s[0]);
    assert_eq!(d.next_deadline(), None, "nothing is waiting");
    got.extend(feed(&mut d, &s[2]));
    got.extend(feed(&mut d, &coded));
    d.set_time(ms(8));
    got.extend(feed(&mut d, &src(&mut e, 4)));
    assert_eq!(got.len(), 1);
    assert_eq!(d.next_deadline(), Some(ms(10)));
    assert!(d.handle_timeout(ms(9)).is_empty());

    let events = d.handle_timeout(ms(10));
    assert!(matches!(
        events[..],
        [
            DecoderEvent::UnrecoverableGap {
                first_missing: 1,
                count: 1
            },
            DecoderEvent::SourceReady { id: 2, .. }
        ]
    ));
    assert_eq!(d.next_deadline(), Some(ms(18)));

    // The equation is of no use for 3 on its own, so the encoder must hear
    // that one more is needed.
    let report = d.feedback();
    let report = FeedbackPacket::parse(&report).unwrap();
    assert_eq!((report.first_src_id, report.nb_missing_src), (3, 1));
    assert_eq!(report.nb_not_used_coded, 0);

    let got = feed(&mut d, &raw(e.generate_coded().unwrap().unwrap()));
    assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), [3, 4]);
    assert_eq!(&got[0].1[..], &sym(3)[..]);
    assert_eq!(d.next_deadline(), None);
}

/// One equation for two evicted symbols can never be solved: do not wait.
#[test]
fn hopeless_symbols_are_given_up_at_once() {
    let (mut e, mut d) = (enc(2), dec());
    src(&mut e, 0);
    src(&mut e, 1);
    let c01 = raw(e.generate_coded().unwrap().unwrap());
    let (s2, s3) = (src(&mut e, 2), src(&mut e, 3));
    let c23 = raw(e.generate_coded().unwrap().unwrap());
    let mut got = vec![];
    for p in [&c01, &s2, &s3, &c23] {
        got.extend(feed(&mut d, p));
    }
    assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), [2, 3]);
}

/// A receiver that has everything must not report a missing symbol: the sender
/// would keep repairing a loss that never happened.
#[test]
fn nothing_is_missing_when_everything_was_delivered() {
    let cfg = DecoderConfig::builder(16).feedback_every(1);
    let (mut e, mut d) = (enc(8), DefaultDecoder::with_defaults(cfg.build().unwrap()));
    // Symbol 1 arrives late, so that one is missing for a while.
    let pkts: Vec<_> = (0..4).map(|i| src(&mut e, i)).collect();
    let mut missing = vec![];
    for i in [0, 2, 1, 3] {
        let delp::wire::DelpPacket::Source(p) = delp::wire::DelpPacket::parse(&pkts[i]).unwrap()
        else {
            unreachable!()
        };
        for ev in d.handle_source(&p).unwrap() {
            if let DecoderEvent::SendFeedback(raw) = ev {
                match delp::wire::DelpPacket::parse(&raw).unwrap() {
                    delp::wire::DelpPacket::Feedback(f) => missing.push(f.nb_missing_src),
                    _ => unreachable!(),
                }
            }
        }
    }
    assert_eq!(missing, [0, 1, 0, 0]);
}

/// `Decoder::feedback` reports the current state without a packet arriving.
#[test]
fn feedback_on_demand() {
    let (mut e, mut d) = (enc(8), dec());
    let pkts: Vec<_> = (0..3).map(|i| src(&mut e, i)).collect();
    feed(&mut d, &pkts[0]);
    feed(&mut d, &pkts[2]);
    let fb = delp::wire::FeedbackPacket::parse(&d.feedback()).unwrap();
    assert_eq!((fb.first_src_id, fb.nb_missing_src), (1, 1));
    assert_eq!(fb.acked_ids().collect::<Vec<_>>(), [2]);
    assert_eq!(fb.cci, 2u32.to_be_bytes(), "packets received");
}

/// Vandermonde coefficients repeat every 255 IDs.  Symbols that far apart must
/// not share a packet, or no number of packets could tell them apart.
#[test]
fn losses_255_apart_can_be_repaired() {
    let (mut e, mut d) = (enc(200), dec());
    let mut got = vec![];
    for i in 0..300 {
        let s = src(&mut e, i);
        if i != 10 && i != 265 {
            got.extend(feed(&mut d, &s));
        }
        let fb = delp::wire::FeedbackPacket::parse(&d.feedback()).unwrap();
        e.handle_feedback(0, &fb);
    }
    assert_eq!(e.window_size(), 2);
    for _ in 0..4 {
        let c = raw(e.generate_coded().unwrap().unwrap());
        got.extend(feed(&mut d, &c));
    }
    check(&got, 300);
}

/// A window wider than one packet can cover, with losses all over it.
#[test]
fn wide_window_is_repaired() {
    let (mut e, mut d) = (enc(1000), dec());
    let mut got = vec![];
    for i in 0..1000 {
        let s = src(&mut e, i);
        if i % 10 != 0 {
            got.extend(feed(&mut d, &s));
        }
    }
    let mut packets = 0;
    while e.window_size() > 0 {
        let fb = delp::wire::FeedbackPacket::parse(&d.feedback()).unwrap();
        e.handle_feedback(0, &fb);
        if let Some(c) = e.generate_coded().unwrap() {
            got.extend(feed(&mut d, &raw(c)));
            packets += 1;
        }
        assert!(
            packets < 200,
            "100 losses should not take this many packets"
        );
    }
    check(&got, 1000);
}

/// More losses at once than the decoder has rows for.  It has to keep the
/// equations for the oldest symbols, which are the ones holding up the window.
#[test]
fn more_losses_than_matrix_rows_are_repaired() {
    let (mut e, mut d) = (enc(1000), dec());
    assert!(
        DecoderConfig::builder(16)
            .build()
            .unwrap()
            .max_matrix_rows()
            < 900
    );
    let mut got = vec![];
    for i in 0..1000 {
        let s = src(&mut e, i);
        if i % 10 == 0 {
            got.extend(feed(&mut d, &s));
        }
    }
    let mut packets = 0;
    while e.window_size() > 0 {
        let fb = delp::wire::FeedbackPacket::parse(&d.feedback()).unwrap();
        e.handle_feedback(0, &fb);
        if let Some(c) = e.generate_coded().unwrap() {
            got.extend(feed(&mut d, &raw(c)));
            packets += 1;
        }
        assert!(packets < 3000, "no progress");
    }
    println!("{packets} packets for 900 losses");
    check(&got, 1000);
}

/// GF(2⁴) had 14 different coded packets and the same coefficient for symbols 15
/// apart, so a burst of 15 or more could not be repaired by any number of them.
#[test]
fn gf2_4_repairs_a_burst_longer_than_the_field() {
    let cfg = EncoderConfig::builder(16)
        .field(Field::Gf2_4)
        .window_capacity(64)
        .fec_rate(0, 1)
        .build()
        .unwrap();
    let mut e = DefaultEncoder::with_defaults(cfg);
    let cfg = DecoderConfig::builder(16).field(Field::Gf2_4);
    let mut d = DefaultDecoder::with_defaults(cfg.build().unwrap());
    let mut got = vec![];
    for i in 0..64 {
        let s = src(&mut e, i);
        if !(10..50).contains(&i) {
            got.extend(feed(&mut d, &s));
        }
    }
    for _ in 0..44 {
        let c = raw(e.generate_coded().unwrap().unwrap());
        got.extend(feed(&mut d, &c));
    }
    check(&got, 64);
}

/// From the first later symbol to the recovery, or no time at all if a coded packet
/// was there before any later symbol.
#[test]
fn recovery_time_is_that_without_the_symbol() {
    use std::time::Duration;
    let ms = Duration::from_millis;
    let (mut e, mut d) = (enc(8), dec());
    let mut at = |time, p: &[u8]| {
        d.set_time(ms(time));
        feed(&mut d, p);
        d.stats()
    };
    let s: Vec<_> = (0..4).map(|i| src(&mut e, i)).collect();
    at(0, &s[0]);
    // 1 is missing from here on.
    at(10, &s[2]);
    at(20, &s[3]);
    let c = raw(e.generate_coded().unwrap().unwrap());
    let stats = at(45, &c);
    assert_eq!((stats.received, stats.recovered, stats.lost), (3, 1, 0));
    assert_eq!(stats.recovery_time, ms(35));
    let before = stats.recovery_times;
    let longest = before.quantile(1.0).unwrap();
    assert!((ms(35)..ms(44)).contains(&longest), "{longest:?}");

    // Too late to count as received.
    let stats = at(50, &s[1]);
    assert_eq!((stats.received, stats.source_packets), (3, 4));

    src(&mut e, 4);
    let c = raw(e.generate_coded().unwrap().unwrap());
    let stats = at(60, &c);
    assert_eq!((stats.recovered, stats.coded_packets), (2, 2));
    assert_eq!(stats.recovery_time, ms(35));
    let times = stats.recovery_times;
    assert_eq!((times.count(), times.within(ms(0))), (2, 1));
    assert_eq!(times.since(&before).quantile(1.0), Some(ms(0)));
}
