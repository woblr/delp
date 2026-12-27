//! GF(2^8) and GF(2^4) SIMD kernel benchmarks.
//!
//! Run with:
//!   cargo bench --bench gf_bench
//!   cargo bench --bench gf_bench -- mul_acc_gf2_8   # single group
//!
//! HTML report: target/criterion/

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use delp::gf::simd::ops::{
    mul_acc_gf2_4, mul_acc_gf2_8, mul_acc_many_gf2_4, mul_acc_many_gf2_8, mul_scale_gf2_8,
};
use delp::gf::simd::{mul_acc_gf2_4_reference, mul_acc_gf2_8_reference, mul_scale_gf2_8_reference};

// ── GF(2^8) mul-accumulate ────────────────────────────────────────────────

fn bench_mul_acc_gf2_8(c: &mut Criterion) {
    let mut group = c.benchmark_group("mul_acc_gf2_8");
    for size in [64usize, 256, 1024, 4096, 16384, 65536] {
        let src = vec![0xABu8; size];
        let mut dst = vec![0u8; size];
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::new("simd", size), &size, |b, _| {
            b.iter(|| mul_acc_gf2_8(black_box(&mut dst), black_box(&src), black_box(0x7F)));
        });
        group.bench_with_input(BenchmarkId::new("scalar", size), &size, |b, _| {
            b.iter(|| {
                mul_acc_gf2_8_reference(black_box(&mut dst), black_box(&src), black_box(0x7F))
            });
        });
    }
    group.finish();
}

// ── Sums over many symbols ────────────────────────────────────────────────

type MulAcc = fn(&mut [u8], &[u8], u8);
type MulAccMany = fn(&mut [u8], &[(&[u8], u8)]);

fn bench_many(c: &mut Criterion, name: &str, len: usize, many: MulAccMany, one: MulAcc) {
    let mut group = c.benchmark_group(format!("{name}/{len} bytes"));
    for n in [1usize, 2, 4, 7, 8, 9, 16, 64, 254] {
        let data = vec![vec![0xABu8; len]; n];
        let sources: Vec<(&[u8], u8)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (&d[..], (i % 15) as u8 + 1))
            .collect();
        let mut dst = vec![0u8; len];
        group.throughput(Throughput::Bytes((len * n) as u64));
        group.bench_with_input(BenchmarkId::new("together", n), &n, |b, _| {
            b.iter(|| many(black_box(&mut dst), black_box(&sources)));
        });
        group.bench_with_input(BenchmarkId::new("one by one", n), &n, |b, _| {
            b.iter(|| {
                for &(src, coef) in black_box(&sources) {
                    one(black_box(&mut dst), src, coef);
                }
            });
        });
    }
    group.finish();
}

fn bench_mul_acc_many(c: &mut Criterion) {
    for len in [64, 1200] {
        bench_many(
            c,
            "mul_acc_many_gf2_8",
            len,
            mul_acc_many_gf2_8,
            mul_acc_gf2_8,
        );
        bench_many(
            c,
            "mul_acc_many_gf2_4",
            len,
            mul_acc_many_gf2_4,
            mul_acc_gf2_4,
        );
    }
}

// ── GF(2^8) mul-scale (in-place) ─────────────────────────────────────────

fn bench_mul_scale_gf2_8(c: &mut Criterion) {
    let mut group = c.benchmark_group("mul_scale_gf2_8");
    for size in [64usize, 256, 1024, 4096, 16384, 65536] {
        let data = vec![0xCDu8; size];
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::new("simd", size), &size, |b, _| {
            let mut buf = data.clone();
            b.iter(|| mul_scale_gf2_8(black_box(&mut buf), black_box(0x3A)));
        });
        group.bench_with_input(BenchmarkId::new("scalar", size), &size, |b, _| {
            let mut buf = data.clone();
            b.iter(|| mul_scale_gf2_8_reference(black_box(&mut buf), black_box(0x3A)));
        });
    }
    group.finish();
}

// ── GF(2^4) mul-accumulate (packed nibbles) ───────────────────────────────

fn bench_mul_acc_gf2_4(c: &mut Criterion) {
    let mut group = c.benchmark_group("mul_acc_gf2_4");
    for size in [64usize, 256, 1024, 4096, 16384] {
        let src = vec![0x55u8; size];
        let mut dst = vec![0u8; size];
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::new("simd", size), &size, |b, _| {
            b.iter(|| mul_acc_gf2_4(black_box(&mut dst), black_box(&src), black_box(0x37)));
        });
        group.bench_with_input(BenchmarkId::new("scalar", size), &size, |b, _| {
            b.iter(|| {
                mul_acc_gf2_4_reference(black_box(&mut dst), black_box(&src), black_box(0x37))
            });
        });
    }
    group.finish();
}

// ── Coefficient sweep: all 256 coefs, fixed 1 KB buffer ──────────────────
//
// Measures dispatch overhead per coefficient value — useful to detect
// pathological behaviour for specific coefs (e.g. coef=0 early-return).

fn bench_coef_sweep_gf2_8(c: &mut Criterion) {
    let src = vec![0x42u8; 1024];
    let mut dst = vec![0u8; 1024];
    c.bench_function("mul_acc_gf2_8/coef_sweep_1kb", |b| {
        b.iter(|| {
            for coef in 0u8..=255 {
                mul_acc_gf2_8(black_box(&mut dst), black_box(&src), black_box(coef));
            }
        });
    });
}

criterion_group!(
    benches,
    bench_mul_acc_gf2_8,
    bench_mul_acc_many,
    bench_mul_scale_gf2_8,
    bench_mul_acc_gf2_4,
    bench_coef_sweep_gf2_8,
);
criterion_main!(benches);
