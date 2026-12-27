/// SIMD-accelerated bulk GF arithmetic — `std::arch` + runtime dispatch.
///
/// Dispatch order (detected once at run time; without the `std` feature it is
/// taken from the compile-time target features):
///
/// | Path   | Instruction     | Bytes/iter | Requires           |
/// |--------|-----------------|------------|--------------------|
/// | GFNI   | vgf2p8affineqb  | 32         | GFNI, AVX2 (x86_64)|
/// | AVX2   | vpshufb         | 32         | AVX2 (x86_64)      |
/// | SSSE3  | pshufb          | 16         | SSSE3 (x86_64)     |
/// | NEON   | vqtbl1q_u8      | 16         | NEON (aarch64)     |
/// | WASM   | i8x16.swizzle   | 16         | simd128 (wasm)     |
/// | Scalar | nibble table    | 1          | always (fallback)  |
///
/// WebAssembly has no run-time detection: a module with instructions that the
/// engine does not know fails to load.  `simd128` has to be enabled when
/// compiling.
///
/// The SIMD kernels are left out on soft-float targets such as
/// `x86_64-unknown-none`, which have no vector registers to use.
///
/// **Algorithm — split-nibble table lookup:**
///
/// For coefficient `c`, precompute two 16-entry tables:
///   `lo[x] = c * x`       for x in 0..16  (low nibble products)
///   `hi[x] = c * (x<<4)`  for x in 0..16  (high nibble products)
///
/// Then for any byte `b`:
///   `c * b = lo[b & 0x0F] ^ hi[b >> 4]`
///
/// SSSE3 `pshufb` / AVX2 `vpshufb` perform 16/32 parallel table lookups
/// in a single instruction — the key to high throughput.
///
/// **Sums over many symbols on NEON — carry-less multiplication:**
///
/// `pmull` multiplies bytes as polynomials.  The 16-bit products are summed
/// over all symbols as they are and reduced modulo the field polynomial only
/// once, at the end.  See `mul_acc_many_gf2_8`.
///
/// **GFNI — bit matrices:**
///
/// Multiplying by a constant is linear in the bits of the other factor, so it
/// is an 8×8 matrix over GF(2).  `vgf2p8affineqb` applies one to 32 bytes at
/// once, whatever the field polynomial is.
///
/// **Sums over very many symbols:**
///
/// Symbols whose coefficients have bits in common can be added up before the
/// multiplication.  See the module `grouped` and `mul_acc_grouped`.
///
/// All 256 nibble table pairs per field are computed at compile time (8 KB
/// each), eliminating per-call table construction.
use super::grouped;
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
use super::tables::GF2_8_POLY;
use super::tables::{GF2_4_EXP, GF2_4_LOG, GF2_4_ORDER, GF2_8_EXP, GF2_8_LOG};

// ═══════════════════════════════════════════════════════════════
// Nibble lookup tables
// ═══════════════════════════════════════════════════════════════

/// Precomputed split-nibble tables for one GF coefficient.
pub struct NibbleTables {
    /// `lo[x] = coef * x`       for x in 0..16
    pub lo: [u8; 16],
    /// `hi[x] = coef * (x<<4)`  for x in 0..16
    pub hi: [u8; 16],
}

impl NibbleTables {
    const fn for_gf2_8(coef: u8) -> Self {
        let mut lo = [0u8; 16];
        let mut hi = [0u8; 16];
        let mut x = 0u8;
        while x < 16 {
            lo[x as usize] = gf2_8_mul_raw(x, coef);
            hi[x as usize] = gf2_8_mul_raw(x << 4, coef);
            x += 1;
        }
        NibbleTables { lo, hi }
    }

    /// For bytes that hold two elements each, both multiplied by the low four
    /// bits of `coef`.
    const fn for_gf2_4(coef: u8) -> Self {
        let c = coef & 0x0F;
        let mut lo = [0u8; 16];
        let mut hi = [0u8; 16];
        let mut x = 0u8;
        while x < 16 {
            lo[x as usize] = gf2_4_mul_raw(x, c); // low element product
            hi[x as usize] = gf2_4_mul_raw(x, c) << 4; // high element product, pre-shifted
            x += 1;
        }
        NibbleTables { lo, hi }
    }
}

// ═══════════════════════════════════════════════════════════════
// Precomputed static tables
// ═══════════════════════════════════════════════════════════════

static GF2_8_TBL: [NibbleTables; 256] = {
    let mut t = [const { NibbleTables::for_gf2_8(0) }; 256];
    let mut c = 0;
    while c < 256 {
        t[c] = NibbleTables::for_gf2_8(c as u8);
        c += 1;
    }
    t
};

static GF2_4_TBL: [NibbleTables; 256] = {
    let mut t = [const { NibbleTables::for_gf2_4(0) }; 256];
    let mut c = 0;
    while c < 256 {
        t[c] = NibbleTables::for_gf2_4(c as u8);
        c += 1;
    }
    t
};

/// The bit matrix that multiplies like `t`, as `vgf2p8affineqb` wants it: bit
/// `i` of the result is the parity of the input ANDed with byte `7 - i`.
#[cfg(any(test, all(target_arch = "x86_64", target_feature = "sse2")))]
const fn bit_matrix(t: &NibbleTables) -> u64 {
    let mut matrix = 0;
    let mut j = 0;
    while j < 8 {
        // The product of input bit `j` is column `j`.
        let column = if j < 4 {
            t.lo[1 << j]
        } else {
            t.hi[1 << (j - 4)]
        };
        let mut i = 0;
        while i < 8 {
            if column >> i & 1 == 1 {
                matrix |= 1 << (8 * (7 - i) + j);
            }
            i += 1;
        }
        j += 1;
    }
    matrix
}

#[cfg(any(test, all(target_arch = "x86_64", target_feature = "sse2")))]
const fn bit_matrices(tables: &[NibbleTables; 256]) -> [u64; 256] {
    let mut m = [0; 256];
    let mut c = 0;
    while c < 256 {
        m[c] = bit_matrix(&tables[c]);
        c += 1;
    }
    m
}

#[cfg(any(test, all(target_arch = "x86_64", target_feature = "sse2")))]
static GF2_8_MATRICES: [u64; 256] = bit_matrices(&GF2_8_TBL);
#[cfg(any(test, all(target_arch = "x86_64", target_feature = "sse2")))]
static GF2_4_MATRICES: [u64; 256] = bit_matrices(&GF2_4_TBL);

#[inline]
pub(crate) fn gf2_8_tbl() -> &'static [NibbleTables; 256] {
    &GF2_8_TBL
}

#[inline]
pub(crate) fn gf2_4_tbl() -> &'static [NibbleTables; 256] {
    &GF2_4_TBL
}

// ═══════════════════════════════════════════════════════════════
// Runtime dispatch — detected once at startup
// ═══════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dispatch {
    /// GFNI and AVX2.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    Gfni,
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    Avx2,
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    Ssse3,
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    Neon,
    #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
    Simd128,
    Scalar,
}

#[cfg(feature = "std")]
#[inline]
pub(crate) fn dispatch() -> Dispatch {
    static DISPATCH: std::sync::OnceLock<Dispatch> = std::sync::OnceLock::new();
    *DISPATCH.get_or_init(|| {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        {
            if is_x86_feature_detected!("avx2") {
                if is_x86_feature_detected!("gfni") {
                    return Dispatch::Gfni;
                }
                return Dispatch::Avx2;
            }
            if is_x86_feature_detected!("ssse3") {
                return Dispatch::Ssse3;
            }
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                return Dispatch::Neon;
            }
        }
        #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
        {
            if cfg!(target_feature = "simd128") {
                return Dispatch::Simd128;
            }
        }
        Dispatch::Scalar
    })
}

/// Without `std` there is no run-time CPU detection: use what the target is
/// compiled for.
#[cfg(not(feature = "std"))]
#[inline]
pub(crate) fn dispatch() -> Dispatch {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    {
        if cfg!(target_feature = "avx2") {
            if cfg!(target_feature = "gfni") {
                return Dispatch::Gfni;
            }
            return Dispatch::Avx2;
        }
        if cfg!(target_feature = "ssse3") {
            return Dispatch::Ssse3;
        }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        if cfg!(target_feature = "neon") {
            return Dispatch::Neon;
        }
    }
    #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
    {
        if cfg!(target_feature = "simd128") {
            return Dispatch::Simd128;
        }
    }
    Dispatch::Scalar
}

// ═══════════════════════════════════════════════════════════════
// Public API
// ═══════════════════════════════════════════════════════════════

/// `dst[i] ^= coef * src[i]` over GF(2^8).
#[inline]
pub fn mul_acc_gf2_8(dst: &mut [u8], src: &[u8], coef: u8) {
    assert_eq!(dst.len(), src.len());
    if coef == 0 {
        return;
    }
    let t = &gf2_8_tbl()[coef as usize];
    match dispatch() {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Gfni if dst.len() >= 32 => unsafe {
            gfni_mul_acc_many(dst, &[(src, coef)], &GF2_8_MATRICES)
        },
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Gfni | Dispatch::Avx2 => unsafe { avx2_mul_acc(dst, src, t) },
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Ssse3 => unsafe { ssse3_mul_acc(dst, src, t) },
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        Dispatch::Neon => unsafe { neon_mul_acc(dst, src, t) },
        #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
        Dispatch::Simd128 => wasm_mul_acc_many(dst, &[(src, coef)], &GF2_8_TBL),
        Dispatch::Scalar => scalar_mul_acc(dst, src, t),
    }
}

/// `dst[i] ^= Σ coef * src[i]` over GF(2^8), for all `(src, coef)` in `sources`.
///
/// Same result as [`mul_acc_gf2_8`] for one source after the other, but faster
/// when there are several, except on x86-64 with only SSSE3.
///
/// # Panics
/// Panics if a source is not as long as `dst`.
pub fn mul_acc_many_gf2_8(dst: &mut [u8], sources: &[(&[u8], u8)]) {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    if x86_mul_acc_many(dst, sources, &GF2_8_TBL, &GF2_8_MATRICES) {
        return;
    }
    #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
    if dispatch() == Dispatch::Simd128 {
        let sources = mul_acc_grouped::<true>(dst, sources);
        return wasm_mul_acc_many(dst, sources, &GF2_8_TBL);
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    let sources = neon_mul_acc_summed::<true>(dst, sources);
    // Vectors are dealt with above, so this is for the portable code.
    let sources = if dispatch() == Dispatch::Scalar {
        mul_acc_grouped::<true>(dst, sources)
    } else {
        sources
    };
    for &(src, coef) in sources {
        mul_acc_gf2_8(dst, src, coef);
    }
}

/// `dst[i] ^= Σ coef * src[i]` over GF(2^4), for all `(src, coef)` in `sources`.
///
/// Same result as [`mul_acc_gf2_4`] for one source after the other, but faster
/// when there are several, except on x86-64 with only SSSE3.
///
/// # Panics
/// Panics if a source is not as long as `dst`.
pub fn mul_acc_many_gf2_4(dst: &mut [u8], sources: &[(&[u8], u8)]) {
    let sources = mul_acc_grouped::<false>(dst, sources);
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    if x86_mul_acc_many(dst, sources, &GF2_4_TBL, &GF2_4_MATRICES) {
        return;
    }
    #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
    if dispatch() == Dispatch::Simd128 {
        return wasm_mul_acc_many(dst, sources, &GF2_4_TBL);
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    let sources = neon_mul_acc_summed::<false>(dst, sources);
    for &(src, coef) in sources {
        mul_acc_gf2_4(dst, src, coef);
    }
}

/// Whether 64-bit integers can be read at any address without a detour through
/// single bytes.  Only for architectures where the code that needs it was
/// measured to be faster than table lookups.
const FAST_UNALIGNED: bool = cfg!(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_family = "wasm"
));

/// Do a part of `dst ^= Σ coef * src` with the functions in `grouped`, if this
/// is faster on this CPU, and return the sources that are left.  Over GF(2^8) if
/// `BYTES`, otherwise over GF(2^4).
///
/// Multiplying 32 bytes by a constant is so fast with AVX2 and GFNI, and 16 with
/// NEON over GF(2^8), that reading each source twice takes longer.
fn mul_acc_grouped<'a, 'b, const BYTES: bool>(
    dst: &mut [u8],
    mut sources: &'a [(&'b [u8], u8)],
) -> &'a [(&'b [u8], u8)] {
    type Kernel = unsafe fn(&mut [u8], &[(&[u8], u8)]);
    // With fewer sources, or with shorter ones, the other kernels are faster.
    let (by_groups, min_sources, min_len): (Kernel, usize, usize) = match dispatch() {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Avx2 if !BYTES => (avx2_mul_acc_by_groups_gf2_4, 48, 256),
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        Dispatch::Neon if !BYTES => (neon_mul_acc_by_groups_gf2_4, 48, 256),
        // At 64 sources it depends on the CPU which one is faster.
        #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
        Dispatch::Simd128 => (
            grouped::mul_acc_by_groups::<core::arch::wasm32::v128, BYTES>,
            96,
            256,
        ),
        Dispatch::Scalar if FAST_UNALIGNED => (grouped::mul_acc_by_groups::<u64, BYTES>, 48, 8),
        #[allow(unreachable_patterns)]
        _ => return sources,
    };
    if dst.len() < min_len {
        return sources;
    }
    while sources.len() >= min_sources {
        let (group, rest) = sources.split_at(sources.len().min(grouped::MAX_BY_GROUPS));
        // SAFETY: the CPU has the features.
        unsafe { by_groups(dst, group) };
        sources = rest;
    }
    if dispatch() == Dispatch::Scalar {
        while sources.len() >= 2 {
            let (some, rest) = sources.split_at(sources.len().min(grouped::MAX_BY_BITS));
            // SAFETY: integers need no features.
            unsafe { grouped::mul_acc_by_bits::<u64, BYTES>(dst, some) };
            sources = rest;
        }
    }
    sources
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "avx2")]
unsafe fn avx2_mul_acc_by_groups_gf2_4(dst: &mut [u8], sources: &[(&[u8], u8)]) {
    grouped::mul_acc_by_groups::<core::arch::x86_64::__m256i, false>(dst, sources);
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn neon_mul_acc_by_groups_gf2_4(dst: &mut [u8], sources: &[(&[u8], u8)]) {
    grouped::mul_acc_by_groups::<core::arch::aarch64::uint8x16_t, false>(dst, sources);
}

/// `buf[i] = coef * buf[i]` over GF(2^8), in-place.
#[inline]
pub fn mul_scale_gf2_8(buf: &mut [u8], coef: u8) {
    if coef == 0 {
        buf.fill(0);
        return;
    }
    if coef == 1 {
        return;
    }
    let t = &gf2_8_tbl()[coef as usize];
    match dispatch() {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Gfni | Dispatch::Avx2 => unsafe { avx2_mul_scale(buf, t) },
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Ssse3 => unsafe { ssse3_mul_scale(buf, t) },
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        Dispatch::Neon => unsafe { neon_mul_scale(buf, t) },
        #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
        Dispatch::Simd128 => wasm_mul_scale(buf, t),
        Dispatch::Scalar => scalar_mul_scale(buf, t),
    }
}

/// `dst[i] ^= coef * src[i]` over GF(2^4).
///
/// Each byte of `dst` and `src` is interpreted as two packed 4-bit elements
/// (high nibble + low nibble); both halves are multiplied by the same 4-bit
/// scalar `coef`.  Only the low 4 bits of `coef` are used.
#[inline]
pub fn mul_acc_gf2_4(dst: &mut [u8], src: &[u8], coef: u8) {
    assert_eq!(dst.len(), src.len());
    let c = coef & 0x0F;
    if c == 0 {
        return;
    }
    let t = &gf2_4_tbl()[c as usize];
    match dispatch() {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Gfni if dst.len() >= 32 => unsafe {
            gfni_mul_acc_many(dst, &[(src, c)], &GF2_4_MATRICES)
        },
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Gfni | Dispatch::Avx2 => unsafe { avx2_mul_acc(dst, src, t) },
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Ssse3 => unsafe { ssse3_mul_acc(dst, src, t) },
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        Dispatch::Neon => unsafe { neon_mul_acc(dst, src, t) },
        #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
        Dispatch::Simd128 => wasm_mul_acc_many(dst, &[(src, c)], &GF2_4_TBL),
        Dispatch::Scalar => scalar_mul_acc(dst, src, t),
    }
}

/// `buf[i] = coef * buf[i]` over GF(2^4), in-place.
///
/// Each byte of `buf` is interpreted as two packed 4-bit elements; both
/// halves are multiplied by the same 4-bit scalar.  Only the low 4 bits
/// of `coef` are used.
#[inline]
pub fn mul_scale_gf2_4(buf: &mut [u8], coef: u8) {
    let c = coef & 0x0F;
    if c == 0 {
        buf.fill(0);
        return;
    }
    let t = &gf2_4_tbl()[c as usize];
    match dispatch() {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Gfni | Dispatch::Avx2 => unsafe { avx2_mul_scale(buf, t) },
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        Dispatch::Ssse3 => unsafe { ssse3_mul_scale(buf, t) },
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        Dispatch::Neon => unsafe { neon_mul_scale(buf, t) },
        #[cfg(all(target_family = "wasm", target_feature = "simd128"))]
        Dispatch::Simd128 => wasm_mul_scale(buf, t),
        Dispatch::Scalar => scalar_mul_scale(buf, t),
    }
}

/// Re-export module for canonical import path.
pub mod ops {
    pub use super::{
        mul_acc_gf2_4, mul_acc_gf2_8, mul_acc_many_gf2_4, mul_acc_many_gf2_8, mul_scale_gf2_4,
        mul_scale_gf2_8,
    };
}

// ═══════════════════════════════════════════════════════════════
// Scalar fallback
// ═══════════════════════════════════════════════════════════════

#[inline]
fn scalar_mul_acc(dst: &mut [u8], src: &[u8], t: &NibbleTables) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d ^= t.lo[(s & 0x0F) as usize] ^ t.hi[(s >> 4) as usize];
    }
}

#[inline]
fn scalar_mul_scale(dst: &mut [u8], t: &NibbleTables) {
    for d in dst.iter_mut() {
        let s = *d;
        *d = t.lo[(s & 0x0F) as usize] ^ t.hi[(s >> 4) as usize];
    }
}

// ═══════════════════════════════════════════════════════════════
// SSSE3 kernel — 16 bytes/iter
// ═══════════════════════════════════════════════════════════════

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "ssse3")]
unsafe fn ssse3_mul_acc(dst: &mut [u8], src: &[u8], t: &NibbleTables) {
    use core::arch::x86_64::*;
    let lo_tbl = _mm_loadu_si128(t.lo.as_ptr() as *const __m128i);
    let hi_tbl = _mm_loadu_si128(t.hi.as_ptr() as *const __m128i);
    let mask_0f = _mm_set1_epi8(0x0F_u8 as i8);

    let chunks = dst.len() / 16;
    let tail = dst.len() % 16;

    for i in 0..chunks {
        let off = i * 16;
        let inp = _mm_loadu_si128(src[off..].as_ptr() as *const __m128i);
        let lo_n = _mm_and_si128(inp, mask_0f);
        let hi_n = _mm_and_si128(_mm_srli_epi16(inp, 4), mask_0f);
        let prod = _mm_xor_si128(
            _mm_shuffle_epi8(lo_tbl, lo_n),
            _mm_shuffle_epi8(hi_tbl, hi_n),
        );
        let cur = _mm_loadu_si128(dst[off..].as_ptr() as *const __m128i);
        _mm_storeu_si128(
            dst[off..].as_mut_ptr() as *mut __m128i,
            _mm_xor_si128(cur, prod),
        );
    }

    let base = chunks * 16;
    scalar_mul_acc(&mut dst[base..base + tail], &src[base..base + tail], t);
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "ssse3")]
unsafe fn ssse3_mul_scale(dst: &mut [u8], t: &NibbleTables) {
    use core::arch::x86_64::*;
    let lo_tbl = _mm_loadu_si128(t.lo.as_ptr() as *const __m128i);
    let hi_tbl = _mm_loadu_si128(t.hi.as_ptr() as *const __m128i);
    let mask_0f = _mm_set1_epi8(0x0F_u8 as i8);

    let chunks = dst.len() / 16;
    let tail = dst.len() % 16;

    for i in 0..chunks {
        let off = i * 16;
        let inp = _mm_loadu_si128(dst[off..].as_ptr() as *const __m128i);
        let lo_n = _mm_and_si128(inp, mask_0f);
        let hi_n = _mm_and_si128(_mm_srli_epi16(inp, 4), mask_0f);
        let prod = _mm_xor_si128(
            _mm_shuffle_epi8(lo_tbl, lo_n),
            _mm_shuffle_epi8(hi_tbl, hi_n),
        );
        _mm_storeu_si128(dst[off..].as_mut_ptr() as *mut __m128i, prod);
    }

    let base = chunks * 16;
    scalar_mul_scale(&mut dst[base..base + tail], t);
}

// ═══════════════════════════════════════════════════════════════
// AVX2 kernel — 32 bytes/iter
// ═══════════════════════════════════════════════════════════════

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "avx2")]
unsafe fn avx2_mul_acc(dst: &mut [u8], src: &[u8], t: &NibbleTables) {
    use core::arch::x86_64::*;
    let lo128 = _mm_loadu_si128(t.lo.as_ptr() as *const __m128i);
    let hi128 = _mm_loadu_si128(t.hi.as_ptr() as *const __m128i);
    let lo_tbl = _mm256_broadcastsi128_si256(lo128);
    let hi_tbl = _mm256_broadcastsi128_si256(hi128);
    let mask_0f = _mm256_set1_epi8(0x0F_u8 as i8);

    // ── 2× unrolled main loop: 64 bytes per iteration ────────────────
    //
    // Two independent load→nibble-split→shuffle→xor→store chains let
    // the CPU's out-of-order engine overlap them: while chain A waits
    // on vpshufb (~5 cycles), chain B's loads are already in flight.
    let unrolled = dst.len() / 64;
    let rem = dst.len() % 64;

    for i in 0..unrolled {
        let off = i * 64;

        // Chain A — bytes [off .. off+32]
        let inp_a = _mm256_loadu_si256(src[off..].as_ptr() as *const __m256i);
        let lo_a = _mm256_and_si256(inp_a, mask_0f);
        let hi_a = _mm256_and_si256(_mm256_srli_epi16(inp_a, 4), mask_0f);
        let prod_a = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, lo_a),
            _mm256_shuffle_epi8(hi_tbl, hi_a),
        );
        let cur_a = _mm256_loadu_si256(dst[off..].as_ptr() as *const __m256i);

        // Chain B — bytes [off+32 .. off+64]
        let inp_b = _mm256_loadu_si256(src[off + 32..].as_ptr() as *const __m256i);
        let lo_b = _mm256_and_si256(inp_b, mask_0f);
        let hi_b = _mm256_and_si256(_mm256_srli_epi16(inp_b, 4), mask_0f);
        let prod_b = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, lo_b),
            _mm256_shuffle_epi8(hi_tbl, hi_b),
        );
        let cur_b = _mm256_loadu_si256(dst[off + 32..].as_ptr() as *const __m256i);

        _mm256_storeu_si256(
            dst[off..].as_mut_ptr() as *mut __m256i,
            _mm256_xor_si256(cur_a, prod_a),
        );
        _mm256_storeu_si256(
            dst[off + 32..].as_mut_ptr() as *mut __m256i,
            _mm256_xor_si256(cur_b, prod_b),
        );
    }

    // ── Remainder: up to 63 bytes via SSSE3 + scalar tail ────────────
    let base = unrolled * 64;
    ssse3_mul_acc(&mut dst[base..base + rem], &src[base..base + rem], t);
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "avx2")]
unsafe fn avx2_mul_scale(dst: &mut [u8], t: &NibbleTables) {
    use core::arch::x86_64::*;
    let lo128 = _mm_loadu_si128(t.lo.as_ptr() as *const __m128i);
    let hi128 = _mm_loadu_si128(t.hi.as_ptr() as *const __m128i);
    let lo_tbl = _mm256_broadcastsi128_si256(lo128);
    let hi_tbl = _mm256_broadcastsi128_si256(hi128);
    let mask_0f = _mm256_set1_epi8(0x0F_u8 as i8);

    // ── 2× unrolled: 64 bytes per iteration ──────────────────────────
    let unrolled = dst.len() / 64;
    let rem = dst.len() % 64;

    for i in 0..unrolled {
        let off = i * 64;

        // Chain A
        let inp_a = _mm256_loadu_si256(dst[off..].as_ptr() as *const __m256i);
        let prod_a = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(inp_a, mask_0f)),
            _mm256_shuffle_epi8(
                hi_tbl,
                _mm256_and_si256(_mm256_srli_epi16(inp_a, 4), mask_0f),
            ),
        );

        // Chain B
        let inp_b = _mm256_loadu_si256(dst[off + 32..].as_ptr() as *const __m256i);
        let prod_b = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(inp_b, mask_0f)),
            _mm256_shuffle_epi8(
                hi_tbl,
                _mm256_and_si256(_mm256_srli_epi16(inp_b, 4), mask_0f),
            ),
        );

        _mm256_storeu_si256(dst[off..].as_mut_ptr() as *mut __m256i, prod_a);
        _mm256_storeu_si256(dst[off + 32..].as_mut_ptr() as *mut __m256i, prod_b);
    }

    // ── Remainder ─────────────────────────────────────────────────────
    let base = unrolled * 64;
    ssse3_mul_scale(&mut dst[base..base + rem], t);
}

// ═══════════════════════════════════════════════════════════════
// Sums over many symbols on x86-64 — 32 bytes/iter
// ═══════════════════════════════════════════════════════════════

/// Sources read side by side in one pass, as for NEON.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
const X86_MAX_SOURCES: usize = 32;

/// `dst ^= Σ coef * src`, or `false` if there is no kernel for this CPU,
/// length or number of sources and nothing was done.  Entry `coef` of `tables` and of `matrices`
/// multiplies by `coef`.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
fn x86_mul_acc_many(
    dst: &mut [u8],
    sources: &[(&[u8], u8)],
    tables: &[NibbleTables; 256],
    matrices: &[u64; 256],
) -> bool {
    let dispatch = dispatch();
    let min_sources = match dispatch {
        Dispatch::Gfni => 1,
        // For a single source `avx2_mul_acc` is faster.
        Dispatch::Avx2 => 2,
        _ => return false,
    };
    if dst.len() < 32 || sources.len() < min_sources {
        return false;
    }
    for group in sources.chunks(X86_MAX_SOURCES) {
        assert!(group.iter().all(|(src, _)| src.len() == dst.len()));
        // SAFETY: the CPU has the features, `dst` has at least 32 bytes and all
        // sources are as long as `dst`.
        unsafe {
            if dispatch == Dispatch::Gfni {
                gfni_mul_acc_many(dst, group, matrices);
            } else {
                avx2_mul_acc_many(dst, group, tables);
            }
        }
    }
    true
}

/// Defines a function for `dst ^= Σ coef * src`, which loads and stores `dst`
/// only once.  `$load` prepares the table entry of a coefficient, `$product`
/// multiplies 32 bytes by it.
///
/// A macro, because a function with other target features could not be inlined.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
macro_rules! x86_mul_acc_many {
    (
        $name:ident, $entry:ty, $factor:ty,
        |$e:ident| $load:expr, |$s:ident, $f:ident| $product:expr
    ) => {
        /// # Safety
        /// The CPU must have the features of the kernel, `dst` must have at
        /// least 32 bytes, and all sources must be as long as `dst`.
        #[target_feature(enable = "avx2")]
        unsafe fn $name(dst: &mut [u8], sources: &[(&[u8], u8)], table: &[$entry; 256]) {
            use core::arch::x86_64::*;

            #[inline]
            #[target_feature(enable = "avx2")]
            unsafe fn load($e: &$entry) -> $factor {
                $load
            }

            #[inline]
            #[target_feature(enable = "avx2")]
            unsafe fn product($s: __m256i, $f: $factor) -> __m256i {
                $product
            }

            /// The sum for `32 * N` bytes from `off` on.
            #[inline]
            #[target_feature(enable = "avx2")]
            unsafe fn sum<const N: usize>(
                sources: &[(&[u8], u8)],
                table: &[$entry; 256],
                off: usize,
            ) -> [__m256i; N] {
                let mut sum = [_mm256_setzero_si256(); N];
                for (src, coef) in sources {
                    let factor = load(&table[*coef as usize]);
                    let src = src.as_ptr().add(off);
                    for (i, sum) in sum.iter_mut().enumerate() {
                        let s = _mm256_loadu_si256(src.add(32 * i) as *const __m256i);
                        *sum = _mm256_xor_si256(*sum, product(s, factor));
                    }
                }
                sum
            }

            #[inline]
            #[target_feature(enable = "avx2")]
            unsafe fn add(dst: *mut u8, sum: __m256i) {
                let dst = dst as *mut __m256i;
                _mm256_storeu_si256(dst, _mm256_xor_si256(_mm256_loadu_si256(dst), sum));
            }

            let len = dst.len();
            let dp = dst.as_mut_ptr();
            let mut off = 0;
            while len - off >= 128 {
                let s = sum::<4>(sources, table, off);
                for (i, &s) in s.iter().enumerate() {
                    add(dp.add(off + 32 * i), s);
                }
                off += 128;
            }
            while len - off >= 32 {
                let [s] = sum::<1>(sources, table, off);
                add(dp.add(off), s);
                off += 32;
            }
            if off < len {
                // The last 32 bytes, the first `done` of which are finished.
                const MASK: [[u8; 32]; 2] = [[0; 32], [0xFF; 32]];
                let done = 32 - (len - off);
                let mask = (MASK.as_ptr() as *const u8).add(32 - done);
                let todo = _mm256_loadu_si256(mask as *const __m256i);
                let [s] = sum::<1>(sources, table, len - 32);
                add(dp.add(len - 32), _mm256_and_si256(s, todo));
            }
        }
    };
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
x86_mul_acc_many!(
    avx2_mul_acc_many,
    NibbleTables,
    (__m256i, __m256i),
    |t| (
        _mm256_broadcastsi128_si256(_mm_loadu_si128(t.lo.as_ptr() as *const __m128i)),
        _mm256_broadcastsi128_si256(_mm_loadu_si128(t.hi.as_ptr() as *const __m128i)),
    ),
    |s, tables| {
        let mask_0f = _mm256_set1_epi8(0x0F);
        let lo = _mm256_and_si256(s, mask_0f);
        let hi = _mm256_and_si256(_mm256_srli_epi16::<4>(s), mask_0f);
        _mm256_xor_si256(
            _mm256_shuffle_epi8(tables.0, lo),
            _mm256_shuffle_epi8(tables.1, hi),
        )
    }
);

// The intrinsic for this instruction needs Rust 1.89, so it is written in
// assembly.  Besides AVX2 the CPU must have GFNI.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
x86_mul_acc_many!(
    gfni_mul_acc_many,
    u64,
    __m256i,
    |matrix| _mm256_set1_epi64x(*matrix as i64),
    |s, matrix| {
        let product: __m256i;
        core::arch::asm!(
            "vgf2p8affineqb {product}, {s}, {matrix}, 0",
            product = lateout(ymm_reg) product,
            s = in(ymm_reg) s,
            matrix = in(ymm_reg) matrix,
            options(pure, nomem, nostack, preserves_flags),
        );
        product
    }
);

// ═══════════════════════════════════════════════════════════════
// WebAssembly kernels — 16 bytes/iter via i8x16.swizzle
// ═══════════════════════════════════════════════════════════════

#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
#[inline]
fn wasm_load(bytes: &[u8]) -> core::arch::wasm32::v128 {
    let bytes = &bytes[..16];
    // SAFETY: reads 16 bytes, at any alignment.
    unsafe { core::arch::wasm32::v128_load(bytes.as_ptr().cast()) }
}

#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
#[inline]
fn wasm_store(bytes: &mut [u8], v: core::arch::wasm32::v128) {
    let bytes = &mut bytes[..16];
    // SAFETY: writes 16 bytes, at any alignment.
    unsafe { core::arch::wasm32::v128_store(bytes.as_mut_ptr().cast(), v) }
}

/// Multiply 16 bytes by the coefficient that the tables `lo` and `hi` are for.
#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
#[inline]
fn wasm_product(
    s: core::arch::wasm32::v128,
    (lo, hi): (core::arch::wasm32::v128, core::arch::wasm32::v128),
) -> core::arch::wasm32::v128 {
    use core::arch::wasm32::*;
    v128_xor(
        u8x16_swizzle(lo, v128_and(s, u8x16_splat(0x0F))),
        u8x16_swizzle(hi, u8x16_shr(s, 4)),
    )
}

/// `dst ^= Σ coef * src`, loading and storing `dst` only once.  Entry `coef` of
/// `tables` multiplies by `coef`.
#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
fn wasm_mul_acc_many(dst: &mut [u8], sources: &[(&[u8], u8)], tables: &[NibbleTables; 256]) {
    use core::arch::wasm32::*;

    /// Add the sum of the products to `N` vectors from `off` on.
    #[inline]
    fn add<const N: usize>(
        dst: &mut [u8],
        sources: &[(&[u8], u8)],
        tables: &[NibbleTables; 256],
        off: usize,
    ) {
        let dst = &mut dst[off..off + 16 * N];
        let mut sum: [v128; N] = core::array::from_fn(|i| wasm_load(&dst[16 * i..]));
        for (src, coef) in sources {
            let t = &tables[*coef as usize];
            let factor = (wasm_load(&t.lo), wasm_load(&t.hi));
            let src = &src[off..off + 16 * N];
            for (sum, s) in sum.iter_mut().zip(src.chunks_exact(16)) {
                *sum = v128_xor(*sum, wasm_product(wasm_load(s), factor));
            }
        }
        for (dst, sum) in dst.chunks_exact_mut(16).zip(sum) {
            wasm_store(dst, sum);
        }
    }

    assert!(sources.iter().all(|(src, _)| src.len() == dst.len()));
    let len = dst.len();
    let mut off = 0;
    while len - off >= 64 {
        add::<4>(dst, sources, tables, off);
        off += 64;
    }
    while len - off >= 16 {
        add::<1>(dst, sources, tables, off);
        off += 16;
    }
    if off < len {
        for (src, coef) in sources {
            scalar_mul_acc(&mut dst[off..], &src[off..], &tables[*coef as usize]);
        }
    }
}

#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
fn wasm_mul_scale(dst: &mut [u8], t: &NibbleTables) {
    let factor = (wasm_load(&t.lo), wasm_load(&t.hi));
    let mut chunks = dst.chunks_exact_mut(16);
    for chunk in &mut chunks {
        let product = wasm_product(wasm_load(chunk), factor);
        wasm_store(chunk, product);
    }
    scalar_mul_scale(chunks.into_remainder(), t);
}

// ═══════════════════════════════════════════════════════════════
// aarch64 NEON kernel — 16 bytes/iter via vqtbl1q_u8
// ═══════════════════════════════════════════════════════════════

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn neon_mul_acc(dst: &mut [u8], src: &[u8], t: &NibbleTables) {
    use core::arch::aarch64::*;
    let lo_tbl = vld1q_u8(t.lo.as_ptr());
    let hi_tbl = vld1q_u8(t.hi.as_ptr());
    let mask_0f = vdupq_n_u8(0x0F);

    let len = dst.len();
    let chunks = len / 16;
    let tail = len % 16;
    let mut sp = src.as_ptr();
    let mut dp = dst.as_mut_ptr();

    for _ in 0..chunks {
        let inp = vld1q_u8(sp);
        let lo_n = vandq_u8(inp, mask_0f);
        let hi_n = vshrq_n_u8::<4>(inp);
        let prod = veorq_u8(vqtbl1q_u8(lo_tbl, lo_n), vqtbl1q_u8(hi_tbl, hi_n));
        let cur = vld1q_u8(dp);
        vst1q_u8(dp, veorq_u8(cur, prod));
        sp = sp.add(16);
        dp = dp.add(16);
    }

    if tail > 0 {
        let base = chunks * 16;
        scalar_mul_acc(&mut dst[base..base + tail], &src[base..base + tail], t);
    }
}

/// With fewer sources of `len` bytes the table lookups are faster.  A compromise: an
/// Apple M1 is up to three times as fast with this for 4 to 7 short sources, a
/// Neoverse N2 between a fifth slower and a fifth faster.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
const fn neon_min_sources<const BYTES: bool>(len: usize) -> usize {
    match (len < 512, BYTES) {
        (true, _) => 4,
        (false, true) => 8,
        (false, false) => 16,
    }
}

/// Sources read side by side in one pass.  More than this gains little, and
/// every source is a separate stream for the CPU to prefetch.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
const NEON_MAX_SOURCES: usize = 32;

/// Whether the CPU can XOR three vectors in one instruction.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline]
fn has_eor3() -> bool {
    #[cfg(feature = "std")]
    return std::arch::is_aarch64_feature_detected!("sha3");
    #[cfg(not(feature = "std"))]
    return cfg!(target_feature = "sha3");
}

/// Defines a function for `dst ^= Σ coef * src` over GF(2^8) if `BYTES`, otherwise
/// over GF(2^4).
///
/// The products of two bytes as polynomials have at most 15 bits and are added
/// with XOR, so any number of them can be summed before the reduction.  That
/// leaves two multiplications and two XORs per source and 16 bytes, or one with
/// `eor3`, and `dst` is loaded and stored only once.
///
/// Over GF(2^4) the products of the two halves of a byte have at most 7 bits each,
/// but overlap in that of the whole byte.  With the product of the upper half
/// alone, which takes one shift more, the sums can still be told apart.
///
/// A macro, because a function with other target features could not be inlined.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
macro_rules! neon_mul_acc_many {
    ($name:ident, $features:literal, |$a:ident, $b:ident, $c:ident| $xor3:expr) => {
        /// # Safety
        /// The CPU must have the target features, `dst` must have at least 16
        /// bytes, and all sources must be as long as `dst`.
        #[target_feature(enable = $features)]
        unsafe fn $name<const BYTES: bool>(dst: &mut [u8], sources: &[(&[u8], u8)]) {
            use core::arch::aarch64::*;

            #[inline]
            #[target_feature(enable = "neon")]
            unsafe fn factor<const BYTES: bool>(coef: u8) -> poly8x16_t {
                vdupq_n_p8(if BYTES { coef } else { coef & 0x0F })
            }

            /// The products of 16 bytes and `coef`, not reduced: the first and the
            /// last 8 over GF(2^8), the lower bytes of all and those of the upper
            /// halves over GF(2^4).
            #[inline]
            #[target_feature(enable = "neon")]
            unsafe fn products<const BYTES: bool>(
                src: *const u8,
                coef: poly8x16_t,
            ) -> (uint8x16_t, uint8x16_t) {
                let s = vld1q_u8(src);
                if !BYTES {
                    let upper = vreinterpretq_p8_u8(vshrq_n_u8::<4>(s));
                    return (
                        vreinterpretq_u8_p8(vmulq_p8(vreinterpretq_p8_u8(s), coef)),
                        vreinterpretq_u8_p8(vmulq_p8(upper, coef)),
                    );
                }
                let s = vreinterpretq_p8_u8(s);
                (
                    vreinterpretq_u8_p16(vmull_p8(vget_low_p8(s), vget_low_p8(coef))),
                    vreinterpretq_u8_p16(vmull_high_p8(s, coef)),
                )
            }

            // Not a closure: those only have the target features of the function
            // around them since Rust 1.86.
            #[inline]
            #[target_feature(enable = $features)]
            unsafe fn xor3($a: uint8x16_t, $b: uint8x16_t, $c: uint8x16_t) -> uint8x16_t {
                $xor3
            }

            /// The sum for `16 * N` bytes from `off` on, reduced.
            #[inline]
            #[target_feature(enable = $features)]
            unsafe fn sum<const N: usize, const BYTES: bool>(
                sources: &[(&[u8], u8)],
                off: usize,
            ) -> [uint8x16_t; N] {
                let mut lo = [vdupq_n_u8(0); N];
                let mut hi = [vdupq_n_u8(0); N];
                let mut pairs = sources.chunks_exact(2);
                for pair in &mut pairs {
                    let (a, coef_a) = (pair[0].0.as_ptr().add(off), factor::<BYTES>(pair[0].1));
                    let (b, coef_b) = (pair[1].0.as_ptr().add(off), factor::<BYTES>(pair[1].1));
                    for i in 0..N {
                        let (a_lo, a_hi) = products::<BYTES>(a.add(16 * i), coef_a);
                        let (b_lo, b_hi) = products::<BYTES>(b.add(16 * i), coef_b);
                        lo[i] = xor3(lo[i], a_lo, b_lo);
                        hi[i] = xor3(hi[i], a_hi, b_hi);
                    }
                }
                for (src, coef) in pairs.remainder() {
                    let coef = factor::<BYTES>(*coef);
                    for i in 0..N {
                        let (p_lo, p_hi) = products::<BYTES>(src.as_ptr().add(off + 16 * i), coef);
                        lo[i] = veorq_u8(lo[i], p_lo);
                        hi[i] = veorq_u8(hi[i], p_hi);
                    }
                }

                let mut out = [vdupq_n_u8(0); N];
                if !BYTES {
                    // `h * x^4` is `h * (x + 1)`, which has at most 4 bits, as `h`
                    // has 3.  It is added in both halves of each byte at once.
                    for i in 0..N {
                        let lower = veorq_u8(lo[i], vshlq_n_u8::<4>(hi[i]));
                        let rest = vsliq_n_u8::<4>(lower, hi[i]);
                        let h = vsriq_n_u8::<4>(hi[i], lower);
                        let h = vandq_u8(h, vdupq_n_u8(0x77));
                        out[i] = xor3(rest, h, vaddq_u8(h, h));
                    }
                    return out;
                }

                // The upper byte `h` of each sum stands for `h * x^8`, and
                // `x^8` is `GF2_8_POLY` without its leading term, which leaves
                // one multiplication in the field.
                let t = &GF2_8_TBL[(GF2_8_POLY & 0xFF) as usize];
                let lo_tbl = vld1q_u8(t.lo.as_ptr());
                let hi_tbl = vld1q_u8(t.hi.as_ptr());
                for i in 0..N {
                    let upper = vuzp2q_u8(lo[i], hi[i]);
                    out[i] = xor3(
                        vuzp1q_u8(lo[i], hi[i]),
                        vqtbl1q_u8(lo_tbl, vandq_u8(upper, vdupq_n_u8(0x0F))),
                        vqtbl1q_u8(hi_tbl, vshrq_n_u8::<4>(upper)),
                    );
                }
                out
            }

            let len = dst.len();
            let dp = dst.as_mut_ptr();
            let mut off = 0;
            while len - off >= 64 {
                let s = sum::<4, BYTES>(sources, off);
                for (i, &s) in s.iter().enumerate() {
                    let d = dp.add(off + 16 * i);
                    vst1q_u8(d, veorq_u8(vld1q_u8(d), s));
                }
                off += 64;
            }
            while len - off >= 16 {
                let [s] = sum::<1, BYTES>(sources, off);
                let d = dp.add(off);
                vst1q_u8(d, veorq_u8(vld1q_u8(d), s));
                off += 16;
            }
            if off < len {
                // The last 16 bytes, the first `done` of which are finished.
                const INDEX: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
                let done = 16 - (len - off);
                let [s] = sum::<1, BYTES>(sources, len - 16);
                let todo = vcgeq_u8(vld1q_u8(INDEX.as_ptr()), vdupq_n_u8(done as u8));
                let d = dp.add(len - 16);
                vst1q_u8(d, veorq_u8(vld1q_u8(d), vandq_u8(s, todo)));
            }
        }
    };
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
neon_mul_acc_many!(neon_mul_acc_many, "neon", |a, b, c| veorq_u8(
    veorq_u8(a, b),
    c
));
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
neon_mul_acc_many!(neon_eor3_mul_acc_many, "neon,sha3", |a, b, c| veor3q_u8(
    a, b, c
));

/// Do a part of `dst ^= Σ coef * src` with the function above that suits this CPU, and
/// return the sources that are left, for which the table lookups are faster.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
fn neon_mul_acc_summed<'a, 'b, const BYTES: bool>(
    dst: &mut [u8],
    mut sources: &'a [(&'b [u8], u8)],
) -> &'a [(&'b [u8], u8)] {
    // Little-endian only, as the order of the lanes is not tested on others.
    if cfg!(target_endian = "big") || dst.len() < 16 || dispatch() != Dispatch::Neon {
        return sources;
    }
    while sources.len() >= neon_min_sources::<BYTES>(dst.len()) {
        let (group, rest) = sources.split_at(sources.len().min(NEON_MAX_SOURCES));
        assert!(group.iter().all(|(src, _)| src.len() == dst.len()));
        // SAFETY: the CPU has the features, `dst` has at least 16 bytes and all
        // sources are as long as `dst`.
        unsafe {
            if has_eor3() {
                neon_eor3_mul_acc_many::<BYTES>(dst, group);
            } else {
                neon_mul_acc_many::<BYTES>(dst, group);
            }
        }
        sources = rest;
    }
    sources
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn neon_mul_scale(dst: &mut [u8], t: &NibbleTables) {
    use core::arch::aarch64::*;
    let lo_tbl = vld1q_u8(t.lo.as_ptr());
    let hi_tbl = vld1q_u8(t.hi.as_ptr());
    let mask_0f = vdupq_n_u8(0x0F);

    let len = dst.len();
    let chunks = len / 16;
    let tail = len % 16;
    let mut p = dst.as_mut_ptr();

    for _ in 0..chunks {
        let inp = vld1q_u8(p);
        let lo_n = vandq_u8(inp, mask_0f);
        let hi_n = vshrq_n_u8::<4>(inp);
        let prod = veorq_u8(vqtbl1q_u8(lo_tbl, lo_n), vqtbl1q_u8(hi_tbl, hi_n));
        vst1q_u8(p, prod);
        p = p.add(16);
    }

    if tail > 0 {
        let base = chunks * 16;
        scalar_mul_scale(&mut dst[base..base + tail], t);
    }
}

// ═══════════════════════════════════════════════════════════════
// Raw GF scalar multiply (for table construction only)
// ═══════════════════════════════════════════════════════════════

#[inline(always)]
const fn gf2_8_mul_raw(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    GF2_8_EXP[GF2_8_LOG[a as usize] as usize + GF2_8_LOG[b as usize] as usize]
}

#[inline(always)]
const fn gf2_4_mul_raw(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    GF2_4_EXP[(GF2_4_LOG[a as usize] as usize + GF2_4_LOG[b as usize] as usize) % (GF2_4_ORDER - 1)]
}

// ═══════════════════════════════════════════════════════════════
// Test oracles
// ═══════════════════════════════════════════════════════════════

/// Scalar reference implementations — always compiled.
/// Used for correctness tests and as SIMD baseline in benchmarks.
pub fn mul_acc_gf2_8_reference(dst: &mut [u8], src: &[u8], coef: u8) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d ^= gf2_8_mul_raw(s, coef);
    }
}
pub fn mul_scale_gf2_8_reference(buf: &mut [u8], coef: u8) {
    for b in buf.iter_mut() {
        *b = gf2_8_mul_raw(*b, coef);
    }
}
pub fn mul_acc_gf2_4_reference(dst: &mut [u8], src: &[u8], coef: u8) {
    let c = coef & 0x0F;
    for (d, &s) in dst.iter_mut().zip(src) {
        let hi = gf2_4_mul_raw((s >> 4) & 0x0F, c) << 4;
        let lo = gf2_4_mul_raw(s & 0x0F, c);
        *d ^= hi | lo;
    }
}

#[cfg(test)]
mod tests {
    use super::ops::*;
    use super::{
        dispatch, mul_acc_gf2_4_reference, mul_acc_gf2_8_reference, mul_scale_gf2_8_reference,
        Dispatch, GF2_4_MATRICES, GF2_8_MATRICES,
    };
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    use super::{GF2_4_TBL, GF2_8_TBL};

    fn payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 7 + 13) & 0xFF) as u8).collect()
    }

    #[test]
    fn dispatch_picks_a_supported_path() {
        // We don't pin a specific dispatch level — that depends on the host —
        // but we verify a level was selected and is sane.
        let d = dispatch();
        match d {
            #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
            Dispatch::Gfni => {
                assert!(is_x86_feature_detected!("avx2") && is_x86_feature_detected!("gfni"))
            }
            #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
            Dispatch::Avx2 => assert!(is_x86_feature_detected!("avx2")),
            #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
            Dispatch::Ssse3 => assert!(is_x86_feature_detected!("ssse3")),
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Dispatch::Neon => assert!(std::arch::is_aarch64_feature_detected!("neon")),
            Dispatch::Scalar => {}
        }
    }

    #[test]
    fn gf2_8_acc_all_coefficients() {
        for coef in 0u8..=255 {
            let src = payload(256);
            let mut s = vec![0u8; 256];
            let mut r = vec![0u8; 256];
            mul_acc_gf2_8(&mut s, &src, coef);
            mul_acc_gf2_8_reference(&mut r, &src, coef);
            assert_eq!(s, r, "coef={coef}");
        }
    }

    #[test]
    fn gf2_8_scale_all_coefficients() {
        for coef in 0u8..=255 {
            let data = payload(256);
            let mut s = data.clone();
            let mut r = data.clone();
            mul_scale_gf2_8(&mut s, coef);
            mul_scale_gf2_8_reference(&mut r, coef);
            assert_eq!(s, r, "coef={coef}");
        }
    }

    #[test]
    fn gf2_4_acc_all_coefficients() {
        // GF(2^4) takes a 4-bit scalar (0..16) — only the low nibble of
        // `coef` is significant; the SIMD path broadcasts it into both halves.
        for coef in 0u8..16 {
            let src = payload(256);
            let mut s = vec![0u8; 256];
            let mut r = vec![0u8; 256];
            mul_acc_gf2_4(&mut s, &src, coef);
            mul_acc_gf2_4_reference(&mut r, &src, coef);
            assert_eq!(s, r, "coef={coef}");
        }
    }

    #[test]
    fn tail_bytes_all_lengths_1_to_63() {
        let src: Vec<u8> = (0..64).collect();
        for len in 1..=63 {
            let mut a = vec![0u8; len];
            let mut b = vec![0u8; len];
            mul_acc_gf2_8(&mut a, &src[..len], 0xAB);
            mul_acc_gf2_8_reference(&mut b, &src[..len], 0xAB);
            assert_eq!(a, b, "len={len}");
        }
    }

    #[test]
    fn many_sources_match_one_after_the_other() {
        // Around the block sizes and the limit on sources per pass, with a
        // `dst` that is not empty and coefficients that include 0, 1 and 255.
        for len in (0..=80).chain([127, 128, 129, 1200, 1400]) {
            for n in [0, 1, 2, 3, 31, 32, 33, 47, 48, 70, 129, 180] {
                let data: Vec<Vec<u8>> = (0..n)
                    .map(|k| (0..len).map(|i| (i * 31 + k * 87 + i * k) as u8).collect())
                    .collect();
                let sources: Vec<(&[u8], u8)> = data
                    .iter()
                    .enumerate()
                    .map(|(k, d)| (&d[..], (k * 255) as u8 ^ (k / 3) as u8))
                    .collect();
                let mut got = payload(len);
                let mut want = got.clone();
                mul_acc_many_gf2_8(&mut got, &sources);
                for (src, coef) in &sources {
                    mul_acc_gf2_8_reference(&mut want, src, *coef);
                }
                assert_eq!(got, want, "len={len} sources={n}");

                let mut got = payload(len);
                let mut want = got.clone();
                mul_acc_many_gf2_4(&mut got, &sources);
                for (src, coef) in &sources {
                    mul_acc_gf2_4_reference(&mut want, src, *coef);
                }
                assert_eq!(got, want, "GF(2^4), len={len} sources={n}");
            }
        }
    }

    /// Computes in software what `vgf2p8affineqb` does with each byte, so that
    /// the matrices are tested on every machine.
    #[test]
    fn bit_matrices_multiply() {
        let apply = |matrix: u64, x: u8| {
            (0..8).fold(0, |out, i| {
                let row = matrix.to_le_bytes()[7 - i];
                out | (((row & x).count_ones() & 1) as u8) << i
            })
        };
        for coef in 0u8..=255 {
            for x in 0u8..=255 {
                let mut want = [0];
                mul_acc_gf2_8_reference(&mut want, &[x], coef);
                assert_eq!(apply(GF2_8_MATRICES[coef as usize], x), want[0]);
                let mut want = [0];
                mul_acc_gf2_4_reference(&mut want, &[x], coef);
                assert_eq!(apply(GF2_4_MATRICES[coef as usize], x), want[0]);
            }
        }
    }

    /// Only one of the kernels is dispatched, so each is also tested directly.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[test]
    fn x86_kernels_agree() {
        type Reference = fn(&mut [u8], &[u8], u8);
        let fields: [(_, _, Reference); 2] = [
            (&GF2_8_TBL, &GF2_8_MATRICES, mul_acc_gf2_8_reference),
            (&GF2_4_TBL, &GF2_4_MATRICES, mul_acc_gf2_4_reference),
        ];
        for (tables, matrices, reference) in fields {
            for len in (32..=300).chain([1200, 1400]) {
                for n in [1, 2, 3, 32] {
                    let data: Vec<Vec<u8>> = (0..n)
                        .map(|k| (0..len).map(|i| (i * 29 + k * 91) as u8).collect())
                        .collect();
                    let sources: Vec<(&[u8], u8)> = data
                        .iter()
                        .enumerate()
                        .map(|(k, d)| (&d[..], (k * 53 + 7) as u8))
                        .collect();
                    let mut want = payload(len);
                    for (src, coef) in &sources {
                        reference(&mut want, src, *coef);
                    }
                    if is_x86_feature_detected!("avx2") {
                        let mut got = payload(len);
                        unsafe { super::avx2_mul_acc_many(&mut got, &sources, tables) };
                        assert_eq!(got, want, "AVX2, len={len} sources={n}");
                        if is_x86_feature_detected!("gfni") {
                            let mut got = payload(len);
                            unsafe { super::gfni_mul_acc_many(&mut got, &sources, matrices) };
                            assert_eq!(got, want, "GFNI, len={len} sources={n}");
                        }
                    }
                }
            }
        }
    }

    /// The dispatched kernel is the one with `eor3` where the CPU has it, so
    /// the other one needs a test of its own.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[test]
    fn neon_kernels_agree() {
        fn check<const BYTES: bool>(reference: fn(&mut [u8], &[u8], u8)) {
            for len in (16..=150).chain([1200, 1400]) {
                for n in [1, 2, 7, 8, 32] {
                    let data: Vec<Vec<u8>> = (0..n)
                        .map(|k| (0..len).map(|i| (i * 29 + k * 91) as u8).collect())
                        .collect();
                    let sources: Vec<(&[u8], u8)> = data
                        .iter()
                        .enumerate()
                        .map(|(k, d)| (&d[..], (k * 53 + 7) as u8))
                        .collect();
                    let mut want = payload(len);
                    for (src, coef) in &sources {
                        reference(&mut want, src, *coef);
                    }
                    let mut got = payload(len);
                    unsafe { super::neon_mul_acc_many::<BYTES>(&mut got, &sources) };
                    assert_eq!(got, want, "bytes={BYTES} len={len} sources={n}");
                    if super::has_eor3() {
                        let mut got = payload(len);
                        unsafe { super::neon_eor3_mul_acc_many::<BYTES>(&mut got, &sources) };
                        assert_eq!(got, want, "eor3, bytes={BYTES} len={len} sources={n}");
                    }
                }
            }
        }
        check::<true>(mul_acc_gf2_8_reference);
        check::<false>(mul_acc_gf2_4_reference);
    }

    #[test]
    fn many_sources_every_product() {
        let src: Vec<u8> = (0..=255).collect();
        let zero = [0u8; 256];
        for coef in 0u8..=255 {
            let mut got = vec![0u8; 256];
            let mut want = vec![0u8; 256];
            let mut sources = [(&zero[..], 1); 9];
            sources[(coef % 9) as usize] = (&src, coef);
            mul_acc_many_gf2_8(&mut got, &sources);
            mul_acc_gf2_8_reference(&mut want, &src, coef);
            assert_eq!(got, want, "coef={coef}");

            let (mut got, mut want) = (vec![0u8; 256], vec![0u8; 256]);
            mul_acc_many_gf2_4(&mut got, &sources);
            mul_acc_gf2_4_reference(&mut want, &src, coef);
            assert_eq!(got, want, "GF(2^4), coef={coef}");
        }
    }

    #[test]
    #[should_panic(expected = "assertion")]
    fn many_sources_of_different_length_panic() {
        let mut sources = [(&[0u8; 32][..], 1); 9];
        sources[5].0 = &[0; 16];
        mul_acc_many_gf2_8(&mut [0; 32], &sources);
    }

    #[test]
    fn avx2_chunks_and_tail() {
        // 33 bytes = 1×32 AVX2 chunk + 1 byte tail
        let src = payload(33);
        let mut a = vec![0u8; 33];
        let mut b = vec![0u8; 33];
        mul_acc_gf2_8(&mut a, &src, 0x7F);
        mul_acc_gf2_8_reference(&mut b, &src, 0x7F);
        assert_eq!(a, b);
    }

    #[test]
    fn coef_zero_noop() {
        let src = payload(64);
        let mut dst = vec![0xABu8; 64];
        let orig = dst.clone();
        mul_acc_gf2_8(&mut dst, &src, 0);
        assert_eq!(dst, orig);
    }

    #[test]
    fn coef_zero_scale_zeros() {
        let mut buf = payload(64);
        mul_scale_gf2_8(&mut buf, 0);
        assert!(buf.iter().all(|&b| b == 0));
    }
}
