use alloc::{vec, vec::Vec};

use super::common::{CciLength, CommonHeader, PacketType};
use crate::error::{DelpError, Result};

/// Delp protocol §5.3 — Window Update (Feedback) Packet.
///
/// ```text
/// [CommonHeader][CCI?][TSI?]
/// [nb_missing_src: u32][nb_not_used_coded: u32]
/// [first_src_id: u32][plr: u8][sack_size: u8][pad: u16]
/// [sack_vector: sack_size bytes, padded to 32-bit boundary]
/// ```
///
/// The SACK vector is MSB-first: bit `i` of byte `i/8` corresponds to
/// source symbol `first_src_id + i`.  A set bit means "acknowledged".
#[derive(Debug, Clone)]
pub struct FeedbackPacket {
    /// Congestion-control information (0, 4, 8 or 12 bytes), handed to
    /// [`CongestionControl::process_cci`] by the encoder.
    ///
    /// [`CongestionControl::process_cci`]: crate::policy::CongestionControl::process_cci
    pub cci: Vec<u8>,
    pub tsi: Option<u32>,
    pub nb_missing_src: u32,
    pub nb_not_used_coded: u32,
    /// First source ID in the cumulative ACK / SACK window.
    pub first_src_id: u32,
    /// Packet loss rate, encoded as `plr * 256 / 100` (saturating at 255).
    pub plr_raw: u8,
    /// SACK bit vector — each bit acknowledges one source symbol ID.
    /// At most [`FeedbackPacket::MAX_SACK_BYTES`] long.
    pub sack: Vec<u8>,
    /// Whether the receiver knows [`IdStorageFormat::Compact`], so that coded
    /// packets for it may use it.
    ///
    /// [`IdStorageFormat::Compact`]: super::ev::id_storage::IdStorageFormat::Compact
    pub compact_ids: bool,
}

impl FeedbackPacket {
    /// Longest SACK vector the one-byte size field can describe.
    pub const MAX_SACK_BYTES: usize = u8::MAX as usize;

    // ── PLR helpers ──────────────────────────────────────────────────────

    /// Encode a loss rate in \[0.0, 1.0\] to the wire `plr` byte.
    pub fn encode_plr(loss: f64) -> u8 {
        (loss.clamp(0.0, 1.0) * 256.0).min(255.0) as u8
    }

    /// Decode the wire `plr` byte to a loss rate in \[0.0, 1.0\].
    pub fn decode_plr(raw: u8) -> f64 {
        raw as f64 / 256.0
    }

    // ── Build a feedback packet from a received-ACK bit-set ──────────────

    /// Build a feedback packet.
    ///
    /// `acked_ids` — sorted slice of source IDs that have been received
    /// and should be acknowledged.  IDs below `first_src_id`, or too far above
    /// it to fit in [`Self::MAX_SACK_BYTES`], are left out; the receiver
    /// acknowledges them in a later packet.
    pub fn build(
        first_src_id: u32,
        nb_missing_src: u32,
        nb_not_used_coded: u32,
        loss_rate: f64,
        acked_ids: &[u32],
    ) -> Self {
        let sack = build_sack(first_src_id, acked_ids);
        Self {
            cci: Vec::new(),
            tsi: None,
            nb_missing_src,
            nb_not_used_coded,
            first_src_id,
            plr_raw: Self::encode_plr(loss_rate),
            sack,
            compact_ids: true,
        }
    }

    // ── Serialisation ────────────────────────────────────────────────────

    /// # Panics
    ///
    /// Panics if `cci` is not 0, 4, 8 or 12 bytes long.
    pub fn serialise(&self) -> Vec<u8> {
        assert!(self.cci.len() % 4 == 0 && self.cci.len() <= 12);
        let cci_words = (self.cci.len() / 4) as u8;
        let sack = &self.sack[..self.sack.len().min(Self::MAX_SACK_BYTES)];
        let sack_bytes = sack.len();
        let sack_padded = (sack_bytes + 3) & !3; // round up to 32-bit
        let tsi_words = self.tsi.is_some() as u8;
        // hdr: 1(common) + cci + tsi + 4(fixed body) + SACK.  Feedback has no
        // payload, so the header length is the packet length.
        let hdr_words = 1 + cci_words + tsi_words + 4 + (sack_padded / 4) as u8;
        let total = hdr_words as usize * 4;

        let mut hdr = CommonHeader::new(
            PacketType::Feedback,
            CciLength::from_words(cci_words),
            self.tsi.is_some(),
            hdr_words,
        );

        if self.compact_ids {
            hdr.reserved |= CommonHeader::FLAG_COMPACT_IDS;
        }

        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&hdr.to_bytes());
        out.extend_from_slice(&self.cci);
        if let Some(t) = self.tsi {
            out.extend_from_slice(&t.to_be_bytes());
        }
        out.extend_from_slice(&self.nb_missing_src.to_be_bytes());
        out.extend_from_slice(&self.nb_not_used_coded.to_be_bytes());
        out.extend_from_slice(&self.first_src_id.to_be_bytes());
        out.push(self.plr_raw);
        out.push(sack_bytes as u8);
        out.extend_from_slice(&[0u8; 2]); // padding
        out.extend_from_slice(sack);
        // Pad SACK to 32-bit boundary
        out.resize(out.len() + (sack_padded - sack_bytes), 0);
        out
    }

    // ── Parsing ──────────────────────────────────────────────────────────

    pub fn parse(buf: &[u8]) -> Result<Self> {
        let header = CommonHeader::parse(buf)?;
        if header.packet_type()? != PacketType::Feedback {
            return Err(DelpError::UnknownPacketType(buf[3]));
        }
        let off = header.body_offset();
        let cci_end = CommonHeader::SIZE + header.cci_length().bytes();

        // Fixed body: nb_missing(4) + nb_not_used(4) + first_src_id(4)
        //           + plr(1) + sack_size(1) + pad(2) = 16 bytes
        if buf.len() < off + 16 {
            return Err(DelpError::BufferTooShort {
                needed: off + 16,
                available: buf.len(),
            });
        }

        let tsi = if header.has_tsi() {
            let t = u32::from_be_bytes(buf[cci_end..cci_end + 4].try_into().unwrap());
            Some(t)
        } else {
            None
        };

        let nb_missing_src = u32::from_be_bytes(buf[off..off + 4].try_into().unwrap());
        let nb_not_used_coded = u32::from_be_bytes(buf[off + 4..off + 8].try_into().unwrap());
        let first_src_id = u32::from_be_bytes(buf[off + 8..off + 12].try_into().unwrap());
        let plr_raw = buf[off + 12];
        let sack_size = buf[off + 13] as usize;
        // skip 2 padding bytes → off + 16

        let sack_start = off + 16;
        if buf.len() < sack_start + sack_size {
            return Err(DelpError::BufferTooShort {
                needed: sack_start + sack_size,
                available: buf.len(),
            });
        }
        let sack = buf[sack_start..sack_start + sack_size].to_vec();

        Ok(Self {
            cci: buf[CommonHeader::SIZE..cci_end].to_vec(),
            tsi,
            nb_missing_src,
            nb_not_used_coded,
            first_src_id,
            plr_raw,
            sack,
            compact_ids: header.reserved & CommonHeader::FLAG_COMPACT_IDS != 0,
        })
    }

    // ── SACK query ───────────────────────────────────────────────────────

    /// Returns `true` if source symbol `id` is acknowledged in this packet.
    pub fn is_acked(&self, id: u32) -> bool {
        if id < self.first_src_id {
            return false;
        }
        let offset = (id - self.first_src_id) as usize;
        let byte = offset / 8;
        let bit = 7 - (offset % 8); // MSB-first
        if byte >= self.sack.len() {
            return false;
        }
        (self.sack[byte] >> bit) & 1 == 1
    }

    /// Iterator over all acknowledged source symbol IDs.
    pub fn acked_ids(&self) -> impl Iterator<Item = u32> + '_ {
        let base = self.first_src_id;
        self.sack
            .iter()
            .enumerate()
            .flat_map(move |(byte_idx, &byte)| {
                (0..8u32).filter_map(move |bit| {
                    if (byte >> (7 - bit)) & 1 == 1 {
                        // IDs past u32::MAX do not exist; ignore such bits.
                        base.checked_add(byte_idx as u32 * 8 + bit)
                    } else {
                        None
                    }
                })
            })
    }
}

// ── Internal: build SACK bit vector ─────────────────────────────────────

fn build_sack(first_src_id: u32, acked_ids: &[u32]) -> Vec<u8> {
    if acked_ids.is_empty() {
        return Vec::new();
    }

    let last_id = *acked_ids.iter().max().unwrap();
    if last_id < first_src_id {
        return Vec::new();
    }

    let span = (last_id - first_src_id) as usize + 1;
    let byte_len = span.div_ceil(8).min(FeedbackPacket::MAX_SACK_BYTES);
    let mut sack = vec![0u8; byte_len];

    for &id in acked_ids {
        if id < first_src_id {
            continue;
        }
        let offset = (id - first_src_id) as usize;
        let byte = offset / 8;
        let bit = 7 - (offset % 8);
        if let Some(b) = sack.get_mut(byte) {
            *b |= 1 << bit;
        }
    }
    sack
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sack_round_trip() {
        let acked: Vec<u32> = vec![10, 11, 13, 15];
        let pkt = FeedbackPacket::build(10, 2, 0, 0.1, &acked);
        assert!(pkt.is_acked(10));
        assert!(pkt.is_acked(11));
        assert!(!pkt.is_acked(12));
        assert!(pkt.is_acked(13));
        assert!(!pkt.is_acked(14));
        assert!(pkt.is_acked(15));

        let collected: Vec<u32> = pkt.acked_ids().collect();
        assert_eq!(collected, vec![10, 11, 13, 15]);
    }

    #[test]
    fn serialise_parse_round_trip() {
        let acked: Vec<u32> = (0..24).filter(|i| i % 3 != 0).collect();
        let original = FeedbackPacket::build(0, 5, 2, 0.05, &acked);
        let bytes = original.serialise();
        let parsed = FeedbackPacket::parse(&bytes).unwrap();

        assert_eq!(parsed.first_src_id, original.first_src_id);
        assert_eq!(parsed.nb_missing_src, original.nb_missing_src);
        assert_eq!(parsed.nb_not_used_coded, original.nb_not_used_coded);
        assert_eq!(parsed.plr_raw, original.plr_raw);
        assert_eq!(parsed.sack, original.sack);
    }

    #[test]
    fn cci_and_tsi_round_trip() {
        let mut pkt = FeedbackPacket::build(7, 0, 0, 0.0, &[8]);
        pkt.cci = vec![1, 2, 3, 4];
        pkt.tsi = Some(0xDEAD_BEEF);
        let parsed = FeedbackPacket::parse(&pkt.serialise()).unwrap();
        assert_eq!(parsed.cci, [1, 2, 3, 4]);
        assert_eq!(parsed.tsi, Some(0xDEAD_BEEF));
        assert!(parsed.is_acked(8));
    }

    #[test]
    fn sack_is_capped_at_what_the_size_field_can_hold() {
        // Bit 2047 needs 256 bytes, which would wrap the size field to 0.
        let pkt = FeedbackPacket::build(0, 0, 0, 0.0, &[1, 2039, 2047, u32::MAX]);
        assert_eq!(pkt.sack.len(), FeedbackPacket::MAX_SACK_BYTES);
        let parsed = FeedbackPacket::parse(&pkt.serialise()).unwrap();
        assert_eq!(parsed.acked_ids().collect::<Vec<_>>(), [1, 2039]);
    }

    #[test]
    fn plr_encoding() {
        assert_eq!(FeedbackPacket::encode_plr(0.0), 0);
        assert_eq!(FeedbackPacket::encode_plr(1.0), 255);
        let v = FeedbackPacket::encode_plr(0.1);
        let r = FeedbackPacket::decode_plr(v);
        assert!((r - 0.1).abs() < 0.01);
    }
}
