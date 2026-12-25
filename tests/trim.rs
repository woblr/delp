//! Packets without the zeros at the end of their symbols.

use bytes::Bytes;
use proptest::prelude::*;

use delp::codec::{DecoderEvent, DefaultDecoder, DefaultEncoder, EncoderOutput};
use delp::config::{DecoderConfig, EncoderConfig, Field, MatrixStrategy};
use delp::error::{DelpError, Result};
use delp::wire::{CodedPacket, DelpPacket, SourcePacket};

const SYM: usize = 100;

fn encoder(trim: bool, field: Field, strategy: MatrixStrategy) -> DefaultEncoder {
    let cfg = EncoderConfig::builder(SYM)
        .window_capacity(7)
        .backpressure(delp::BackpressureMode::EvictOldest)
        .field(field)
        .matrix_strategy(strategy)
        .fec_rate(1, 2)
        .trim(trim)
        .build()
        .unwrap();
    DefaultEncoder::with_defaults(cfg)
}

fn decoder(field: Field) -> DefaultDecoder {
    DefaultDecoder::with_defaults(DecoderConfig::builder(SYM).field(field).build().unwrap())
}

fn receive(dec: &mut DefaultDecoder, raw: &[u8]) -> Result<Vec<DecoderEvent>> {
    match DelpPacket::parse(raw)? {
        DelpPacket::Source(p) => dec.handle_source(&p),
        DelpPacket::Coded(p) => dec.handle_coded(&p),
        DelpPacket::Feedback(_) => unreachable!(),
    }
}

fn raw(out: EncoderOutput) -> Vec<u8> {
    match out {
        EncoderOutput::Source(raw) | EncoderOutput::Coded(raw) => raw,
    }
}

/// `len` bytes that do not end in zero, then zeros.
fn symbol(len: usize, seed: u8) -> Bytes {
    let mut data: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(seed)).collect();
    if let Some(last) = data.last_mut() {
        *last |= 1;
    }
    data.resize(SYM, 0);
    data.into()
}

proptest! {
    /// Whatever the lengths and the losses, the decoder does exactly the same as
    /// with full packets, and each packet is as short as it can be.
    #[test]
    fn decodes_the_same_from_shorter_packets(
        symbols in prop::collection::vec((0..=SYM, any::<u8>(), any::<bool>(), any::<bool>()), 1..60),
        gf16: bool,
        cauchy: bool,
    ) {
        let field = if gf16 { Field::Gf2_4 } else { Field::Gf2_8 };
        let strategy = if cauchy { MatrixStrategy::Cauchy } else { MatrixStrategy::Vandermonde };
        let (mut full, mut trimmed) =
            (encoder(false, field, strategy), encoder(true, field, strategy));
        let (mut from_full, mut from_trimmed) = (decoder(field), decoder(field));
        for (i, &(len, seed, lose_source, lose_coded)) in symbols.iter().enumerate() {
            let data = symbol(len, seed);
            let one = full.submit_source(data.clone()).unwrap();
            let other = trimmed.submit_source(data).unwrap();
            prop_assert_eq!(one.len(), other.len());
            for (one, other) in one.into_iter().zip(other) {
                let source = matches!(one, EncoderOutput::Source(_));
                let (one, other) = (raw(one), raw(other));
                let header = usize::from(one[2]) * 4;
                let used = one[header..].iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
                prop_assert_eq!(&other[header..], &one[header..header + used]);
                if source {
                    prop_assert_eq!(used, len);
                } else {
                    let first = i.saturating_sub(6);
                    let longest = symbols[first..=i].iter().map(|s| s.0).max().unwrap();
                    prop_assert!(used <= longest);
                }
                if if source { lose_source } else { lose_coded } {
                    continue;
                }
                let expected = receive(&mut from_full, &one).unwrap();
                let got = receive(&mut from_trimmed, &other).unwrap();
                prop_assert_eq!(format!("{got:?}"), format!("{expected:?}"));
            }
        }
    }
}

/// Without the option, packets are what they always were: old decoders know no
/// others.
#[test]
fn packets_are_full_by_default() {
    assert!(!EncoderConfig::builder(SYM).build().unwrap().trim());
    let mut enc = encoder(false, Field::Gf2_8, MatrixStrategy::Vandermonde);
    for _ in 0..4 {
        for out in enc.submit_source(symbol(3, 1)).unwrap() {
            let raw = raw(out);
            assert_eq!(raw[1], 0);
            assert_eq!(raw.len(), usize::from(raw[2]) * 4 + SYM);
        }
    }
}

/// A packet of the wrong size still means that the two ends are configured
/// differently, unless it says that zeros were left out.
#[test]
fn only_marked_packets_may_be_short() {
    let mut enc = encoder(true, Field::Gf2_8, MatrixStrategy::Vandermonde);
    let mut source = raw(enc.submit_source(symbol(10, 1)).unwrap().remove(0));
    let mut coded = raw(enc.generate_coded().unwrap().unwrap());
    let mismatch = |raw: &[u8]| {
        matches!(
            receive(&mut decoder(Field::Gf2_8), raw),
            Err(DelpError::SymbolSizeMismatch { expected: SYM, .. })
        )
    };
    assert!(SourcePacket::parse(&source).unwrap().header.is_trimmed());
    assert!(CodedPacket::parse(&coded).unwrap().header.is_trimmed());
    for raw in [&mut source, &mut coded] {
        assert!(!mismatch(raw));
        raw[1] = 0;
        assert!(mismatch(raw));
        // Nor may a marked one be too long.
        raw[1] = 1;
        raw.resize(usize::from(raw[2]) * 4 + SYM, 0);
        assert!(!mismatch(raw));
        raw.push(0);
        assert!(mismatch(raw));
    }
}
