use alloc::collections::{btree_map, BTreeMap};
use alloc::{vec, vec::Vec};

use bytes::Bytes;
use smallvec::SmallVec;

use crate::config::Field;
use crate::error::{DelpError, Result};
use crate::gf::simd::ops::{
    mul_acc_gf2_4, mul_acc_gf2_8, mul_acc_many_gf2_4, mul_acc_many_gf2_8, mul_scale_gf2_4,
    mul_scale_gf2_8,
};
use crate::policy::SourceSymbolId;
use crate::wire::ev::{EncodingVector, MAX_ID_SPAN};

// ── Dense coefficient row ─────────────────────────────────────────────────

/// Coefficients of one equation, stored densely and indexed by
/// `source_id - base_id`.  Dense storage gives O(1) access and turns
/// `subtract_scaled` into a tight SIMD loop.
#[derive(Debug, Clone)]
struct DenseCoefs {
    /// Source ID of `coefs[0]`.
    base_id: SourceSymbolId,
    coefs: Vec<u8>,
}

impl DenseCoefs {
    fn new(base_id: SourceSymbolId, len: usize) -> Self {
        Self {
            base_id,
            coefs: vec![0u8; len],
        }
    }

    #[inline]
    fn get(&self, id: SourceSymbolId) -> u8 {
        id.checked_sub(self.base_id)
            .and_then(|idx| self.coefs.get(idx as usize))
            .copied()
            .unwrap_or(0)
    }

    /// Set the coefficient of `id` to zero and return its previous value.
    #[inline]
    fn take(&mut self, id: SourceSymbolId) -> u8 {
        id.checked_sub(self.base_id)
            .and_then(|idx| self.coefs.get_mut(idx as usize))
            .map(core::mem::take)
            .unwrap_or(0)
    }

    /// XOR-accumulate `factor * other` into self, growing to cover it.
    fn subtract_scaled(&mut self, other: &DenseCoefs, factor: u8, field: Field) {
        if other.coefs.is_empty() || factor == 0 {
            return;
        }
        if other.base_id < self.base_id {
            let prepend = (self.base_id - other.base_id) as usize;
            self.coefs.splice(0..0, core::iter::repeat_n(0, prepend));
            self.base_id = other.base_id;
        }
        let off = (other.base_id - self.base_id) as usize;
        let end = off + other.coefs.len();
        if end > self.coefs.len() {
            self.coefs.resize(end, 0);
        }
        mul_acc(&mut self.coefs[off..end], &other.coefs, factor, field);
    }

    /// Drop leading and trailing zeros so rows do not keep growing over a
    /// long session.
    fn trim(&mut self) {
        let end = self
            .coefs
            .iter()
            .rposition(|&c| c != 0)
            .map_or(0, |i| i + 1);
        self.coefs.truncate(end);
        let start = self.coefs.iter().position(|&c| c != 0).unwrap_or(0);
        self.coefs.drain(..start);
        self.base_id += start as u32;
    }

    /// First source ID with a non-zero coefficient, and that coefficient.
    fn pivot(&self) -> Option<(SourceSymbolId, u8)> {
        self.coefs
            .iter()
            .position(|&c| c != 0)
            .map(|i| (self.base_id + i as u32, self.coefs[i]))
    }

    /// True when exactly one non-zero coefficient remains (= recovery).
    fn is_singleton(&self) -> bool {
        self.coefs.iter().filter(|&&c| c != 0).take(2).count() == 1
    }
}

// ── MatrixRow ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct MatrixRow {
    coefs: DenseCoefs,
    payload: Vec<u8>,
}

impl MatrixRow {
    fn subtract_scaled(&mut self, other: &MatrixRow, factor: u8, field: Field) {
        self.coefs.subtract_scaled(&other.coefs, factor, field);
        mul_acc(&mut self.payload, &other.payload, factor, field);
    }

    /// Substitute a known symbol.  Returns `true` if the row referenced it.
    fn substitute(&mut self, id: SourceSymbolId, data: &[u8], field: Field) -> bool {
        let c = self.coefs.take(id);
        if c != 0 {
            mul_acc(&mut self.payload, data, c, field);
        }
        c != 0
    }

    fn scale(&mut self, factor: u8, field: Field) {
        match field {
            Field::Gf2_8 => {
                mul_scale_gf2_8(&mut self.coefs.coefs, factor);
                mul_scale_gf2_8(&mut self.payload, factor);
            }
            Field::Gf2_4 => {
                mul_scale_gf2_4(&mut self.coefs.coefs, factor);
                mul_scale_gf2_4(&mut self.payload, factor);
            }
        }
    }
}

// ── Lookup ────────────────────────────────────────────────────────────────

/// Finds the symbols of a packet among the known ones.
///
/// Source IDs nearly always ascend in small steps, so walking along the map is
/// much faster than searching it for each.  Any other order works too.
struct Lookup<'a> {
    known: &'a BTreeMap<SourceSymbolId, Bytes>,
    rest: btree_map::Range<'a, SourceSymbolId, Bytes>,
    /// The first entry at or above `last`.
    next: Option<(&'a SourceSymbolId, &'a Bytes)>,
    last: SourceSymbolId,
}

impl<'a> Lookup<'a> {
    /// Search anew instead of walking further than this.
    const MAX_STEP: u32 = 8;

    fn new(known: &'a BTreeMap<SourceSymbolId, Bytes>) -> Self {
        let mut rest = known.range(..);
        let next = rest.next();
        Self {
            known,
            rest,
            next,
            last: 0,
        }
    }

    fn get(&mut self, id: SourceSymbolId) -> Option<&'a Bytes> {
        // Also true when `id` is below `last`.
        if id.wrapping_sub(self.last) > Self::MAX_STEP {
            self.rest = self.known.range(id..);
            self.next = self.rest.next();
        }
        self.last = id;
        while let Some((&key, data)) = self.next {
            if key >= id {
                return (key == id).then_some(data);
            }
            self.next = self.rest.next();
        }
        None
    }
}

// ── GF helpers ────────────────────────────────────────────────────────────

#[inline]
fn mul_acc(dst: &mut [u8], src: &[u8], coef: u8, field: Field) {
    match field {
        Field::Gf2_8 => mul_acc_gf2_8(dst, src, coef),
        Field::Gf2_4 => mul_acc_gf2_4(dst, src, coef),
    }
}

/// Payloads to add up, with their coefficients.
type Terms<'a> = SmallVec<[(&'a [u8], u8); 64]>;

fn mul_acc_many(dst: &mut [u8], terms: &Terms<'_>, field: Field) {
    match field {
        Field::Gf2_8 => mul_acc_many_gf2_8(dst, terms),
        Field::Gf2_4 => mul_acc_many_gf2_4(dst, terms),
    }
}

fn gf_inv(v: u8, field: Field) -> Result<u8> {
    use crate::gf::{Field as GfField, Gf2_4, Gf2_8};
    if v == 0 {
        return Err(DelpError::DivisionByZero);
    }
    Ok(match field {
        Field::Gf2_8 => Gf2_8::new(v).inv().to_u8(),
        Field::Gf2_4 => Gf2_4::new(v & 0x0F).inv().to_u8(),
    })
}

// ── DecodingMatrix ────────────────────────────────────────────────────────

/// Incremental Gaussian elimination decoding matrix.
///
/// The rows are kept in **reduced row-echelon form**: each row is stored
/// under its pivot (its first non-zero column), that coefficient is 1, and no
/// other row has a non-zero entry in that column.  A symbol is therefore
/// recovered exactly when its row has a single non-zero coefficient, and
/// removing such a row never affects the others.
#[derive(Debug)]
pub struct DecodingMatrix {
    /// Pivot ID → row.
    rows: BTreeMap<SourceSymbolId, MatrixRow>,
    field: Field,
    symbol_size: usize,
    max_rows: usize,
}

impl DecodingMatrix {
    pub fn new(field: Field, symbol_size: usize, max_rows: usize) -> Self {
        Self {
            rows: BTreeMap::new(),
            field,
            symbol_size,
            max_rows: max_rows.max(1),
        }
    }

    // ── Public interface ─────────────────────────────────────────────────

    /// Add a coded equation to the matrix.
    ///
    /// Symbols in `known_sources` are substituted before elimination.
    /// Returns every source symbol recovered as a result.
    pub fn add_coded(
        &mut self,
        ev: &EncodingVector,
        payload: &[u8],
        known_sources: &BTreeMap<SourceSymbolId, Bytes>,
    ) -> Result<Vec<(SourceSymbolId, Bytes)>> {
        if ev.field != self.field {
            return Err(DelpError::MalformedEncodingVector {
                reason: "field differs from the decoder's",
            });
        }
        if payload.len() != self.symbol_size {
            return Err(DelpError::SymbolSizeMismatch {
                expected: self.symbol_size,
                actual: payload.len(),
            });
        }

        if ev.coded_id == 0 && !ev.has_explicit_coefs() && !ev.is_seeded() {
            return Err(DelpError::MalformedEncodingVector {
                reason: "coded ID 0 is not valid for Vandermonde coefficients",
            });
        }

        // The row spans the unknown symbols only.  With none left the packet
        // is redundant, which on a clean link is every coded packet, so skip
        // the payload work altogether.
        let mut lookup = Lookup::new(known_sources);
        let mut span: Option<(SourceSymbolId, SourceSymbolId)> = None;
        for &id in &ev.source_ids {
            if lookup.get(id).is_none() {
                let (min, max) = span.unwrap_or((id, id));
                span = Some((min.min(id), max.max(id)));
            }
        }
        let Some((min, max)) = span else {
            return Ok(Vec::new());
        };
        if max - min >= MAX_ID_SPAN {
            return Err(DelpError::MalformedEncodingVector {
                reason: "source IDs too far apart",
            });
        }

        let mut row = MatrixRow {
            coefs: DenseCoefs::new(min, (max - min) as usize + 1),
            payload: payload.to_vec(),
        };
        let mut known = Terms::new();
        for (i, &id) in ev.source_ids.iter().enumerate() {
            let c = ev.coefficient(i);
            match lookup.get(id) {
                Some(data) => known.push((data, c)),
                None => row.coefs.coefs[(id - min) as usize] ^= c,
            }
        }
        mul_acc_many(&mut row.payload, &known, self.field);

        self.insert_row(row)?;
        Ok(self.take_recovered())
    }

    /// Notify the matrix that a source symbol has been received.
    ///
    /// Substitutes it into every row and returns the symbols this recovers.
    pub fn add_known_source(
        &mut self,
        id: SourceSymbolId,
        data: &[u8],
    ) -> Result<Vec<(SourceSymbolId, Bytes)>> {
        if data.len() != self.symbol_size {
            return Err(DelpError::SymbolSizeMismatch {
                expected: self.symbol_size,
                actual: data.len(),
            });
        }

        let mut changed = false;
        if let Some(mut row) = self.rows.remove(&id) {
            // `id` was this row's pivot.  What is left has a new first column
            // with an arbitrary coefficient, so it has to be reduced again
            // before it can go back in.  (No other row references `id`.)
            row.substitute(id, data, self.field);
            self.insert_row(row)?;
            changed = true;
        } else {
            for (_, row) in self.rows.range_mut(..id) {
                changed |= row.substitute(id, data, self.field);
            }
        }

        if changed {
            Ok(self.take_recovered())
        } else {
            Ok(Vec::new())
        }
    }

    /// Discard the equations for symbols below `floor`, which no future
    /// equation may cover.
    ///
    /// Such a row can only ever yield its pivot, because no other row
    /// references it.  A future equation that did could be combined with the
    /// row to solve for a later symbol.
    pub fn drop_below(&mut self, floor: SourceSymbolId) {
        while self
            .rows
            .first_key_value()
            .is_some_and(|(&id, _)| id < floor)
        {
            self.rows.pop_first();
        }
    }

    /// The first symbol in `from..window_start` that can still be recovered,
    /// given that no future equation covers anything below `window_start`.
    ///
    /// Such a symbol needs a row of its own whose other unknowns are all in
    /// the window: they may yet be solved, and it with them.  If its row
    /// involves another evicted unknown, that one is a free variable for good.
    pub fn first_recoverable(
        &self,
        from: SourceSymbolId,
        window_start: SourceSymbolId,
    ) -> Option<SourceSymbolId> {
        if from >= window_start {
            return None;
        }
        self.rows
            .range(from..window_start)
            .find(|(&pivot, row)| {
                let evicted = (window_start - row.coefs.base_id) as usize;
                let evicted = evicted.min(row.coefs.coefs.len());
                let own = (pivot - row.coefs.base_id) as usize;
                row.coefs.coefs[own + 1..evicted].iter().all(|&c| c == 0)
            })
            .map(|(&pivot, _)| pivot)
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Number of equations that can yield a symbol at or above `floor`.
    pub fn rows_from(&self, floor: SourceSymbolId) -> usize {
        self.rows.range(floor..).count()
    }

    // ── Internals ────────────────────────────────────────────────────────

    /// Reduce `row` against the matrix and insert it, keeping the matrix in
    /// reduced row-echelon form.  Linearly dependent rows are discarded.
    fn insert_row(&mut self, mut row: MatrixRow) -> Result<()> {
        // No row has an entry in the pivot column of another, so subtracting
        // one does not change the factors of those that follow.
        let mut payloads = Terms::new();
        for (&pid, existing) in &self.rows {
            let c = row.coefs.get(pid);
            if c != 0 {
                row.coefs.subtract_scaled(&existing.coefs, c, self.field);
                payloads.push((&existing.payload, c));
            }
        }
        mul_acc_many(&mut row.payload, &payloads, self.field);
        drop(payloads);

        row.coefs.trim();
        let Some((pivot_id, pivot_coef)) = row.coefs.pivot() else {
            return Ok(());
        };
        if pivot_coef != 1 {
            row.scale(gf_inv(pivot_coef, self.field)?, self.field);
        }

        if self.rows.len() >= self.max_rows {
            // Keep the equations for the oldest symbols: those hold up delivery
            // and the encoder's window, and the newest are the easiest to get
            // again.
            match self.rows.last_key_value() {
                Some((&newest, _)) if newest > pivot_id => self.rows.pop_last(),
                _ => return Ok(()),
            };
        }
        for existing in self.rows.values_mut() {
            let c = existing.coefs.get(pivot_id);
            if c != 0 {
                existing.subtract_scaled(&row, c, self.field);
                existing.coefs.trim();
            }
        }
        self.rows.insert(pivot_id, row);
        Ok(())
    }

    /// Remove and return all rows that have been solved.
    fn take_recovered(&mut self) -> Vec<(SourceSymbolId, Bytes)> {
        let solved: Vec<SourceSymbolId> = self
            .rows
            .iter()
            .filter(|(_, row)| row.coefs.is_singleton())
            .map(|(&id, _)| id)
            .collect();
        solved
            .into_iter()
            .filter_map(|id| Some((id, Bytes::from(self.rows.remove(&id)?.payload))))
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests {
    use super::*;
    use crate::config::Field;
    use crate::wire::ev::EncodingVector;
    use smallvec::SmallVec;

    fn make_ev(field: Field, source_ids: &[u32], coded_id: u32) -> EncodingVector {
        let ids: SmallVec<[u32; 64]> = source_ids.iter().copied().collect();
        EncodingVector::vandermonde(field, coded_id, ids)
    }

    fn compute_coded_payload(field: Field, sources: &[(u32, Vec<u8>)], coded_id: u32) -> Vec<u8> {
        let sym_size = sources[0].1.len();
        let mut payload = vec![0u8; sym_size];
        for (src_id, data) in sources {
            let c = crate::wire::ev::coef_gen::vandermonde_coef(field, *src_id, coded_id);
            match field {
                Field::Gf2_8 => mul_acc_gf2_8(&mut payload, data, c),
                Field::Gf2_4 => mul_acc_gf2_4(&mut payload, data, c),
            }
        }
        payload
    }

    #[test]
    fn lookup_finds_what_the_map_does() {
        let known: BTreeMap<u32, Bytes> = (0..200u32)
            .filter(|id| id % 7 != 3 && !(50..90).contains(id))
            .chain([u32::MAX - 1, u32::MAX])
            .map(|id| (id, Bytes::copy_from_slice(&id.to_le_bytes())))
            .collect();
        let ascending = 0..210;
        let sparse = (0..210).step_by(9);
        let descending = (0..210).rev();
        let mixed = (0..500u32).map(|i| i.wrapping_mul(0x9E37_79B9) >> 24);
        let edges = [5, 5, 3, 3, 4, 0, u32::MAX, u32::MAX - 1, 0, u32::MAX - 9, 1];
        let mut lookup = Lookup::new(&known);
        for id in ascending
            .chain(sparse)
            .chain(descending)
            .chain(mixed)
            .chain(edges)
        {
            assert_eq!(lookup.get(id), known.get(&id), "id={id}");
        }
        assert_eq!(Lookup::new(&BTreeMap::new()).get(0), None);
    }

    #[test]
    fn single_erasure_recovery_gf2_8() {
        let field = Field::Gf2_8;
        let sym_size = 64;
        let src0 = vec![0xAAu8; sym_size];
        let src1 = vec![0xBBu8; sym_size];
        let src2 = vec![0xCCu8; sym_size];
        let sources = vec![
            (0u32, src0.clone()),
            (1u32, src1.clone()),
            (2u32, src2.clone()),
        ];

        // Simulate: src1 is lost; src0, src2 received; coded_1 received
        let coded_payload = compute_coded_payload(field, &sources, 1);
        let ev = make_ev(field, &[0, 1, 2], 1);

        let mut known: BTreeMap<u32, Bytes> = BTreeMap::new();
        known.insert(0, Bytes::from(src0.clone()));
        known.insert(2, Bytes::from(src2.clone()));

        let mut matrix = DecodingMatrix::new(field, sym_size, 256);
        let recovered = matrix.add_coded(&ev, &coded_payload, &known).unwrap();

        assert_eq!(recovered.len(), 1);
        let (rid, rdata) = &recovered[0];
        assert_eq!(*rid, 1);
        assert_eq!(rdata.as_ref(), src1.as_slice());
    }

    #[test]
    fn two_erasure_recovery_requires_two_coded() {
        let field = Field::Gf2_8;
        let sym_size = 32;
        let src0 = (0..32u8).collect::<Vec<_>>();
        let src1 = (0..32u8).map(|x| x ^ 0xFF).collect::<Vec<_>>();
        let src2 = vec![0x55u8; 32];
        let sources = vec![
            (0u32, src0.clone()),
            (1u32, src1.clone()),
            (2u32, src2.clone()),
        ];

        let c1 = compute_coded_payload(field, &sources, 1);
        let c2 = compute_coded_payload(field, &sources, 2);

        let mut known: BTreeMap<u32, Bytes> = BTreeMap::new();
        known.insert(2, Bytes::from(src2.clone()));

        let mut matrix = DecodingMatrix::new(field, sym_size, 256);
        let ev1 = make_ev(field, &[0, 1, 2], 1);
        let ev2 = make_ev(field, &[0, 1, 2], 2);

        let r1 = matrix.add_coded(&ev1, &c1, &known).unwrap();
        assert!(r1.is_empty(), "need second coded packet first");

        let r2 = matrix.add_coded(&ev2, &c2, &known).unwrap();
        assert_eq!(r2.len(), 2, "both erasures should be recovered");

        let recovered_map: BTreeMap<u32, Vec<u8>> =
            r2.into_iter().map(|(id, d)| (id, d.to_vec())).collect();
        assert_eq!(recovered_map[&0], src0);
        assert_eq!(recovered_map[&1], src1);
    }

    /// Full encoder→decoder round-trip with random packet loss.
    ///
    /// Sends N source symbols + FEC coded packets through a simulated channel
    /// that drops packets at a given loss rate.  Verifies that all source
    /// symbols are recovered when the redundancy is sufficient.
    fn round_trip_with_loss(
        field: Field,
        n_src: usize,
        sym_size: usize,
        fec_rate: f64,  // e.g. 0.5 = one coded per two source
        loss_rate: f64, // e.g. 0.25 = 25 % drop
        seed: u64,
    ) {
        use crate::wire::ev::coef_gen::vandermonde_coef;

        // ── Generate source symbols ──────────────────────────────────────
        let mut rng_state = seed;
        let mut lcg = move || -> u8 {
            rng_state = rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng_state >> 33) as u8
        };

        let sources: Vec<Vec<u8>> = (0..n_src)
            .map(|_| (0..sym_size).map(|_| lcg()).collect())
            .collect();

        // ── Compute coded payloads (Vandermonde) ─────────────────────────
        let n_coded = (n_src as f64 * fec_rate).ceil() as usize;
        let coded_payloads: Vec<(u32, Vec<u8>)> = (1..=n_coded as u32)
            .map(|coded_id| {
                let mut payload = vec![0u8; sym_size];
                for (src_id, data) in sources.iter().enumerate() {
                    let c = vandermonde_coef(field, src_id as u32, coded_id);
                    match field {
                        Field::Gf2_8 => mul_acc_gf2_8(&mut payload, data, c),
                        Field::Gf2_4 => mul_acc_gf2_4(&mut payload, data, c),
                    }
                }
                (coded_id, payload)
            })
            .collect();

        // ── Simulate channel: drop packets at loss_rate ───────────────────
        let mut drop_state = seed ^ 0xDEADBEEF;
        let mut should_drop = move || -> bool {
            drop_state = drop_state
                .wrapping_mul(2862933555777941757)
                .wrapping_add(3037000499);
            let r = (drop_state >> 33) as f64 / u32::MAX as f64;
            r < loss_rate
        };

        let mut known: BTreeMap<u32, Bytes> = BTreeMap::new();
        let mut matrix = DecodingMatrix::new(field, sym_size, n_src + n_coded);

        // Deliver source packets (some dropped)
        for (src_id, data) in sources.iter().enumerate() {
            if !should_drop() {
                known.insert(src_id as u32, Bytes::from(data.clone()));
            }
        }

        // Deliver coded packets (some dropped)
        for (coded_id, payload) in &coded_payloads {
            if should_drop() {
                continue;
            }
            let ev = make_ev(field, &(0..n_src as u32).collect::<Vec<_>>(), *coded_id);
            let recovered = matrix.add_coded(&ev, payload, &known).unwrap();
            for (id, data) in recovered {
                known.insert(id, data);
            }
        }

        // ── Verify all source symbols are known ───────────────────────────
        for (src_id, orig) in sources.iter().enumerate() {
            let pct = (loss_rate * 100.0) as u32;
            let recovered = known.get(&(src_id as u32)).unwrap_or_else(|| {
                panic!("source {src_id} not recovered (loss={pct}%, seed={seed})")
            });
            assert_eq!(
                recovered.as_ref(),
                orig.as_slice(),
                "source {src_id} data mismatch"
            );
        }
    }

    #[test]
    fn round_trip_no_loss_gf2_8() {
        round_trip_with_loss(Field::Gf2_8, 8, 64, 0.5, 0.0, 42);
    }

    /// Controlled loss: exactly 2 of 8 sources dropped, 4 coded packets all delivered.
    /// With 4 coded = 4 equations and 2 unknowns, recovery is guaranteed.
    #[test]
    fn round_trip_2_erasures_guaranteed_recovery() {
        let field = Field::Gf2_8;
        let n_src = 8usize;
        let sym_size = 48usize;
        use crate::wire::ev::coef_gen::vandermonde_coef;

        let sources: Vec<Vec<u8>> = (0..n_src)
            .map(|i| (0..sym_size).map(|j| (i * 17 + j) as u8).collect())
            .collect();

        // All 4 coded packets
        let coded: Vec<(u32, Vec<u8>)> = (1..=4u32)
            .map(|cid| {
                let mut p = vec![0u8; sym_size];
                for (sid, data) in sources.iter().enumerate() {
                    let c = vandermonde_coef(field, sid as u32, cid);
                    mul_acc_gf2_8(&mut p, data, c);
                }
                (cid, p)
            })
            .collect();

        // Drop sources 3 and 5 exactly
        let mut known: BTreeMap<u32, Bytes> = BTreeMap::new();
        for i in 0..n_src {
            if i == 3 || i == 5 {
                continue;
            }
            known.insert(i as u32, Bytes::from(sources[i].clone()));
        }

        let mut matrix = DecodingMatrix::new(field, sym_size, 64);
        for (cid, payload) in &coded {
            let ev = make_ev(field, &(0..n_src as u32).collect::<Vec<_>>(), *cid);
            let rec = matrix.add_coded(&ev, payload, &known).unwrap();
            for (id, data) in rec {
                known.insert(id, data);
            }
        }

        assert_eq!(
            known.get(&3).map(|b| b.as_ref()),
            Some(sources[3].as_slice()),
            "source 3 not recovered"
        );
        assert_eq!(
            known.get(&5).map(|b| b.as_ref()),
            Some(sources[5].as_slice()),
            "source 5 not recovered"
        );
    }

    #[test]
    fn round_trip_burst_loss_gf2_8() {
        // Simulate all first 4 of 8 sources dropped — FEC must recover them
        let field = Field::Gf2_8;
        let n_src = 8usize;
        let sym_size = 32usize;
        use crate::wire::ev::coef_gen::vandermonde_coef;

        let sources: Vec<Vec<u8>> = (0..n_src)
            .map(|i| vec![(i as u8).wrapping_mul(17); sym_size])
            .collect();

        // Coded payloads
        let coded: Vec<(u32, Vec<u8>)> = (1..=4u32)
            .map(|cid| {
                let mut p = vec![0u8; sym_size];
                for (sid, data) in sources.iter().enumerate() {
                    let c = vandermonde_coef(field, sid as u32, cid);
                    mul_acc_gf2_8(&mut p, data, c);
                }
                (cid, p)
            })
            .collect();

        // Only last 4 sources received
        let mut known: BTreeMap<u32, Bytes> = BTreeMap::new();
        for i in 4..n_src {
            known.insert(i as u32, Bytes::from(sources[i].clone()));
        }

        let mut matrix = DecodingMatrix::new(field, sym_size, 64);
        for (cid, payload) in &coded {
            let ev = make_ev(field, &(0..n_src as u32).collect::<Vec<_>>(), *cid);
            let rec = matrix.add_coded(&ev, payload, &known).unwrap();
            for (id, data) in rec {
                known.insert(id, data);
            }
        }

        for (sid, orig) in sources.iter().enumerate() {
            let got = known
                .get(&(sid as u32))
                .unwrap_or_else(|| panic!("source {sid} not recovered"));
            assert_eq!(got.as_ref(), orig.as_slice());
        }
    }

    #[test]
    fn redundant_equation_silently_discarded() {
        let field = Field::Gf2_8;
        let sym_size = 16;
        let src0 = vec![1u8; 16];
        let sources = vec![(0u32, src0.clone())];

        let c1 = compute_coded_payload(field, &sources, 1);
        let ev = make_ev(field, &[0], 1);
        let mut known: BTreeMap<u32, Bytes> = BTreeMap::new();

        let mut matrix = DecodingMatrix::new(field, sym_size, 256);
        let r1 = matrix.add_coded(&ev, &c1, &known).unwrap();
        assert_eq!(r1.len(), 1);

        // Submit same equation again → redundant
        known.insert(0, r1[0].1.clone());
        let r2 = matrix.add_coded(&ev, &c1, &known).unwrap();
        assert!(r2.is_empty());
    }
}
