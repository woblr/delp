//! Sums over many symbols with few multiplications.
//!
//! `Σ c · s` over symbols `s` with coefficients `c` usually takes one
//! multiplication per symbol.  As `c` is the sum of the powers of two whose bits
//! are set in it, the result is also `Σ bit[i] · 2ⁱ`, where `bit[i]` is the sum
//! of all symbols whose coefficient has bit `i`.  That takes one doubling per
//! bit, however many symbols there are.
//!
//! [`mul_acc_by_bits`] adds up `bit[i]` directly: about two XORs per symbol in
//! GF(2⁴), and four in GF(2⁸).  [`mul_acc_by_groups`] takes half as many.  It
//! first adds up the symbols that have the same four bits in their
//! coefficients, and then the 15 sums, which is a fixed cost that pays off with
//! many symbols.  This is the idea of the "method of the four Russians" for
//! matrices over GF(2).
//!
//! The code is the same for all instruction sets, see [`Vector`].

use core::mem::MaybeUninit;

/// Most symbols for one call of [`mul_acc_by_bits`].
pub(super) const MAX_BY_BITS: usize = 32;

/// Most symbols for one call of [`mul_acc_by_groups`].
pub(super) const MAX_BY_GROUPS: usize = 128;

/// Vectors that are worked on side by side.
const LANES: usize = 4;

/// Size of the largest [`Vector`].
const MAX_SIZE: usize = 32;

/// A vector register, or an integer that is used as one.
///
/// All methods are `#[inline(always)]` so that they become part of a function
/// that enables the target features.
///
/// # Safety
/// The methods may only be called if the CPU has the features of the vector.
/// `load` and `store` need a pointer that is valid for `SIZE` bytes, at any
/// alignment.
pub(super) trait Vector: Copy {
    /// Size in bytes.
    const SIZE: usize;

    unsafe fn load(p: *const u8) -> Self;
    unsafe fn store(self, p: *mut u8);
    unsafe fn zero() -> Self;
    unsafe fn xor(self, other: Self) -> Self;
    /// Twice each byte in GF(2⁸).
    unsafe fn double_gf2_8(self) -> Self;
    /// Twice each half of each byte in GF(2⁴).
    unsafe fn double_gf2_4(self) -> Self;
}

impl Vector for u64 {
    const SIZE: usize = 8;

    #[inline(always)]
    unsafe fn load(p: *const u8) -> Self {
        p.cast::<u64>().read_unaligned()
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut u8) {
        p.cast::<u64>().write_unaligned(self)
    }
    #[inline(always)]
    unsafe fn zero() -> Self {
        0
    }
    #[inline(always)]
    unsafe fn xor(self, other: Self) -> Self {
        self ^ other
    }
    #[inline(always)]
    unsafe fn double_gf2_8(self) -> Self {
        const LOW: u64 = 0x0101_0101_0101_0101;
        let carry = (self >> 7) & LOW;
        ((self & !(LOW << 7)) << 1) ^ (carry * 0x1D)
    }
    #[inline(always)]
    unsafe fn double_gf2_4(self) -> Self {
        const LOW: u64 = 0x1111_1111_1111_1111;
        let carry = (self >> 3) & LOW;
        ((self & !(LOW << 3)) << 1) ^ (carry * 0x3)
    }
}

/// Needs AVX2.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
impl Vector for core::arch::x86_64::__m256i {
    const SIZE: usize = 32;

    #[inline(always)]
    unsafe fn load(p: *const u8) -> Self {
        core::arch::x86_64::_mm256_loadu_si256(p.cast())
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut u8) {
        core::arch::x86_64::_mm256_storeu_si256(p.cast(), self)
    }
    #[inline(always)]
    unsafe fn zero() -> Self {
        core::arch::x86_64::_mm256_setzero_si256()
    }
    #[inline(always)]
    unsafe fn xor(self, other: Self) -> Self {
        core::arch::x86_64::_mm256_xor_si256(self, other)
    }
    #[inline(always)]
    unsafe fn double_gf2_8(self) -> Self {
        use core::arch::x86_64::*;
        let carry = _mm256_cmpgt_epi8(_mm256_setzero_si256(), self);
        _mm256_xor_si256(
            _mm256_add_epi8(self, self),
            _mm256_and_si256(carry, _mm256_set1_epi8(0x1D)),
        )
    }
    #[inline(always)]
    unsafe fn double_gf2_4(self) -> Self {
        use core::arch::x86_64::*;
        let carry = _mm256_and_si256(_mm256_srli_epi16::<3>(self), _mm256_set1_epi8(0x11));
        let rest = _mm256_and_si256(self, _mm256_set1_epi8(0x77));
        _mm256_xor_si256(
            _mm256_add_epi8(rest, rest),
            _mm256_add_epi8(carry, _mm256_add_epi8(carry, carry)),
        )
    }
}

/// Needs NEON.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
impl Vector for core::arch::aarch64::uint8x16_t {
    const SIZE: usize = 16;

    #[inline(always)]
    unsafe fn load(p: *const u8) -> Self {
        core::arch::aarch64::vld1q_u8(p)
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut u8) {
        core::arch::aarch64::vst1q_u8(p, self)
    }
    #[inline(always)]
    unsafe fn zero() -> Self {
        core::arch::aarch64::vdupq_n_u8(0)
    }
    #[inline(always)]
    unsafe fn xor(self, other: Self) -> Self {
        core::arch::aarch64::veorq_u8(self, other)
    }
    #[inline(always)]
    unsafe fn double_gf2_8(self) -> Self {
        use core::arch::aarch64::*;
        let carry = vcltzq_s8(vreinterpretq_s8_u8(self));
        veorq_u8(vshlq_n_u8::<1>(self), vandq_u8(carry, vdupq_n_u8(0x1D)))
    }
    #[inline(always)]
    unsafe fn double_gf2_4(self) -> Self {
        use core::arch::aarch64::*;
        let carry = vandq_u8(vshrq_n_u8::<3>(self), vdupq_n_u8(0x11));
        let rest = vandq_u8(self, vdupq_n_u8(0x77));
        veorq_u8(
            vaddq_u8(rest, rest),
            vaddq_u8(carry, vaddq_u8(carry, carry)),
        )
    }
}

/// Needs `simd128`.
#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
impl Vector for core::arch::wasm32::v128 {
    const SIZE: usize = 16;

    #[inline(always)]
    unsafe fn load(p: *const u8) -> Self {
        core::arch::wasm32::v128_load(p.cast())
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut u8) {
        core::arch::wasm32::v128_store(p.cast(), self)
    }
    #[inline(always)]
    unsafe fn zero() -> Self {
        core::arch::wasm32::u8x16_splat(0)
    }
    #[inline(always)]
    unsafe fn xor(self, other: Self) -> Self {
        core::arch::wasm32::v128_xor(self, other)
    }
    #[inline(always)]
    unsafe fn double_gf2_8(self) -> Self {
        use core::arch::wasm32::*;
        let carry = i8x16_lt(self, i8x16_splat(0));
        v128_xor(i8x16_add(self, self), v128_and(carry, u8x16_splat(0x1D)))
    }
    #[inline(always)]
    unsafe fn double_gf2_4(self) -> Self {
        use core::arch::wasm32::*;
        let carry = v128_and(u8x16_shr(self, 3), u8x16_splat(0x11));
        let rest = v128_and(self, u8x16_splat(0x77));
        v128_xor(
            i8x16_add(rest, rest),
            i8x16_add(carry, i8x16_add(carry, carry)),
        )
    }
}

/// `sum` plus the bytes of all `sources` from `off` on.
///
/// # Safety
/// As for [`Vector`]; `N` vectors from `off` on must be inside of all sources.
#[inline(always)]
unsafe fn add_all<V: Vector, const N: usize>(
    mut sum: [V; N],
    sources: &[*const u8],
    off: usize,
) -> [V; N] {
    for src in sources {
        let src = src.add(off);
        let mut i = 0;
        while i < N {
            sum[i] = sum[i].xor(V::load(src.add(i * V::SIZE)));
            i += 1;
        }
    }
    sum
}

/// Twice `sum` in GF(2⁸) if `BYTES`, otherwise in GF(2⁴).
///
/// # Safety
/// As for [`Vector`].
#[inline(always)]
unsafe fn double<V: Vector, const N: usize, const BYTES: bool>(mut sum: [V; N]) -> [V; N] {
    let mut i = 0;
    while i < N {
        sum[i] = if BYTES {
            sum[i].double_gf2_8()
        } else {
            sum[i].double_gf2_4()
        };
        i += 1;
    }
    sum
}

/// Symbols in some order, and where parts of it end.
struct Sorted<const LEN: usize, const PARTS: usize> {
    sources: [*const u8; LEN],
    ends: [u16; PARTS],
}

impl<const LEN: usize, const PARTS: usize> Sorted<LEN, PARTS> {
    #[inline(always)]
    fn part(&self, p: usize) -> &[*const u8] {
        let start = if p == 0 { 0 } else { self.ends[p - 1] };
        &self.sources[start as usize..self.ends[p] as usize]
    }
}

/// A way to compute `Σ coef * src`.
trait Plan {
    /// The sum for `N` vectors from `off` on.
    ///
    /// # Safety
    /// As for [`Vector`]; the vectors must be inside of all sources.
    unsafe fn sum<V: Vector, const N: usize, const BYTES: bool>(&self, off: usize) -> [V; N];
}

/// Part `i` holds the sources whose coefficients have bit `7 - i`.
type ByBits = Sorted<{ 8 * MAX_BY_BITS }, 8>;

impl ByBits {
    fn new(sources: &[(&[u8], u8)], bits: usize) -> Self {
        let mut sorted = [core::ptr::null(); 8 * MAX_BY_BITS];
        let mut ends = [0; 8];
        let mut len = 0;
        for (i, end) in ends.iter_mut().enumerate().skip(8 - bits) {
            for (src, coef) in sources {
                if coef >> (7 - i) & 1 == 1 {
                    sorted[len] = src.as_ptr();
                    len += 1;
                }
            }
            *end = len as u16;
        }
        Self {
            sources: sorted,
            ends,
        }
    }
}

impl Plan for ByBits {
    #[inline(always)]
    unsafe fn sum<V: Vector, const N: usize, const BYTES: bool>(&self, off: usize) -> [V; N] {
        let mut sum = [V::zero(); N];
        let mut i = if BYTES { 0 } else { 4 };
        while i < 8 {
            sum = add_all(double::<V, N, BYTES>(sum), self.part(i), off);
            i += 1;
        }
        sum
    }
}

/// Part `v` holds the sources for which `v` is in the four bits of the
/// coefficient that the sources are sorted by.
type ByGroups = Sorted<MAX_BY_GROUPS, 16>;

impl ByGroups {
    /// Sort by the four bits from `shift` on.
    fn new(sources: &[(&[u8], u8)], shift: u32) -> Self {
        let value = |coef: u8| (coef >> shift & 0x0F) as usize;
        let mut ends = [0; 16];
        for (_, coef) in sources {
            ends[value(*coef)] += 1;
        }
        // Where the next source of each part belongs.
        let mut next = [0; 16];
        let mut start = 0;
        for (next, end) in next.iter_mut().zip(&mut ends) {
            *next = start;
            *end += start;
            start = *end;
        }
        let mut sorted = [core::ptr::null(); MAX_BY_GROUPS];
        for (src, coef) in sources {
            let next = &mut next[value(*coef)];
            sorted[*next as usize] = src.as_ptr();
            *next += 1;
        }
        Self {
            sources: sorted,
            ends,
        }
    }

    /// `sum * 2⁴`, plus the product of each source and its four bits.
    ///
    /// # Safety
    /// As for [`Plan::sum`].
    #[inline(always)]
    unsafe fn add_to<V: Vector, const N: usize, const BYTES: bool>(
        &self,
        mut sum: [V; N],
        off: usize,
    ) -> [V; N] {
        // Entry 0 stays empty: it would be multiplied by zero.
        let mut group = [MaybeUninit::<[V; N]>::uninit(); 16];
        let mut v = 1;
        while v < 16 {
            group[v].write(add_all([V::zero(); N], self.part(v), off));
            v += 1;
        }
        // The groups with the highest bit are added to the sum and to the group
        // that has the same lower bits, which leaves half as many groups for
        // the next bit.
        let mut half = 8;
        while half > 0 {
            sum = double::<V, N, BYTES>(sum);
            let mut v = 0;
            while v < half {
                // SAFETY: entries 1 to 15 were written above.
                let upper = group[half + v].assume_init();
                let mut i = 0;
                while i < N {
                    sum[i] = sum[i].xor(upper[i]);
                    i += 1;
                }
                if v > 0 {
                    let mut lower = group[v].assume_init();
                    let mut i = 0;
                    while i < N {
                        lower[i] = lower[i].xor(upper[i]);
                        i += 1;
                    }
                    group[v].write(lower);
                }
                v += 1;
            }
            half /= 2;
        }
        sum
    }
}

/// The groups for the lower four bits, and for the upper ones in GF(2⁸).
impl Plan for (ByGroups, Option<ByGroups>) {
    #[inline(always)]
    unsafe fn sum<V: Vector, const N: usize, const BYTES: bool>(&self, off: usize) -> [V; N] {
        let mut sum = [V::zero(); N];
        if let (true, Some(upper)) = (BYTES, &self.1) {
            sum = upper.add_to::<V, N, BYTES>(sum, off);
        }
        self.0.add_to::<V, N, BYTES>(sum, off)
    }
}

/// `dst ^= plan.sum()`.
///
/// # Safety
/// As for [`Vector`]; all sources of the plan must be as long as `dst`, which
/// must have at least `V::SIZE` bytes.
#[inline(always)]
unsafe fn add_plan<V: Vector, const BYTES: bool>(dst: &mut [u8], plan: &impl Plan) {
    #[inline(always)]
    unsafe fn add<V: Vector, const N: usize>(dst: *mut u8, sum: [V; N]) {
        let mut i = 0;
        while i < N {
            let p = dst.add(i * V::SIZE);
            V::load(p).xor(sum[i]).store(p);
            i += 1;
        }
    }

    let len = dst.len();
    let p = dst.as_mut_ptr();
    let mut off = 0;
    while len - off >= LANES * V::SIZE {
        add(p.add(off), plan.sum::<V, LANES, BYTES>(off));
        off += LANES * V::SIZE;
    }
    while len - off >= V::SIZE {
        add(p.add(off), plan.sum::<V, 1, BYTES>(off));
        off += V::SIZE;
    }
    if off < len {
        // The last vector, of which only the end is still missing.
        let mut last = [0; MAX_SIZE];
        let [sum] = plan.sum::<V, 1, BYTES>(len - V::SIZE);
        sum.store(last.as_mut_ptr());
        let missing = V::SIZE - (len - off)..V::SIZE;
        for (d, s) in dst[off..].iter_mut().zip(&last[missing]) {
            *d ^= s;
        }
    }
}

/// `dst ^= Σ coef * src` over GF(2⁸) if `BYTES`, otherwise over GF(2⁴), for at
/// most [`MAX_BY_BITS`] sources.
///
/// # Safety
/// The CPU must have the features of `V`.
///
/// # Panics
/// Panics if there are too many sources, one is not as long as `dst`, or `dst`
/// is shorter than a vector.
#[inline(always)]
pub(super) unsafe fn mul_acc_by_bits<V: Vector, const BYTES: bool>(
    dst: &mut [u8],
    sources: &[(&[u8], u8)],
) {
    assert!(dst.len() >= V::SIZE && sources.len() <= MAX_BY_BITS);
    assert!(sources.iter().all(|(src, _)| src.len() == dst.len()));
    let plan = ByBits::new(sources, if BYTES { 8 } else { 4 });
    add_plan::<V, BYTES>(dst, &plan);
}

/// Same as [`mul_acc_by_bits`] for at most [`MAX_BY_GROUPS`] sources.
///
/// # Safety
/// The CPU must have the features of `V`.
///
/// # Panics
/// Panics if there are too many sources, one is not as long as `dst`, or `dst`
/// is shorter than a vector.
#[inline(always)]
pub(super) unsafe fn mul_acc_by_groups<V: Vector, const BYTES: bool>(
    dst: &mut [u8],
    sources: &[(&[u8], u8)],
) {
    assert!(dst.len() >= V::SIZE && sources.len() <= MAX_BY_GROUPS);
    assert!(sources.iter().all(|(src, _)| src.len() == dst.len()));
    let upper = BYTES.then(|| ByGroups::new(sources, 4));
    add_plan::<V, BYTES>(dst, &(ByGroups::new(sources, 0), upper));
}

#[cfg(test)]
mod tests {
    use super::super::simd::{mul_acc_gf2_4_reference, mul_acc_gf2_8_reference};
    use super::*;

    type Kernel = unsafe fn(&mut [u8], &[(&[u8], u8)]);

    /// Both functions with `V` against the reference, around the block sizes.
    ///
    /// # Safety
    /// The CPU must have the features of `V`.
    unsafe fn check<V: Vector>() {
        for len in (V::SIZE..=5 * V::SIZE + 1).chain([1200, 1400]) {
            for n in [0, 1, 2, 31, 32, 33, 127, 128] {
                let data: Vec<Vec<u8>> = (0..n)
                    .map(|k| (0..len).map(|i| (i * 29 + k * 91 + i * k) as u8).collect())
                    .collect();
                let sources: Vec<(&[u8], u8)> = data
                    .iter()
                    .enumerate()
                    .map(|(k, d)| (&d[..], (k * 53 + 7) as u8))
                    .collect();
                let before: Vec<u8> = (0..len).map(|i| (i * 7 + 13) as u8).collect();
                let (mut want8, mut want4) = (before.clone(), before.clone());
                for (src, coef) in &sources {
                    mul_acc_gf2_8_reference(&mut want8, src, *coef);
                    mul_acc_gf2_4_reference(&mut want4, src, *coef);
                }

                let run = |f: Kernel| {
                    let mut got = before.clone();
                    f(&mut got, &sources);
                    got
                };
                let what = format!("len={len} sources={n}");
                assert_eq!(run(mul_acc_by_groups::<V, true>), want8, "{what}");
                assert_eq!(run(mul_acc_by_groups::<V, false>), want4, "{what}");
                if n <= MAX_BY_BITS {
                    assert_eq!(run(mul_acc_by_bits::<V, true>), want8, "{what}");
                    assert_eq!(run(mul_acc_by_bits::<V, false>), want4, "{what}");
                }
            }
        }
    }

    #[test]
    fn portable() {
        unsafe { check::<u64>() };
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[test]
    fn neon() {
        unsafe { check::<core::arch::aarch64::uint8x16_t>() };
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[test]
    fn avx2() {
        if is_x86_feature_detected!("avx2") {
            unsafe { check::<core::arch::x86_64::__m256i>() };
        }
    }

    #[test]
    fn every_product() {
        let all: Vec<u8> = (0..=255).collect();
        for coef in 0..=255 {
            let (mut want8, mut want4) = ([0; 256], [0; 256]);
            mul_acc_gf2_8_reference(&mut want8, &all, coef);
            mul_acc_gf2_4_reference(&mut want4, &all, coef);
            let kernels: [(Kernel, [u8; 256]); 4] = [
                (mul_acc_by_bits::<u64, true>, want8),
                (mul_acc_by_groups::<u64, true>, want8),
                (mul_acc_by_bits::<u64, false>, want4),
                (mul_acc_by_groups::<u64, false>, want4),
            ];
            for (kernel, want) in kernels {
                let mut got = [0; 256];
                unsafe { kernel(&mut got, &[(&all, coef)]) };
                assert_eq!(got, want, "coef={coef}");
            }
        }
    }

    #[test]
    #[should_panic(expected = "assertion")]
    fn sources_of_different_length_panic() {
        unsafe { mul_acc_by_groups::<u64, true>(&mut [0; 32], &[(&[0; 16], 1)]) };
    }
}
