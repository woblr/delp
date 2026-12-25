pub mod coef_gen;
pub mod id_storage;

use alloc::vec::Vec;

use crate::config::Field;
use crate::error::{DelpError, Result};
use id_storage::IdStorageFormat;
use smallvec::SmallVec;

/// Most source IDs one encoding vector can carry (`NB_IDS` is one byte).
pub const MAX_SOURCE_IDS: usize = u8::MAX as usize;

/// Source IDs in one encoding vector must lie within this distance of each
/// other.  It keeps every ID delta representable in 16 bits and bounds the
/// memory a single packet can make the decoder allocate.
pub const MAX_ID_SPAN: u32 = 1 << 16;

/// `CCGI` of GF(2⁴) with seeded coefficients.
const CCGI_SEEDED: u8 = 2;
/// Added to `CCGI` if the source IDs are in [`IdStorageFormat::Compact`].
const CCGI_COMPACT_IDS: u8 = 8;

/// Delp Encoding Vector.
///
/// ```text
/// Byte 0: EV_LEN (8 bits) — length in 32-bit words
/// Byte 1: [CCGI:4][I:2][C:1][G:1]
/// Byte 2: NB_IDS (8 bits)
/// Byte 3: NB_COEFS (8 bits)
/// Byte 4..7: FIRST_SOURCE_ID (32 bits)
/// [If G=1] Byte 8: GENERATION (8 bits); bytes 9..11: padding (zero)
/// Then: source ID bit-field (I-format dependent, padded to 32-bit)
/// Then: coefficient bit-field (if C=1, else implicit)
/// ```
///
/// **`G` (Generation Present):** delp extension over RFC 9407.  Repurposes the
/// reserved `V` bit to signal a 1-byte `GENERATION` field after `FIRST_SOURCE_ID`.
/// Cauchy uses generation rotation to support unlimited-length sessions; the
/// receiver rotates the y-point assignment by `(coded_id + gen * K) mod cycle`
/// to keep successive cycles linearly independent.
///
/// `G=0` packets are bit-for-bit identical to RFC 9407 EVs (full backward
/// compatibility for sources where generation never advances).
///
/// `CCGI` selects GF(2⁴)=0 or GF(2⁸)=1, with Vandermonde coefficients if C=0.
/// 2 is a delp extension: GF(2⁴) with the coefficients of
/// [`seeded_coef_gf2_4`](coef_gen::seeded_coef_gf2_4), always with C=0.
/// Versions that do not know it reject the packet.
///
/// 8 is added to `CCGI` if the source IDs are in [`IdStorageFormat::Compact`],
/// with I=0.  Versions that do not know that reject the packet, too, so the
/// encoder only uses it for receivers whose feedback says that they do.
#[derive(Debug, Clone)]
pub struct EncodingVector {
    pub field: Field,
    pub coded_id: u32,
    /// Generation counter — when non-zero, serialised as the optional
    /// `GENERATION` byte and the `G` flag is set.  Used by Cauchy to rotate
    /// the y-point set so wrapped coded IDs produce independent equations.
    pub generation: u8,
    pub id_format: IdStorageFormat,
    pub source_ids: SmallVec<[u32; 64]>,
    /// Explicit per-source coefficients (empty when C=0 → implicit).
    pub coefficients: SmallVec<[u8; 64]>,
    /// Whether implicit coefficients are the seeded ones instead of Vandermonde.
    seeded: bool,
}

impl EncodingVector {
    // ── Constructors ─────────────────────────────────────────────────────

    /// Build an encoding vector with implicit Vandermonde coefficients
    /// (most bandwidth-efficient; C=0 on the wire).  Generation defaults to 0
    /// — Vandermonde does not use generation rotation.
    ///
    /// `source_ids` must be strictly ascending.
    ///
    /// # Panics
    ///
    /// Panics if there are more than [`MAX_SOURCE_IDS`] IDs.
    pub fn vandermonde(field: Field, coded_id: u32, source_ids: SmallVec<[u32; 64]>) -> Self {
        assert!(source_ids.len() <= MAX_SOURCE_IDS);
        let id_format = IdStorageFormat::best_for(&source_ids);
        Self {
            field,
            coded_id,
            generation: 0,
            id_format,
            source_ids,
            coefficients: SmallVec::new(),
            seeded: false,
        }
    }

    /// Build a GF(2⁴) encoding vector with implicit seeded coefficients, see
    /// [`seeded_coef_gf2_4`](coef_gen::seeded_coef_gf2_4).  As long as one from
    /// [`Self::vandermonde`].
    ///
    /// `source_ids` must be strictly ascending.
    ///
    /// # Panics
    ///
    /// Panics if there are more than [`MAX_SOURCE_IDS`] IDs.
    pub fn seeded(coded_id: u32, source_ids: SmallVec<[u32; 64]>) -> Self {
        Self {
            seeded: true,
            ..Self::vandermonde(Field::Gf2_4, coded_id, source_ids)
        }
    }

    /// Build an encoding vector with explicit per-source coefficients (C=1).
    /// Generation defaults to 0; use [`Self::with_generation`] to set it for
    /// Cauchy long-session rotation.
    ///
    /// `source_ids` must be strictly ascending.
    ///
    /// # Panics
    ///
    /// Panics if there are more than [`MAX_SOURCE_IDS`] IDs, or if the two
    /// lists differ in length.
    pub fn explicit(
        field: Field,
        coded_id: u32,
        source_ids: SmallVec<[u32; 64]>,
        coefficients: SmallVec<[u8; 64]>,
    ) -> Self {
        assert!(source_ids.len() <= MAX_SOURCE_IDS);
        assert_eq!(source_ids.len(), coefficients.len());
        let id_format = IdStorageFormat::best_for(&source_ids);
        Self {
            field,
            coded_id,
            generation: 0,
            id_format,
            source_ids,
            coefficients,
            seeded: false,
        }
    }

    /// Set the generation counter (for Cauchy long-session y-point rotation).
    pub fn with_generation(mut self, generation: u8) -> Self {
        self.generation = generation;
        self
    }

    /// Store the source IDs in [`IdStorageFormat::Compact`] if that is shorter.
    pub fn with_compact_ids(mut self) -> Self {
        let (Some(first), Some(last)) = (self.source_ids.first(), self.source_ids.last()) else {
            return self;
        };
        let len = |format| pad32(id_storage::encoded_len(&self.source_ids, format));
        // No receiver takes IDs that are farther apart.
        if last - first < MAX_ID_SPAN && len(IdStorageFormat::Compact) < len(self.id_format) {
            self.id_format = IdStorageFormat::Compact;
        }
        self
    }

    pub fn has_explicit_coefs(&self) -> bool {
        !self.coefficients.is_empty()
    }
    /// Whether the coefficients are those of
    /// [`seeded_coef_gf2_4`](coef_gen::seeded_coef_gf2_4).
    pub fn is_seeded(&self) -> bool {
        self.seeded
    }
    /// Coefficient of `source_ids[i]`, explicit or not.
    ///
    /// # Panics
    ///
    /// Panics if there is no such ID.
    #[inline]
    pub fn coefficient(&self, i: usize) -> u8 {
        if self.has_explicit_coefs() {
            self.coefficients[i]
        } else if self.seeded {
            coef_gen::seeded_coef_gf2_4(self.source_ids[i], self.coded_id)
        } else {
            coef_gen::vandermonde_coef(self.field, self.source_ids[i], self.coded_id)
        }
    }
    pub fn has_generation(&self) -> bool {
        self.generation != 0
    }
    pub fn nb_ids(&self) -> u8 {
        self.source_ids.len() as u8
    }
    pub fn nb_coefs(&self) -> u8 {
        self.coefficients.len() as u8
    }

    // ── Serialisation ────────────────────────────────────────────────────

    pub fn serialise(&self) -> Vec<u8> {
        let mut id_bits = id_storage::encode(&self.source_ids, self.id_format);
        let id_padded = pad32(id_bits.len());
        id_bits.resize(id_padded, 0);

        let coef_bytes = if self.has_explicit_coefs() {
            let bits = match self.field {
                Field::Gf2_8 => self.coefficients.to_vec(),
                Field::Gf2_4 => pack_nibbles(&self.coefficients),
            };
            let padded = pad32(bits.len());
            let mut v = bits;
            v.resize(padded, 0);
            v
        } else {
            Vec::new()
        };

        let has_gen = self.has_generation();
        let gen_block = if has_gen { 4 } else { 0 }; // 1 byte + 3 padding
                                                     // Fixed part: 8 bytes (ev_len + flags + nb_ids + nb_coefs + first_src_id)
                                                     //           + optional 4 bytes for the generation block
        let body_len = 8 + gen_block + id_padded + coef_bytes.len();
        let ev_len_words = body_len.div_ceil(4) as u8;

        let mut ccgi_bit: u8 = match self.field {
            Field::Gf2_4 if self.seeded => CCGI_SEEDED,
            Field::Gf2_4 => 0,
            Field::Gf2_8 => 1,
        };
        if self.id_format == IdStorageFormat::Compact {
            ccgi_bit |= CCGI_COMPACT_IDS;
        }
        let i_bits: u8 = self.id_format.wire_value();
        let c_bit: u8 = self.has_explicit_coefs() as u8;
        let g_bit: u8 = has_gen as u8;
        // bit layout: [CCGI:4][I:2][C:1][G:1]
        let byte1 = (ccgi_bit << 4) | (i_bits << 2) | (c_bit << 1) | g_bit;

        let first_src_id = self.source_ids.first().copied().unwrap_or(0);

        let mut out = Vec::with_capacity(body_len + 4);
        out.push(ev_len_words);
        out.push(byte1);
        out.push(self.nb_ids());
        out.push(self.nb_coefs());
        out.extend_from_slice(&first_src_id.to_be_bytes());
        if has_gen {
            out.push(self.generation);
            out.extend_from_slice(&[0u8; 3]); // pad to 32-bit boundary
        }
        out.extend_from_slice(&id_bits);
        out.extend_from_slice(&coef_bytes);
        out
    }

    // ── Parsing ──────────────────────────────────────────────────────────

    /// Parse an encoding vector from `buf` starting at offset 0.
    /// Returns the EV and the number of bytes consumed.
    pub fn parse(buf: &[u8], coded_id: u32) -> Result<(Self, usize)> {
        if buf.len() < 8 {
            return Err(DelpError::BufferTooShort {
                needed: 8,
                available: buf.len(),
            });
        }

        let ev_len_words = buf[0] as usize;
        let ev_bytes = ev_len_words * 4;
        if buf.len() < ev_bytes {
            return Err(DelpError::EncodingVectorOverflow {
                ev_len_words: buf[0],
            });
        }
        if ev_bytes < 8 {
            return Err(DelpError::MalformedEncodingVector {
                reason: "EV_LEN shorter than the fixed header",
            });
        }
        // Everything below reads from the declared vector only, never from
        // the payload behind it.
        let buf = &buf[..ev_bytes];

        let byte1 = buf[1];
        let compact_ids = (byte1 >> 4) & CCGI_COMPACT_IDS != 0;
        let ccgi_bit = (byte1 >> 4) & !CCGI_COMPACT_IDS;
        let i_bits = (byte1 >> 2) & 0x3;
        let c_bit = (byte1 >> 1) & 0x1;
        let g_bit = byte1 & 0x1;

        let seeded = ccgi_bit == CCGI_SEEDED;
        let field = match ccgi_bit {
            0 | CCGI_SEEDED => Field::Gf2_4,
            1 => Field::Gf2_8,
            _ => {
                return Err(DelpError::MalformedEncodingVector {
                    reason: "invalid CCGI",
                })
            }
        };

        let nb_ids = buf[2] as usize;
        let nb_coefs = buf[3] as usize;
        if nb_ids == 0 {
            return Err(DelpError::MalformedEncodingVector {
                reason: "no source IDs",
            });
        }

        if c_bit == 0 && nb_coefs != 0 {
            return Err(DelpError::CoefficientFieldInconsistency);
        }
        if c_bit == 1 && (nb_coefs != nb_ids || seeded) {
            return Err(DelpError::CoefficientFieldInconsistency);
        }

        let first_src_id = u32::from_be_bytes(buf[4..8].try_into().unwrap());

        // Optional GENERATION block: 1 byte + 3 padding when G=1.
        let (generation, body_off) = if g_bit == 1 {
            if buf.len() < 12 {
                return Err(DelpError::BufferTooShort {
                    needed: 12,
                    available: buf.len(),
                });
            }
            (buf[8], 12)
        } else {
            (0u8, 8)
        };

        let id_format = match (compact_ids, i_bits) {
            (false, _) => IdStorageFormat::from_wire(i_bits)?,
            (true, 0) => IdStorageFormat::Compact,
            (true, _) => {
                return Err(DelpError::MalformedEncodingVector {
                    reason: "two source ID formats",
                })
            }
        };
        let (source_ids, id_bytes_consumed) =
            id_storage::decode(&buf[body_off..], nb_ids, first_src_id, id_format)?;

        if source_ids.windows(2).any(|w| w[0] >= w[1]) {
            return Err(DelpError::MalformedEncodingVector {
                reason: "source IDs not strictly ascending",
            });
        }
        if source_ids[nb_ids - 1] - source_ids[0] >= MAX_ID_SPAN {
            return Err(DelpError::MalformedEncodingVector {
                reason: "source IDs too far apart",
            });
        }

        let coef_offset = body_off + pad32(id_bytes_consumed);
        let coefficients = if c_bit == 1 {
            let coef_bytes_needed = match field {
                Field::Gf2_8 => nb_coefs,
                Field::Gf2_4 => nb_coefs.div_ceil(2),
            };
            if buf.len() < coef_offset + coef_bytes_needed {
                return Err(DelpError::BufferTooShort {
                    needed: coef_offset + coef_bytes_needed,
                    available: buf.len(),
                });
            }
            let raw = &buf[coef_offset..coef_offset + coef_bytes_needed];
            match field {
                Field::Gf2_8 => SmallVec::from_slice(raw),
                Field::Gf2_4 => unpack_nibbles(raw, nb_coefs),
            }
        } else {
            SmallVec::new()
        };

        Ok((
            Self {
                field,
                coded_id,
                generation,
                id_format,
                source_ids: SmallVec::from(source_ids),
                coefficients,
                seeded,
            },
            ev_bytes,
        ))
    }
}

// ── Nibble packing for GF(2^4) coefficients ──────────────────────────────

fn pack_nibbles(coefs: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(coefs.len().div_ceil(2));
    for chunk in coefs.chunks(2) {
        let hi = chunk[0] & 0x0F;
        let lo = chunk.get(1).copied().unwrap_or(0) & 0x0F;
        out.push((hi << 4) | lo);
    }
    out
}

fn unpack_nibbles(bytes: &[u8], count: usize) -> SmallVec<[u8; 64]> {
    let mut out = SmallVec::with_capacity(count);
    for byte in bytes {
        out.push((byte >> 4) & 0x0F);
        if out.len() < count {
            out.push(byte & 0x0F);
        }
    }
    out.truncate(count);
    out
}

/// Round up to next 32-bit boundary.
#[inline(always)]
fn pad32(len: usize) -> usize {
    (len + 3) & !3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contiguous_ids(start: u32, count: u32) -> SmallVec<[u32; 64]> {
        (start..start + count).collect()
    }

    #[test]
    fn vandermonde_round_trip_gf2_8() {
        let ids = contiguous_ids(10, 8);
        let ev = EncodingVector::vandermonde(Field::Gf2_8, 3, ids.clone());
        let bytes = ev.serialise();
        let (parsed, consumed) = EncodingVector::parse(&bytes, 3).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(parsed.source_ids.as_slice(), ids.as_slice());
        assert!(!parsed.has_explicit_coefs());
        assert_eq!(parsed.field, Field::Gf2_8);
    }

    #[test]
    fn explicit_coefs_round_trip_gf2_8() {
        let ids: SmallVec<[u32; 64]> = (0..4).collect();
        let coefs: SmallVec<[u8; 64]> = smallvec::smallvec![0x01, 0x02, 0x04, 0x08];
        let ev = EncodingVector::explicit(Field::Gf2_8, 1, ids.clone(), coefs.clone());
        let bytes = ev.serialise();
        let (parsed, _) = EncodingVector::parse(&bytes, 1).unwrap();
        assert_eq!(parsed.source_ids.as_slice(), ids.as_slice());
        assert_eq!(parsed.coefficients.as_slice(), coefs.as_slice());
    }

    #[test]
    fn seeded_round_trip() {
        let ev = EncodingVector::seeded(70_000, contiguous_ids(10, 40));
        let mut bytes = ev.serialise();
        let plain = EncodingVector::vandermonde(Field::Gf2_4, 3, contiguous_ids(10, 40));
        assert_eq!(bytes.len(), plain.serialise().len());
        // Must not be 0 or 1: versions that only know those would compute
        // other coefficients and deliver garbage.
        assert_eq!(bytes[1] >> 4, 2);

        let (parsed, _) = EncodingVector::parse(&bytes, 70_000).unwrap();
        assert!(parsed.is_seeded() && !parsed.has_explicit_coefs());
        assert_eq!(parsed.field, Field::Gf2_4);
        for i in 0..40 {
            let expected = coef_gen::seeded_coef_gf2_4(10 + i as u32, 70_000);
            assert_eq!(parsed.coefficient(i), expected);
        }

        // Explicit coefficients would contradict it.
        bytes[1] |= 1 << 1;
        bytes[3] = bytes[2];
        assert!(EncodingVector::parse(&bytes, 70_000).is_err());
    }

    #[test]
    fn compact_ids_round_trip() {
        let ids: SmallVec<[u32; 64]> = (100..300).filter(|id| id % 7 != 3).collect();
        let coefs: SmallVec<[u8; 64]> = ids.iter().map(|&id| id as u8 & 15).collect();
        for ev in [
            EncodingVector::vandermonde(Field::Gf2_8, 9, ids.clone()),
            EncodingVector::seeded(9, ids.clone()),
            EncodingVector::explicit(Field::Gf2_4, 9, ids.clone(), coefs).with_generation(3),
        ] {
            let plain = ev.serialise();
            let mut bytes = ev.clone().with_compact_ids().serialise();
            assert!(bytes.len() + 80 < plain.len());
            // Versions that do not know the format must reject it, and they
            // only accept a CCGI of up to 2.
            assert!(bytes[1] >> 4 > 2);

            let (parsed, consumed) = EncodingVector::parse(&bytes, 9).unwrap();
            assert_eq!(consumed, bytes.len());
            assert_eq!(parsed.id_format, IdStorageFormat::Compact);
            assert_eq!(parsed.source_ids, ev.source_ids);
            assert_eq!(parsed.coefficients, ev.coefficients);
            assert_eq!(parsed.generation, ev.generation);
            assert_eq!(
                (parsed.field, parsed.is_seeded()),
                (ev.field, ev.is_seeded())
            );

            bytes[1] |= 1 << 2;
            assert!(EncodingVector::parse(&bytes, 9).is_err());
        }
    }

    /// Without gaps the IDs take no space at all.
    #[test]
    fn compact_ids_only_if_shorter() {
        let ev = EncodingVector::vandermonde(Field::Gf2_8, 3, contiguous_ids(10, 200));
        assert_eq!(ev.with_compact_ids().id_format, IdStorageFormat::None);
    }

    #[test]
    fn nibble_pack_unpack_roundtrip() {
        let coefs: Vec<u8> = (1..=6).collect();
        let packed = pack_nibbles(&coefs);
        let unpacked = unpack_nibbles(&packed, coefs.len());
        assert_eq!(unpacked.as_slice(), coefs.as_slice());
    }
}
