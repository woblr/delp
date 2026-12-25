//! Interleaves submissions with arbitrary feedback packets.  Every coded
//! packet the encoder produces must parse.
#![no_main]

use bytes::Bytes;
use delp::codec::{DefaultEncoder, EncoderOutput};
use delp::config::EncoderConfig;
use delp::wire::{CodedPacket, FeedbackPacket};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let cfg = EncoderConfig::builder(4)
        .window_capacity(32)
        .trim(true)
        .build()
        .unwrap();
    let mut enc = DefaultEncoder::with_defaults(cfg);
    for chunk in data.chunks(24) {
        let mut symbol = *b"delp";
        symbol[usize::from(chunk[0] % 5)..].fill(0);
        let _ = enc.submit_source(Bytes::copy_from_slice(&symbol));
        if let Ok(fb) = FeedbackPacket::parse(chunk) {
            enc.handle_feedback(u64::from(chunk[0] & 1), &fb);
        }
        let ids: Vec<u32> = chunk.iter().map(|&b| b.into()).collect();
        for out in [
            enc.generate_coded(),
            enc.generate_coded_targeted(&ids),
            enc.generate_coded_for_receiver(0),
        ] {
            if let Some(EncoderOutput::Coded(raw)) = out.unwrap() {
                CodedPacket::parse(&raw).unwrap();
            }
        }
    }
});
