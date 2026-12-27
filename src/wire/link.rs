use alloc::vec::Vec;

use super::common::CommonHeader;
use crate::error::{DelpError, Result};

/// Shows over which of two links between the same ends it came, and that this link
/// works (delp extension).
///
/// ```text
/// [CommonHeader][flags: u8][number: u8][reserved: 2 bytes]
/// [sent: u64][seen: u64][arrived: u64]
/// ```
///
/// Earlier versions neither send the second line nor read it.
///
/// Only used in sessions with a key, encrypted like everything else, and if the
/// other end has said in its [`HelloPacket`](super::HelloPacket) that it knows them.
/// Like that, it is not a variant of [`DelpPacket`](super::DelpPacket).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkPacket {
    /// Whether this is the second link (bit 0 of the flags).
    pub second: bool,
    /// Whether this answers another one, and needs no answer itself (bit 1).
    pub answer: bool,
    /// Whether the end that sends this gets no answers over this link, so that the
    /// other one had better not use it (bit 2).  Earlier versions ignore it.
    pub deaf: bool,
    /// Tells the packets over a link apart; an answer repeats that of the packet it
    /// answers.  0 from earlier versions, which do not repeat it either, and from the
    /// end that has not added the second link: after a loss it sends one over each
    /// link, which makes the other end send its own at once.
    pub number: u8,
    /// `None` from earlier versions.
    pub counts: Option<LinkCounts>,
}

/// What the end that sends a [`LinkPacket`] has counted on this link since the session
/// began.  Together with its own counts, the other end can tell how much gets lost in
/// each direction, whatever happens to single packets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkCounts {
    /// Datagrams it has sent, including this one.
    pub sent: u64,
    /// The highest `sent` that has reached it from the other end.
    pub seen: u64,
    /// Datagrams that had arrived when that one did, including it.
    pub arrived: u64,
}

impl LinkPacket {
    /// Value of the packet type in the common header.
    pub const PACKET_TYPE: u8 = 0x04;
    /// Without the counts.
    pub const SIZE: usize = 8;
    /// With them.
    pub const FULL_SIZE: usize = Self::SIZE + 3 * 8;

    /// Whether the datagram claims to be such a packet.
    pub fn matches(raw: &[u8]) -> bool {
        raw.get(3) == Some(&Self::PACKET_TYPE)
    }

    /// Ignores what a later version may append.
    pub fn parse(buf: &[u8]) -> Result<Self> {
        let header = CommonHeader::parse(buf)?;
        if header.pkt_type != Self::PACKET_TYPE {
            return Err(DelpError::UnknownPacketType(header.pkt_type));
        }
        let Some(&[flags, number, ..]) = buf.get(CommonHeader::SIZE..Self::SIZE) else {
            return Err(DelpError::BufferTooShort {
                needed: Self::SIZE,
                available: buf.len(),
            });
        };
        let counts = buf.get(Self::SIZE..Self::FULL_SIZE).map(|raw| {
            let mut words = raw
                .chunks_exact(8)
                .map(|word| word.iter().fold(0, |n, &byte| n << 8 | u64::from(byte)));
            let mut next = || words.next().unwrap_or_default();
            LinkCounts {
                sent: next(),
                seen: next(),
                arrived: next(),
            }
        });
        Ok(Self {
            second: flags & 1 != 0,
            answer: flags & 2 != 0,
            deaf: flags & 4 != 0,
            number,
            counts,
        })
    }

    pub fn serialise(&self) -> Vec<u8> {
        let flags = u8::from(self.second) + 2 * u8::from(self.answer) + 4 * u8::from(self.deaf);
        let size = if self.counts.is_some() {
            Self::FULL_SIZE
        } else {
            Self::SIZE
        };
        let mut out = Vec::with_capacity(size);
        out.push(CommonHeader::VERSION << 4);
        out.extend_from_slice(&[0, (size / 4) as u8, Self::PACKET_TYPE]);
        out.extend_from_slice(&[flags, self.number, 0, 0]);
        if let Some(counts) = &self.counts {
            for n in [counts.sent, counts.seen, counts.arrived] {
                out.extend_from_slice(&n.to_be_bytes());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::DelpPacket;

    #[test]
    fn round_trip() {
        for flags in 0..8 {
            let packet = LinkPacket {
                second: flags & 1 != 0,
                answer: flags & 2 != 0,
                deaf: flags & 4 != 0,
                number: 31 * flags,
                counts: None,
            };
            let mut raw = packet.serialise();
            assert!(LinkPacket::matches(&raw));
            assert_eq!(LinkPacket::parse(&raw).unwrap(), packet);
            assert!(DelpPacket::parse(&raw).is_err());
            raw.extend_from_slice(b"more");
            assert_eq!(LinkPacket::parse(&raw).unwrap(), packet);
            for n in 0..LinkPacket::SIZE {
                assert!(LinkPacket::parse(&raw[..n]).is_err());
            }
        }
    }

    #[test]
    fn counts_are_appended_to_what_earlier_versions_read() {
        let packet = LinkPacket {
            second: true,
            answer: false,
            deaf: true,
            number: 7,
            counts: Some(LinkCounts {
                sent: 0x0102_0304_0506_0708,
                seen: u64::MAX,
                arrived: 3,
            }),
        };
        let mut raw = packet.serialise();
        assert_eq!(raw.len(), 32);
        assert_eq!(raw[8..16], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(LinkPacket::parse(&raw).unwrap(), packet);
        let without = LinkPacket {
            counts: None,
            ..packet
        };
        // Only the length in the common header differs.
        assert_eq!(raw[3..8], without.serialise()[3..]);
        raw.extend_from_slice(b"more");
        assert_eq!(LinkPacket::parse(&raw).unwrap(), packet);
    }
}
