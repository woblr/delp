//! Feeds a decoder a sequence of arbitrary datagrams.
//!
//! Input: `max_wait`, whether delivery is unordered and whether to join late (one bit
//! each), then datagrams, each preceded by one length byte and arriving one time unit
//! after the other.
#![no_main]

use std::collections::BTreeSet;
use std::time::Duration;

use delp::codec::{DecoderEvent, DefaultDecoder};
use delp::config::DecoderConfig;
use delp::message::Reassembler;
use delp::wire::DelpPacket;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let [max_wait, options, data @ ..] = data else {
        return;
    };
    let (max_wait, unordered) = (*max_wait, options & 1 != 0);
    let mut cfg = DecoderConfig::builder(4)
        .feedback_every(1)
        .unordered(unordered)
        .join_late(options & 2 != 0);
    if max_wait < 128 {
        cfg = cfg.max_wait(Duration::from_secs(max_wait.into()));
    }
    let mut dec = DefaultDecoder::with_defaults(cfg.build().unwrap());
    let mut now = Duration::ZERO;
    let mut expected = 0u32;
    // Those delivered before an earlier one.
    let mut ahead = BTreeSet::new();
    let mut messages = if unordered {
        Reassembler::unordered(20)
    } else {
        Reassembler::new(20)
    };

    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let (raw, tail) = tail.split_at(tail.len().min(len as usize));
        rest = tail;
        now += Duration::from_secs(1);
        dec.set_time(now);
        let events = match DelpPacket::parse(raw) {
            Ok(DelpPacket::Source(p)) => {
                let started = dec.has_started();
                let events = dec.handle_source(&p);
                if !started && dec.has_started() {
                    expected = p.source_symbol_id;
                }
                events
            }
            Ok(DelpPacket::Coded(p)) => dec.handle_coded(&p),
            _ => continue,
        };
        for ev in events.unwrap_or_default() {
            match ev {
                DecoderEvent::SourceReady { id, data } => {
                    assert!(id >= expected);
                    assert!(unordered || id == expected);
                    assert!(ahead.insert(id));
                    let message = messages.push(id, &data);
                    assert!(message.is_none_or(|m| m.len() <= 20));
                }
                DecoderEvent::UnrecoverableGap {
                    first_missing,
                    count,
                } => {
                    assert_eq!(first_missing, expected);
                    expected += count;
                    assert!(ahead.first().is_none_or(|&id| id >= expected));
                }
                DecoderEvent::SendFeedback(raw) => {
                    DelpPacket::parse(&raw).unwrap();
                }
            }
            while ahead.remove(&expected) {
                expected += 1;
            }
        }
        assert_eq!(dec.next_delivery_id(), expected);
        messages.settle(expected);
    }
});
