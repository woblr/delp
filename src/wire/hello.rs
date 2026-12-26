use alloc::vec::Vec;

use super::common::CommonHeader;
use crate::config::{Field, MAX_WINDOW};
use crate::error::{DelpError, Result};

/// Announces what a sender is going to send, so that the other end can set up
/// its decoder (delp extension).
///
/// ```text
/// [CommonHeader][nonce: u32][peer_nonce: u32]
/// [symbol_size: u16][window: u16][field bits: u8][confirmed: u8]
/// [options: u8][reserved: 1 byte]
/// ```
///
/// Later versions may append fields: a receiver ignores what follows.  It is not
/// a variant of [`DelpPacket`](super::DelpPacket), whose parser rejects it as an
/// unknown type, as versions that predate it do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloPacket {
    /// Identifies the session of the end that sent this.  Never 0.
    pub nonce: u32,
    /// The nonce received from the other end, 0 if none was yet.
    pub peer_nonce: u32,
    pub symbol_size: u16,
    /// Capacity of the encoding window.
    pub window: u16,
    pub field: Field,
    /// Whether the end that sent this knows that the other one got its
    /// parameters.  If not, it needs an answer.
    pub confirmed: bool,
    /// Whether the decoder of the end that sent this takes packets from which
    /// zeros were left out (bit 0 of the options).  Earlier versions send 0.
    pub takes_trimmed: bool,
    /// Whether that end finds all messages in a symbol that several share (bit 1
    /// of the options).  Earlier versions send 0.
    pub takes_shared: bool,
    /// Whether that end knows [`LinkPacket`](super::LinkPacket)s (bit 2 of the
    /// options).  Earlier versions send 0.
    pub takes_links: bool,
}

impl HelloPacket {
    /// Value of the packet type in the common header.
    pub const PACKET_TYPE: u8 = 0x03;
    /// Bytes this version writes, and needs.
    pub const SIZE: usize = 20;
    const TAKES_TRIMMED: u8 = 1;
    const TAKES_SHARED: u8 = 2;
    const TAKES_LINKS: u8 = 4;

    /// Whether the datagram claims to be such a packet.
    pub fn matches(raw: &[u8]) -> bool {
        raw.get(3) == Some(&Self::PACKET_TYPE)
    }

    pub fn parse(buf: &[u8]) -> Result<Self> {
        let header = CommonHeader::parse(buf)?;
        if header.pkt_type != Self::PACKET_TYPE {
            return Err(DelpError::UnknownPacketType(header.pkt_type));
        }
        let Some(body) = buf.get(CommonHeader::SIZE..Self::SIZE) else {
            return Err(DelpError::BufferTooShort {
                needed: Self::SIZE,
                available: buf.len(),
            });
        };
        if header.hdr_len_bytes() < Self::SIZE || header.body_offset() != CommonHeader::SIZE {
            return Err(DelpError::InvalidHeaderLength {
                hdr_len_words: header.hdr_len_words,
                packet_len: buf.len(),
            });
        }
        let u32_at =
            |i: usize| u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]);
        let u16_at = |i: usize| u16::from_be_bytes([body[i], body[i + 1]]);
        let hello = Self {
            nonce: u32_at(0),
            peer_nonce: u32_at(4),
            symbol_size: u16_at(8),
            window: u16_at(10),
            field: match body[12] {
                8 => Field::Gf2_8,
                4 => Field::Gf2_4,
                // One that only a later version can know.
                other => return Err(DelpError::UnsupportedVersion(other)),
            },
            confirmed: body[13] != 0,
            takes_trimmed: body[14] & Self::TAKES_TRIMMED != 0,
            takes_shared: body[14] & Self::TAKES_SHARED != 0,
            takes_links: body[14] & Self::TAKES_LINKS != 0,
        };
        if hello.symbol_size == 0 {
            return Err(DelpError::InvalidSymbolSize(0));
        }
        if hello.window == 0 || usize::from(hello.window) > MAX_WINDOW {
            return Err(DelpError::InvalidWindowCapacity);
        }
        Ok(hello)
    }

    pub fn serialise(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.push(CommonHeader::VERSION << 4);
        out.push(0);
        out.push((Self::SIZE / 4) as u8);
        out.push(Self::PACKET_TYPE);
        out.extend_from_slice(&self.nonce.to_be_bytes());
        out.extend_from_slice(&self.peer_nonce.to_be_bytes());
        out.extend_from_slice(&self.symbol_size.to_be_bytes());
        out.extend_from_slice(&self.window.to_be_bytes());
        out.push(match self.field {
            Field::Gf2_8 => 8,
            Field::Gf2_4 => 4,
        });
        out.push(u8::from(self.confirmed));
        out.push(
            u8::from(self.takes_trimmed) * Self::TAKES_TRIMMED
                + u8::from(self.takes_shared) * Self::TAKES_SHARED
                + u8::from(self.takes_links) * Self::TAKES_LINKS,
        );
        out.push(0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::DelpPacket;

    fn hello() -> HelloPacket {
        HelloPacket {
            nonce: 0x0102_0304,
            peer_nonce: 7,
            symbol_size: 1200,
            window: 2040,
            field: Field::Gf2_4,
            confirmed: true,
            takes_trimmed: true,
            takes_shared: true,
            takes_links: true,
        }
    }

    #[test]
    fn round_trip() {
        let raw = hello().serialise();
        assert_eq!(raw.len(), HelloPacket::SIZE);
        assert!(HelloPacket::matches(&raw));
        assert_eq!(HelloPacket::parse(&raw).unwrap(), hello());
    }

    #[test]
    fn ignores_what_later_versions_append() {
        let mut raw = hello().serialise();
        raw[2] += 1;
        raw.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(HelloPacket::parse(&raw).unwrap(), hello());
    }

    /// Versions that predate the options send zeros there.
    #[test]
    fn options_are_off_in_earlier_versions() {
        let mut raw = hello().serialise();
        for (options, takes_trimmed) in [(0, false), (1, true)] {
            raw[18] = options;
            let old = HelloPacket {
                takes_trimmed,
                takes_shared: false,
                takes_links: false,
                ..hello()
            };
            assert_eq!(HelloPacket::parse(&raw).unwrap(), old);
            assert_eq!(old.serialise(), raw);
        }
    }

    #[test]
    fn rejects_malformed_packets() {
        let raw = hello().serialise();
        for n in 0..raw.len() {
            assert!(HelloPacket::parse(&raw[..n]).is_err(), "{n} bytes");
        }
        // Header length, options, symbol size, window, field.
        for (at, bytes) in [
            (2, &[4][..]),
            (0, &[0x14]),
            (12, &[0, 0]),
            (14, &[0, 0]),
            (14, &[0xff, 0xff]),
            (16, &[16]),
        ] {
            let mut bad = raw.clone();
            bad[at..at + bytes.len()].copy_from_slice(bytes);
            assert!(HelloPacket::parse(&bad).is_err(), "{bytes:?} at {at}");
        }
    }

    #[test]
    fn is_an_unknown_type_to_the_packet_parser() {
        assert!(matches!(
            DelpPacket::parse(&hello().serialise()),
            Err(DelpError::UnknownPacketType(3))
        ));
    }
}
