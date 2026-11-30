//! JBP1 image decoding used by PB3B image types 2 and 3.
//!
//! Use [`crate::format::pb3::decode`] for a complete PB3B resource. This module exposes the
//! underlying bounded decoder; its entropy coding is shared with [`crate::format::jbpd`].

// Hash-bound decoder: 0x1400a0ad0 (header), 0x1400b4020 (trees, streams, MCU
// layout), 0x1400b3c80 (dequantization and integer IDCT), and the 768-byte table
// at 0x1400e47b0 (color clamp).
use crate::{
    FormatError, MAX_PAYLOAD,
    format::jbpd::{
        AC_TAG_COEFF, AC_TAG_EOB, AC_TAG_MASK, AC_TAG_RUN, AcSlow, AcTable, Bits, DcTable, ORDER,
        Tree, word,
    },
    host::image::DecodeThreads,
};

const AC_COL_MASK: [u8; 64] = {
    let mut out = [0u8; 64];
    let mut i = 0;
    while i < 64 {
        let at = ORDER[i];
        out[i] = if at >= 8 { 1u8 << (at & 7) } else { 0 };
        i += 1;
    }
    out
};

/// The only flags met in this game: 4:2:0 (bits 28-29 = 1), explicit quantizers (bit 27).
const FLAGS: u32 = 0x58c0_0002;

/// Decoded opaque JBP1 image samples before any PB3 alpha plane is applied.
///
/// Decoding covers MCU-aligned dimensions rounded up to multiples of 16, discarding padding pixels.
// Mode 1 MCU alignment matches 0x1400a0ad0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jbp1 {
    /// Image width in pixels.
    // Header +16.
    pub width: u16,
    /// Image height in pixels.
    // Header +18.
    pub height: u16,
    /// Opaque RGBA, top-down, `width` x `height`.
    pub rgba: Vec<u8>,
}

/// `(c * v) >> 16` with the 32-bit wrapping multiply and arithmetic shift of the original.
#[cfg(any(
    test,
    not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))
))]
#[inline(always)]
fn scale(c: i32, v: i32) -> i32 {
    c.wrapping_mul(v) >> 16
}

/// The odd half shared by both IDCT passes, from inputs 1, 3, 5, 7.
#[cfg(any(
    test,
    not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))
))]
#[inline(always)]
fn odd(x1: i32, x3: i32, x5: i32, x7: i32) -> [i32; 4] {
    let a = scale(77062, x5.wrapping_add(x1).wrapping_add(x7).wrapping_add(x3));
    let b = a.wrapping_add(scale(-25570, x5.wrapping_add(x1)));
    let c = a.wrapping_add(scale(-128553, x7.wrapping_add(x3)));
    let d = scale(-167963, x5.wrapping_add(x3));
    let e = scale(-58980, x7.wrapping_add(x1));
    [
        e.wrapping_add(b).wrapping_add(scale(98390, x1)),
        d.wrapping_add(c).wrapping_add(scale(201373, x3)),
        d.wrapping_add(b).wrapping_add(scale(134553, x5)),
        c.wrapping_add(e).wrapping_add(scale(19571, x7)),
    ]
}

/// The even half: [x0+x4 ± t2, x0-x4 ± t6] from inputs 0, 2, 4, 6.
#[cfg(any(
    test,
    not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))
))]
#[inline(always)]
fn even(x0: i32, x2: i32, x4: i32, x6: i32) -> [i32; 4] {
    let z = scale(35467, x2.wrapping_add(x6));
    let t2 = z.wrapping_add(scale(50159, x2));
    let t6 = z.wrapping_add(scale(-121094, x6));
    let sum = x0.wrapping_add(x4);
    let diff = x0.wrapping_sub(x4);
    [
        sum.wrapping_add(t2),
        diff.wrapping_add(t6),
        diff.wrapping_sub(t6),
        sum.wrapping_sub(t2),
    ]
}

/// 0x1400b3c80: columns first, multiplying each coefficient by the natural-order quantizer
/// into 32 bits (a column whose rows 1..7 are zero is filled with the 16-bit product of row
/// 0); rows second, shifting right by 3. Every intermediate is 32-bit wrapping and only the
/// stored results are truncated to 16 bits. No rounding or level shift happens here.
#[inline(always)]
fn idct(block: &mut [i16; 64], quant: &[u8; 64], dc_only: bool, ac_cols: u8) {
    if dc_only {
        // Column 0 becomes the 16-bit product and the others zero; each row is then
        // [v, 0, ..] and its pass yields v in every column before the shift.
        let value = i32::from(block[0]).wrapping_mul(i32::from(quant[0])) as i16;
        block.fill((i32::from(value) >> 3) as i16);
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified above; fixed-size 64-element arrays.
        #[allow(unsafe_code)]
        unsafe {
            idct_avx2(block, quant, ac_cols);
        }
        return;
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    {
        // SAFETY: NEON is baseline on AArch64; fixed-size 64-element arrays.
        #[allow(unsafe_code)]
        unsafe {
            idct_neon(block, quant, ac_cols);
        }
    }
    #[cfg(not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    )))]
    idct_scalar(block, quant, ac_cols);
}

#[cfg(any(
    test,
    not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))
))]
fn idct_scalar(block: &mut [i16; 64], quant: &[u8; 64], ac_cols: u8) {
    for c in 0..8 {
        if ac_cols & (1 << c) == 0 {
            let value = i32::from(block[c]).wrapping_mul(i32::from(quant[c])) as i16;
            block[c] = value;
            block[8 + c] = value;
            block[16 + c] = value;
            block[24 + c] = value;
            block[32 + c] = value;
            block[40 + c] = value;
            block[48 + c] = value;
            block[56 + c] = value;
            continue;
        }
        let x0 = i32::from(block[c]).wrapping_mul(i32::from(quant[c]));
        let x1 = i32::from(block[8 + c]).wrapping_mul(i32::from(quant[8 + c]));
        let x2 = i32::from(block[16 + c]).wrapping_mul(i32::from(quant[16 + c]));
        let x3 = i32::from(block[24 + c]).wrapping_mul(i32::from(quant[24 + c]));
        let x4 = i32::from(block[32 + c]).wrapping_mul(i32::from(quant[32 + c]));
        let x5 = i32::from(block[40 + c]).wrapping_mul(i32::from(quant[40 + c]));
        let x6 = i32::from(block[48 + c]).wrapping_mul(i32::from(quant[48 + c]));
        let x7 = i32::from(block[56 + c]).wrapping_mul(i32::from(quant[56 + c]));
        let [e0, e1, e2, e3] = even(x0, x2, x4, x6);
        let [o0, o1, o2, o3] = odd(x1, x3, x5, x7);
        block[c] = e0.wrapping_add(o0) as i16;
        block[8 + c] = e1.wrapping_add(o1) as i16;
        block[16 + c] = e2.wrapping_add(o2) as i16;
        block[24 + c] = e3.wrapping_add(o3) as i16;
        block[32 + c] = e3.wrapping_sub(o3) as i16;
        block[40 + c] = e2.wrapping_sub(o2) as i16;
        block[48 + c] = e1.wrapping_sub(o1) as i16;
        block[56 + c] = e0.wrapping_sub(o0) as i16;
    }
    for r in 0..8 {
        let base = r * 8;
        let [e0, e1, e2, e3] = even(
            i32::from(block[base]),
            i32::from(block[base + 2]),
            i32::from(block[base + 4]),
            i32::from(block[base + 6]),
        );
        let [o0, o1, o2, o3] = odd(
            i32::from(block[base + 1]),
            i32::from(block[base + 3]),
            i32::from(block[base + 5]),
            i32::from(block[base + 7]),
        );
        block[base] = (e0.wrapping_add(o0) >> 3) as i16;
        block[base + 1] = (e1.wrapping_add(o1) >> 3) as i16;
        block[base + 2] = (e2.wrapping_add(o2) >> 3) as i16;
        block[base + 3] = (e3.wrapping_add(o3) >> 3) as i16;
        block[base + 4] = (e3.wrapping_sub(o3) >> 3) as i16;
        block[base + 5] = (e2.wrapping_sub(o2) >> 3) as i16;
        block[base + 6] = (e1.wrapping_sub(o1) >> 3) as i16;
        block[base + 7] = (e0.wrapping_sub(o0) >> 3) as i16;
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn idct_avx2(block: &mut [i16; 64], quant: &[u8; 64], ac_cols: u8) {
    use std::arch::x86_64::*;

    #[inline(always)]
    unsafe fn scale_v(c: i32, v: __m256i) -> __m256i {
        // SAFETY: AVX2 enabled by caller.
        unsafe { _mm256_srai_epi32::<16>(_mm256_mullo_epi32(_mm256_set1_epi32(c), v)) }
    }

    #[inline(always)]
    unsafe fn even_v(x0: __m256i, x2: __m256i, x4: __m256i, x6: __m256i) -> [__m256i; 4] {
        // SAFETY: AVX2 enabled by caller.
        unsafe {
            let z = scale_v(35467, _mm256_add_epi32(x2, x6));
            let t2 = _mm256_add_epi32(z, scale_v(50159, x2));
            let t6 = _mm256_add_epi32(z, scale_v(-121094, x6));
            let sum = _mm256_add_epi32(x0, x4);
            let diff = _mm256_sub_epi32(x0, x4);
            [
                _mm256_add_epi32(sum, t2),
                _mm256_add_epi32(diff, t6),
                _mm256_sub_epi32(diff, t6),
                _mm256_sub_epi32(sum, t2),
            ]
        }
    }

    #[inline(always)]
    unsafe fn odd_v(x1: __m256i, x3: __m256i, x5: __m256i, x7: __m256i) -> [__m256i; 4] {
        // SAFETY: AVX2 enabled by caller.
        unsafe {
            let x51 = _mm256_add_epi32(x5, x1);
            let x73 = _mm256_add_epi32(x7, x3);
            let a = scale_v(77062, _mm256_add_epi32(x51, x73));
            let b = _mm256_add_epi32(a, scale_v(-25570, x51));
            let c = _mm256_add_epi32(a, scale_v(-128553, x73));
            let d = scale_v(-167963, _mm256_add_epi32(x5, x3));
            let e = scale_v(-58980, _mm256_add_epi32(x7, x1));
            [
                _mm256_add_epi32(_mm256_add_epi32(e, b), scale_v(98390, x1)),
                _mm256_add_epi32(_mm256_add_epi32(d, c), scale_v(201373, x3)),
                _mm256_add_epi32(_mm256_add_epi32(d, b), scale_v(134553, x5)),
                _mm256_add_epi32(_mm256_add_epi32(c, e), scale_v(19571, x7)),
            ]
        }
    }

    #[inline(always)]
    unsafe fn transpose_8x8(r: [__m256i; 8]) -> [__m256i; 8] {
        // SAFETY: AVX2 enabled by caller.
        unsafe {
            let t0 = _mm256_unpacklo_epi32(r[0], r[1]);
            let t1 = _mm256_unpackhi_epi32(r[0], r[1]);
            let t2 = _mm256_unpacklo_epi32(r[2], r[3]);
            let t3 = _mm256_unpackhi_epi32(r[2], r[3]);
            let t4 = _mm256_unpacklo_epi32(r[4], r[5]);
            let t5 = _mm256_unpackhi_epi32(r[4], r[5]);
            let t6 = _mm256_unpacklo_epi32(r[6], r[7]);
            let t7 = _mm256_unpackhi_epi32(r[6], r[7]);

            let s0 = _mm256_unpacklo_epi64(t0, t2);
            let s1 = _mm256_unpackhi_epi64(t0, t2);
            let s2 = _mm256_unpacklo_epi64(t1, t3);
            let s3 = _mm256_unpackhi_epi64(t1, t3);
            let s4 = _mm256_unpacklo_epi64(t4, t6);
            let s5 = _mm256_unpackhi_epi64(t4, t6);
            let s6 = _mm256_unpacklo_epi64(t5, t7);
            let s7 = _mm256_unpackhi_epi64(t5, t7);

            [
                _mm256_permute2x128_si256::<0x20>(s0, s4),
                _mm256_permute2x128_si256::<0x20>(s1, s5),
                _mm256_permute2x128_si256::<0x20>(s2, s6),
                _mm256_permute2x128_si256::<0x20>(s3, s7),
                _mm256_permute2x128_si256::<0x31>(s0, s4),
                _mm256_permute2x128_si256::<0x31>(s1, s5),
                _mm256_permute2x128_si256::<0x31>(s2, s6),
                _mm256_permute2x128_si256::<0x31>(s3, s7),
            ]
        }
    }

    #[inline(always)]
    unsafe fn wrap_i16_in_i32(v: __m256i) -> __m256i {
        // SAFETY: AVX2 enabled by caller.
        unsafe { _mm256_srai_epi32::<16>(_mm256_slli_epi32::<16>(v)) }
    }

    // SAFETY: `block` has 64 `i16`s and `quant` has 64 `u8`s (8 rows of 8).
    unsafe {
        let bp = block.as_ptr();
        let qp = quant.as_ptr();
        let load_dequant = |r: usize| -> __m256i {
            let b = _mm256_cvtepi16_epi32(_mm_loadu_si128(bp.add(r * 8).cast::<__m128i>()));
            let q = _mm256_cvtepu8_epi32(_mm_loadl_epi64(qp.add(r * 8).cast::<__m128i>()));
            _mm256_mullo_epi32(b, q)
        };
        let col_rows: [__m256i; 8] = if ac_cols == 0 {
            let v0 = wrap_i16_in_i32(load_dequant(0));
            [v0; 8]
        } else {
            let x0 = load_dequant(0);
            let x1 = load_dequant(1);
            let x2 = load_dequant(2);
            let x3 = load_dequant(3);
            let x4 = load_dequant(4);
            let x5 = load_dequant(5);
            let x6 = load_dequant(6);
            let x7 = load_dequant(7);
            let [e0, e1, e2, e3] = even_v(x0, x2, x4, x6);
            let [o0, o1, o2, o3] = odd_v(x1, x3, x5, x7);
            [
                wrap_i16_in_i32(_mm256_add_epi32(e0, o0)),
                wrap_i16_in_i32(_mm256_add_epi32(e1, o1)),
                wrap_i16_in_i32(_mm256_add_epi32(e2, o2)),
                wrap_i16_in_i32(_mm256_add_epi32(e3, o3)),
                wrap_i16_in_i32(_mm256_sub_epi32(e3, o3)),
                wrap_i16_in_i32(_mm256_sub_epi32(e2, o2)),
                wrap_i16_in_i32(_mm256_sub_epi32(e1, o1)),
                wrap_i16_in_i32(_mm256_sub_epi32(e0, o0)),
            ]
        };

        let c = transpose_8x8(col_rows);
        let [e0, e1, e2, e3] = even_v(c[0], c[2], c[4], c[6]);
        let [o0, o1, o2, o3] = odd_v(c[1], c[3], c[5], c[7]);
        let y = [
            _mm256_srai_epi32::<3>(_mm256_add_epi32(e0, o0)),
            _mm256_srai_epi32::<3>(_mm256_add_epi32(e1, o1)),
            _mm256_srai_epi32::<3>(_mm256_add_epi32(e2, o2)),
            _mm256_srai_epi32::<3>(_mm256_add_epi32(e3, o3)),
            _mm256_srai_epi32::<3>(_mm256_sub_epi32(e3, o3)),
            _mm256_srai_epi32::<3>(_mm256_sub_epi32(e2, o2)),
            _mm256_srai_epi32::<3>(_mm256_sub_epi32(e1, o1)),
            _mm256_srai_epi32::<3>(_mm256_sub_epi32(e0, o0)),
        ];
        let out_rows = transpose_8x8(y);
        // Extract exact low 16 bits of each i32 (wrapping cast `as i16`, never saturating).
        let pack_shuf = _mm256_setr_epi8(
            0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1, 0, 1, 4, 5, 8, 9, 12, 13, -1,
            -1, -1, -1, -1, -1, -1, -1,
        );
        let dst = block.as_mut_ptr();
        for (r, row) in out_rows.into_iter().enumerate() {
            let s = _mm256_shuffle_epi8(row, pack_shuf);
            let packed = _mm256_castsi256_si128(_mm256_permute4x64_epi64::<0xd8>(s));
            _mm_storeu_si128(dst.add(r * 8).cast::<__m128i>(), packed);
        }
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn idct_neon(block: &mut [i16; 64], quant: &[u8; 64], ac_cols: u8) {
    use std::arch::aarch64::*;

    #[inline(always)]
    unsafe fn scale_v(c: i32, v: int32x4_t) -> int32x4_t {
        // SAFETY: NEON baseline on AArch64.
        unsafe { vshrq_n_s32::<16>(vmulq_s32(vdupq_n_s32(c), v)) }
    }

    #[inline(always)]
    unsafe fn even_v(x0: int32x4_t, x2: int32x4_t, x4: int32x4_t, x6: int32x4_t) -> [int32x4_t; 4] {
        // SAFETY: NEON baseline on AArch64.
        unsafe {
            let z = scale_v(35467, vaddq_s32(x2, x6));
            let t2 = vaddq_s32(z, scale_v(50159, x2));
            let t6 = vaddq_s32(z, scale_v(-121094, x6));
            let sum = vaddq_s32(x0, x4);
            let diff = vsubq_s32(x0, x4);
            [
                vaddq_s32(sum, t2),
                vaddq_s32(diff, t6),
                vsubq_s32(diff, t6),
                vsubq_s32(sum, t2),
            ]
        }
    }

    #[inline(always)]
    unsafe fn odd_v(x1: int32x4_t, x3: int32x4_t, x5: int32x4_t, x7: int32x4_t) -> [int32x4_t; 4] {
        // SAFETY: NEON baseline on AArch64.
        unsafe {
            let x51 = vaddq_s32(x5, x1);
            let x73 = vaddq_s32(x7, x3);
            let a = scale_v(77062, vaddq_s32(x51, x73));
            let b = vaddq_s32(a, scale_v(-25570, x51));
            let c = vaddq_s32(a, scale_v(-128553, x73));
            let d = scale_v(-167963, vaddq_s32(x5, x3));
            let e = scale_v(-58980, vaddq_s32(x7, x1));
            [
                vaddq_s32(vaddq_s32(e, b), scale_v(98390, x1)),
                vaddq_s32(vaddq_s32(d, c), scale_v(201373, x3)),
                vaddq_s32(vaddq_s32(d, b), scale_v(134553, x5)),
                vaddq_s32(vaddq_s32(c, e), scale_v(19571, x7)),
            ]
        }
    }

    #[inline(always)]
    unsafe fn transpose_4x8_s16(r: [int16x8_t; 4]) -> [int16x8_t; 4] {
        // Self-inverse 4x8 <-> 8x4 16-bit transpose (8 instructions instead of two 32-bit 4x4s):
        // maps 4 rows `[r_i0..r_i7]` to 4 packed column pairs `[col_k | col_{k+4}]`, and vice versa.
        // SAFETY: NEON baseline on AArch64.
        unsafe {
            let a0 = vreinterpretq_s32_s16(vtrn1q_s16(r[0], r[1]));
            let a1 = vreinterpretq_s32_s16(vtrn2q_s16(r[0], r[1]));
            let a2 = vreinterpretq_s32_s16(vtrn1q_s16(r[2], r[3]));
            let a3 = vreinterpretq_s32_s16(vtrn2q_s16(r[2], r[3]));
            [
                vreinterpretq_s16_s32(vtrn1q_s32(a0, a2)),
                vreinterpretq_s16_s32(vtrn1q_s32(a1, a3)),
                vreinterpretq_s16_s32(vtrn2q_s32(a0, a2)),
                vreinterpretq_s16_s32(vtrn2q_s32(a1, a3)),
            ]
        }
    }

    #[inline(always)]
    unsafe fn row_pass_4(r: [int16x8_t; 4], dst: *mut i16) {
        // SAFETY: NEON baseline on AArch64; `dst` points to 32 writable `i16`s (4 rows of 8).
        unsafe {
            let [b0, b1, b2, b3] = transpose_4x8_s16(r);
            let [e0, e1, e2, e3] = even_v(
                vmovl_s16(vget_low_s16(b0)),
                vmovl_s16(vget_low_s16(b2)),
                vmovl_high_s16(b0),
                vmovl_high_s16(b2),
            );
            let [o0, o1, o2, o3] = odd_v(
                vmovl_s16(vget_low_s16(b1)),
                vmovl_s16(vget_low_s16(b3)),
                vmovl_high_s16(b1),
                vmovl_high_s16(b3),
            );
            let p0 = vshrn_high_n_s32::<3>(vshrn_n_s32::<3>(vaddq_s32(e0, o0)), vsubq_s32(e3, o3));
            let p1 = vshrn_high_n_s32::<3>(vshrn_n_s32::<3>(vaddq_s32(e1, o1)), vsubq_s32(e2, o2));
            let p2 = vshrn_high_n_s32::<3>(vshrn_n_s32::<3>(vaddq_s32(e2, o2)), vsubq_s32(e1, o1));
            let p3 = vshrn_high_n_s32::<3>(vshrn_n_s32::<3>(vaddq_s32(e3, o3)), vsubq_s32(e0, o0));
            let [out0, out1, out2, out3] = transpose_4x8_s16([p0, p1, p2, p3]);
            vst1q_s16(dst, out0);
            vst1q_s16(dst.add(8), out1);
            vst1q_s16(dst.add(16), out2);
            vst1q_s16(dst.add(24), out3);
        }
    }

    // SAFETY: `block` has 64 `i16`s and `quant` has 64 `u8`s (8 rows of 8).
    unsafe {
        // Column pass: pack all 8 transformed rows into 8 `int16x8_t` registers (half the
        // register footprint of separate 64-bit lo/hi halves) and keep everything register-
        // resident across passes. `vmovl_u8` produces lanes in 0..=255 (non-negative as `i16`),
        // so `vmull_s16` / `vmull_high_s16` multiplies `block * quant` into `int32x4_t` directly.
        let bp = block.as_ptr();
        let qp = quant.as_ptr();
        let b0_full = vld1q_s16(bp);
        let q0_full = vreinterpretq_s16_u16(vmovl_u8(vld1_u8(qp)));
        let d0_lo = vmull_s16(vget_low_s16(b0_full), vget_low_s16(q0_full));
        let d0_hi = vmull_high_s16(b0_full, q0_full);

        let col_lo: [int16x4_t; 8] = if ac_cols & 0x0f == 0 {
            [vmovn_s32(d0_lo); 8]
        } else {
            let load_lo = |r: usize| -> int32x4_t {
                let b = vld1_s16(bp.add(r * 8));
                let q = vget_low_s16(vreinterpretq_s16_u16(vmovl_u8(vld1_u8(qp.add(r * 8)))));
                vmull_s16(b, q)
            };
            let [e0, e1, e2, e3] = even_v(d0_lo, load_lo(2), load_lo(4), load_lo(6));
            let [o0, o1, o2, o3] = odd_v(load_lo(1), load_lo(3), load_lo(5), load_lo(7));
            [
                vmovn_s32(vaddq_s32(e0, o0)),
                vmovn_s32(vaddq_s32(e1, o1)),
                vmovn_s32(vaddq_s32(e2, o2)),
                vmovn_s32(vaddq_s32(e3, o3)),
                vmovn_s32(vsubq_s32(e3, o3)),
                vmovn_s32(vsubq_s32(e2, o2)),
                vmovn_s32(vsubq_s32(e1, o1)),
                vmovn_s32(vsubq_s32(e0, o0)),
            ]
        };

        let rows: [int16x8_t; 8] = if ac_cols & 0xf0 == 0 {
            let v0 = vmovn_s32(d0_hi);
            [
                vcombine_s16(col_lo[0], v0),
                vcombine_s16(col_lo[1], v0),
                vcombine_s16(col_lo[2], v0),
                vcombine_s16(col_lo[3], v0),
                vcombine_s16(col_lo[4], v0),
                vcombine_s16(col_lo[5], v0),
                vcombine_s16(col_lo[6], v0),
                vcombine_s16(col_lo[7], v0),
            ]
        } else {
            let load_hi = |r: usize| -> int32x4_t {
                let b = vld1q_s16(bp.add(r * 8));
                let q = vreinterpretq_s16_u16(vmovl_u8(vld1_u8(qp.add(r * 8))));
                vmull_high_s16(b, q)
            };
            let [e0, e1, e2, e3] = even_v(d0_hi, load_hi(2), load_hi(4), load_hi(6));
            let [o0, o1, o2, o3] = odd_v(load_hi(1), load_hi(3), load_hi(5), load_hi(7));
            [
                vmovn_high_s32(col_lo[0], vaddq_s32(e0, o0)),
                vmovn_high_s32(col_lo[1], vaddq_s32(e1, o1)),
                vmovn_high_s32(col_lo[2], vaddq_s32(e2, o2)),
                vmovn_high_s32(col_lo[3], vaddq_s32(e3, o3)),
                vmovn_high_s32(col_lo[4], vsubq_s32(e3, o3)),
                vmovn_high_s32(col_lo[5], vsubq_s32(e2, o2)),
                vmovn_high_s32(col_lo[6], vsubq_s32(e1, o1)),
                vmovn_high_s32(col_lo[7], vsubq_s32(e0, o0)),
            ]
        };

        // Row pass: 4 rows at a time directly from register-resident `rows`.
        let dst = block.as_mut_ptr();
        row_pass_4([rows[0], rows[1], rows[2], rows[3]], dst);
        row_pass_4([rows[4], rows[5], rows[6], rows[7]], dst.add(32));
    }
}

/// Converts 16 YCbCr 4:2:0 pixels (`luma[16]`, `cb[8]`, `cr[8]`) into 64 opaque RGBA bytes.
/// When `CHECK_BOUNDS` is true, returns `true` if any intermediate sample fell outside
/// the original JBP1 768-byte clamp table (`[-256, 511]`).
#[inline(always)]
pub(crate) fn ycbcr_row_to_rgba<const CHECK_BOUNDS: bool>(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    out: &mut [u8; 64],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified; fixed-size arrays.
        #[allow(unsafe_code)]
        return unsafe { ycbcr_row_to_rgba_avx2::<CHECK_BOUNDS>(luma, cb, cr, out) };
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    {
        // SAFETY: NEON is baseline on AArch64; fixed-size arrays.
        #[allow(unsafe_code)]
        return unsafe { ycbcr_row_to_rgba_neon::<CHECK_BOUNDS>(luma, cb, cr, out) };
    }
    #[cfg(not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    )))]
    ycbcr_row_to_rgba_scalar::<CHECK_BOUNDS>(luma, cb, cr, out)
}

#[cfg(any(
    test,
    not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))
))]
fn ycbcr_row_to_rgba_scalar<const CHECK_BOUNDS: bool>(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    out: &mut [u8; 64],
) -> bool {
    let mut tb_wide = [0i32; 16];
    let mut tg_wide = [0i32; 16];
    let mut tr_wide = [0i32; 16];
    for k in 0..8 {
        let cb_v = i32::from(cb[k]);
        let cr_v = i32::from(cr[k]);
        let tb = scale(116112, cb_v);
        let tg = scale(46784, cr_v)
            .wrapping_add(scale(22544, cb_v))
            .wrapping_neg();
        let tr = scale(91888, cr_v);
        tb_wide[k * 2] = tb;
        tb_wide[k * 2 + 1] = tb;
        tg_wide[k * 2] = tg;
        tg_wide[k * 2 + 1] = tg;
        tr_wide[k * 2] = tr;
        tr_wide[k * 2 + 1] = tr;
    }
    let mut words = [0u32; 16];
    let mut outside = 0u32;
    for x in 0..16 {
        let l = i32::from(luma[x]) + 128;
        let r = l.wrapping_add(tr_wide[x]);
        let g = l.wrapping_add(tg_wide[x]);
        let b = l.wrapping_add(tb_wide[x]);
        if CHECK_BOUNDS {
            outside |= u32::from((r + 256) as u32 >= 768)
                | u32::from((g + 256) as u32 >= 768)
                | u32::from((b + 256) as u32 >= 768);
        }
        let rc = r.clamp(0, 255) as u32;
        let gc = g.clamp(0, 255) as u32;
        let bc = b.clamp(0, 255) as u32;
        words[x] = rc | (gc << 8) | (bc << 16) | 0xff00_0000;
    }
    for (bytes, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *bytes = word.to_le_bytes();
    }
    outside != 0
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn ycbcr_row_to_rgba_avx2<const CHECK_BOUNDS: bool>(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    out: &mut [u8; 64],
) -> bool {
    use std::arch::x86_64::*;
    // SAFETY: AVX2 enabled by caller; fixed-size arrays.
    unsafe {
        let vcb = _mm256_cvtepi16_epi32(_mm_loadu_si128(cb.as_ptr().cast::<__m128i>()));
        let vcr = _mm256_cvtepi16_epi32(_mm_loadu_si128(cr.as_ptr().cast::<__m128i>()));
        let tb = _mm256_srai_epi32::<16>(_mm256_mullo_epi32(_mm256_set1_epi32(116112), vcb));
        let tg = _mm256_sub_epi32(
            _mm256_setzero_si256(),
            _mm256_add_epi32(
                _mm256_srai_epi32::<16>(_mm256_mullo_epi32(_mm256_set1_epi32(46784), vcr)),
                _mm256_srai_epi32::<16>(_mm256_mullo_epi32(_mm256_set1_epi32(22544), vcb)),
            ),
        );
        let tr = _mm256_srai_epi32::<16>(_mm256_mullo_epi32(_mm256_set1_epi32(91888), vcr));

        // Duplicate 8 chroma lanes [0..8] into [0,0,1,1,2,2,3,3] and [4,4,5,5,6,6,7,7].
        let dup_pair = |v: __m256i| -> (__m256i, __m256i) {
            let lo_in = _mm256_unpacklo_epi32(v, v); // [0,0,1,1 | 4,4,5,5]
            let hi_in = _mm256_unpackhi_epi32(v, v); // [2,2,3,3 | 6,6,7,7]
            (
                _mm256_permute2x128_si256::<0x20>(lo_in, hi_in),
                _mm256_permute2x128_si256::<0x31>(lo_in, hi_in),
            )
        };
        let (tr0, tr1) = dup_pair(tr);
        let (tg0, tg1) = dup_pair(tg);
        let (tb0, tb1) = dup_pair(tb);

        let c128 = _mm256_set1_epi32(128);
        let l0 = _mm256_add_epi32(
            _mm256_cvtepi16_epi32(_mm_loadu_si128(luma.as_ptr().cast::<__m128i>())),
            c128,
        );
        let l1 = _mm256_add_epi32(
            _mm256_cvtepi16_epi32(_mm_loadu_si128(luma.as_ptr().add(8).cast::<__m128i>())),
            c128,
        );

        let r0 = _mm256_add_epi32(l0, tr0);
        let g0 = _mm256_add_epi32(l0, tg0);
        let b0 = _mm256_add_epi32(l0, tb0);
        let r1 = _mm256_add_epi32(l1, tr1);
        let g1 = _mm256_add_epi32(l1, tg1);
        let b1 = _mm256_add_epi32(l1, tb1);

        if CHECK_BOUNDS {
            let lo_bound = _mm256_set1_epi32(-256);
            let hi_bound = _mm256_set1_epi32(511);
            let check = |v: __m256i| -> __m256i {
                _mm256_or_si256(
                    _mm256_cmpgt_epi32(lo_bound, v),
                    _mm256_cmpgt_epi32(v, hi_bound),
                )
            };
            let oob = _mm256_or_si256(
                _mm256_or_si256(_mm256_or_si256(check(r0), check(g0)), check(b0)),
                _mm256_or_si256(_mm256_or_si256(check(r1), check(g1)), check(b1)),
            );
            if _mm256_testz_si256(oob, oob) == 0 {
                return true;
            }
        }

        let zero = _mm256_setzero_si256();
        let c255 = _mm256_set1_epi32(255);
        let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
        let pack8 = |r: __m256i, g: __m256i, b: __m256i| -> __m256i {
            let rc = _mm256_min_epi32(_mm256_max_epi32(r, zero), c255);
            let gc = _mm256_min_epi32(_mm256_max_epi32(g, zero), c255);
            let bc = _mm256_min_epi32(_mm256_max_epi32(b, zero), c255);
            _mm256_or_si256(
                _mm256_or_si256(rc, _mm256_slli_epi32::<8>(gc)),
                _mm256_or_si256(_mm256_slli_epi32::<16>(bc), alpha),
            )
        };
        _mm256_storeu_si256(out.as_mut_ptr().cast::<__m256i>(), pack8(r0, g0, b0));
        _mm256_storeu_si256(
            out.as_mut_ptr().add(32).cast::<__m256i>(),
            pack8(r1, g1, b1),
        );
        false
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn ycbcr_row_to_rgba_neon<const CHECK_BOUNDS: bool>(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    out: &mut [u8; 64],
) -> bool {
    use std::arch::aarch64::vdupq_n_u8;
    // SAFETY: NEON baseline on AArch64; fixed-size arrays.
    unsafe { ycbcr_row_to_rgba_neon_with_alpha::<CHECK_BOUNDS>(luma, cb, cr, vdupq_n_u8(255), out) }
}

/// Converts 16 JBPE YCbCr 4:2:0 pixels together with 16 signed alpha samples (`-128..=383`)
/// directly into 64 RGBA bytes on AArch64 NEON, rejecting any alpha sample outside `-128..=383`.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[inline(always)]
pub(crate) fn ycbcr_row_to_rgba_alpha_neon(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    alpha_lo: &[i16; 8],
    alpha_hi: &[i16; 8],
    out: &mut [u8; 64],
) -> Result<(), FormatError> {
    // SAFETY: NEON is baseline on AArch64; all inputs and output are fixed-size arrays.
    #[allow(unsafe_code)]
    unsafe {
        ycbcr_row_to_rgba_alpha_neon_inner(luma, cb, cr, alpha_lo, alpha_hi, out)
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn ycbcr_row_to_rgba_alpha_neon_inner(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    alpha_lo: &[i16; 8],
    alpha_hi: &[i16; 8],
    out: &mut [u8; 64],
) -> Result<(), FormatError> {
    use std::arch::aarch64::*;
    // SAFETY: NEON baseline on AArch64; fixed-size arrays.
    unsafe {
        let a0 = vld1q_s16(alpha_lo.as_ptr());
        let a1 = vld1q_s16(alpha_hi.as_ptr());
        let lo_bound = vdupq_n_s16(-128);
        let hi_bound = vdupq_n_s16(383);
        let bad0 = vorrq_u16(vcltq_s16(a0, lo_bound), vcgtq_s16(a0, hi_bound));
        let bad1 = vorrq_u16(vcltq_s16(a1, lo_bound), vcgtq_s16(a1, hi_bound));
        if vmaxvq_u16(vorrq_u16(bad0, bad1)) != 0 {
            return Err(FormatError(
                "JBPE alpha sample outside the verified clamp table",
            ));
        }
        let alpha = vcombine_u8(vqmovun_s16(a0), vqmovun_s16(a1));
        ycbcr_row_to_rgba_neon_with_alpha::<false>(luma, cb, cr, alpha, out);
        Ok(())
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn ycbcr_row_to_rgba_neon_with_alpha<const CHECK_BOUNDS: bool>(
    luma: &[i16; 16],
    cb: &[i16; 8],
    cr: &[i16; 8],
    alpha: std::arch::aarch64::uint8x16_t,
    out: &mut [u8; 64],
) -> bool {
    use std::arch::aarch64::*;
    // SAFETY: NEON baseline on AArch64; fixed-size arrays.
    unsafe {
        let cb_raw = vld1q_s16(cb.as_ptr());
        let cr_raw = vld1q_s16(cr.as_ptr());
        let c_b = vdupq_n_s32(116112);
        let c_g1 = vdupq_n_s32(46784);
        let c_g2 = vdupq_n_s32(22544);
        let c_r = vdupq_n_s32(91888);
        let c128 = vdupq_n_s32(128);
        let lo_bound = vdupq_n_s32(-256);
        let hi_bound = vdupq_n_s32(511);
        let mut oob = vdupq_n_u32(0);

        let mut r_bytes = [vdup_n_u8(0); 2];
        let mut g_bytes = [vdup_n_u8(0); 2];
        let mut b_bytes = [vdup_n_u8(0); 2];

        for half in 0..2 {
            let vcb = if half == 0 {
                vmovl_s16(vget_low_s16(cb_raw))
            } else {
                vmovl_high_s16(cb_raw)
            };
            let vcr = if half == 0 {
                vmovl_s16(vget_low_s16(cr_raw))
            } else {
                vmovl_high_s16(cr_raw)
            };
            let tb = vshrq_n_s32::<16>(vmulq_s32(c_b, vcb));
            let tg = vnegq_s32(vaddq_s32(
                vshrq_n_s32::<16>(vmulq_s32(c_g1, vcr)),
                vshrq_n_s32::<16>(vmulq_s32(c_g2, vcb)),
            ));
            let tr = vshrq_n_s32::<16>(vmulq_s32(c_r, vcr));

            let tr_pair = vzipq_s32(tr, tr);
            let tg_pair = vzipq_s32(tg, tg);
            let tb_pair = vzipq_s32(tb, tb);
            let l_raw = vld1q_s16(luma.as_ptr().add(half * 8));
            let l0 = vaddq_s32(vmovl_s16(vget_low_s16(l_raw)), c128);
            let l1 = vaddq_s32(vmovl_high_s16(l_raw), c128);

            let r0 = vaddq_s32(l0, tr_pair.0);
            let g0 = vaddq_s32(l0, tg_pair.0);
            let b0 = vaddq_s32(l0, tb_pair.0);
            let r1 = vaddq_s32(l1, tr_pair.1);
            let g1 = vaddq_s32(l1, tg_pair.1);
            let b1 = vaddq_s32(l1, tb_pair.1);

            if CHECK_BOUNDS {
                let chk = |v: int32x4_t| vorrq_u32(vcltq_s32(v, lo_bound), vcgtq_s32(v, hi_bound));
                oob = vorrq_u32(
                    oob,
                    vorrq_u32(
                        vorrq_u32(vorrq_u32(chk(r0), chk(g0)), chk(b0)),
                        vorrq_u32(vorrq_u32(chk(r1), chk(g1)), chk(b1)),
                    ),
                );
            }
            let clamp8 = |v0: int32x4_t, v1: int32x4_t| -> uint8x8_t {
                vqmovun_s16(vcombine_s16(vqmovn_s32(v0), vqmovn_s32(v1)))
            };
            r_bytes[half] = clamp8(r0, r1);
            g_bytes[half] = clamp8(g0, g1);
            b_bytes[half] = clamp8(b0, b1);
        }
        if CHECK_BOUNDS && vmaxvq_u32(oob) != 0 {
            return true;
        }
        vst4q_u8(
            out.as_mut_ptr(),
            uint8x16x4_t(
                vcombine_u8(r_bytes[0], r_bytes[1]),
                vcombine_u8(g_bytes[0], g_bytes[1]),
                vcombine_u8(b_bytes[0], b_bytes[1]),
                alpha,
            ),
        );
        false
    }
}

#[derive(Clone)]
struct Jbp1Mcu {
    samples: [[i16; 64]; 6],
    dc_only: u8,
    ac_cols: [u8; 6],
}

impl Default for Jbp1Mcu {
    fn default() -> Self {
        Self {
            samples: [[0i16; 64]; 6],
            dc_only: 0,
            ac_cols: [0u8; 6],
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn render_jbp1_mcu_interior_avx2(
    samples: &[[i16; 64]; 6],
    mut row_at: usize,
    row_stride: usize,
    rgba: &mut [u8],
) -> bool {
    let mut outside = false;
    for y in 0..16 {
        let mut luma = [0i16; 16];
        let luma_row = (y & 7) * 8;
        let luma_top = (y >> 3) * 2;
        luma[..8].copy_from_slice(&samples[luma_top][luma_row..luma_row + 8]);
        luma[8..].copy_from_slice(&samples[luma_top + 1][luma_row..luma_row + 8]);
        let chroma_row = (y >> 1) * 8;
        let cb: &[i16; 8] = samples[4][chroma_row..chroma_row + 8].try_into().unwrap();
        let cr: &[i16; 8] = samples[5][chroma_row..chroma_row + 8].try_into().unwrap();
        let dst: &mut [u8; 64] = (&mut rgba[row_at..row_at + 64]).try_into().unwrap();
        // SAFETY: AVX2 enabled by caller; fixed-size arrays.
        outside |= unsafe { ycbcr_row_to_rgba_avx2::<true>(&luma, cb, cr, dst) };
        row_at += row_stride;
    }
    outside
}

#[inline(always)]
fn render_jbp1_mcu(
    samples: &[[i16; 64]; 6],
    mx: usize,
    my: usize,
    y_base: usize,
    stored_width: usize,
    stored_height: usize,
    rgba: &mut [u8],
) -> Result<(), FormatError> {
    let cols = (stored_width - mx * 16).min(16);
    let y0 = my * 16;
    if cols == 16 && y0 + 16 <= stored_height {
        let mut row_at = ((y0 - y_base) * stored_width + mx * 16) * 4;
        let row_stride = stored_width * 4;
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support verified once for the entire 16-row MCU.
            #[allow(unsafe_code)]
            let outside =
                unsafe { render_jbp1_mcu_interior_avx2(samples, row_at, row_stride, rgba) };
            if outside {
                return Err(FormatError("JBP1 sample outside the original clamp table"));
            }
            return Ok(());
        }
        for y in 0..16 {
            let mut luma = [0i16; 16];
            let luma_row = (y & 7) * 8;
            let luma_top = (y >> 3) * 2;
            luma[..8].copy_from_slice(&samples[luma_top][luma_row..luma_row + 8]);
            luma[8..].copy_from_slice(&samples[luma_top + 1][luma_row..luma_row + 8]);
            let chroma_row = (y >> 1) * 8;
            let cb: &[i16; 8] = samples[4][chroma_row..chroma_row + 8].try_into().unwrap();
            let cr: &[i16; 8] = samples[5][chroma_row..chroma_row + 8].try_into().unwrap();
            let dst: &mut [u8; 64] = (&mut rgba[row_at..row_at + 64]).try_into().unwrap();
            if ycbcr_row_to_rgba::<true>(&luma, cb, cr, dst) {
                return Err(FormatError("JBP1 sample outside the original clamp table"));
            }
            row_at += row_stride;
        }
        return Ok(());
    }
    for y in 0..16 {
        // The 0x1400e47b0 lookup is indexed by luma + 384 + a chroma term: 0..256
        // gives 0, 256..512 index - 256, 512..768 255. Outside it the original reads
        // neighbouring data, which is rejected.
        let mut luma = [0i16; 16];
        let luma_row = (y & 7) * 8;
        let luma_top = (y >> 3) * 2;
        luma[..8].copy_from_slice(&samples[luma_top][luma_row..luma_row + 8]);
        luma[8..].copy_from_slice(&samples[luma_top + 1][luma_row..luma_row + 8]);
        let chroma_row = (y >> 1) * 8;
        let cb: &[i16; 8] = samples[4][chroma_row..chroma_row + 8].try_into().unwrap();
        let cr: &[i16; 8] = samples[5][chroma_row..chroma_row + 8].try_into().unwrap();
        let mut out = [0u8; 64];
        if ycbcr_row_to_rgba::<true>(&luma, cb, cr, &mut out) {
            return Err(FormatError("JBP1 sample outside the original clamp table"));
        }
        // Padding samples still pass the clamp-table check above.
        let abs_y = y0 + y;
        if abs_y >= stored_height {
            continue;
        }
        let at = ((abs_y - y_base) * stored_width + mx * 16) * 4;
        if cols == 16 {
            rgba[at..at + 64].copy_from_slice(&out);
        } else {
            rgba[at..at + cols * 4].copy_from_slice(&out[..cols * 4]);
        }
    }
    Ok(())
}

#[inline(always)]
fn decode_ac_block(
    ac: &mut Bits<'_>,
    ac_table: &AcTable,
    block: &mut [i16; 64],
) -> Result<(bool, u8), FormatError> {
    let mut dc_only = true;
    let mut ac_cols = 0u8;
    let mut pos = 1;
    while pos < 64 {
        ac.ensure(32);
        let entry = ac_table.entry(ac.peek());
        match entry & AC_TAG_MASK {
            AC_TAG_COEFF => {
                ac.consume((entry & 0x3f) as u32);
                let at = ORDER[pos];
                block[at] = (entry >> 16) as i16;
                // Fused AC coefficients have symbol in 1..=14 and are guaranteed nonzero.
                dc_only = false;
                ac_cols |= AC_COL_MASK[pos];
                pos += 1;
            }
            AC_TAG_RUN => {
                ac.consume((entry & 0x3f) as u32);
                pos += (entry >> 16) as usize;
                if pos > 64 {
                    ac.check()?;
                    return Err(FormatError("JBP1 zero run outside block"));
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
                    return Err(FormatError("JBP1 zero run selector outside table"));
                }
                AcSlow::Run(advance) => {
                    pos += advance;
                    if pos > 64 {
                        ac.check()?;
                        return Err(FormatError("JBP1 zero run outside block"));
                    }
                }
                AcSlow::Coeff(coeff) => {
                    let at = ORDER[pos];
                    block[at] = coeff;
                    if coeff != 0 {
                        dc_only = false;
                        ac_cols |= AC_COL_MASK[pos];
                    }
                    pos += 1;
                }
            },
        }
    }
    Ok((dc_only, ac_cols))
}

/// Decode a JBP1 stream (PB3B type 3 data at file offset 52) to cropped RGBA.
pub fn decode(data: &[u8]) -> Result<Jbp1, FormatError> {
    decode_with(data, DecodeThreads::default())
}

/// [`decode`], spreading IDCT and YCbCr→RGBA conversion across `threads` for large images.
pub(crate) fn decode_with(data: &[u8], threads: DecodeThreads) -> Result<Jbp1, FormatError> {
    if data.len() > MAX_PAYLOAD || data.get(..4) != Some(b"JBP1") {
        return Err(FormatError("expected bounded JBP1 stream"));
    }
    if word(data, 8)? != FLAGS {
        return Err(FormatError("unsupported JBP1 flags"));
    }
    let dimensions = word(data, 16)?;
    let (width, height) = (dimensions as u16, (dimensions >> 16) as u16);
    let padded_width = usize::from(width).next_multiple_of(16);
    let padded_height = usize::from(height).next_multiple_of(16);
    if width == 0
        || height == 0
        || padded_width
            .checked_mul(padded_height)
            .is_none_or(|n| n > MAX_PAYLOAD / 4)
        || word(data, 20)? != 24
    {
        return Err(FormatError("unsupported JBP1 dimensions or bit depth"));
    }
    let table = usize::try_from(word(data, 4)?)
        .ok()
        .filter(|&n| n >= 36 && n <= data.len().saturating_sub(272))
        .ok_or(FormatError("JBP1 table offset outside stream"))?;
    let head = &data[table..table + 272];
    let runs: [u8; 16] = head[128..144].try_into().unwrap();
    let dc_table = DcTable::new(Tree::new(&head[..64])?);
    let ac_table = AcTable::new(Tree::new(&head[64..128])?, runs);
    let quant_luma: [u8; 64] = head[144..208].try_into().unwrap();
    let quant_chroma: [u8; 64] = head[208..272].try_into().unwrap();
    let start = table + 272;
    let split = start
        .checked_add(word(data, 28)? as usize)
        .ok_or(FormatError("JBP1 stream offset overflow"))?;
    let end = split
        .checked_add(word(data, 32)? as usize)
        .ok_or(FormatError("JBP1 stream size overflow"))?;
    let mut dc = Bits::new(
        data.get(start..split)
            .ok_or(FormatError("JBP1 DC stream outside data"))?,
    );
    let mut ac = Bits::new(
        data.get(split..end)
            .ok_or(FormatError("JBP1 AC stream outside data"))?,
    );
    let (columns, rows) = (padded_width / 16, padded_height / 16);
    // All DC differences come first and accumulate over the whole image (kept as 16 bits).
    let mut values = Vec::with_capacity(columns * rows * 6);
    let mut previous = 0i16;
    for _ in 0..columns * rows * 6 {
        previous = previous.wrapping_add(dc_table.decode(&mut dc));
        values.push(previous);
    }
    dc.check()?;

    let (stored_width, stored_height) = (usize::from(width), usize::from(height));
    let threads = threads.bounded(rows);
    let num_bands = if threads.extra > 0 && columns * rows >= 256 && rows >= 4 {
        ((threads.extra + 1) * 2).min(rows)
    } else {
        1
    };

    if num_bands == 1 {
        let mut rgba = vec![0u8; stored_width * stored_height * 4];
        let mut dc_index = 0;
        for my in 0..rows {
            for mx in 0..columns {
                let mut samples = [[0i16; 64]; 6];
                for (n, block) in samples.iter_mut().enumerate() {
                    block[0] = values[dc_index];
                    dc_index += 1;
                    let (dc_only, ac_cols) = decode_ac_block(&mut ac, &ac_table, block)?;
                    let q = if n < 4 { &quant_luma } else { &quant_chroma };
                    idct(block, q, dc_only, ac_cols);
                }
                ac.check()?;
                render_jbp1_mcu(&samples, mx, my, 0, stored_width, stored_height, &mut rgba)?;
            }
        }
        return Ok(Jbp1 {
            width,
            height,
            rgba,
        });
    }

    // Pipelined parallel path: borrow a reusable zero-initialized thread-local MCU buffer
    // (avoiding ~6.3 MiB alloc + main-thread memset per 1080p image), stream each horizontal
    // MCU-row band directly into its disjoint RGBA slice, and zero each MCU in parallel on
    // workers right after rendering while it is still hot in L1 cache.
    #[cfg(target_pointer_width = "32")]
    const MAX_CACHED_JBP1_MCUS: usize = 2_048;
    #[cfg(not(target_pointer_width = "32"))]
    const MAX_CACHED_JBP1_MCUS: usize = 12_288;
    std::thread_local! {
        // Android expands thread_local! via the fallback TLS initializer.
        #[cfg_attr(target_os = "android", allow(clippy::missing_const_for_thread_local))]
        static JBP1_MCU_BUF: std::cell::RefCell<Vec<Jbp1Mcu>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let total_mcus = columns * rows;
    let rows_per_band = rows.div_ceil(num_bands);
    let mut rgba = vec![0u8; stored_width * stored_height * 4];
    let mut band_errors: Vec<Result<(), FormatError>> = vec![Ok(()); num_bands];

    let mut decode_bands = |mcu_buf: &mut [Jbp1Mcu]| -> Result<(), FormatError> {
        threads.scope(|scope| -> Result<(), FormatError> {
            let mut remaining_rgba = rgba.as_mut_slice();
            let mut remaining_mcus = mcu_buf;
            let mut dc_index = 0;
            for (band, band_err) in band_errors.iter_mut().enumerate() {
                let my_start = band * rows_per_band;
                let my_end = ((band + 1) * rows_per_band).min(rows);
                if my_start >= my_end {
                    break;
                }
                let y_start = (my_start * 16).min(stored_height);
                let y_end = (my_end * 16).min(stored_height);
                let band_bytes = (y_end - y_start) * stored_width * 4;
                let (band_dst, rest) = remaining_rgba.split_at_mut(band_bytes);
                remaining_rgba = rest;
                let band_count = (my_end - my_start) * columns;
                let (band_mcus, rest_mcus) = remaining_mcus.split_at_mut(band_count);
                remaining_mcus = rest_mcus;
                for (mcu_idx, mcu) in band_mcus.iter_mut().enumerate() {
                    let mut dc_only_bits = 0u8;
                    for (n, block) in mcu.samples.iter_mut().enumerate() {
                        block[0] = values[dc_index];
                        dc_index += 1;
                        let decoded = decode_ac_block(&mut ac, &ac_table, block);
                        let (dc_only, ac_cols) = match decoded {
                            Ok(v) => v,
                            Err(err) => {
                                // Restore zero invariant for dirty MCUs in this unspawned band.
                                for dirty in &mut band_mcus[..=mcu_idx] {
                                    dirty.samples = [[0i16; 64]; 6];
                                }
                                return Err(err);
                            }
                        };
                        if dc_only {
                            dc_only_bits |= 1 << n;
                        }
                        mcu.ac_cols[n] = ac_cols;
                    }
                    if let Err(err) = ac.check() {
                        for dirty in &mut band_mcus[..=mcu_idx] {
                            dirty.samples = [[0i16; 64]; 6];
                        }
                        return Err(err);
                    }
                    mcu.dc_only = dc_only_bits;
                }
                scope.spawn(move |_| {
                    let mut idx = 0;
                    let mut failed = None;
                    for my in my_start..my_end {
                        for mx in 0..columns {
                            let mcu = &mut band_mcus[idx];
                            idx += 1;
                            if failed.is_none() {
                                for (n, block) in mcu.samples.iter_mut().enumerate() {
                                    let q = if n < 4 { &quant_luma } else { &quant_chroma };
                                    idct(block, q, mcu.dc_only & (1 << n) != 0, mcu.ac_cols[n]);
                                }
                                if let Err(err) = render_jbp1_mcu(
                                    &mcu.samples,
                                    mx,
                                    my,
                                    y_start,
                                    stored_width,
                                    stored_height,
                                    band_dst,
                                ) {
                                    failed = Some(err);
                                }
                            }
                            // Zero samples in parallel while hot in L1 so the next image skips memset.
                            mcu.samples = [[0i16; 64]; 6];
                        }
                    }
                    if let Some(err) = failed {
                        *band_err = Err(err);
                    }
                });
            }
            Ok(())
        })
    };

    let phase1 = if total_mcus <= MAX_CACHED_JBP1_MCUS {
        JBP1_MCU_BUF.with(|cell| {
            if let Ok(mut cached) = cell.try_borrow_mut() {
                struct PanicClear<'a>(&'a mut Vec<Jbp1Mcu>);
                impl Drop for PanicClear<'_> {
                    fn drop(&mut self) {
                        if std::thread::panicking() {
                            self.0.clear();
                        }
                    }
                }
                let guard = PanicClear(&mut cached);
                if guard.0.len() < total_mcus {
                    guard.0.resize(total_mcus, Jbp1Mcu::default());
                }
                decode_bands(&mut guard.0[..total_mcus])
            } else {
                let mut local = vec![Jbp1Mcu::default(); total_mcus];
                decode_bands(&mut local)
            }
        })
    } else {
        let mut local = vec![Jbp1Mcu::default(); total_mcus];
        decode_bands(&mut local)
    };
    phase1?;
    for err in band_errors {
        err?;
    }
    Ok(Jbp1 {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jbp1_idct_simd_matches_scalar_bit_for_bit() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..200 {
            let mut quant = [0u8; 64];
            for q in &mut quant {
                *q = (next() & 0xff) as u8;
            }
            let mut block = [0i16; 64];
            let ac_cols = match case {
                0 => 0u8,
                1 => 0xff,
                _ => (next() & 0xff) as u8,
            };
            for c in 0..8 {
                block[c] = match case {
                    1 => {
                        if c % 2 == 0 {
                            i16::MAX
                        } else {
                            i16::MIN
                        }
                    }
                    _ => (next() & 0xffff) as i16,
                };
                if ac_cols & (1 << c) != 0 {
                    for r in 1..8 {
                        block[r * 8 + c] = match case {
                            1 => {
                                if (r + c) % 2 == 0 {
                                    i16::MAX
                                } else {
                                    i16::MIN
                                }
                            }
                            _ => (next() & 0xffff) as i16,
                        };
                    }
                }
            }
            let mut actual = block;
            let mut expected = block;
            idct(&mut actual, &quant, false, ac_cols);
            idct_scalar(&mut expected, &quant, ac_cols);
            assert_eq!(actual, expected, "jbp1 idct mismatch on case {case}");
        }
    }

    #[test]
    fn ycbcr_row_simd_matches_scalar_including_bounds_boundaries() {
        let mut seed = 0xdead_beef_cafe_1234u64;
        let mut next = || -> i16 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 32) as i16) % 400
        };
        for case in 0..200 {
            let mut luma = [0i16; 16];
            let mut cb = [0i16; 8];
            let mut cr = [0i16; 8];
            for v in &mut luma {
                *v = next();
            }
            for v in &mut cb {
                *v = next();
            }
            for v in &mut cr {
                *v = next();
            }
            if case == 0 {
                // Exact boundary: r = -256 (in bounds) and r = 511 (in bounds).
                luma = [-384, 383, -384, 383, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                cb = [0; 8];
                cr = [0; 8];
            } else if case == 1 {
                // Exact out-of-bounds: r = -257.
                luma = [-385, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                cb = [0; 8];
                cr = [0; 8];
            } else if case == 2 {
                // Exact out-of-bounds: r = 512.
                luma = [384, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                cb = [0; 8];
                cr = [0; 8];
            }
            let (mut out_a, mut out_b) = ([0u8; 64], [0u8; 64]);
            let oob_a = ycbcr_row_to_rgba::<true>(&luma, &cb, &cr, &mut out_a);
            let oob_b = ycbcr_row_to_rgba_scalar::<true>(&luma, &cb, &cr, &mut out_b);
            assert_eq!(oob_a, oob_b, "oob mismatch on case {case}");
            if !oob_a {
                assert_eq!(out_a, out_b, "checked rgba mismatch on case {case}");
            }
            let (mut out_c, mut out_d) = ([0u8; 64], [0u8; 64]);
            ycbcr_row_to_rgba::<false>(&luma, &cb, &cr, &mut out_c);
            ycbcr_row_to_rgba_scalar::<false>(&luma, &cb, &cr, &mut out_d);
            assert_eq!(out_c, out_d, "unchecked rgba mismatch on case {case}");
        }
    }
}
