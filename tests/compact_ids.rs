//! Coded packets over a window with many gaps must not grow far beyond the
//! symbols, and only receivers that know the compact ID lists may get them.

use bytes::Bytes;
use delp::codec::{DecoderEvent, DefaultDecoder, DefaultEncoder, EncoderOutput};
use delp::config::{DecoderConfig, EncoderConfig, Field, MatrixStrategy};
use delp::wire::ev::id_storage::IdStorageFormat;
use delp::wire::{CodedPacket, FeedbackPacket, SourcePacket};

const SYM: usize = 16;

fn symbol(id: u32) -> Bytes {
    (0..SYM as u32).map(|i| (id * 31 + i * 7) as u8).collect()
}

/// An encoder that has sent `n` symbols, and a decoder that got those for which
/// `arrives` is true.
fn stream(
    n: u32,
    field: Field,
    strategy: MatrixStrategy,
    arrives: impl Fn(u32) -> bool,
) -> (DefaultEncoder, DefaultDecoder) {
    let cfg = EncoderConfig::builder(SYM)
        .window_capacity(n as usize)
        .field(field)
        .matrix_strategy(strategy)
        .fec_rate(0, 1)
        .build()
        .unwrap();
    let mut enc = DefaultEncoder::with_defaults(cfg);
    let cfg = DecoderConfig::builder(SYM)
        .field(field)
        .feedback_every(u32::MAX)
        .build()
        .unwrap();
    let mut dec = DefaultDecoder::with_defaults(cfg);
    for id in 0..n {
        for out in enc.submit_source(symbol(id)).unwrap() {
            if let EncoderOutput::Source(raw) = out {
                if arrives(id) {
                    dec.handle_source(&SourcePacket::parse(&raw).unwrap())
                        .unwrap();
                }
            }
        }
    }
    (enc, dec)
}

fn coded(enc: &mut DefaultEncoder) -> Vec<u8> {
    match enc.generate_coded().unwrap() {
        Some(EncoderOutput::Coded(raw)) => raw,
        other => panic!("{other:?}"),
    }
}

fn id_format(raw: &[u8]) -> IdStorageFormat {
    CodedPacket::parse(raw).unwrap().ev.id_format
}

/// Every fourth symbol is lost, up to as many as one packet can cover.
#[test]
fn many_gaps_take_little_space_and_can_be_repaired() {
    use MatrixStrategy::{Cauchy, Vandermonde};
    for (n, field, strategy, max_header) in [
        (1000, Field::Gf2_8, Vandermonde, 150),
        (250, Field::Gf2_4, Vandermonde, 52),
        (128, Field::Gf2_8, Cauchy, 72),
    ] {
        let lost = |id: u32| id % 4 == 1;
        let (mut enc, mut dec) = stream(n, field, strategy, |id| !lost(id));
        let feedback = FeedbackPacket::parse(&dec.feedback()).unwrap();
        assert!(feedback.compact_ids);
        enc.handle_feedback(0, &feedback);

        let mut recovered = 0;
        let all = (0..n).filter(|&id| lost(id)).count() as u32;
        for _ in 0..all + 10 {
            let raw = coded(&mut enc);
            assert_eq!(id_format(&raw), IdStorageFormat::Compact);
            let header = raw.len() - SYM;
            assert!(header <= max_header, "{strategy:?}: {header} bytes");
            let packet = CodedPacket::parse(&raw).unwrap();
            for event in dec.handle_coded(&packet).unwrap() {
                if let DecoderEvent::SourceReady { id, data } = event {
                    assert_eq!(data, symbol(id));
                    recovered += u32::from(lost(id));
                }
            }
        }
        assert_eq!(recovered, all, "{strategy:?}, {field:?}");
    }
}

/// Earlier versions would drop the packets, and nothing would be repaired.
#[test]
fn receivers_that_do_not_know_the_format_do_not_get_it() {
    let (mut enc, dec) = stream(200, Field::Gf2_8, MatrixStrategy::Vandermonde, |id| {
        id % 4 != 1
    });
    let new = dec.feedback();
    // Bit 1 of the second byte, which earlier versions leave at 0.
    let mut old = new.clone();
    old[1] &= !2;
    assert_ne!(old, new);
    let new = FeedbackPacket::parse(&new).unwrap();
    let old = FeedbackPacket::parse(&old).unwrap();
    assert!(!old.compact_ids);

    enc.handle_feedback(0, &old);
    assert_ne!(id_format(&coded(&mut enc)), IdStorageFormat::Compact);
    // One of two receivers is not enough.
    enc.handle_feedback(1, &new);
    assert_ne!(id_format(&coded(&mut enc)), IdStorageFormat::Compact);
    // The program at the other end was updated.
    enc.handle_feedback(0, &new);
    assert_eq!(id_format(&coded(&mut enc)), IdStorageFormat::Compact);
    // And back.
    enc.handle_feedback(0, &old);
    assert_ne!(id_format(&coded(&mut enc)), IdStorageFormat::Compact);
}
