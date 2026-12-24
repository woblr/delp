//! Feeds a decoder a sequence of arbitrary datagrams.
//!
//! Input: datagrams, each preceded by one length byte.
#![no_main]

use delp::codec::{DecoderEvent, DefaultDecoder};
use delp::config::DecoderConfig;
use delp::wire::DelpPacket;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let cfg = DecoderConfig::builder(4).feedback_every(1).build().unwrap();
    let mut dec = DefaultDecoder::with_defaults(cfg);
    let mut expected = 0u32;

    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let (raw, tail) = tail.split_at(tail.len().min(len as usize));
        rest = tail;
        let events = match DelpPacket::parse(raw) {
            Ok(DelpPacket::Source(p)) => dec.handle_source(&p),
            Ok(DelpPacket::Coded(p)) => dec.handle_coded(&p),
            _ => continue,
        };
        for ev in events.unwrap_or_default() {
            match ev {
                DecoderEvent::SourceReady { id, .. } => {
                    assert_eq!(id, expected);
                    expected = expected.wrapping_add(1);
                }
                DecoderEvent::UnrecoverableGap {
                    first_missing,
                    count,
                } => {
                    assert_eq!(first_missing, expected);
                    expected += count;
                }
                DecoderEvent::SendFeedback(raw) => {
                    DelpPacket::parse(&raw).unwrap();
                }
            }
        }
    }
});
