use alloc::vec::Vec;

use super::common::CommonHeader;
use crate::error::{DelpError, Result};

/// Shows over which of two links between the same ends it came, and that this link
/// works (delp extension).
///
/// ```text
/// [CommonHeader][flags: u8][number: u8][reserved: 2 bytes]
/// ```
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
}

impl LinkPacket {
    /// Value of the packet type in the common header.
    pub const PACKET_TYPE: u8 = 0x04;
    pub const SIZE: usize = 8;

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
        Ok(Self {
            second: flags & 1 != 0,
            answer: flags & 2 != 0,
            deaf: flags & 4 != 0,
            number,
        })
    }

    pub fn serialise(&self) -> Vec<u8> {
        let flags = u8::from(self.second) + 2 * u8::from(self.answer) + 4 * u8::from(self.deaf);
        let mut out = Vec::with_capacity(Self::SIZE);
        out.push(CommonHeader::VERSION << 4);
        out.extend_from_slice(&[0, (Self::SIZE / 4) as u8, Self::PACKET_TYPE]);
        out.extend_from_slice(&[flags, self.number, 0, 0]);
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
}
