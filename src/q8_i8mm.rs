//! Q8_0 matrix multiplication for ARM CPUs with the int8 matrix extension
//! (i8mm; phones from about 2021 on), used in place of ggml's `llamafile_sgemm`
//! where the CPU has it. The weights stay as they are in the (memory-mapped)
//! model file: ggml's own i8mm kernels need them repacked into a second copy.
//!
//! ggml's fallback computes one output per dot-product chain. Here both inputs
//! are interleaved in pairs of rows on the fly, so each `smmla` yields a 2x2
//! block. The integer part is exact in both; only the order of the final
//! floating-point sums differs.

#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

/// Values per quantization block.
const QK: usize = 32;
/// Rows of A and columns of B computed together.
const TILE: usize = 4;
/// Tiles of rows handed to a thread at a time. Small enough that fast and
/// slow cores finish together, whatever their speed difference.
const TILES_PER_JOB: usize = 8;

/// ggml's `block_q8_0`: a half-precision scale and 32 signed bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Block {
    pub(crate) scale: u16,
    pub(crate) q: [i8; QK],
}

/// One block of two interleaved rows: 8 bytes of the first, 8 of the second.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Pair {
    q: [[i8; 16]; 4],
    /// Scales laid out to multiply a 2x2 result directly.
    scale: [f32; 4],
}

const ZERO_PAIR: Pair = Pair {
    q: [[0; 16]; 4],
    scale: [0.0; 4],
};

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::*;
    use std::arch::aarch64::*;
    use std::cell::RefCell;
    use std::os::raw::{c_int, c_void};
    use std::sync::atomic::{AtomicU8, Ordering};

    const Q8_0: c_int = 8; // GGML_TYPE_Q8_0
    const F32: c_int = 0; // GGML_TYPE_F32

    #[repr(C)]
    pub(super) struct ComputeParams {
        ith: c_int,
        nth: c_int,
        wsize: usize,
        wdata: *mut c_void,
        threadpool: *mut c_void,
        use_ref: bool,
    }

    extern "C" {
        #[link_name = "__real_llamafile_sgemm"]
        fn real_sgemm(
            params: *const ComputeParams,
            m: i64,
            n: i64,
            k: i64,
            a: *const c_void,
            lda: i64,
            b: *const c_void,
            ldb: i64,
            c: *mut c_void,
            ldc: i64,
            a_type: c_int,
            b_type: c_int,
            c_type: c_int,
        ) -> bool;
        fn ggml_barrier(pool: *mut c_void);
        fn ggml_threadpool_chunk_set(pool: *mut c_void, value: c_int);
        fn ggml_threadpool_chunk_add(pool: *mut c_void, value: c_int) -> c_int;
    }

    pub(crate) fn has_i8mm() -> bool {
        static STATE: AtomicU8 = AtomicU8::new(0);
        match STATE.load(Ordering::Relaxed) {
            0 => {
                const HWCAP2_I8MM: libc::c_ulong = 1 << 13;
                let yes = unsafe { libc::getauxval(libc::AT_HWCAP2) } & HWCAP2_I8MM != 0;
                STATE.store(1 + yes as u8, Ordering::Relaxed);
                yes
            }
            state => state == 2,
        }
    }

    thread_local! {
        static PACKED: RefCell<(Vec<Pair>, Vec<Pair>)> = const { RefCell::new((Vec::new(), Vec::new())) };
    }

    #[no_mangle]
    unsafe extern "C" fn __wrap_llamafile_sgemm(
        params: *const ComputeParams,
        m: i64,
        n: i64,
        k: i64,
        a: *const c_void,
        lda: i64,
        b: *const c_void,
        ldb: i64,
        c: *mut c_void,
        ldc: i64,
        a_type: c_int,
        b_type: c_int,
        c_type: c_int,
    ) -> bool {
        // Interleaving only pays off when it is reused over several columns
        // (the encoder); single-token decoder steps keep ggml's kernel.
        let ours = a_type == Q8_0
            && b_type == Q8_0
            && c_type == F32
            && n >= TILE as i64
            && m >= TILE as i64
            && k > 0
            && has_i8mm();
        if !ours {
            return real_sgemm(
                params, m, n, k, a, lda, b, ldb, c, ldc, a_type, b_type, c_type,
            );
        }
        let p = &*params;
        let (m, n, k) = (m as usize, n as usize, k as usize);
        let jobs = m.div_ceil(TILE * TILES_PER_JOB);
        if p.ith == 0 {
            ggml_threadpool_chunk_set(p.threadpool, p.nth);
        }
        ggml_barrier(p.threadpool);
        PACKED.with(|packed| {
            let (pa, pb) = &mut *packed.borrow_mut();
            let mut job = p.ith as usize;
            if job < jobs {
                pack(b.cast(), ldb as usize, n, k, false, pb);
            }
            while job < jobs {
                let from = job * TILE * TILES_PER_JOB;
                let to = (from + TILE * TILES_PER_JOB).min(m);
                rows(
                    a.cast::<Block>().add(from * lda as usize),
                    lda as usize,
                    to - from,
                    pb,
                    n,
                    k,
                    c.cast::<f32>().add(from),
                    ldc as usize,
                    pa,
                );
                job = ggml_threadpool_chunk_add(p.threadpool, 1) as usize;
            }
        });
        // The caller may start the next matrix of a batch right away, which
        // resets the shared job counter.
        ggml_barrier(p.threadpool);
        true
    }

    /// `m` output rows, for all `n` columns packed in `pb`.
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn rows(
        a: *const Block,
        lda: usize,
        m: usize,
        pb: &[Pair],
        n: usize,
        k: usize,
        c: *mut f32,
        ldc: usize,
        pa: &mut Vec<Pair>,
    ) {
        for i in (0..m).step_by(TILE) {
            let height = (m - i).min(TILE);
            pack(a.add(i * lda), lda, height, k, true, pa);
            pa.resize(2 * k, ZERO_PAIR);
            for j in (0..n).step_by(TILE) {
                let width = (n - j).min(TILE);
                let mut out = [0f32; TILE * TILE];
                let b = &pb[j / 2 * k..(j / 2 + 2) * k];
                tile(pa.as_ptr(), b.as_ptr(), k, &mut out);
                for y in 0..width {
                    for x in 0..height {
                        *c.add((j + y) * ldc + i + x) = out[y * TILE + x];
                    }
                }
            }
        }
    }

    /// Interleaves `rows` rows of `k` blocks in pairs, padded with zeros to a
    /// multiple of [`TILE`] rows. `left` selects the scale layout.
    pub(super) unsafe fn pack(
        src: *const Block,
        stride: usize,
        rows: usize,
        k: usize,
        left: bool,
        out: &mut Vec<Pair>,
    ) {
        out.clear();
        out.resize(rows.next_multiple_of(TILE) / 2 * k, ZERO_PAIR);
        for r in (0..rows).step_by(2) {
            let first = src.add(r * stride);
            let second = (r + 1 < rows).then(|| src.add((r + 1) * stride));
            let out = &mut out[r / 2 * k..(r / 2 + 1) * k];
            for (l, pair) in out.iter_mut().enumerate() {
                let x = &*first.add(l);
                let (y_q, y_scale) = match second {
                    Some(y) => {
                        let y = &*y.add(l);
                        (y.q.as_ptr(), half_to_f32(y.scale))
                    }
                    None => ([0i8; QK].as_ptr(), 0.0),
                };
                for half in 0..2 {
                    let xq = vreinterpretq_s64_s8(vld1q_s8(x.q.as_ptr().add(half * 16)));
                    let yq = vreinterpretq_s64_s8(vld1q_s8(y_q.add(half * 16)));
                    let lo = vreinterpretq_s8_s64(vzip1q_s64(xq, yq));
                    let hi = vreinterpretq_s8_s64(vzip2q_s64(xq, yq));
                    vst1q_s8(pair.q[half * 2].as_mut_ptr(), lo);
                    vst1q_s8(pair.q[half * 2 + 1].as_mut_ptr(), hi);
                }
                let x_scale = half_to_f32(x.scale);
                // smmla(b, a) returns [b0a0, b0a1, b1a0, b1a1].
                pair.scale = if left {
                    [x_scale, y_scale, x_scale, y_scale]
                } else {
                    [x_scale, x_scale, y_scale, y_scale]
                };
            }
        }
    }

    #[inline(always)]
    unsafe fn half_to_f32(half: u16) -> f32 {
        let out: f32;
        std::arch::asm!("fmov {t:s}, {h:w}", "fcvt {o:s}, {t:h}",
            h = in(reg) half as u32, t = out(vreg) _, o = lateout(vreg) out,
            options(pure, nomem, nostack));
        out
    }

    #[inline(always)]
    unsafe fn smmla(acc: int32x4_t, x: int8x16_t, y: int8x16_t) -> int32x4_t {
        let out: int32x4_t;
        std::arch::asm!(".arch_extension i8mm", "smmla {a:v}.4s, {x:v}.16b, {y:v}.16b",
            a = inlateout(vreg) acc => out, x = in(vreg) x, y = in(vreg) y,
            options(pure, nomem, nostack, preserves_flags));
        out
    }

    /// 4 rows of A times 4 columns of B; `out[column * 4 + row]`.
    unsafe fn tile(a: *const Pair, b: *const Pair, k: usize, out: &mut [f32; TILE * TILE]) {
        let mut sum = [[vdupq_n_f32(0.0); 2]; 2]; // [B pair][A pair]
        for l in 0..k {
            for (y, sums) in sum.iter_mut().enumerate() {
                let bp = &*b.add(y * k + l);
                let b_scale = vld1q_f32(bp.scale.as_ptr());
                for (x, sum) in sums.iter_mut().enumerate() {
                    let ap = &*a.add(x * k + l);
                    let mut acc = vdupq_n_s32(0);
                    for g in 0..4 {
                        acc = smmla(
                            acc,
                            vld1q_s8(bp.q[g].as_ptr()),
                            vld1q_s8(ap.q[g].as_ptr()),
                        );
                    }
                    let scale = vmulq_f32(b_scale, vld1q_f32(ap.scale.as_ptr()));
                    *sum = vfmaq_f32(*sum, vcvtq_f32_s32(acc), scale);
                }
            }
        }
        for (y, sums) in sum.iter().enumerate() {
            let (lo, hi) = (
                vreinterpretq_f64_f32(sums[0]),
                vreinterpretq_f64_f32(sums[1]),
            );
            let o = out.as_mut_ptr().add(y * 2 * TILE);
            vst1q_f32(o, vreinterpretq_f32_f64(vzip1q_f64(lo, hi)));
            vst1q_f32(o.add(TILE), vreinterpretq_f32_f64(vzip2q_f64(lo, hi)));
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub(crate) use arm::has_i8mm;

/// Compares the kernel with a plain scalar product on random matrices of odd
/// and even sizes. Runs on ARM only: `cargo test` on a PC skips it.
#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;

    #[test]
    fn matches_scalar_product() {
        assert!(has_i8mm(), "needs a CPU with i8mm");
        let mut seed = 1u32;
        let mut random = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 16
        };
        // Normal halves between 2^-6 and 2^-4, like real scales.
        let halves = |x: u32| (((9 + x % 2) << 10) | (x >> 4 & 0x3ff)) as u16;
        let to_f32 = |h: u16| {
            f32::from_bits(((h as u32 & 0x7c00) + (112 << 10)) << 13 | (h as u32 & 0x3ff) << 13)
        };
        for (m, n, k) in [(4, 4, 1), (8, 5, 3), (33, 7, 32), (6, 13, 5), (37, 126, 8)] {
            let mut make = |rows: usize, pad: usize| -> Vec<Block> {
                (0..rows * (k + pad))
                    .map(|_| Block {
                        scale: halves(random()),
                        q: std::array::from_fn(|_| (random() % 255) as i8),
                    })
                    .collect()
            };
            let (a, b) = (make(m, 2), make(n, 0));
            let ldc = m + 3;
            let mut c = vec![f32::NAN; ldc * n];
            let (mut pa, mut pb) = (Vec::new(), Vec::new());
            unsafe {
                arm::pack(b.as_ptr(), k, n, k, false, &mut pb);
                arm::rows(a.as_ptr(), k + 2, m, &pb, n, k, c.as_mut_ptr(), ldc, &mut pa);
            }
            for j in 0..n {
                for i in 0..m {
                    let expected: f64 = (0..k)
                        .map(|l| {
                            let (x, y) = (&a[i * (k + 2) + l], &b[j * k + l]);
                            let dot: i32 =
                                x.q.iter().zip(&y.q).map(|(&x, &y)| x as i32 * y as i32).sum();
                            dot as f64 * to_f32(x.scale) as f64 * to_f32(y.scale) as f64
                        })
                        .sum();
                    let got = c[j * ldc + i] as f64;
                    assert!(
                        (got - expected).abs() <= 1e-4 * expected.abs().max(1.0),
                        "{m}x{n}x{k} at {i},{j}: {got} instead of {expected}"
                    );
                }
                assert!(c[j * ldc + m..(j + 1) * ldc].iter().all(|x| x.is_nan()));
            }
        }
    }
}
