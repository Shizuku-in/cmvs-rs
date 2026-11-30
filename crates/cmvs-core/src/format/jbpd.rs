//! JBPD/JBPE movie-frame decoding for CMV6 and CMV8.
//!
//! All blocks are decoded independently of the previous frame. Container indexing
//! and frame selection are provided by [`crate::format::cmv`].

// Hash-bound decoder: 0x1400ab650 / 0x1400af100 (tiles and entropy),
// 0x1400b51c0 (integer IDCT), 0x1400a2300 (color), 0x1400a3850 (alpha).
// Uses the original non-consecutive-frame path, which decodes every block.
use crate::{FormatError, MAX_PAYLOAD, host::image::DecodeThreads, render::raster::RgbaImage};

/// Zigzag scan; JBP1's 0x1400e4730 holds entries 1..64 of the same order.
pub(crate) const ORDER: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];
const ROW: [[i32; 32]; 4] = [
    [
        16384, 21407, 16384, 8867, 16384, -8867, 16384, -21407, 16384, 8867, -16384, -21407,
        -16384, 21407, 16384, -8867, 22725, 19266, 19266, -4520, 12873, -22725, 4520, -12873,
        12873, 4520, -22725, -12873, 4520, 19266, 19266, -22725,
    ],
    [
        22725, 29692, 22725, 12288, 22725, -12299, 22725, -29692, 22725, 12299, -22725, -29692,
        -22725, 29692, 22725, -12299, 31521, 26722, 26722, -6270, 17855, -31521, 6270, -17855,
        17855, 6270, -31521, -17855, 6270, 26722, 26722, -31521,
    ],
    [
        21407, 27969, 21407, 11585, 21407, -11585, 21407, -27969, 21407, 11585, -21407, -27969,
        -21407, 27969, 21407, -11585, 29692, 25172, 25172, -5906, 16819, -29692, 5906, -16819,
        16819, 5906, -29692, -16819, 5906, 25172, 25172, -29692,
    ],
    [
        19266, 25172, 19266, 10426, 19266, -10426, 19266, -25172, 19266, 10426, -19266, -25172,
        -19266, 25172, 19266, -10426, 26722, 22654, 22654, -5315, 15137, -26722, 5315, -15137,
        15137, 5315, -26722, -15137, 5315, 22654, 22654, -26722,
    ],
];
fn sat(x: i32) -> i16 {
    x.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}
fn add(a: i16, b: i16) -> i16 {
    a.saturating_add(b)
}
fn sub(a: i16, b: i16) -> i16 {
    a.saturating_sub(b)
}
fn mul(a: i16, b: i16) -> i16 {
    ((i32::from(a) * i32::from(b)) >> 16) as i16
}
/// Row tables of 0x1400b51c0, by row.
const ROW_TABLE: [usize; 8] = [0, 1, 2, 3, 0, 3, 2, 1];

#[cfg(target_arch = "x86_64")]
const ROW_I16: [[i16; 32]; 4] = {
    let mut out = [[0i16; 32]; 4];
    let mut t = 0;
    while t < 4 {
        let mut i = 0;
        while i < 32 {
            out[t][i] = ROW[t][i] as i16;
            i += 1;
        }
        t += 1;
    }
    out
};

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
static ROW_NEON_BY_ROW: [[[i16; 4]; 8]; 8] = {
    let mut out = [[[0i16; 4]; 8]; 8];
    let mut r = 0;
    while r < 8 {
        let t = ROW_TABLE[r];
        let mut j = 0;
        while j < 4 {
            out[r][0][j] = ROW[t][2 * j] as i16;
            out[r][1][j] = ROW[t][2 * j + 1] as i16;
            out[r][2][j] = ROW[t][8 + 2 * j] as i16;
            out[r][3][j] = ROW[t][9 + 2 * j] as i16;
            out[r][4][j] = ROW[t][16 + 2 * j] as i16;
            out[r][5][j] = ROW[t][17 + 2 * j] as i16;
            out[r][6][j] = ROW[t][24 + 2 * j] as i16;
            out[r][7][j] = ROW[t][25 + 2 * j] as i16;
            j += 1;
        }
        r += 1;
    }
    out
};

#[cfg(any(
    test,
    not(any(
        target_arch = "x86_64",
        all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )
    ))
))]
#[inline(always)]
fn idct_row(x: &[i16], c: &[i32; 32]) -> [i16; 8] {
    let mut row = [0i16; 8];
    for j in 0..4 {
        let e = 1024i32
            .wrapping_add(i32::from(x[0]) * c[2 * j])
            .wrapping_add(i32::from(x[2]) * c[2 * j + 1])
            .wrapping_add(i32::from(x[4]) * c[8 + 2 * j])
            .wrapping_add(i32::from(x[6]) * c[9 + 2 * j]);
        let o = (i32::from(x[1]) * c[16 + 2 * j])
            .wrapping_add(i32::from(x[3]) * c[17 + 2 * j])
            .wrapping_add(i32::from(x[5]) * c[24 + 2 * j])
            .wrapping_add(i32::from(x[7]) * c[25 + 2 * j]);
        row[j] = sat(e.wrapping_add(o) >> 11);
        row[7 - j] = sat(e.wrapping_sub(o) >> 11);
    }
    row
}

#[inline(always)]
fn idct_column(x: [i16; 8]) -> [i16; 8] {
    let a = sub(mul(13036, x[1]), x[7]);
    let b = add(mul(x[7], 13036), x[1]);
    let d = add(add(mul(x[5], -21746), x[5]), x[3]);
    let e = sub(x[5], add(mul(-21746, x[3]), x[3]));
    let f = add(add(d, b), 1);
    let g = add(sub(a, e), 1);
    let h = add(a, e);
    let i = sub(b, d);
    let j = add(mul(x[6], 27146), x[2]);
    let k = sub(mul(27146, x[2]), x[6]);
    let l = add(x[4], x[0]);
    let m = sub(l, j);
    let n = add(add(i, g), mul(-19195, add(i, g))) | 1;
    let p = add(mul(-19195, sub(i, g)), sub(i, g)) | 1;
    let q = add(add(l, j), 32);
    let s = sub(x[0], x[4]);
    let t = add(sub(s, k), 31);
    let u = add(add(s, k), 32);
    let v = add(m, 31);
    [
        add(f, q) >> 6,
        add(u, n) >> 6,
        add(t, p) >> 6,
        add(h, v) >> 6,
        sub(v, h) >> 6,
        sub(t, p) >> 6,
        sub(u, n) >> 6,
        sub(q, f) >> 6,
    ]
}

/// 0x1400b51c0. `rows` has bit r set for every row that may hold a nonzero coefficient
/// (a superset is fine); a zero row's pass yields zeros, so it is skipped. `dc_only`
/// means only `block[0]` may be nonzero, which makes every column equal.
fn idct(block: &mut [i16; 64], rows: u8, dc_only: bool) {
    if dc_only {
        // Row 0 with only x[0]: every output is (1024 + x0 * 16384) >> 11 (table 0).
        let r0 = sat(1024i32.wrapping_add(i32::from(block[0]) * ROW[0][0]) >> 11);
        let column = idct_column([r0, 0, 0, 0, 0, 0, 0, 0]);
        for (r, &value) in column.iter().enumerate() {
            block[r * 8..r * 8 + 8].fill(value);
        }
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is baseline on x86-64; `block` is a fixed 64-element array.
        #[allow(unsafe_code)]
        unsafe {
            idct_sse2(block, rows);
        }
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    {
        // SAFETY: NEON is baseline on AArch64; `block` is a fixed 64-element array.
        #[allow(unsafe_code)]
        unsafe {
            idct_neon(block, rows);
        }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )
    )))]
    idct_scalar(block, rows);
}

#[cfg(any(
    test,
    not(any(
        target_arch = "x86_64",
        all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )
    ))
))]
fn idct_scalar(block: &mut [i16; 64], rows: u8) {
    for r in 0..8 {
        if rows & (1 << r) != 0 {
            let row = idct_row(&block[r * 8..r * 8 + 8], &ROW[ROW_TABLE[r]]);
            block[r * 8..r * 8 + 8].copy_from_slice(&row);
        }
    }
    if rows == 1 {
        for c in 0..8 {
            let out = idct_column([block[c], 0, 0, 0, 0, 0, 0, 0]);
            for r in 0..8 {
                block[r * 8 + c] = out[r];
            }
        }
        return;
    }
    for c in 0..8 {
        let out = idct_column(std::array::from_fn(|r| block[r * 8 + c]));
        for r in 0..8 {
            block[r * 8 + c] = out[r];
        }
    }
}

/// 0x1400b51c0 in native SSE2: `pmaddwd` row pass + 8-column-wide `pmulhw`/`paddsw`/`psubsw`
/// column pass matching the original MMX/SSE2 integer IDCT bit-for-bit.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn idct_sse2(block: &mut [i16; 64], rows: u8) {
    use std::arch::x86_64::*;

    #[inline(always)]
    unsafe fn row_sse2(x: __m128i, c: &[i16; 32]) -> __m128i {
        // SAFETY: SSE2 baseline; `c` has 32 `i16`s.
        unsafe {
            // Reorder [x0,x1,x2,x3, x4,x5,x6,x7] -> [(x0,x2),(x1,x3),(x4,x6),(x5,x7)].
            let s = _mm_shufflehi_epi16::<0xd8>(_mm_shufflelo_epi16::<0xd8>(x));
            let x02 = _mm_shuffle_epi32::<0x00>(s);
            let x13 = _mm_shuffle_epi32::<0x55>(s);
            let x46 = _mm_shuffle_epi32::<0xaa>(s);
            let x57 = _mm_shuffle_epi32::<0xff>(s);
            let cp = c.as_ptr().cast::<__m128i>();
            let e = _mm_add_epi32(
                _mm_set1_epi32(1024),
                _mm_add_epi32(
                    _mm_madd_epi16(x02, _mm_loadu_si128(cp)),
                    _mm_madd_epi16(x46, _mm_loadu_si128(cp.add(1))),
                ),
            );
            let o = _mm_add_epi32(
                _mm_madd_epi16(x13, _mm_loadu_si128(cp.add(2))),
                _mm_madd_epi16(x57, _mm_loadu_si128(cp.add(3))),
            );
            let lo = _mm_srai_epi32::<11>(_mm_add_epi32(e, o));
            let hi = _mm_shuffle_epi32::<0x1b>(_mm_srai_epi32::<11>(_mm_sub_epi32(e, o)));
            _mm_packs_epi32(lo, hi)
        }
    }

    // SAFETY: SSE2 baseline; `block` has 64 `i16`s.
    unsafe {
        let bp = block.as_ptr().cast::<__m128i>();
        let zero = _mm_setzero_si128();
        let mut x = [zero; 8];
        for r in 0..8 {
            if rows & (1 << r) != 0 {
                x[r] = row_sse2(_mm_loadu_si128(bp.add(r)), &ROW_I16[ROW_TABLE[r]]);
            }
        }
        // All 8 columns in parallel using exact saturating 16-bit arithmetic.
        let c13036 = _mm_set1_epi16(13036);
        let cm21746 = _mm_set1_epi16(-21746);
        let c27146 = _mm_set1_epi16(27146);
        let cm19195 = _mm_set1_epi16(-19195);
        let c1 = _mm_set1_epi16(1);
        let c31 = _mm_set1_epi16(31);
        let c32 = _mm_set1_epi16(32);

        let a = _mm_subs_epi16(_mm_mulhi_epi16(c13036, x[1]), x[7]);
        let b = _mm_adds_epi16(_mm_mulhi_epi16(x[7], c13036), x[1]);
        let d = _mm_adds_epi16(_mm_adds_epi16(_mm_mulhi_epi16(x[5], cm21746), x[5]), x[3]);
        let e = _mm_subs_epi16(x[5], _mm_adds_epi16(_mm_mulhi_epi16(cm21746, x[3]), x[3]));
        let f = _mm_adds_epi16(_mm_adds_epi16(d, b), c1);
        let g = _mm_adds_epi16(_mm_subs_epi16(a, e), c1);
        let h = _mm_adds_epi16(a, e);
        let i = _mm_subs_epi16(b, d);
        let j = _mm_adds_epi16(_mm_mulhi_epi16(x[6], c27146), x[2]);
        let k = _mm_subs_epi16(_mm_mulhi_epi16(c27146, x[2]), x[6]);
        let l = _mm_adds_epi16(x[4], x[0]);
        let m = _mm_subs_epi16(l, j);
        let ig_add = _mm_adds_epi16(i, g);
        let ig_sub = _mm_subs_epi16(i, g);
        let n = _mm_or_si128(_mm_adds_epi16(ig_add, _mm_mulhi_epi16(cm19195, ig_add)), c1);
        let p = _mm_or_si128(_mm_adds_epi16(_mm_mulhi_epi16(cm19195, ig_sub), ig_sub), c1);
        let q = _mm_adds_epi16(_mm_adds_epi16(l, j), c32);
        let s = _mm_subs_epi16(x[0], x[4]);
        let t = _mm_adds_epi16(_mm_subs_epi16(s, k), c31);
        let u = _mm_adds_epi16(_mm_adds_epi16(s, k), c32);
        let v = _mm_adds_epi16(m, c31);

        let dst = block.as_mut_ptr().cast::<__m128i>();
        _mm_storeu_si128(dst, _mm_srai_epi16::<6>(_mm_adds_epi16(f, q)));
        _mm_storeu_si128(dst.add(1), _mm_srai_epi16::<6>(_mm_adds_epi16(u, n)));
        _mm_storeu_si128(dst.add(2), _mm_srai_epi16::<6>(_mm_adds_epi16(t, p)));
        _mm_storeu_si128(dst.add(3), _mm_srai_epi16::<6>(_mm_adds_epi16(h, v)));
        _mm_storeu_si128(dst.add(4), _mm_srai_epi16::<6>(_mm_subs_epi16(v, h)));
        _mm_storeu_si128(dst.add(5), _mm_srai_epi16::<6>(_mm_subs_epi16(t, p)));
        _mm_storeu_si128(dst.add(6), _mm_srai_epi16::<6>(_mm_subs_epi16(u, n)));
        _mm_storeu_si128(dst.add(7), _mm_srai_epi16::<6>(_mm_subs_epi16(q, f)));
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn idct_neon(block: &mut [i16; 64], rows: u8) {
    use std::arch::aarch64::*;

    #[inline(always)]
    unsafe fn mulhi_s16(a: int16x8_t, b: int16x8_t) -> int16x8_t {
        // SAFETY: NEON baseline on AArch64.
        unsafe {
            let lo = vshrn_n_s32::<16>(vmull_s16(vget_low_s16(a), vget_low_s16(b)));
            vshrn_high_n_s32::<16>(lo, vmull_high_s16(a, b))
        }
    }

    #[inline(always)]
    unsafe fn row_neon(x: int16x8_t, c: &[[i16; 4]; 8]) -> int16x8_t {
        // SAFETY: NEON baseline on AArch64; `c` has 8 contiguous `[i16; 4]` rows (32 `i16`s).
        unsafe {
            let cp = c.as_ptr().cast::<i16>();
            let c01 = vld1q_s16(cp);
            let c23 = vld1q_s16(cp.add(8));
            let c45 = vld1q_s16(cp.add(16));
            let c67 = vld1q_s16(cp.add(24));

            let mut e = vdupq_n_s32(1024);
            e = vmlal_laneq_s16::<0>(e, vget_low_s16(c01), x);
            e = vmlal_high_laneq_s16::<2>(e, c01, x);
            e = vmlal_laneq_s16::<4>(e, vget_low_s16(c23), x);
            e = vmlal_high_laneq_s16::<6>(e, c23, x);

            let mut o = vmull_laneq_s16::<1>(vget_low_s16(c45), x);
            o = vmlal_high_laneq_s16::<3>(o, c45, x);
            o = vmlal_laneq_s16::<5>(o, vget_low_s16(c67), x);
            o = vmlal_high_laneq_s16::<7>(o, c67, x);

            let lo = vqshrn_n_s32::<11>(vaddq_s32(e, o));
            let hi = vrev64_s16(vqshrn_n_s32::<11>(vsubq_s32(e, o)));
            vcombine_s16(lo, hi)
        }
    }

    // SAFETY: NEON baseline on AArch64; `block` has 64 `i16`s.
    unsafe {
        let dst = block.as_mut_ptr();
        let bp = dst.cast_const();
        if rows == 1 {
            let x0 = row_neon(vld1q_s16(bp), &ROW_NEON_BY_ROW[0]);
            let c1 = vdupq_n_s16(1);
            let c31 = vdupq_n_s16(31);
            let c32 = vdupq_n_s16(32);
            let q = vqaddq_s16(x0, c32);
            let t = vqaddq_s16(x0, c31);
            let r01 = vshrq_n_s16::<6>(vqaddq_s16(q, c1));
            let r2 = vshrq_n_s16::<6>(vqsubq_s16(t, c1));
            let r34 = vshrq_n_s16::<6>(t);
            let r5 = vshrq_n_s16::<6>(vqaddq_s16(t, c1));
            let r67 = vshrq_n_s16::<6>(vqsubq_s16(q, c1));
            vst1q_s16(dst, r01);
            vst1q_s16(dst.add(8), r01);
            vst1q_s16(dst.add(16), r2);
            vst1q_s16(dst.add(24), r34);
            vst1q_s16(dst.add(32), r34);
            vst1q_s16(dst.add(40), r5);
            vst1q_s16(dst.add(48), r67);
            vst1q_s16(dst.add(56), r67);
            return;
        }
        let zero = vdupq_n_s16(0);
        let mut x = [zero; 8];
        // Iterate only over set row bits (`r < 8` because `rem: u8 != 0`), keeping one compact
        // `row_neon` body in I-cache with zero bounds checks.
        let mut rem = rows;
        let tbl = ROW_NEON_BY_ROW.as_ptr();
        while rem != 0 {
            let r = rem.trailing_zeros() as usize;
            rem &= rem - 1;
            *x.as_mut_ptr().add(r) = row_neon(vld1q_s16(bp.add(r * 8)), &*tbl.add(r));
        }
        // Even constants (13036, -21746, 27146) use half-value SQDMULH (`vqdmulhq_s16`),
        // which computes `(2 * v * (c/2)) >> 16` without saturation since `c/2 != -32768`.
        let c6518 = vdupq_n_s16(6518);
        let cm10873 = vdupq_n_s16(-10873);
        let c13573 = vdupq_n_s16(13573);
        let cm19195 = vdupq_n_s16(-19195);
        let c1 = vdupq_n_s16(1);
        let c31 = vdupq_n_s16(31);
        let c32 = vdupq_n_s16(32);

        let a = vqsubq_s16(vqdmulhq_s16(x[1], c6518), x[7]);
        let b = vqaddq_s16(vqdmulhq_s16(x[7], c6518), x[1]);
        let d = vqaddq_s16(vqaddq_s16(vqdmulhq_s16(x[5], cm10873), x[5]), x[3]);
        let e = vqsubq_s16(x[5], vqaddq_s16(vqdmulhq_s16(x[3], cm10873), x[3]));
        let f = vqaddq_s16(vqaddq_s16(d, b), c1);
        let g = vqaddq_s16(vqsubq_s16(a, e), c1);
        let h = vqaddq_s16(a, e);
        let i = vqsubq_s16(b, d);
        let j = vqaddq_s16(vqdmulhq_s16(x[6], c13573), x[2]);
        let k = vqsubq_s16(vqdmulhq_s16(x[2], c13573), x[6]);
        let l = vqaddq_s16(x[4], x[0]);
        let m = vqsubq_s16(l, j);
        let ig_add = vqaddq_s16(i, g);
        let ig_sub = vqsubq_s16(i, g);
        let n = vorrq_s16(vqaddq_s16(ig_add, mulhi_s16(cm19195, ig_add)), c1);
        let p = vorrq_s16(vqaddq_s16(mulhi_s16(cm19195, ig_sub), ig_sub), c1);
        let q = vqaddq_s16(vqaddq_s16(l, j), c32);
        let s = vqsubq_s16(x[0], x[4]);
        let t = vqaddq_s16(vqsubq_s16(s, k), c31);
        let u = vqaddq_s16(vqaddq_s16(s, k), c32);
        let v = vqaddq_s16(m, c31);

        vst1q_s16(dst, vshrq_n_s16::<6>(vqaddq_s16(f, q)));
        vst1q_s16(dst.add(8), vshrq_n_s16::<6>(vqaddq_s16(u, n)));
        vst1q_s16(dst.add(16), vshrq_n_s16::<6>(vqaddq_s16(t, p)));
        vst1q_s16(dst.add(24), vshrq_n_s16::<6>(vqaddq_s16(h, v)));
        vst1q_s16(dst.add(32), vshrq_n_s16::<6>(vqsubq_s16(v, h)));
        vst1q_s16(dst.add(40), vshrq_n_s16::<6>(vqsubq_s16(t, p)));
        vst1q_s16(dst.add(48), vshrq_n_s16::<6>(vqsubq_s16(u, n)));
        vst1q_s16(dst.add(56), vshrq_n_s16::<6>(vqsubq_s16(q, f)));
    }
}

/// Bits taken low bit first from each byte (the originals load 32-bit words), refilled
/// 64 at a time.
/// Reads past the end see zero bits and are reported by [`Bits::check`], which every
/// caller runs before using what it read, so truncation fails where reading bit by bit would.
///
/// Buffered bits stay in native LSB-first order (next bit at bit 0), so [`Self::ensure`]
/// needs no bit-reversal on refill. Fused [`DcTable`] and [`AcTable`] lookups pre-decode
/// coefficients and zero runs directly from LSB-first prefixes, confining MSB-first sign
/// reversal to the rare slow path.
pub(crate) struct Bits<'a> {
    data: &'a [u8],
    /// Next byte to load.
    next: usize,
    /// Valid bits live in the low `count` bits (bit 0 is next); bits above `count` are 0
    /// or pre-loaded duplicates of `data[next]`.
    buffer: u64,
    /// Valid bits in `buffer`.
    count: u32,
}
impl<'a> Bits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next: 0,
            buffer: 0,
            count: 0,
        }
    }
    /// Ensure at least `min` valid bits are buffered (up to 57).
    /// Fast path stays inline so `buffer`/`count`/`next` remain in registers; only
    /// the rare EOF tail calls out to `refill_tail`.
    #[inline(always)]
    pub(crate) fn ensure(&mut self, min: u32) {
        if self.count < min {
            if self.data.len().saturating_sub(self.next) >= 8 {
                let bytes = &self.data[self.next..self.next + 8];
                let word = u64::from_le_bytes(bytes.try_into().unwrap());
                self.buffer |= word << self.count;
                // Bits of a partly counted byte are loaded again at the same position later.
                let taken = (64 - self.count) >> 3;
                self.next += taken as usize;
                self.count += taken << 3;
            } else {
                self.refill_tail();
            }
        }
    }
    /// Cold EOF fallback; at least 57 bits are valid afterwards.
    #[cold]
    #[inline(never)]
    fn refill_tail(&mut self) {
        while self.count <= 56 {
            let byte = self.data.get(self.next).copied().unwrap_or(0);
            self.buffer |= u64::from(byte) << self.count;
            self.next += 1;
            self.count += 8;
        }
    }
    #[inline(always)]
    pub(crate) fn peek(&self) -> u64 {
        self.buffer
    }
    #[inline(always)]
    pub(crate) fn consume(&mut self, n: u32) {
        self.buffer >>= n;
        self.count -= n;
    }
    #[inline(always)]
    pub(crate) fn check(&self) -> Result<(), FormatError> {
        let consumed = self
            .next
            .saturating_mul(8)
            .saturating_sub(self.count as usize);
        if consumed > self.data.len() * 8 {
            Err(FormatError("JBP bitstream truncated"))
        } else {
            Ok(())
        }
    }
    /// Zero-run selector assuming at least 17 bits are already buffered.
    #[inline(always)]
    pub(crate) fn run_selector_ready(&mut self) -> Option<usize> {
        let ones = self.buffer.trailing_ones().min(16);
        self.consume(if ones == 16 { 16 } else { ones + 1 });
        (ones < 16).then_some(ones as usize)
    }
    /// Branchless `n`-bit signed JBP value (`1..=16`, or `0`) assuming at least `n` bits
    /// are already buffered.
    #[inline(always)]
    pub(crate) fn signed_ready(&mut self, n: usize) -> i16 {
        if n == 0 {
            return 0;
        }
        let rev = (self.buffer as u16).reverse_bits();
        self.consume(n as u32);
        let v = i32::from(rev >> (16 - n));
        let neg_mask = !(i32::from(rev as i16) >> 15);
        (v - (((1 << n) - 1) & neg_mask)) as i16
    }
    #[cfg(test)]
    pub(crate) fn signed_unchecked(&mut self, n: usize) -> i16 {
        self.ensure(16);
        self.signed_ready(n)
    }
}

#[inline(always)]
fn jbp_signed_from_lsb(raw_lsb: usize, width: u32) -> i16 {
    let raw_msb = (raw_lsb as u32).reverse_bits() >> (32 - width);
    let half = 1u32 << (width - 1);
    if raw_msb < half {
        (raw_msb as i32 - (1i32 << width) + 1) as i16
    } else {
        raw_msb as i16
    }
}

const DC_BITS: u32 = 10;
const DC_MASK: u64 = (1u64 << DC_BITS) - 1;

/// Fused DC Huffman + signed-value lookup table indexed by the next [`DC_BITS`] LSB-first bits.
///
/// Entry encoding (`i32`):
/// - `entry & 0x40 == 0`: fused — consume `entry & 0x3f` bits; diff is `(entry >> 16) as i16`.
/// - `entry & 0x40 != 0`: slow — consume `entry & 0x3f` bits; `(entry >> 8) & 0xff` is either
///   a leaf symbol `1..=15` needing [`Bits::signed_ready`] or an internal node `16..=30`.
pub(crate) struct DcTable {
    children: [[u8; 2]; 31],
    table: Box<[i32; 1 << DC_BITS]>,
}
impl DcTable {
    pub(crate) fn new(tree: Tree) -> Self {
        fn fill(
            tree: &Tree,
            node: usize,
            depth: u32,
            lsb_code: usize,
            table: &mut [i32; 1 << DC_BITS],
        ) {
            if node < 16 {
                let rem = DC_BITS - depth;
                let symbol = node as u32;
                if symbol == 0 {
                    let entry = depth as i32;
                    for suffix in 0..(1usize << rem) {
                        table[lsb_code | (suffix << depth)] = entry;
                    }
                } else if depth + symbol <= DC_BITS {
                    let mask = (1usize << symbol) - 1;
                    let total_bits = (depth + symbol) as i32;
                    for suffix in 0..(1usize << rem) {
                        let diff = jbp_signed_from_lsb(suffix & mask, symbol);
                        table[lsb_code | (suffix << depth)] = (i32::from(diff) << 16) | total_bits;
                    }
                } else {
                    let entry = 0x40 | (depth as i32) | ((node as i32) << 8);
                    for suffix in 0..(1usize << rem) {
                        table[lsb_code | (suffix << depth)] = entry;
                    }
                }
            } else if depth == DC_BITS {
                table[lsb_code] = 0x40 | (DC_BITS as i32) | ((node as i32) << 8);
            } else {
                let [left, right] = tree.children[node];
                fill(tree, usize::from(left), depth + 1, lsb_code, table);
                fill(
                    tree,
                    usize::from(right),
                    depth + 1,
                    lsb_code | (1usize << depth),
                    table,
                );
            }
        }
        let mut table: Box<[i32; 1 << DC_BITS]> = vec![0i32; 1 << DC_BITS]
            .into_boxed_slice()
            .try_into()
            .expect("DC table length");
        fill(&tree, 30, 0, 0, &mut table);
        Self {
            children: tree.children,
            table,
        }
    }

    #[inline(always)]
    pub(crate) fn decode(&self, bits: &mut Bits<'_>) -> i16 {
        bits.ensure(32);
        let entry = self.table[(bits.peek() & DC_MASK) as usize];
        if entry & 0x40 == 0 {
            bits.consume((entry & 0x3f) as u32);
            (entry >> 16) as i16
        } else {
            self.decode_slow(bits, entry)
        }
    }

    #[cold]
    #[inline(never)]
    fn decode_slow(&self, bits: &mut Bits<'_>, entry: i32) -> i16 {
        bits.consume((entry & 0x3f) as u32);
        let mut node = ((entry >> 8) & 0xff) as usize;
        while node >= 16 {
            node = usize::from(self.children[node][(bits.peek() & 1) as usize]);
            bits.consume(1);
        }
        bits.signed_ready(node)
    }
}

const AC_BITS: u32 = 11;
pub(crate) const AC_MASK: u64 = (1u64 << AC_BITS) - 1;
pub(crate) const AC_TAG_MASK: i32 = 0xc0;
pub(crate) const AC_TAG_COEFF: i32 = 0x00;
pub(crate) const AC_TAG_RUN: i32 = 0x40;
pub(crate) const AC_TAG_EOB: i32 = 0x80;
const AC_TAG_SLOW: i32 = 0xc0;

pub(crate) enum AcSlow {
    Eob,
    Run(usize),
    Coeff(i16),
    RunOutOfRange,
}

/// Fused AC Huffman + signed-coefficient / zero-run lookup table indexed by the next
/// [`AC_BITS`] LSB-first bits.
///
/// Entry encoding (`i32`):
/// - `tag == 0x00`: fused nonzero coefficient — consume `entry & 0x3f` bits; coeff is `(entry >> 16) as i16`.
/// - `tag == 0x40`: fused zero run — consume `entry & 0x3f` bits; advance `pos` by `(entry >> 16) as usize`.
/// - `tag == 0x80`: EOB — consume `entry & 0x3f` bits and terminate block.
/// - `tag == 0xc0`: slow path handled by [`Self::decode_slow`].
pub(crate) struct AcTable {
    children: [[u8; 2]; 31],
    runs: [u8; 16],
    table: Box<[i32; 1 << AC_BITS]>,
}
impl AcTable {
    pub(crate) fn new(tree: Tree, runs: [u8; 16]) -> Self {
        fn fill(
            tree: &Tree,
            runs: &[u8; 16],
            node: usize,
            depth: u32,
            lsb_code: usize,
            table: &mut [i32; 1 << AC_BITS],
        ) {
            if node < 16 {
                let rem = AC_BITS - depth;
                if node == 15 {
                    let entry = AC_TAG_EOB | (depth as i32);
                    for suffix in 0..(1usize << rem) {
                        table[lsb_code | (suffix << depth)] = entry;
                    }
                } else if node == 0 {
                    let slow_entry = AC_TAG_SLOW | (depth as i32);
                    for suffix in 0..(1usize << rem) {
                        let ones = suffix.trailing_ones();
                        let entry = if ones < rem {
                            let advance = i32::from(runs[ones as usize]) + 1;
                            let total_bits = (depth + ones + 1) as i32;
                            (advance << 16) | AC_TAG_RUN | total_bits
                        } else {
                            slow_entry
                        };
                        table[lsb_code | (suffix << depth)] = entry;
                    }
                } else {
                    let symbol = node as u32;
                    if depth + symbol <= AC_BITS {
                        let mask = (1usize << symbol) - 1;
                        let total_bits = (depth + symbol) as i32;
                        for suffix in 0..(1usize << rem) {
                            let coeff = jbp_signed_from_lsb(suffix & mask, symbol);
                            table[lsb_code | (suffix << depth)] =
                                (i32::from(coeff) << 16) | AC_TAG_COEFF | total_bits;
                        }
                    } else {
                        let entry = AC_TAG_SLOW | (depth as i32) | ((node as i32) << 8);
                        for suffix in 0..(1usize << rem) {
                            table[lsb_code | (suffix << depth)] = entry;
                        }
                    }
                }
            } else if depth == AC_BITS {
                table[lsb_code] = AC_TAG_SLOW | (AC_BITS as i32) | ((node as i32) << 8);
            } else {
                let [left, right] = tree.children[node];
                fill(tree, runs, usize::from(left), depth + 1, lsb_code, table);
                fill(
                    tree,
                    runs,
                    usize::from(right),
                    depth + 1,
                    lsb_code | (1usize << depth),
                    table,
                );
            }
        }
        let mut table: Box<[i32; 1 << AC_BITS]> = vec![0i32; 1 << AC_BITS]
            .into_boxed_slice()
            .try_into()
            .expect("AC table length");
        fill(&tree, &runs, 30, 0, 0, &mut table);
        Self {
            children: tree.children,
            runs,
            table,
        }
    }

    #[inline(always)]
    pub(crate) fn entry(&self, peek: u64) -> i32 {
        self.table[(peek & AC_MASK) as usize]
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn decode_slow(&self, bits: &mut Bits<'_>, entry: i32) -> AcSlow {
        bits.consume((entry & 0x3f) as u32);
        let mut node = ((entry >> 8) & 0xff) as usize;
        while node >= 16 {
            node = usize::from(self.children[node][(bits.peek() & 1) as usize]);
            bits.consume(1);
        }
        if node == 15 {
            AcSlow::Eob
        } else if node == 0 {
            match bits.run_selector_ready() {
                Some(run) => AcSlow::Run(usize::from(self.runs[run]) + 1),
                None => AcSlow::RunOutOfRange,
            }
        } else {
            AcSlow::Coeff(bits.signed_ready(node))
        }
    }
}

/// Frequency tree shared by JBPD (0x1400a0960) and JBP1 (0x1400b3b40): repeatedly join the
/// two lowest weights, lower node index first, the first one on bit 0.
pub(crate) struct Tree {
    children: [[u8; 2]; 31],
}
impl Tree {
    pub(crate) fn new(data: &[u8]) -> Result<Self, FormatError> {
        let mut weights = [0u32; 31];
        let mut active = [false; 31];
        let mut children = [[0u8; 2]; 31];
        let chunks = data.as_chunks::<4>().0;
        let leaf_count = chunks.len().min(16);
        for i in 0..leaf_count {
            weights[i] = u32::from_le_bytes(chunks[i]);
            active[i] = true;
        }
        let mut count = leaf_count;
        for _ in 0..15 {
            let mut a = usize::MAX;
            let mut b = usize::MAX;
            for i in 0..count {
                if !active[i] {
                    continue;
                }
                let w = weights[i];
                if a == usize::MAX || w < weights[a] {
                    b = a;
                    a = i;
                } else if b == usize::MAX || w < weights[b] {
                    b = i;
                }
            }
            let sum = weights[a]
                .checked_add(weights[b])
                .filter(|&v| v < 2099999999)
                .ok_or(FormatError("JBP Huffman frequencies overflow"))?;
            active[a] = false;
            active[b] = false;
            weights[count] = sum;
            active[count] = true;
            children[count] = [a as u8, b as u8];
            count += 1;
        }
        Ok(Self { children })
    }
}
pub(crate) fn word(data: &[u8], at: usize) -> Result<u32, FormatError> {
    Ok(u32::from_le_bytes(
        data.get(at..at + 4)
            .ok_or(FormatError("JBP header truncated"))?
            .try_into()
            .unwrap(),
    ))
}

/// Decode a self-contained CMV6 JBPD frame to top-down opaque RGBA.
/// Other JBP versions, subsampling modes, and missing quantization tables are rejected.
pub fn decode(data: &[u8]) -> Result<RgbaImage, FormatError> {
    decode_inner(data, None, false, DecodeThreads::default())
}

/// [`decode`] using `threads` for parallel tile-row IDCT and colour conversion.
pub(crate) fn decode_with(data: &[u8], threads: DecodeThreads) -> Result<RgbaImage, FormatError> {
    decode_inner(data, None, false, threads)
}

/// Decodes a self-contained CMV8 `JBPE` frame to top-down RGBA with alpha.
///
/// Each MCU carries four alpha blocks after its six colour blocks, dequantized with a third
/// quantization table; the optional reuse mask covers the 16-pixel-aligned MCU grid. Only
/// payloads carrying the `JBPE` signature are accepted.
// Original CMV8 JBPE decoder: 0x1400af100 (does not validate the magic signature).
pub fn decode_alpha(data: &[u8]) -> Result<RgbaImage, FormatError> {
    decode_inner(data, None, true, DecodeThreads::default())
}

/// [`decode_alpha`] using `threads` for parallel tile-row IDCT and colour conversion.
pub(crate) fn decode_alpha_with(
    data: &[u8],
    threads: DecodeThreads,
) -> Result<RgbaImage, FormatError> {
    decode_inner(data, None, true, threads)
}

/// 0x1400a3850 writes byte 0 of `0x1400e3b30[4 * v + 512]` for each alpha IDCT sample:
/// clamp(v, 0, 255) for v in -128..=383. Other entries hold unrelated values and samples
/// below -128 read before the table, so they are rejected.
fn alpha_sample(v: i16) -> Result<u8, FormatError> {
    match v {
        -128..=383 => Ok(v.clamp(0, 255) as u8),
        _ => Err(FormatError(
            "JBPE alpha sample outside the verified clamp table",
        )),
    }
}

/// CMV9: the outer bitmap marks static blocks. Base data contains the set bits;
/// ordinary frames contain the clear bits. Frames decode independently over the base.
/// The base stream's table offset lacks the regular frame's four-byte tile mask.
pub(crate) fn decode_masked_with(
    data: &[u8],
    mask: &[u8],
    static_blocks: bool,
    base: Option<&RgbaImage>,
    threads: DecodeThreads,
) -> Result<RgbaImage, FormatError> {
    decode_inner(data, Some((mask, static_blocks, base)), false, threads)
}

/// Decodes CMV9 dynamic MCUs directly into compact dirty rectangular bands over `base`,
/// avoiding a full-frame `base.pixels().to_vec()` copy on CPU and full-frame GPU upload.
pub(crate) fn decode_masked_patch(
    data: &[u8],
    mask: &[u8],
    base: &RgbaImage,
    band_rects: &[[u32; 4]],
) -> Result<RgbaImage, FormatError> {
    let (bands, _) = decode_masked_patch_bands(
        data,
        mask,
        (base.width(), base.height()),
        Some(base.pixels()),
        band_rects,
    )?;
    RgbaImage::new_patched_opaque(base.clone(), bands)
}

/// Decodes CMV9 dynamic MCUs directly into compact band buffers. When `base_pixels` is
/// `Some`, static pixels inside each band rectangle are pre-populated from `base_pixels`;
/// when `None`, callers copy static MCUs into the bands once base decoding finishes.
pub(crate) fn decode_masked_patch_bands(
    data: &[u8],
    mask: &[u8],
    base_dims: (u32, u32),
    base_pixels: Option<&[u8]>,
    band_rects: &[[u32; 4]],
) -> Result<(Vec<crate::render::raster::FramePatchBand>, Vec<u16>), FormatError> {
    let mut parsed = parse_jbpd(
        data,
        Some(MaskedDecode {
            mask,
            static_blocks: false,
            base_dims: Some(base_dims),
        }),
        false,
    )?;
    let (w, h) = (parsed.w, parsed.h);
    let mcu_rows = h.div_ceil(16);
    let mut row_to_band = vec![u16::MAX; mcu_rows];
    let mut bands = Vec::with_capacity(band_rects.len());
    for (idx, &[bx, by, bw, bh]) in band_rects.iter().enumerate() {
        let (bx_u, by_u, bw_u, bh_u) = (bx as usize, by as usize, bw as usize, bh as usize);
        if bx_u.checked_add(bw_u).is_none_or(|x1| x1 > w)
            || by_u.checked_add(bh_u).is_none_or(|y1| y1 > h)
        {
            return Err(FormatError("CMV9 patch band outside frame dimensions"));
        }
        let row_bytes = bw_u * 4;
        let mut pixels = vec![0u8; row_bytes * bh_u];
        if let Some(base_pixels) = base_pixels {
            for y in 0..bh_u {
                let src_off = ((by_u + y) * w + bx_u) * 4;
                let dst_off = y * row_bytes;
                pixels[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&base_pixels[src_off..src_off + row_bytes]);
            }
        }
        let first_row = by_u / 16;
        let end_row = (by_u + bh_u).div_ceil(16).min(mcu_rows);
        for slot in &mut row_to_band[first_row..end_row] {
            *slot = idx as u16;
        }
        bands.push(crate::render::raster::FramePatchBand {
            x: bx,
            y: by,
            width: bw,
            height: bh,
            pixels,
        });
    }
    let mut dc_index = 0;
    let mut mcu_index = 0;
    for tile in 0..parsed.count {
        let ty = tile / parsed.cols * 256;
        let tx = tile % parsed.cols * 256;
        let nr = usize::from(parsed.tiles[tile * 2]);
        let nc = usize::from(parsed.tiles[tile * 2 + 1]);
        if nr != (h - ty).min(256).div_ceil(16) || nc != (w - tx).min(256).div_ceil(16) {
            return Err(FormatError("JBPD tile extent differs from grid"));
        }
        for by in 0..nr {
            let y0 = ty + by * 16;
            let my = y0 / 16;
            for bx in 0..nc {
                let is_static = (mask[mcu_index / 8] & (128 >> (mcu_index % 8))) != 0;
                mcu_index += 1;
                if is_static {
                    continue;
                }
                let mut samples = [[0i16; 64]; 10];
                for (n, block) in samples[..parsed.per_mcu].iter_mut().enumerate() {
                    let q = &parsed.quant[if n < 4 { 0..64 } else { 64..128 }];
                    block[0] = parsed.values[dc_index].wrapping_mul(i16::from(q[0]));
                    dc_index += 1;
                    let (row_mask, dc_only) =
                        decode_ac_block(&mut parsed.ac, &parsed.ac_table, q, block)?;
                    idct(block, row_mask, dc_only);
                }
                parsed.ac.check()?;
                let band_idx = usize::from(row_to_band[my]);
                let band = bands
                    .get_mut(band_idx)
                    .ok_or(FormatError("CMV9 patch band missing for dynamic block"))?;
                let x0 = tx + bx * 16;
                let local_x = x0
                    .checked_sub(band.x as usize)
                    .ok_or(FormatError("CMV9 dynamic block outside patch band"))?;
                let local_y = y0
                    .checked_sub(band.y as usize)
                    .ok_or(FormatError("CMV9 dynamic block outside patch band"))?;
                if local_x >= band.width as usize || local_y >= band.height as usize {
                    return Err(FormatError("CMV9 dynamic block outside patch band"));
                }
                render_mcu_into(
                    &samples,
                    [local_x, local_y],
                    0,
                    [band.width as usize, band.height as usize],
                    false,
                    &mut band.pixels,
                )?;
            }
        }
    }
    Ok((bands, row_to_band))
}

#[inline(always)]
fn decode_ac_block(
    ac: &mut Bits<'_>,
    ac_table: &AcTable,
    q: &[u8],
    block: &mut [i16; 64],
) -> Result<(u8, bool), FormatError> {
    let mut row_mask = 1u8;
    let mut dc_only = true;
    let mut pos = 1;
    while pos < 64 {
        ac.ensure(32);
        let entry = ac_table.entry(ac.peek());
        match entry & AC_TAG_MASK {
            AC_TAG_COEFF => {
                ac.consume((entry & 0x3f) as u32);
                let at = ORDER[pos];
                let coeff = ((entry >> 16) as i16).wrapping_mul(i16::from(q[at]));
                block[at] = coeff;
                row_mask |= 1 << (at >> 3);
                if coeff != 0 {
                    dc_only = false;
                }
                pos += 1;
            }
            AC_TAG_RUN => {
                ac.consume((entry & 0x3f) as u32);
                pos += (entry >> 16) as usize;
                if pos > 64 {
                    ac.check()?;
                    return Err(FormatError("JBPD zero run outside block"));
                }
            }
            AC_TAG_EOB => {
                ac.consume((entry & 0x3f) as u32);
                break;
            }
            _ => match ac_table.decode_slow(ac, entry) {
                AcSlow::Eob => break,
                AcSlow::RunOutOfRange => {
                    ac.check()?;
                    return Err(FormatError("JBPD zero run selector outside table"));
                }
                AcSlow::Run(advance) => {
                    pos += advance;
                    if pos > 64 {
                        ac.check()?;
                        return Err(FormatError("JBPD zero run outside block"));
                    }
                }
                AcSlow::Coeff(raw) => {
                    let at = ORDER[pos];
                    let coeff = raw.wrapping_mul(i16::from(q[at]));
                    block[at] = coeff;
                    row_mask |= 1 << (at >> 3);
                    if coeff != 0 {
                        dc_only = false;
                    }
                    pos += 1;
                }
            },
        }
    }
    Ok((row_mask, dc_only))
}

#[derive(Clone)]
struct JbpdMcu {
    x0: u16,
    y0: u16,
    row_masks: [u8; 10],
    dc_only: u16,
    samples: [[i16; 64]; 10],
}

impl Default for JbpdMcu {
    fn default() -> Self {
        Self {
            x0: 0,
            y0: 0,
            row_masks: [1u8; 10],
            dc_only: 0,
            samples: [[0i16; 64]; 10],
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn render_mcu_opaque_avx2(
    samples: &[[i16; 64]; 10],
    bh: usize,
    mut row_at: usize,
    row_stride: usize,
    pixels: &mut [u8],
) {
    for y in 0..bh {
        let luma_top = (y >> 3) * 2;
        let luma_off = (y & 7) * 8;
        let mut luma = [0i16; 16];
        luma[..8].copy_from_slice(&samples[luma_top][luma_off..luma_off + 8]);
        luma[8..].copy_from_slice(&samples[luma_top + 1][luma_off..luma_off + 8]);
        let chroma_off = (y >> 1) * 8;
        let cb: &[i16; 8] = samples[4][chroma_off..chroma_off + 8].try_into().unwrap();
        let cr: &[i16; 8] = samples[5][chroma_off..chroma_off + 8].try_into().unwrap();
        let dst: &mut [u8; 64] = (&mut pixels[row_at..row_at + 64]).try_into().unwrap();
        // SAFETY: AVX2 enabled by caller; fixed-size arrays.
        unsafe {
            crate::format::jbp1::ycbcr_row_to_rgba_avx2::<false>(&luma, cb, cr, dst);
        }
        row_at += row_stride;
    }
}

#[inline(always)]
fn render_mcu_into(
    samples: &[[i16; 64]; 10],
    [x0, y0]: [usize; 2],
    y_base: usize,
    [w, h]: [usize; 2],
    alpha: bool,
    pixels: &mut [u8],
) -> Result<(), FormatError> {
    let (bh, bw) = ((h - y0).min(16), (w - x0).min(16));
    let mut row_at = ((y0 - y_base) * w + x0) * 4;
    let row_stride = w * 4;
    if bw == 16 && !alpha {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support verified once for the entire 16-row MCU.
            #[allow(unsafe_code)]
            unsafe {
                render_mcu_opaque_avx2(samples, bh, row_at, row_stride, pixels);
            }
            return Ok(());
        }
        for y in 0..bh {
            let luma_top = (y >> 3) * 2;
            let luma_off = (y & 7) * 8;
            let mut luma = [0i16; 16];
            luma[..8].copy_from_slice(&samples[luma_top][luma_off..luma_off + 8]);
            luma[8..].copy_from_slice(&samples[luma_top + 1][luma_off..luma_off + 8]);
            let chroma_off = (y >> 1) * 8;
            let cb: &[i16; 8] = samples[4][chroma_off..chroma_off + 8].try_into().unwrap();
            let cr: &[i16; 8] = samples[5][chroma_off..chroma_off + 8].try_into().unwrap();
            let dst: &mut [u8; 64] = (&mut pixels[row_at..row_at + 64]).try_into().unwrap();
            crate::format::jbp1::ycbcr_row_to_rgba::<false>(&luma, cb, cr, dst);
            row_at += row_stride;
        }
        return Ok(());
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    if bw == 16 && alpha {
        for y in 0..bh {
            let luma_top = (y >> 3) * 2;
            let luma_off = (y & 7) * 8;
            let mut luma = [0i16; 16];
            luma[..8].copy_from_slice(&samples[luma_top][luma_off..luma_off + 8]);
            luma[8..].copy_from_slice(&samples[luma_top + 1][luma_off..luma_off + 8]);
            let chroma_off = (y >> 1) * 8;
            let cb: &[i16; 8] = samples[4][chroma_off..chroma_off + 8].try_into().unwrap();
            let cr: &[i16; 8] = samples[5][chroma_off..chroma_off + 8].try_into().unwrap();
            let alpha_top = 6 + luma_top;
            let a_lo: &[i16; 8] = samples[alpha_top][luma_off..luma_off + 8]
                .try_into()
                .unwrap();
            let a_hi: &[i16; 8] = samples[alpha_top + 1][luma_off..luma_off + 8]
                .try_into()
                .unwrap();
            let dst: &mut [u8; 64] = (&mut pixels[row_at..row_at + 64]).try_into().unwrap();
            crate::format::jbp1::ycbcr_row_to_rgba_alpha_neon(&luma, cb, cr, a_lo, a_hi, dst)?;
            row_at += row_stride;
        }
        return Ok(());
    }
    for y in 0..bh {
        let luma_top = (y >> 3) * 2;
        let luma_off = (y & 7) * 8;
        let mut luma = [0i16; 16];
        luma[..8].copy_from_slice(&samples[luma_top][luma_off..luma_off + 8]);
        luma[8..].copy_from_slice(&samples[luma_top + 1][luma_off..luma_off + 8]);
        let chroma_off = (y >> 1) * 8;
        let cb: &[i16; 8] = samples[4][chroma_off..chroma_off + 8].try_into().unwrap();
        let cr: &[i16; 8] = samples[5][chroma_off..chroma_off + 8].try_into().unwrap();
        let mut out = [0u8; 64];
        crate::format::jbp1::ycbcr_row_to_rgba::<false>(&luma, cb, cr, &mut out);
        if alpha {
            let alpha_top = 6 + luma_top;
            for x in 0..bw {
                out[x * 4 + 3] = alpha_sample(samples[alpha_top + (x >> 3)][luma_off + (x & 7)])?;
            }
        }
        if bw == 16 {
            pixels[row_at..row_at + 64].copy_from_slice(&out);
        } else {
            pixels[row_at..row_at + bw * 4].copy_from_slice(&out[..bw * 4]);
        }
        row_at += row_stride;
    }
    Ok(())
}

struct MaskedDecode<'a> {
    mask: &'a [u8],
    static_blocks: bool,
    base_dims: Option<(u32, u32)>,
}

struct ParsedJbpd<'a> {
    w: usize,
    h: usize,
    rows: usize,
    cols: usize,
    count: usize,
    per_mcu: usize,
    tiles: &'a [u8],
    quant: &'a [u8],
    ac_table: AcTable,
    values: Vec<i16>,
    ac: Bits<'a>,
    present_mcus: usize,
}

fn parse_jbpd<'a>(
    data: &'a [u8],
    masked: Option<MaskedDecode<'a>>,
    alpha: bool,
) -> Result<ParsedJbpd<'a>, FormatError> {
    let signature: &[u8] = if alpha { b"JBPE" } else { b"JBPD" };
    if data.len() > MAX_PAYLOAD || data.get(..4) != Some(signature) {
        return Err(FormatError("expected bounded JBPD frame"));
    }
    let flags = word(data, 8)?;
    // Verified 4:2:0, explicit quantizers, CMV6 tile layout. Bit 12 is an optional reuse mask.
    if flags & !0x1000 != 0x58c00002 {
        return Err(FormatError("unsupported JBPD flags"));
    }
    let dimensions = word(data, 16)?;
    let w = (dimensions & 65535) as usize;
    let h = (dimensions >> 16) as usize;
    if w == 0 || h == 0 || w * h > MAX_PAYLOAD / 4 || word(data, 20)? != if alpha { 32 } else { 24 }
    {
        return Err(FormatError("unsupported JBPD dimensions or bit depth"));
    }
    // JBPE has a third (alpha) quantization table.
    let head_size = if alpha { 336 } else { 272 };
    let table = usize::try_from(word(data, 4)?)
        .ok()
        .and_then(|n| {
            n.checked_add(if masked.as_ref().is_some_and(|m| m.static_blocks) {
                0
            } else {
                4
            })
        })
        .filter(|&n| n >= 44 && n <= data.len().saturating_sub(head_size))
        .ok_or(FormatError("JBPD table offset outside frame"))?;
    let head = data
        .get(table..table + head_size)
        .ok_or(FormatError("JBPD tables truncated"))?;
    let runs: [u8; 16] = head[128..144].try_into().unwrap();
    let dc_table = DcTable::new(Tree::new(&head[..64])?);
    let ac_table = AcTable::new(Tree::new(&head[64..128])?, runs);
    let quant = &head[144..head_size];
    let mcus = w.div_ceil(16) * h.div_ceil(16);
    let per_mcu = if alpha { 10 } else { 6 };
    let mut layout = table + head_size;
    if alpha {
        if word(data, layout)? as usize != mcus * per_mcu {
            return Err(FormatError("JBPE DC count differs from the MCU grid"));
        }
        layout += 4;
    }
    let layout_word = word(data, layout)?;
    let rows = (layout_word & 255) as usize;
    let cols = ((layout_word >> 8) & 255) as usize;
    let count = (layout_word >> 16) as usize;
    if rows != h.div_ceil(256) || cols != w.div_ceil(256) || count != rows * cols {
        return Err(FormatError("JBPD tile grid differs from dimensions"));
    }
    let tiles = data
        .get(layout + 4..layout + 4 + count * 2)
        .ok_or(FormatError("JBPD tiles truncated"))?;
    let mut start = layout + (4 + count * 2).next_multiple_of(4);
    if flags & 0x1000 != 0 {
        if masked.is_some() {
            let length = data
                .get(start..start + 2)
                .ok_or(FormatError("CMV9 reuse mask truncated"))?;
            start += 2 + usize::from(u16::from_le_bytes(length.try_into().unwrap()));
        } else {
            // 0x1400a0ad0 rounds both dimensions up to 16 for 4:2:0; 0x1400ab650 (JBPD) and
            // 0x1400af100 (JBPE) size the mask from that MCU grid (hot_n_mov.cmv: 640x360).
            start += mcus.div_ceil(8).next_multiple_of(4);
        }
    }
    let split = start
        .checked_add(word(data, 28)? as usize)
        .ok_or(FormatError("JBPD stream offset overflow"))?;
    let end = split
        .checked_add(word(data, 32)? as usize)
        .ok_or(FormatError("JBPD stream size overflow"))?;
    let dc_data = data
        .get(start..split)
        .ok_or(FormatError("JBPD DC stream outside frame"))?;
    let ac_data = data
        .get(split..end)
        .ok_or(FormatError("JBPD AC stream outside frame"))?;
    let mut dc = Bits::new(dc_data);
    let ac = Bits::new(ac_data);
    if let Some(ref m) = masked
        && (m.mask.len() != mcus.div_ceil(8)
            || m.base_dims
                .is_some_and(|(bw, bh)| bw as usize != w || bh as usize != h))
    {
        return Err(FormatError("CMV9 base mask or dimensions differ"));
    }
    let present = |index: usize| {
        masked
            .as_ref()
            .is_none_or(|m| ((m.mask[index / 8] & (128 >> (index % 8))) != 0) == m.static_blocks)
    };
    let present_mcus = (0..mcus).filter(|&i| present(i)).count();
    let blocks = present_mcus * per_mcu;
    if masked.is_some() && word(data, 36)? as usize != blocks {
        return Err(FormatError("CMV9 DC count differs from block mask"));
    }
    let mut values = Vec::with_capacity(blocks);
    let mut previous = 0i16;
    for _ in 0..blocks {
        previous = previous.wrapping_add(dc_table.decode(&mut dc));
        values.push(previous);
    }
    dc.check()?;
    Ok(ParsedJbpd {
        w,
        h,
        rows,
        cols,
        count,
        per_mcu,
        tiles,
        quant,
        ac_table,
        values,
        ac,
        present_mcus,
    })
}

fn decode_inner(
    data: &[u8],
    masked: Option<(&[u8], bool, Option<&RgbaImage>)>,
    alpha: bool,
    threads: DecodeThreads,
) -> Result<RgbaImage, FormatError> {
    let base_img = masked.and_then(|(_, _, base)| base);
    let mut parsed = parse_jbpd(
        data,
        masked.map(|(mask, static_blocks, base)| MaskedDecode {
            mask,
            static_blocks,
            base_dims: base.map(|b| (b.width(), b.height())),
        }),
        alpha,
    )?;
    let (w, h) = (parsed.w, parsed.h);
    let guaranteed_opaque =
        !alpha && (masked.is_none() || base_img.is_some_and(RgbaImage::is_opaque));
    let build_image = |pixels: Vec<u8>| {
        if guaranteed_opaque {
            RgbaImage::new_opaque(w as u32, h as u32, pixels)
        } else {
            RgbaImage::new(w as u32, h as u32, pixels)
        }
    };
    let threads = threads.bounded(parsed.rows);
    let use_parallel = threads.extra > 0 && parsed.present_mcus >= 256 && parsed.rows >= 2;

    if !use_parallel {
        let present = |index: usize| {
            masked
                .is_none_or(|(mask, set, _)| ((mask[index / 8] & (128 >> (index % 8))) != 0) == set)
        };
        let mut pixels =
            base_img.map_or_else(|| vec![0u8; w * h * 4], |base| base.pixels().to_vec());
        let mut dc_index = 0;
        let mut mcu_index = 0;
        for tile in 0..parsed.count {
            let ty = tile / parsed.cols * 256;
            let tx = tile % parsed.cols * 256;
            let nr = usize::from(parsed.tiles[tile * 2]);
            let nc = usize::from(parsed.tiles[tile * 2 + 1]);
            if nr != (h - ty).min(256).div_ceil(16) || nc != (w - tx).min(256).div_ceil(16) {
                return Err(FormatError("JBPD tile extent differs from grid"));
            }
            for by in 0..nr {
                for bx in 0..nc {
                    let draw = present(mcu_index);
                    mcu_index += 1;
                    if !draw {
                        continue;
                    }
                    let mut samples = [[0i16; 64]; 10];
                    for (n, block) in samples[..parsed.per_mcu].iter_mut().enumerate() {
                        let q = &parsed.quant[match n {
                            0..4 => 0..64,
                            4 | 5 => 64..128,
                            _ => 128..192,
                        }];
                        block[0] = parsed.values[dc_index].wrapping_mul(i16::from(q[0]));
                        dc_index += 1;
                        let (row_mask, dc_only) =
                            decode_ac_block(&mut parsed.ac, &parsed.ac_table, q, block)?;
                        idct(block, row_mask, dc_only);
                    }
                    parsed.ac.check()?;
                    render_mcu_into(
                        &samples,
                        [tx + bx * 16, ty + by * 16],
                        0,
                        [w, h],
                        alpha,
                        &mut pixels,
                    )?;
                }
            }
        }
        return build_image(pixels);
    }

    // Pipelined parallel path: borrow a reusable zero-initialized thread-local MCU buffer
    // (avoiding per-frame 2.5–10 MiB alloc + memset across CMV6 video frames), stream each
    // 256px tile row directly into its disjoint RGBA slice, and zero each MCU in parallel on
    // workers right after rendering while it is still hot in L1 cache.
    #[cfg(target_pointer_width = "32")]
    const MAX_CACHED_JBPD_MCUS: usize = 2_048;
    #[cfg(not(target_pointer_width = "32"))]
    const MAX_CACHED_JBPD_MCUS: usize = 8_192;
    std::thread_local! {
        // Android expands thread_local! via the fallback TLS initializer.
        #[cfg_attr(target_os = "android", allow(clippy::missing_const_for_thread_local))]
        static JBPD_MCU_BUF: std::cell::RefCell<Vec<JbpdMcu>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut pixels = base_img.map_or_else(|| vec![0u8; w * h * 4], |base| base.pixels().to_vec());
    let mut band_errors: Vec<Result<(), FormatError>> = vec![Ok(()); parsed.rows];
    let present_mcus = parsed.present_mcus;
    let mut run_parallel = |mcu_buf: &mut [JbpdMcu]| -> Result<(), FormatError> {
        threads.scope(|scope| {
            stream_tile_rows_in_scope_buffered(
                scope,
                &mut parsed,
                masked.map(|(mask, set, _)| (mask, set)),
                alpha,
                &mut pixels,
                &mut band_errors,
                mcu_buf,
            )
        })
    };
    let phase1 = if present_mcus <= MAX_CACHED_JBPD_MCUS {
        JBPD_MCU_BUF.with(|cell| {
            if let Ok(mut cached) = cell.try_borrow_mut() {
                struct PanicClear<'a>(&'a mut Vec<JbpdMcu>);
                impl Drop for PanicClear<'_> {
                    fn drop(&mut self) {
                        if std::thread::panicking() {
                            self.0.clear();
                        }
                    }
                }
                let guard = PanicClear(&mut cached);
                if guard.0.len() < present_mcus {
                    guard.0.resize(present_mcus, JbpdMcu::default());
                }
                run_parallel(&mut guard.0[..present_mcus])
            } else {
                let mut local = vec![JbpdMcu::default(); present_mcus];
                run_parallel(&mut local)
            }
        })
    } else {
        let mut local = vec![JbpdMcu::default(); present_mcus];
        run_parallel(&mut local)
    };
    phase1?;
    for err in band_errors {
        err?;
    }
    build_image(pixels)
}

fn stream_tile_rows_in_scope_buffered<'scope, 'env: 'scope>(
    scope: &crate::host::image::DecodeScope<'scope, 'env>,
    parsed: &mut ParsedJbpd<'_>,
    masked: Option<(&[u8], bool)>,
    alpha: bool,
    pixels: &'env mut [u8],
    band_errors: &'env mut [Result<(), FormatError>],
    mcu_buf: &'env mut [JbpdMcu],
) -> Result<(), FormatError> {
    let ParsedJbpd {
        w,
        h,
        rows,
        cols,
        per_mcu,
        tiles,
        quant,
        ref ac_table,
        ref values,
        ref mut ac,
        ..
    } = *parsed;
    let present = |index: usize| {
        masked.is_none_or(|(mask, set)| ((mask[index / 8] & (128 >> (index % 8))) != 0) == set)
    };
    let mut remaining_pixels = pixels;
    let mut remaining_mcus = mcu_buf;
    let mut dc_index = 0;
    let mut mcu_index = 0;
    for (tile_row, band_err) in band_errors.iter_mut().take(rows).enumerate() {
        let y_start = tile_row * 256;
        let y_end = (y_start + 256).min(h);
        let band_bytes = (y_end - y_start) * w * 4;
        let (band_dst, rest) = remaining_pixels.split_at_mut(band_bytes);
        remaining_pixels = rest;
        let mut scan_mcu = mcu_index;
        let mut row_present = 0usize;
        for tile_col in 0..cols {
            let tile = tile_row * cols + tile_col;
            let tx = tile_col * 256;
            let nr = usize::from(tiles[tile * 2]);
            let nc = usize::from(tiles[tile * 2 + 1]);
            if nr != (h - y_start).min(256).div_ceil(16) || nc != (w - tx).min(256).div_ceil(16) {
                return Err(FormatError("JBPD tile extent differs from grid"));
            }
            for _ in 0..nr * nc {
                if present(scan_mcu) {
                    row_present += 1;
                }
                scan_mcu += 1;
            }
        }
        if row_present == 0 {
            mcu_index = scan_mcu;
            continue;
        }
        let (mcu_list, rest_mcus) = remaining_mcus.split_at_mut(row_present);
        remaining_mcus = rest_mcus;
        let mut slot = 0usize;
        for tile_col in 0..cols {
            let tile = tile_row * cols + tile_col;
            let tx = tile_col * 256;
            let nr = usize::from(tiles[tile * 2]);
            let nc = usize::from(tiles[tile * 2 + 1]);
            for by in 0..nr {
                let y0 = y_start + by * 16;
                for bx in 0..nc {
                    let draw = present(mcu_index);
                    mcu_index += 1;
                    if !draw {
                        continue;
                    }
                    let mcu = &mut mcu_list[slot];
                    slot += 1;
                    mcu.x0 = (tx + bx * 16) as u16;
                    mcu.y0 = y0 as u16;
                    let mut dc_only_bits = 0u16;
                    for (n, block) in mcu.samples[..per_mcu].iter_mut().enumerate() {
                        let q = &quant[match n {
                            0..4 => 0..64,
                            4 | 5 => 64..128,
                            _ => 128..192,
                        }];
                        block[0] = values[dc_index].wrapping_mul(i16::from(q[0]));
                        dc_index += 1;
                        let (row_mask, dc_only) = match decode_ac_block(ac, ac_table, q, block) {
                            Ok(v) => v,
                            Err(err) => {
                                for dirty in &mut mcu_list[..slot] {
                                    dirty.samples[..per_mcu].fill([0i16; 64]);
                                }
                                return Err(err);
                            }
                        };
                        mcu.row_masks[n] = row_mask;
                        if dc_only {
                            dc_only_bits |= 1 << n;
                        }
                    }
                    if let Err(err) = ac.check() {
                        for dirty in &mut mcu_list[..slot] {
                            dirty.samples[..per_mcu].fill([0i16; 64]);
                        }
                        return Err(err);
                    }
                    mcu.dc_only = dc_only_bits;
                }
            }
        }
        scope.spawn(move |_| {
            let mut failed = None;
            for mcu in mcu_list.iter_mut() {
                if failed.is_none() {
                    for (n, block) in mcu.samples[..per_mcu].iter_mut().enumerate() {
                        idct(block, mcu.row_masks[n], mcu.dc_only & (1 << n) != 0);
                    }
                    if let Err(err) = render_mcu_into(
                        &mcu.samples,
                        [usize::from(mcu.x0), usize::from(mcu.y0)],
                        y_start,
                        [w, h],
                        alpha,
                        band_dst,
                    ) {
                        failed = Some(err);
                    }
                }
                mcu.samples[..per_mcu].fill([0i16; 64]);
            }
            if let Some(err) = failed {
                *band_err = Err(err);
            }
        });
    }
    Ok(())
}

fn stream_tile_rows_in_scope<'scope, 'env: 'scope>(
    scope: &crate::host::image::DecodeScope<'scope, 'env>,
    parsed: &mut ParsedJbpd<'_>,
    masked: Option<(&[u8], bool)>,
    alpha: bool,
    pixels: &'env mut [u8],
    band_errors: &'env mut [Result<(), FormatError>],
) -> Result<(), FormatError> {
    let ParsedJbpd {
        w,
        h,
        rows,
        cols,
        per_mcu,
        tiles,
        quant,
        ref ac_table,
        ref values,
        ref mut ac,
        ..
    } = *parsed;
    let present = |index: usize| {
        masked.is_none_or(|(mask, set)| ((mask[index / 8] & (128 >> (index % 8))) != 0) == set)
    };
    let mut remaining_pixels = pixels;
    let mut dc_index = 0;
    let mut mcu_index = 0;
    for (tile_row, band_err) in band_errors.iter_mut().take(rows).enumerate() {
        let y_start = tile_row * 256;
        let y_end = (y_start + 256).min(h);
        let band_bytes = (y_end - y_start) * w * 4;
        let (band_dst, rest) = remaining_pixels.split_at_mut(band_bytes);
        remaining_pixels = rest;
        // Count present MCUs in this tile row to allocate once and decode in-place.
        let mut scan_mcu = mcu_index;
        let mut row_present = 0usize;
        for tile_col in 0..cols {
            let tile = tile_row * cols + tile_col;
            let tx = tile_col * 256;
            let nr = usize::from(tiles[tile * 2]);
            let nc = usize::from(tiles[tile * 2 + 1]);
            if nr != (h - y_start).min(256).div_ceil(16) || nc != (w - tx).min(256).div_ceil(16) {
                return Err(FormatError("JBPD tile extent differs from grid"));
            }
            for _ in 0..nr * nc {
                if present(scan_mcu) {
                    row_present += 1;
                }
                scan_mcu += 1;
            }
        }
        if row_present == 0 {
            mcu_index = scan_mcu;
            continue;
        }
        let mut mcu_list = vec![JbpdMcu::default(); row_present];
        let mut slot = 0usize;
        for tile_col in 0..cols {
            let tile = tile_row * cols + tile_col;
            let tx = tile_col * 256;
            let nr = usize::from(tiles[tile * 2]);
            let nc = usize::from(tiles[tile * 2 + 1]);
            for by in 0..nr {
                let y0 = y_start + by * 16;
                for bx in 0..nc {
                    let draw = present(mcu_index);
                    mcu_index += 1;
                    if !draw {
                        continue;
                    }
                    let mcu = &mut mcu_list[slot];
                    slot += 1;
                    mcu.x0 = (tx + bx * 16) as u16;
                    mcu.y0 = y0 as u16;
                    let mut dc_only_bits = 0u16;
                    for (n, block) in mcu.samples[..per_mcu].iter_mut().enumerate() {
                        let q = &quant[match n {
                            0..4 => 0..64,
                            4 | 5 => 64..128,
                            _ => 128..192,
                        }];
                        block[0] = values[dc_index].wrapping_mul(i16::from(q[0]));
                        dc_index += 1;
                        let (row_mask, dc_only) = decode_ac_block(ac, ac_table, q, block)?;
                        mcu.row_masks[n] = row_mask;
                        if dc_only {
                            dc_only_bits |= 1 << n;
                        }
                    }
                    ac.check()?;
                    mcu.dc_only = dc_only_bits;
                }
            }
        }
        scope.spawn(move |_| {
            for mcu in &mut mcu_list {
                for (n, block) in mcu.samples[..per_mcu].iter_mut().enumerate() {
                    idct(block, mcu.row_masks[n], mcu.dc_only & (1 << n) != 0);
                }
                if let Err(err) = render_mcu_into(
                    &mcu.samples,
                    [usize::from(mcu.x0), usize::from(mcu.y0)],
                    y_start,
                    [w, h],
                    alpha,
                    band_dst,
                ) {
                    *band_err = Err(err);
                    return;
                }
            }
        });
    }
    Ok(())
}

/// Streams a masked 24-bit JBPD decode into a caller-owned flat [`DecodeScope`] and
/// pre-allocated pixel buffer (`expected_dims.0 * expected_dims.1 * 4` bytes).
/// Used by CMV9 cold open to overlap static-base and frame-0 entropy + IDCT in one pool.
pub(crate) fn decode_masked_in_scope<'scope, 'env: 'scope>(
    scope: &crate::host::image::DecodeScope<'scope, 'env>,
    data: &[u8],
    mask: &[u8],
    static_blocks: bool,
    expected_dims: (u32, u32),
    pixels: &'env mut [u8],
    band_errors: &'env mut [Result<(), FormatError>],
) -> Result<(), FormatError> {
    let base_dims = (!static_blocks).then_some(expected_dims);
    let mut parsed = parse_jbpd(
        data,
        Some(MaskedDecode {
            mask,
            static_blocks,
            base_dims,
        }),
        false,
    )?;
    if (parsed.w as u32, parsed.h as u32) != expected_dims {
        return Err(FormatError("CMV9 static image dimensions differ"));
    }
    debug_assert_eq!(pixels.len(), parsed.w * parsed.h * 4);
    debug_assert!(band_errors.len() >= parsed.rows);
    stream_tile_rows_in_scope(
        scope,
        &mut parsed,
        Some((mask, static_blocks)),
        false,
        pixels,
        band_errors,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fused_dc_and_ac_tables_match_naive_tree_decoder() {
        // Highly skewed weights force deep codes (depth > AC_BITS = 11) alongside short codes.
        let mut weights = [0u32; 16];
        weights[0] = 50_000;
        weights[1] = 25_000;
        weights[15] = 15_000;
        let mut w = 8_000u32;
        for slot in &mut weights[2..15] {
            *slot = w.max(1);
            w /= 2;
        }
        let mut freq_bytes = Vec::with_capacity(64);
        for val in weights {
            freq_bytes.extend_from_slice(&val.to_le_bytes());
        }
        let tree_dc = Tree::new(&freq_bytes).unwrap();
        let tree_ac = Tree::new(&freq_bytes).unwrap();
        let ref_children = tree_dc.children;
        let runs: [u8; 16] = std::array::from_fn(|i| (i as u8).min(5));
        let dc_table = DcTable::new(tree_dc);
        let ac_table = AcTable::new(tree_ac, runs);

        // Deterministic bitstream covering fused, slow-coeff, slow-run, and >11-bit walk paths.
        let stream: Vec<u8> = (0..512u32)
            .map(|i| ((i.wrapping_mul(1103515245).wrapping_add(12345)) >> 16) as u8)
            .collect();

        // Bit-by-bit reference reader (LSB-first per byte).
        let read_bit = |bit_pos: &mut usize| -> u32 {
            let idx = *bit_pos;
            *bit_pos += 1;
            let byte = stream.get(idx / 8).copied().unwrap_or(0);
            u32::from((byte >> (idx % 8)) & 1)
        };
        let ref_symbol = |bit_pos: &mut usize| -> usize {
            let mut node = 30usize;
            while node >= 16 {
                node = usize::from(ref_children[node][read_bit(bit_pos) as usize]);
            }
            node
        };
        let ref_signed = |bit_pos: &mut usize, n: usize| -> i16 {
            if n == 0 {
                return 0;
            }
            let mut v = 0u32;
            for _ in 0..n {
                v = (v << 1) | read_bit(bit_pos);
            }
            let half = 1u32 << (n - 1);
            if v < half {
                (v as i32 - (1i32 << n) + 1) as i16
            } else {
                v as i16
            }
        };

        // 1. Verify DcTable across 300 symbols.
        let mut dc_bits = Bits::new(&stream);
        let mut ref_pos = 0usize;
        for step in 0..300 {
            let actual = dc_table.decode(&mut dc_bits);
            let sym = ref_symbol(&mut ref_pos);
            let expected = ref_signed(&mut ref_pos, sym);
            assert_eq!(actual, expected, "DC mismatch at step {step}");
        }
        assert!(dc_bits.check().is_ok());

        // 2. Verify AcTable + decode_ac_block across 40 blocks.
        let q = [1u8; 64];
        let mut ac_bits = Bits::new(&stream);
        let mut ref_pos = 0usize;
        for blk in 0..40 {
            let mut actual_block = [0i16; 64];
            let actual_res = decode_ac_block(&mut ac_bits, &ac_table, &q, &mut actual_block);

            let mut expected_block = [0i16; 64];
            let mut expected_row_mask = 1u8;
            let mut expected_dc_only = true;
            let mut pos = 1usize;
            let mut expected_err = false;
            while pos < 64 {
                let sym = ref_symbol(&mut ref_pos);
                if sym == 15 {
                    break;
                }
                if sym == 0 {
                    let mut ones = 0usize;
                    while ones < 16 && read_bit(&mut ref_pos) == 1 {
                        ones += 1;
                    }
                    if ones == 16 {
                        expected_err = true;
                        break;
                    }
                    pos += usize::from(runs[ones]) + 1;
                    if pos > 64 {
                        expected_err = true;
                        break;
                    }
                } else {
                    let at = ORDER[pos];
                    let coeff = ref_signed(&mut ref_pos, sym);
                    expected_block[at] = coeff;
                    expected_row_mask |= 1 << (at >> 3);
                    if coeff != 0 {
                        expected_dc_only = false;
                    }
                    pos += 1;
                }
            }
            if expected_err {
                assert!(actual_res.is_err(), "expected error at block {blk}");
                break;
            }
            let (rm, dco) = actual_res.expect("valid block");
            assert_eq!(actual_block, expected_block, "AC block mismatch at {blk}");
            assert_eq!(rm, expected_row_mask, "row_mask mismatch at {blk}");
            assert_eq!(dco, expected_dc_only, "dc_only mismatch at {blk}");
        }

        // 3. Verify max run length (`runs[i] == 255` -> advance 256) and EOF truncation inside a fused token.
        let max_runs = [255u8; 16];
        let max_ac = AcTable::new(Tree::new(&freq_bytes).unwrap(), max_runs);
        // Zero-padded 1-byte stream with weight[0] highest starts with a zero-run of advance 256 (> 64).
        let mut trunc_bits = Bits::new(&[]);
        let mut trunc_block = [0i16; 64];
        let err = decode_ac_block(&mut trunc_bits, &max_ac, &q, &mut trunc_block).unwrap_err();
        assert_eq!(err, FormatError("JBP bitstream truncated"));
        let mut overrun_bits = Bits::new(&[0u8; 4]);
        let mut overrun_block = [0i16; 64];
        let err = decode_ac_block(&mut overrun_bits, &max_ac, &q, &mut overrun_block).unwrap_err();
        assert_eq!(err, FormatError("JBPD zero run outside block"));
    }

    #[test]
    fn msb_bits_signed_matches_lsb_bit_reversal_across_refill_paths() {
        for n in 1u8..=16 {
            let step = if n <= 11 { 1u32 } else { 13u32 };
            let limit = 1u32 << n;
            let mut raw = 0u32;
            while raw < limit {
                // Exercise both the cold <8-byte tail refill and the fast 8-byte refill path.
                let short = [(raw & 0xff) as u8, ((raw >> 8) & 0xff) as u8, 0, 0];
                let mut long = [0u8; 16];
                long[0] = short[0];
                long[1] = short[1];
                let expected = {
                    let rev = raw.reverse_bits() >> (32 - n);
                    let half = 1u32 << (n - 1);
                    if rev < half {
                        (rev as i32 - (1i32 << n) + 1) as i16
                    } else {
                        rev as i16
                    }
                };
                let mut bits_short = Bits::new(&short);
                assert_eq!(
                    bits_short.signed_unchecked(usize::from(n)),
                    expected,
                    "short mismatch for n={n}, raw={raw:#x}"
                );
                let mut bits_long = Bits::new(&long);
                assert_eq!(
                    bits_long.signed_unchecked(usize::from(n)),
                    expected,
                    "long mismatch for n={n}, raw={raw:#x}"
                );
                raw += step;
            }
        }
        // Verify unaligned refill across multiple 64-bit refills and into EOF tail.
        let stream: Vec<u8> = (0..37u8)
            .map(|i| i.wrapping_mul(73).wrapping_add(19))
            .collect();
        let mut bits = Bits::new(&stream);
        let mut bit_pos = 0usize;
        for step in 0..40 {
            let width = (step % 15) + 1;
            let mut v = 0u32;
            for k in 0..width {
                let idx = bit_pos + k;
                let bit = (stream[idx / 8] >> (idx % 8)) & 1;
                v = (v << 1) | u32::from(bit);
            }
            let half = 1u32 << (width - 1);
            let expected = if v < half {
                (v as i32 - (1i32 << width) + 1) as i16
            } else {
                v as i16
            };
            bits.ensure(32);
            assert_eq!(
                bits.signed_ready(width),
                expected,
                "step={step} bit_pos={bit_pos}"
            );
            bit_pos += width;
        }
        assert!(bits.check().is_ok());
    }

    #[test]
    fn jbpd_idct_simd_matches_scalar_bit_for_bit() {
        let mut seed = 0xfeed_face_1122_3344u64;
        let mut next = || -> i16 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as i16
        };
        // Explicitly test `rows == 0` and `rows == 1` across saturating extremes near
        // `i16::MAX` / `i16::MIN` as well as randomized masks.
        for (rows, row0) in [
            (0u8, [0i16; 8]),
            (
                1u8,
                [32735, 32736, 32737, 32766, 32767, -32768, -32767, -32736],
            ),
            (1u8, [4095, 4096, 4097, -4096, -4095, 32767, -32768, 0]),
        ] {
            let mut block = [0i16; 64];
            block[..8].copy_from_slice(&row0);
            let mut actual = block;
            let mut expected = block;
            idct(&mut actual, rows, false);
            idct_scalar(&mut expected, rows);
            assert_eq!(actual, expected, "jbpd idct edge mismatch rows={rows:#x}");
        }
        for case in 0..256u16 {
            let rows = match case {
                0 => 1u8,
                1 => 0xff,
                _ => ((case as u8).wrapping_mul(37)) | 1,
            };
            let mut block = [0i16; 64];
            for r in 0..8 {
                if rows & (1 << r) != 0 {
                    for c in 0..8 {
                        block[r * 8 + c] = match case {
                            1 => {
                                if (r + c) % 2 == 0 {
                                    i16::MAX
                                } else {
                                    i16::MIN
                                }
                            }
                            _ => next(),
                        };
                    }
                }
            }
            let mut actual = block;
            let mut expected = block;
            idct(&mut actual, rows, false);
            idct_scalar(&mut expected, rows);
            assert_eq!(
                actual, expected,
                "jbpd idct mismatch on case {case} rows={rows:#x}"
            );
        }
    }

    #[test]
    fn tree_new_matches_sort_reference_and_render_mcu_handles_interior_and_edges() {
        // Verify zero-alloc Tree::new matches the original Vec+sort_by_key tie-breaking.
        let ref_tree = |bytes: &[u8]| -> Vec<[usize; 2]> {
            let mut weights = Vec::with_capacity(31);
            for &c in bytes.as_chunks::<4>().0 {
                weights.push(u32::from_le_bytes(c));
            }
            let mut active = vec![true; 16];
            let mut children = vec![[0usize; 2]; 16];
            for _ in 0..15 {
                let mut order: Vec<usize> = (0..weights.len()).filter(|&i| active[i]).collect();
                order.sort_by_key(|&i| (weights[i], i));
                let (a, b) = (order[0], order[1]);
                active[a] = false;
                active[b] = false;
                weights.push(weights[a].wrapping_add(weights[b]));
                active.push(true);
                children.push([a, b]);
            }
            children
        };
        let cases: [[u32; 16]; 4] = [
            [1; 16],
            [0, 0, 5, 5, 1, 1, 9, 2, 2, 0, 3, 3, 7, 7, 4, 4],
            std::array::from_fn(|i| 1u32 << i),
            [
                u32::MAX / 4,
                1,
                2,
                3,
                4,
                5,
                6,
                7,
                8,
                9,
                10,
                11,
                12,
                13,
                14,
                15,
            ],
        ];
        for weights in cases {
            let mut raw = [0u8; 64];
            for (dst, w) in raw.as_chunks_mut::<4>().0.iter_mut().zip(weights) {
                *dst = w.to_le_bytes();
            }
            let tree = Tree::new(&raw).unwrap();
            let expected = ref_tree(&raw);
            for i in 16..31 {
                assert_eq!(
                    [
                        usize::from(tree.children[i][0]),
                        usize::from(tree.children[i][1])
                    ],
                    expected[i],
                    "node {i} mismatch for weights={weights:?}"
                );
            }
        }

        // Verify render_mcu_into direct 64B interior path and clipped right/bottom edge paths.
        let mut samples = [[0i16; 64]; 10];
        for (b, block) in samples.iter_mut().enumerate() {
            for (k, v) in block.iter_mut().enumerate() {
                *v = if !(4..6).contains(&b) {
                    ((b * 23 + k * 7) % 256) as i16
                } else {
                    (((b * 31 + k * 13) % 256) as i16) - 128
                };
            }
        }
        for (w, h, mx, my, alpha) in [
            (32, 32, 0, 0, false),
            (32, 32, 16, 16, true),
            (25, 19, 16, 0, false),
            (25, 19, 0, 16, false),
            (25, 19, 16, 16, true),
        ] {
            let mut actual = vec![0xabu8; w * h * 4];
            render_mcu_into(&samples, [mx, my], 0, [w, h], alpha, &mut actual).unwrap();
            let mut expected = vec![0xabu8; w * h * 4];
            let bh = (h - my).min(16);
            let bw = (w - mx).min(16);
            for y in 0..bh {
                let luma_top = (y >> 3) * 2;
                let luma_off = (y & 7) * 8;
                let chroma_off = (y >> 1) * 8;
                let mut luma = [0i16; 16];
                luma[..8].copy_from_slice(&samples[luma_top][luma_off..luma_off + 8]);
                luma[8..].copy_from_slice(&samples[luma_top + 1][luma_off..luma_off + 8]);
                let cb: &[i16; 8] = samples[4][chroma_off..chroma_off + 8].try_into().unwrap();
                let cr: &[i16; 8] = samples[5][chroma_off..chroma_off + 8].try_into().unwrap();
                let mut row = [0u8; 64];
                crate::format::jbp1::ycbcr_row_to_rgba::<false>(&luma, cb, cr, &mut row);
                if alpha {
                    for x in 0..bw {
                        row[x * 4 + 3] =
                            alpha_sample(samples[6 + luma_top + (x >> 3)][luma_off + (x & 7)])
                                .unwrap();
                    }
                }
                let at = ((my + y) * w + mx) * 4;
                expected[at..at + bw * 4].copy_from_slice(&row[..bw * 4]);
            }
            assert_eq!(
                actual, expected,
                "w={w} h={h} mx={mx} my={my} alpha={alpha}"
            );
        }
    }

    #[test]
    fn jbpe_alpha_render_clamps_and_rejects_exact_boundaries() {
        let mut samples = [[0i16; 64]; 10];
        // Populate out-of-JBP1-range RGB samples (< -256 and > 511) to confirm JBPE's alpha
        // path clamps RGB without rejecting (`CHECK_BOUNDS = false`), checking only alpha.
        samples[0][..8].copy_from_slice(&[-600, -300, -1, 0, 255, 512, 800, 1024]);
        samples[1][..8].copy_from_slice(&[900, 600, 300, 128, -500, -257, 512, 700]);
        samples[4][..8].copy_from_slice(&[-200, 200, -150, 150, 100, -100, 250, -250]);
        samples[5][..8].copy_from_slice(&[200, -200, 150, -150, -100, 100, -250, 250]);
        let valid: [i16; 16] = [
            -128, -127, -1, 0, 1, 127, 128, 254, 255, 256, 300, 382, 383, 64, 192, -64,
        ];
        samples[6][..8].copy_from_slice(&valid[..8]);
        samples[7][..8].copy_from_slice(&valid[8..]);
        let mut out = vec![0u8; 16 * 16 * 4];
        render_mcu_into(&samples, [0, 0], 0, [16, 16], true, &mut out).unwrap();
        let mut expected_rgb = [0u8; 64];
        let mut luma = [0i16; 16];
        luma[..8].copy_from_slice(&samples[0][..8]);
        luma[8..].copy_from_slice(&samples[1][..8]);
        let cb: &[i16; 8] = samples[4][..8].try_into().unwrap();
        let cr: &[i16; 8] = samples[5][..8].try_into().unwrap();
        crate::format::jbp1::ycbcr_row_to_rgba::<false>(&luma, cb, cr, &mut expected_rgb);
        for (x, &v) in valid.iter().enumerate() {
            assert_eq!(
                &out[x * 4..x * 4 + 3],
                &expected_rgb[x * 4..x * 4 + 3],
                "rgb mismatch at x={x}"
            );
            assert_eq!(out[x * 4 + 3], v.clamp(0, 255) as u8, "x={x} v={v}");
        }
        for (lane, bad) in [
            (0usize, -129i16),
            (7, i16::MIN),
            (8, 384),
            (15, i16::MAX),
            (3, 384),
            (12, -129),
        ] {
            let mut bad_samples = samples;
            bad_samples[6 + (lane >> 3)][lane & 7] = bad;
            assert!(
                render_mcu_into(&bad_samples, [0, 0], 0, [16, 16], true, &mut out).is_err(),
                "lane={lane} bad={bad} must fail"
            );
        }
    }
}
