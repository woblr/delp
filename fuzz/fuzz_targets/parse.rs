//! Any byte string either fails to parse or yields a packet that survives
//! being serialised and parsed again.
#![no_main]

use delp::wire::{CodedPacket, DelpPacket, HelloPacket, SourcePacket};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(p) = HelloPacket::parse(data) {
        assert_eq!(HelloPacket::parse(&p.serialise()).unwrap(), p);
    }
    match DelpPacket::parse(data) {
        Ok(DelpPacket::Source(p)) => {
            let raw = SourcePacket::serialise(p.source_symbol_id, p.payload, p.cci, p.tsi);
            let q = SourcePacket::parse(&raw).unwrap();
            assert_eq!(
                (p.source_symbol_id, p.payload, p.cci, p.tsi),
                (q.source_symbol_id, q.payload, q.cci, q.tsi)
            );
        }
        Ok(DelpPacket::Coded(mut p)) => {
            // Re-encode with the format our own encoder would pick.
            p.ev.id_format =
                delp::wire::ev::id_storage::IdStorageFormat::best_for(&p.ev.source_ids);
            let raw = CodedPacket::serialise(p.coded_symbol_id, &p.ev, p.payload, p.cci, p.tsi);
            let q = CodedPacket::parse(&raw).unwrap();
            assert_eq!(p.ev.source_ids, q.ev.source_ids);
            assert_eq!(p.ev.coefficients, q.ev.coefficients);
            assert_eq!(p.ev.generation, q.ev.generation);
            assert_eq!(p.ev.is_seeded(), q.ev.is_seeded());
            assert_eq!((p.payload, p.cci, p.tsi), (q.payload, q.cci, q.tsi));
        }
        Ok(DelpPacket::Feedback(p)) => {
            let q = delp::wire::FeedbackPacket::parse(&p.serialise()).unwrap();
            assert!(p.acked_ids().eq(q.acked_ids()));
        }
        Err(_) => {}
    }
});
