/// Delp protocol §5.2.1 — I-field: four source-ID storage formats.
///
/// | Wire value | Mode               | Description                                      |
/// |:----------:|:------------------:|:------------------------------------------------:|
/// | 0b00       | None               | Contiguous range `[first_src_id .. +nb_ids)`     |
/// | 0b01       | UncompressedEdges  | Raw `b_id`-bit block-edge values                 |
/// | 0b10       | CompressedList     | Delta-encoded list of every source ID            |
/// | 0b11       | CompressedEdges    | Delta-encoded block-edge boundaries              |
///
/// [`IdStorageFormat::Compact`] is a delp extension, marked in `CCGI` instead.
use alloc::vec::Vec;

use crate::error::{DelpError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdStorageFormat {
    None,
    UncompressedEdges,
    CompressedList,
    CompressedEdges,
    /// The lengths of the runs of consecutive IDs and of the gaps between them,
    /// in as few bits as each takes.
    ///
    /// ```text
    /// [k:4] run (gap run)*
    /// ```
    ///
    /// Runs are Elias gamma codes and gaps are exponential Golomb codes of order
    /// `k`, which the encoder chooses.  All lengths are at least 1.  The list ends
    /// with the run that completes `NB_IDS`.
    Compact,
}

impl IdStorageFormat {
    pub fn from_wire(v: u8) -> Result<Self> {
        match v & 0x3 {
            0 => Ok(Self::None),
            1 => Ok(Self::UncompressedEdges),
            2 => Ok(Self::CompressedList),
            3 => Ok(Self::CompressedEdges),
            _ => unreachable!(),
        }
    }

    pub fn wire_value(self) -> u8 {
        match self {
            // I is not used and stays 0.
            Self::None | Self::Compact => 0,
            Self::UncompressedEdges => 1,
            Self::CompressedList => 2,
            Self::CompressedEdges => 3,
        }
    }

    /// Choose the most bandwidth-efficient format for a strictly ascending
    /// ID set, other than [`Compact`](Self::Compact), which not every receiver
    /// knows.
    pub fn best_for(ids: &[u32]) -> Self {
        if ids.is_empty() {
            return Self::None;
        }
        if is_contiguous(ids) {
            return Self::None;
        }
        // Both compressed formats store 16-bit gaps.
        if ids.windows(2).any(|w| w[1] - w[0] > u16::MAX as u32) {
            return Self::UncompressedEdges;
        }
        let list_bytes = (ids.len() - 1) * 2;
        let edge_bytes = to_blocks(ids).len() * 4;
        if edge_bytes < list_bytes {
            Self::CompressedEdges
        } else {
            Self::CompressedList
        }
    }
}

// ── Encoding ─────────────────────────────────────────────────────────────

/// Encode source IDs into a raw byte vector according to `format`.
/// The returned bytes are NOT padded; the caller pads to 32-bit boundary.
pub fn encode(ids: &[u32], format: IdStorageFormat) -> Vec<u8> {
    if ids.is_empty() {
        return Vec::new();
    }
    match format {
        IdStorageFormat::None => {
            // No bit field needed — IDs are implicit from first_src_id + nb_ids.
            Vec::new()
        }
        IdStorageFormat::CompressedList => encode_compressed_list(ids),
        IdStorageFormat::UncompressedEdges => encode_uncompressed_edges(ids),
        IdStorageFormat::CompressedEdges => encode_compressed_edges(ids),
        IdStorageFormat::Compact => encode_compact(ids),
    }
}

/// The most bits an ID distance within an encoding vector takes.
const MAX_LENGTH_BITS: u32 = 16;

/// Bits that [`BitWriter::write_length`] takes for `len`.
fn length_bits(len: u32, k: u32) -> usize {
    let v = len - 1 + (1 << k);
    (2 * v.ilog2() + 1 - k) as usize
}

/// The gaps between blocks, and the order of the codes for them.  Half the mean
/// gives lists within 1 % of the best order's, for losses of 2 to 60 %.
fn gaps(blocks: &[(u32, u32)]) -> (impl Iterator<Item = u32> + '_, u32) {
    let gaps = blocks.windows(2).map(|b| b[1].0 - b[0].0 - b[0].1);
    let mean = gaps.clone().sum::<u32>() / (blocks.len() as u32 - 1).max(1);
    (gaps, (mean / 2).max(1).ilog2())
}

fn encode_compact(ids: &[u32]) -> Vec<u8> {
    let blocks = to_blocks(ids);
    let (gaps, k) = gaps(&blocks);
    let mut writer = BitWriter::new();
    writer.write_bits(k, 4);
    writer.write_length(blocks[0].1, 0);
    for (gap, block) in gaps.zip(&blocks[1..]) {
        writer.write_length(gap, k);
        writer.write_length(block.1, 0);
    }
    writer.finish()
}

/// Length of what [`encode`] returns.  The IDs must lie within
/// [`MAX_ID_SPAN`](super::MAX_ID_SPAN) of each other.
pub(crate) fn encoded_len(ids: &[u32], format: IdStorageFormat) -> usize {
    if ids.is_empty() {
        return 0;
    }
    match format {
        IdStorageFormat::None => 0,
        IdStorageFormat::CompressedList => (ids.len() - 1) * 2,
        IdStorageFormat::UncompressedEdges => to_blocks(ids).len() * 8,
        IdStorageFormat::CompressedEdges => to_blocks(ids).len() * 4,
        IdStorageFormat::Compact => {
            let blocks = to_blocks(ids);
            let (gaps, k) = gaps(&blocks);
            let runs: usize = blocks.iter().map(|b| length_bits(b.1, 0)).sum();
            let gaps: usize = gaps.map(|gap| length_bits(gap, k)).sum();
            (4 + runs + gaps).div_ceil(8)
        }
    }
}

fn encode_compressed_list(ids: &[u32]) -> Vec<u8> {
    // Delta-encode: write differences between consecutive IDs as variable-length
    // bit fields.  For simplicity we use 16-bit deltas (good enough for typical
    // windows ≤ 65535 apart).
    let mut writer = BitWriter::new();
    let mut prev = ids[0];
    // First ID is encoded in FIRST_SOURCE_ID field, so we only write deltas for the rest.
    for &id in ids.iter().skip(1) {
        let delta = id.wrapping_sub(prev);
        // Encode as 16-bit little-endian varint for simplicity
        writer.write_bits(delta, 16);
        prev = id;
    }
    writer.finish()
}

fn encode_uncompressed_edges(ids: &[u32]) -> Vec<u8> {
    // Encode run boundaries: for each contiguous block write (start, end-exclusive)
    // as 32-bit values relative to first_src_id.
    let blocks = to_blocks(ids);
    let mut out = Vec::with_capacity(blocks.len() * 8);
    let base = ids[0];
    for (start, len) in blocks {
        out.extend_from_slice(&(start - base).to_be_bytes());
        out.extend_from_slice(&(start - base + len).to_be_bytes());
    }
    out
}

fn encode_compressed_edges(ids: &[u32]) -> Vec<u8> {
    let blocks = to_blocks(ids);
    let mut writer = BitWriter::new();
    let base = ids[0];
    let mut prev = 0u32;
    for (start, len) in blocks {
        let d_start = (start - base) - prev;
        writer.write_bits(d_start, 16);
        writer.write_bits(len, 16);
        prev = start - base + len;
    }
    writer.finish()
}

// ── Decoding ─────────────────────────────────────────────────────────────

/// Decode source IDs from the bit-field portion of an encoding vector.
///
/// Returns the decoded ID list and the number of bytes consumed from `buf`.
pub fn decode(
    buf: &[u8],
    nb_ids: usize,
    first_src_id: u32,
    format: IdStorageFormat,
) -> Result<(Vec<u32>, usize)> {
    match format {
        IdStorageFormat::None => {
            let mut ids = Vec::with_capacity(nb_ids);
            push_run(&mut ids, first_src_id as u64, nb_ids as u64, nb_ids)?;
            Ok((ids, 0))
        }
        IdStorageFormat::CompressedList => decode_compressed_list(buf, nb_ids, first_src_id),
        IdStorageFormat::UncompressedEdges => decode_uncompressed_edges(buf, nb_ids, first_src_id),
        IdStorageFormat::CompressedEdges => decode_compressed_edges(buf, nb_ids, first_src_id),
        IdStorageFormat::Compact => decode_compact(buf, nb_ids, first_src_id),
    }
}

fn decode_compact(buf: &[u8], nb_ids: usize, first_src_id: u32) -> Result<(Vec<u32>, usize)> {
    const MALFORMED: DelpError = DelpError::MalformedEncodingVector {
        reason: "malformed compact ID list",
    };
    let mut ids = Vec::with_capacity(nb_ids);
    let mut reader = BitReader::new(buf);
    if reader.remaining_bits() < 4 {
        return Err(MALFORMED);
    }
    let k = reader.read_bits(4);
    let mut start = u64::from(first_src_id);
    loop {
        let run = u64::from(reader.read_length(0).ok_or(MALFORMED)?);
        push_run(&mut ids, start, run, nb_ids)?;
        if ids.len() == nb_ids {
            return Ok((ids, reader.bytes_consumed()));
        }
        let gap = u64::from(reader.read_length(k).ok_or(MALFORMED)?);
        start += run + gap;
    }
}

fn decode_compressed_list(
    buf: &[u8],
    nb_ids: usize,
    first_src_id: u32,
) -> Result<(Vec<u32>, usize)> {
    if nb_ids == 0 {
        return Ok((Vec::new(), 0));
    }
    let mut ids = Vec::with_capacity(nb_ids);
    ids.push(first_src_id);

    let needed = (nb_ids - 1) * 2; // 16 bits per delta
    if buf.len() < needed {
        return Err(DelpError::MalformedEncodingVector {
            reason: "CompressedList buffer too short",
        });
    }

    let mut reader = BitReader::new(buf);
    let mut prev = first_src_id;
    for _ in 1..nb_ids {
        let delta = reader.read_bits(16);
        prev = prev.checked_add(delta).ok_or(ID_OVERFLOW)?;
        ids.push(prev);
    }
    let bytes_read = reader.bytes_consumed();
    Ok((ids, bytes_read))
}

fn decode_uncompressed_edges(
    buf: &[u8],
    nb_ids: usize,
    first_src_id: u32,
) -> Result<(Vec<u32>, usize)> {
    // Each block = 2 × u32 (start_delta, end_delta)
    let mut ids = Vec::with_capacity(nb_ids);
    let mut off = 0usize;
    while ids.len() < nb_ids {
        if buf.len() < off + 8 {
            return Err(DelpError::MalformedEncodingVector {
                reason: "UncompressedEdges truncated",
            });
        }
        let start_delta = u32::from_be_bytes(buf[off..off + 4].try_into().unwrap());
        let end_delta = u32::from_be_bytes(buf[off + 4..off + 8].try_into().unwrap());
        off += 8;
        let len = end_delta.saturating_sub(start_delta);
        let start = first_src_id as u64 + start_delta as u64;
        push_run(&mut ids, start, len as u64, nb_ids)?;
    }
    Ok((ids, off))
}

fn decode_compressed_edges(
    buf: &[u8],
    nb_ids: usize,
    first_src_id: u32,
) -> Result<(Vec<u32>, usize)> {
    let mut ids = Vec::with_capacity(nb_ids);
    let mut reader = BitReader::new(buf);
    let mut abs = first_src_id as u64;
    while ids.len() < nb_ids {
        if reader.remaining_bits() < 32 {
            return Err(DelpError::MalformedEncodingVector {
                reason: "CompressedEdges truncated",
            });
        }
        let start = abs + reader.read_bits(16) as u64;
        let len = reader.read_bits(16) as u64;
        push_run(&mut ids, start, len, nb_ids)?;
        abs = start + len;
    }
    Ok((ids, reader.bytes_consumed()))
}

// ── Helpers ───────────────────────────────────────────────────────────────

const ID_OVERFLOW: DelpError = DelpError::MalformedEncodingVector {
    reason: "source ID overflows u32",
};

/// Append the `len` IDs starting at `start`, rejecting runs that are empty,
/// exceed the declared `nb_ids`, or leave the u32 ID space.  The checks come
/// first, so a hostile length never turns into work or memory.
fn push_run(ids: &mut Vec<u32>, start: u64, len: u64, nb_ids: usize) -> Result<()> {
    if len == 0 && nb_ids != 0 {
        return Err(DelpError::MalformedEncodingVector {
            reason: "empty source ID block",
        });
    }
    if len > (nb_ids - ids.len()) as u64 {
        return Err(DelpError::MalformedEncodingVector {
            reason: "source ID blocks exceed NB_IDS",
        });
    }
    if start + len > u32::MAX as u64 + 1 {
        return Err(ID_OVERFLOW);
    }
    ids.extend((start..start + len).map(|id| id as u32));
    Ok(())
}

fn is_contiguous(ids: &[u32]) -> bool {
    ids.windows(2).all(|w| w[0].checked_add(1) == Some(w[1]))
}

/// Split an ascending ID slice into contiguous blocks of (start, length).
///
/// Not (start, end): the end of a block with the last ID does not fit in a u32.
fn to_blocks(ids: &[u32]) -> Vec<(u32, u32)> {
    let mut blocks: Vec<(u32, u32)> = Vec::new();
    for &id in ids {
        match blocks.last_mut() {
            Some((start, len)) if id - *start == *len => *len += 1,
            _ => blocks.push((id, 1)),
        }
    }
    blocks
}

// ── BitWriter / BitReader ─────────────────────────────────────────────────

struct BitWriter {
    buf: Vec<u8>,
    cur_byte: u8,
    bit_pos: u8, // bits written into cur_byte (0..8)
}

impl BitWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            cur_byte: 0,
            bit_pos: 0,
        }
    }

    fn write_bits(&mut self, value: u32, nbits: u8) {
        for i in (0..nbits).rev() {
            let bit = ((value >> i) & 1) as u8;
            self.cur_byte = (self.cur_byte << 1) | bit;
            self.bit_pos += 1;
            if self.bit_pos == 8 {
                self.buf.push(self.cur_byte);
                self.cur_byte = 0;
                self.bit_pos = 0;
            }
        }
    }

    /// Exponential Golomb code of order `k` for a length of at least 1; with
    /// `k` = 0 this is the Elias gamma code.
    fn write_length(&mut self, len: u32, k: u32) {
        let v = len - 1 + (1 << k);
        let bits = v.ilog2() + 1;
        self.write_bits(0, (bits - 1 - k) as u8);
        self.write_bits(v, bits as u8);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_pos > 0 {
            self.buf.push(self.cur_byte << (8 - self.bit_pos));
        }
        self.buf
    }
}

struct BitReader<'a> {
    buf: &'a [u8],
    byte_i: usize,
    bit_pos: u8, // bits consumed in current byte (0..8)
}

impl<'a> BitReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            byte_i: 0,
            bit_pos: 0,
        }
    }

    fn read_bits(&mut self, nbits: u8) -> u32 {
        let mut val = 0u32;
        for _ in 0..nbits {
            if self.byte_i >= self.buf.len() {
                break;
            }
            let bit = (self.buf[self.byte_i] >> (7 - self.bit_pos)) & 1;
            val = (val << 1) | bit as u32;
            self.bit_pos += 1;
            if self.bit_pos == 8 {
                self.byte_i += 1;
                self.bit_pos = 0;
            }
        }
        val
    }

    /// Reads what [`BitWriter::write_length`] wrote.  `None` if the buffer ends
    /// before the code does, or if the length is out of range.
    fn read_length(&mut self, k: u32) -> Option<u32> {
        let mut bits = k;
        loop {
            if self.remaining_bits() == 0 {
                return None;
            }
            if self.read_bits(1) == 1 {
                break;
            }
            bits += 1;
            if bits > MAX_LENGTH_BITS {
                return None;
            }
        }
        if self.remaining_bits() < bits as usize {
            return None;
        }
        let v = (1 << bits) | self.read_bits(bits as u8);
        Some(v - (1 << k) + 1)
    }

    fn bytes_consumed(&self) -> usize {
        if self.bit_pos > 0 {
            self.byte_i + 1
        } else {
            self.byte_i
        }
    }

    fn remaining_bits(&self) -> usize {
        let remaining_bytes = self.buf.len().saturating_sub(self.byte_i);
        remaining_bytes * 8 - self.bit_pos as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(ids: &[u32], format: IdStorageFormat) {
        let encoded = encode(ids, format);
        assert_eq!(encoded.len(), encoded_len(ids, format));
        let (decoded, _) = decode(&encoded, ids.len(), ids[0], format).unwrap();
        assert_eq!(decoded, ids, "round-trip failed for {format:?}");
    }

    #[test]
    fn none_format() {
        let ids: Vec<u32> = (5..15).collect();
        round_trip(&ids, IdStorageFormat::None);
    }

    #[test]
    fn compressed_list_non_contiguous() {
        let ids = vec![1u32, 3, 7, 8, 15, 100];
        round_trip(&ids, IdStorageFormat::CompressedList);
    }

    #[test]
    fn uncompressed_edges() {
        let ids = vec![1u32, 2, 3, 10, 11, 20];
        round_trip(&ids, IdStorageFormat::UncompressedEdges);
    }

    #[test]
    fn compressed_edges() {
        let ids = vec![0u32, 1, 2, 5, 6, 7, 20];
        round_trip(&ids, IdStorageFormat::CompressedEdges);
    }

    /// The block that ends with the last ID has no exclusive end in a u32.
    #[test]
    fn blocks_up_to_the_last_id() {
        const MAX: u32 = u32::MAX;
        for ids in [&[MAX - 9, MAX - 8, MAX - 1, MAX][..], &[MAX - 5, MAX]] {
            round_trip(ids, IdStorageFormat::UncompressedEdges);
            round_trip(ids, IdStorageFormat::CompressedEdges);
            round_trip(ids, IdStorageFormat::best_for(ids));
        }
    }

    #[test]
    fn best_for_contiguous() {
        let ids: Vec<u32> = (10..20).collect();
        assert_eq!(IdStorageFormat::best_for(&ids), IdStorageFormat::None);
    }

    #[test]
    fn best_for_picks_smallest() {
        // Two long runs: edges cost 8 bytes, a list would cost 38.
        let runs: Vec<u32> = (0..10).chain(20..30).collect();
        assert_eq!(
            IdStorageFormat::best_for(&runs),
            IdStorageFormat::CompressedEdges
        );
        // Isolated IDs: a list costs 2 bytes per ID, edges 4.
        let sparse = [1u32, 3, 5, 7];
        assert_eq!(
            IdStorageFormat::best_for(&sparse),
            IdStorageFormat::CompressedList
        );
        // A gap that does not fit in 16 bits.
        let far = [1u32, 100_000];
        assert_eq!(
            IdStorageFormat::best_for(&far),
            IdStorageFormat::UncompressedEdges
        );
        for ids in [&runs[..], &sparse[..], &far[..]] {
            round_trip(ids, IdStorageFormat::best_for(ids));
        }
    }

    #[test]
    fn compact() {
        let worst: Vec<u32> = (0..255).map(|i| i * 257).collect();
        let lists = [
            vec![5],
            (5..260).collect(),
            vec![0, 1, 2, 5, 6, 7, 20],
            vec![7, 7 + (1 << 16) - 1],
            vec![u32::MAX - 9, u32::MAX - 1, u32::MAX],
            (0..255).map(|i| i * 2).collect(),
            worst,
        ];
        for ids in lists {
            round_trip(&ids, IdStorageFormat::Compact);
        }
    }

    /// Half of 508 symbols are missing: 2 bytes each in a plain list.
    #[test]
    fn compact_is_short() {
        let ids: Vec<u32> = (0..254).map(|i| i * 2).collect();
        assert_eq!(encoded_len(&ids, IdStorageFormat::best_for(&ids)), 506);
        assert_eq!(encoded_len(&ids, IdStorageFormat::Compact), 64);
    }

    #[test]
    fn compact_rejects_what_it_cannot_mean() {
        let ids = [0u32, 1, 2, 5, 6, 7, 20];
        let good = encode(&ids, IdStorageFormat::Compact);
        let decode =
            |buf: &[u8], nb_ids, first| decode(buf, nb_ids, first, IdStorageFormat::Compact);
        // Cut off anywhere.
        for len in 0..good.len() {
            assert!(decode(&good[..len], ids.len(), 0).is_err());
        }
        // A run longer than the list, IDs that do not exist, endless zeros.
        assert!(decode(&good, 2, 0).is_err());
        assert!(decode(&good, ids.len(), u32::MAX - 10).is_err());
        assert!(decode(&[0; 64], ids.len(), 0).is_err());
        assert!(decode(&[0xF0; 1], ids.len(), 0).is_err());
    }

    #[test]
    fn best_for_non_contiguous() {
        let ids = vec![1u32, 3, 5];
        assert_ne!(IdStorageFormat::best_for(&ids), IdStorageFormat::None);
    }
}
