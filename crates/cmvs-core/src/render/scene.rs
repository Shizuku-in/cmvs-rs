//! Platform-independent display state managed by scene commands.
//! Renderers read it each frame; this module draws nothing and owns no device.
use crate::{
    host::image::{self, ImageSource},
    render::raster::RgbaImage,
    vm::bytecode::DecodeError,
    vm::dispatch::{Call, Flow},
    vm::evaluate::error,
};
use std::{collections::BTreeMap, error::Error};
mod animation;
pub(crate) mod change;
mod child_slots;
pub mod cvns;
pub(crate) mod effects;
mod image_effect;
mod mask;
pub(crate) mod opacity;
pub(crate) mod position_motion;
mod quake;
mod rotation;
mod scale_motion;
mod strip;
mod world_motion;
pub use animation::{ANIMATION_FRAMES, Animation, AnimationFrame};
pub use change::ImageChange;
pub(crate) use child_slots::ChildSlots;
pub use effects::{
    Circle, CollisionEffect, CollisionParticle, Curtain, FallingEffect, FallingParticle,
    FloatingPlanes, Fragment, FragmentEffect, LegacyEffect, LegacyMesh, Magic, MeshScene, Particle,
    ParticleEffect, ParticleFade, SnowField, Spark, Sprites, Vortex, Walk, WalkOutput, WorldQuad,
};
pub use image_effect::ObjectEffect;
pub use mask::MaskTransition;
pub use opacity::{OPACITY_KEYS, OpacityKey, OpacityTrack};
pub use position_motion::{POSITION_KEYS, PositionKey, PositionMotion, PositionPlayback};
pub use quake::Quake;
pub use rotation::{ROTATION_KEYS, RotationKey, RotationTrack};
pub use scale_motion::{SCALE_KEYS, ScaleKey, ScaleMotion, ScalePlayback};
pub use strip::{Strip, StripWipe};
pub use world_motion::{MotionKey, MotionPlayback, WORLD_MOTION_KEYS, WorldMotion};

/// Number of top-level CMVS scene object slots (`256`).
// Engine +1976 holds 256 object pointers (snapshot records 0x700).
pub const OBJECT_SLOTS: usize = 256;

/// Target clear color and depth-clear flag applied at the start of each rendered frame.
// CD3DDevice +84/+80; constructor 0x14001d5d0 and reset 0x140080700 both zero them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClearState {
    /// Raw clear color word (`0x00RRGGBB` in the low 24 bits, rendered opaque).
    // Set by 0x22cb.
    pub color: u32,
    /// Whether the frame clear also resets the depth buffer to `1.0`.
    // Set by 0x2250.
    pub depth: bool,
}
impl ClearState {
    pub fn rgba(&self) -> [u8; 4] {
        let [b, g, r, _] = self.color.to_le_bytes();
        [r, g, b, 255]
    }
}

// Object +6176 after a successful 0x2030 (image object built by 0x14002fd00).
/// Image pixels, source identity, and properties attached to a scene object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectImage {
    /// Optional image filter `[mode, color, extra]` (color tint or horizontal row blur) applied to
    /// the image and reused on replacement loads.
    // Image +1200 enables +1204..+1212; reused on replacement (0x1400156ef..0x140015768).
    pub filter: Option<[u32; 3]>,
    /// Resource file name (raw bytes) associated with this image.
    // Image +1044 (0x2030).
    pub name: Vec<u8>,
    pub pixels: RgbaImage,
    /// `true` when the source image format carries per-pixel alpha (such as 32-bpp RGBA or
    /// alpha-bearing PB2 codecs) rather than an opaque format.
    // Image +1152.
    pub alpha: bool,
    /// `true` for blank dynamic drawing surfaces (such as scene movie frames) rather than loaded files.
    ///
    /// Gameplay snapshots record only the surface dimensions and alpha flag; `name` retains the
    /// bound movie name for runtime matching.
    // Kind 3 (+1224, 0x140034f60).
    pub surface: bool,
}

/// Exact unsigned 32-bit reciprocal divider for any constant divisor `d >= 1`.
///
/// For `d >= 2`: `q = (t + ((n - t) >> 1)) >> post_shift` where `t = ((n as u64 * m_lo as u64) >> 32) as u32`.
/// This is exact for all `n in 0..=u32::MAX` (Granlund-Montgomery):
/// - Power-of-two `d = 1 << s` (`s >= 1`): `m_lo = 0, post_shift = s - 1` -> `(n >> 1) >> (s - 1) = n >> s`.
/// - General `d >= 3`: `p = floor(log2(d)) + 1`, `m = ceil(2^(32 + p) / d) = 2^32 + m_lo`,
///   `post_shift = p - 1`. Since `m * d - 2^(32 + p) <= d - 1 <= 2^p - 2`, the error term is
///   strictly `< 2^(32 + p)` for every `n <= u32::MAX`.
#[derive(Clone, Copy)]
struct DivU32 {
    m_lo: u32,
    post_shift: u32,
    is_one: bool,
}

impl DivU32 {
    #[inline]
    const fn new(d: u32) -> Self {
        debug_assert!(d >= 1);
        if d == 1 {
            Self {
                m_lo: 0,
                post_shift: 0,
                is_one: true,
            }
        } else if d.is_power_of_two() {
            Self {
                m_lo: 0,
                post_shift: d.trailing_zeros() - 1,
                is_one: false,
            }
        } else {
            let p = d.ilog2() + 1;
            let m = (1u128 << (32 + p)).div_ceil(d as u128);
            Self {
                m_lo: (m - (1u128 << 32)) as u32,
                post_shift: p - 1,
                is_one: false,
            }
        }
    }

    #[inline(always)]
    fn div(self, n: u32) -> u32 {
        if self.is_one {
            return n;
        }
        let t = ((u64::from(n) * u64::from(self.m_lo)) >> 32) as u32;
        (t + ((n - t) >> 1)) >> self.post_shift
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn build_prefix_sums_neon(
    source: &[[u8; 4]],
    plain: &mut [[u32; 4]],
    indexed: &mut [[u32; 4]],
    step: usize,
    triangular: bool,
) {
    use std::arch::aarch64::*;
    let width = source.len();
    debug_assert_eq!(plain.len(), width);
    debug_assert!(!triangular || indexed.len() == width);

    #[inline(always)]
    unsafe fn load_rgba_u32(px: &[u8; 4]) -> uint32x4_t {
        // SAFETY: NEON baseline on AArch64; 4 bytes read into lane 0 and zero-extended to u32x4.
        unsafe {
            let v8 = vreinterpret_u8_u32(vdup_n_u32(u32::from_ne_bytes(*px)));
            vmovl_u16(vget_low_u16(vmovl_u8(v8)))
        }
    }

    // SAFETY: indices below are strictly `< width` matching `plain` (and `indexed` when `triangular`).
    unsafe {
        let pp = plain.as_mut_ptr().cast::<u32>();
        if triangular {
            let ip = indexed.as_mut_ptr().cast::<u32>();
            if step == 1 {
                let mut a = vdupq_n_u32(0);
                let mut b = vdupq_n_u32(0);
                for (j, px) in source.iter().enumerate() {
                    let v = load_rgba_u32(px);
                    a = vaddq_u32(a, v);
                    b = vmlaq_n_u32(b, v, j as u32);
                    vst1q_u32(pp.add(j * 4), a);
                    vst1q_u32(ip.add(j * 4), b);
                }
            } else {
                let first = step.min(width);
                for (j, px) in source[..first].iter().enumerate() {
                    let v = load_rgba_u32(px);
                    vst1q_u32(pp.add(j * 4), v);
                    vst1q_u32(ip.add(j * 4), vmulq_n_u32(v, j as u32));
                }
                for (j, px) in source.iter().enumerate().skip(first) {
                    let v = load_rgba_u32(px);
                    let a = vaddq_u32(vld1q_u32(pp.add((j - step) * 4)), v);
                    let b = vmlaq_n_u32(vld1q_u32(ip.add((j - step) * 4)), v, j as u32);
                    vst1q_u32(pp.add(j * 4), a);
                    vst1q_u32(ip.add(j * 4), b);
                }
            }
        } else if step == 1 {
            let mut a = vdupq_n_u32(0);
            for (j, px) in source.iter().enumerate() {
                let v = load_rgba_u32(px);
                a = vaddq_u32(a, v);
                vst1q_u32(pp.add(j * 4), a);
            }
        } else {
            let first = step.min(width);
            for (j, px) in source[..first].iter().enumerate() {
                vst1q_u32(pp.add(j * 4), load_rgba_u32(px));
            }
            for (j, px) in source.iter().enumerate().skip(first) {
                let v = load_rgba_u32(px);
                let a = vaddq_u32(vld1q_u32(pp.add((j - step) * 4)), v);
                vst1q_u32(pp.add(j * 4), a);
            }
        }
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[inline(always)]
unsafe fn div_u32x4_neon(
    val: std::arch::aarch64::uint32x4_t,
    m_lo_q: std::arch::aarch64::uint32x4_t,
    m_lo_d: std::arch::aarch64::uint32x2_t,
    neg_shift: std::arch::aarch64::int32x4_t,
    is_one: bool,
) -> std::arch::aarch64::uint32x4_t {
    use std::arch::aarch64::*;
    if is_one {
        return val;
    }
    // SAFETY: NEON enabled by caller; `neg_shift` lanes are in `-31..=0`.
    unsafe {
        let lo = vmull_u32(vget_low_u32(val), m_lo_d);
        let hi = vmull_high_u32(val, m_lo_q);
        let t = vshrn_high_n_u64::<32>(vshrn_n_u64::<32>(lo), hi);
        vshlq_u32(vhaddq_u32(t, val), neg_shift)
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn filter_inner_triangular_neon(
    plain: [&[[u32; 4]]; 3],
    indexed: [&[[u32; 4]]; 3],
    out: &mut [[u8; 4]],
    start_x: i64,
    radius_plus_one: i64,
    div: DivU32,
) {
    use std::arch::aarch64::*;
    let [p_before, p_lo, p_last] = plain;
    let [i_before, i_lo, i_last] = indexed;
    let n = out.len();
    debug_assert_eq!(p_before.len(), n);
    debug_assert_eq!(p_lo.len(), n);
    debug_assert_eq!(p_last.len(), n);
    debug_assert_eq!(i_before.len(), n);
    debug_assert_eq!(i_lo.len(), n);
    debug_assert_eq!(i_last.len(), n);

    // SAFETY: all 7 slices have length `n`, so `k < n` is strictly in bounds for every pointer.
    unsafe {
        let pb = p_before.as_ptr().cast::<u32>();
        let pl = p_lo.as_ptr().cast::<u32>();
        let pe = p_last.as_ptr().cast::<u32>();
        let ib = i_before.as_ptr().cast::<u32>();
        let il = i_lo.as_ptr().cast::<u32>();
        let ie = i_last.as_ptr().cast::<u32>();
        let op = out.as_mut_ptr().cast::<u8>();

        let m_lo_d = vdup_n_u32(div.m_lo);
        let m_lo_q = vdupq_n_u32(div.m_lo);
        let neg_shift = vdupq_n_s32(-(div.post_shift as i32));
        let is_one = div.is_one;
        let mut f_l = (radius_plus_one - start_x) as u32;
        let mut f_r = (radius_plus_one + start_x) as u32;

        let mut k = 0usize;
        while k + 2 <= n {
            let off0 = k * 4;
            let pl0 = vld1q_u32(pl.add(off0));
            let il0 = vld1q_u32(il.add(off0));
            let vl0 = vsubq_u32(pl0, vld1q_u32(pb.add(off0)));
            let jvl0 = vsubq_u32(il0, vld1q_u32(ib.add(off0)));
            let vr0 = vsubq_u32(vld1q_u32(pe.add(off0)), pl0);
            let jvr0 = vsubq_u32(vld1q_u32(ie.add(off0)), il0);
            let s0 = vsubq_u32(vmlaq_n_u32(vmlaq_n_u32(jvl0, vl0, f_l), vr0, f_r), jvr0);
            let q0 = div_u32x4_neon(s0, m_lo_q, m_lo_d, neg_shift, is_one);
            f_l = f_l.wrapping_sub(1);
            f_r = f_r.wrapping_add(1);

            let off1 = (k + 1) * 4;
            let pl1 = vld1q_u32(pl.add(off1));
            let il1 = vld1q_u32(il.add(off1));
            let vl1 = vsubq_u32(pl1, vld1q_u32(pb.add(off1)));
            let jvl1 = vsubq_u32(il1, vld1q_u32(ib.add(off1)));
            let vr1 = vsubq_u32(vld1q_u32(pe.add(off1)), pl1);
            let jvr1 = vsubq_u32(vld1q_u32(ie.add(off1)), il1);
            let s1 = vsubq_u32(vmlaq_n_u32(vmlaq_n_u32(jvl1, vl1, f_l), vr1, f_r), jvr1);
            let q1 = div_u32x4_neon(s1, m_lo_q, m_lo_d, neg_shift, is_one);
            f_l = f_l.wrapping_sub(1);
            f_r = f_r.wrapping_add(1);

            let packed16 = vmovn_high_u32(vmovn_u32(q0), q1);
            vst1_u8(op.add(off0), vmovn_u16(packed16));
            k += 2;
        }
        if k < n {
            let off = k * 4;
            let pl0 = vld1q_u32(pl.add(off));
            let il0 = vld1q_u32(il.add(off));
            let vl0 = vsubq_u32(pl0, vld1q_u32(pb.add(off)));
            let jvl0 = vsubq_u32(il0, vld1q_u32(ib.add(off)));
            let vr0 = vsubq_u32(vld1q_u32(pe.add(off)), pl0);
            let jvr0 = vsubq_u32(vld1q_u32(ie.add(off)), il0);
            let s0 = vsubq_u32(vmlaq_n_u32(vmlaq_n_u32(jvl0, vl0, f_l), vr0, f_r), jvr0);
            let q0 = div_u32x4_neon(s0, m_lo_q, m_lo_d, neg_shift, is_one);
            let u16s = vmovn_u32(q0);
            let u8s = vmovn_u16(vcombine_u16(u16s, u16s));
            let px = vget_lane_u32::<0>(vreinterpret_u32_u8(u8s));
            out[k] = px.to_ne_bytes();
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
unsafe fn filter_inner_box_neon(
    p_before: &[[u32; 4]],
    p_last: &[[u32; 4]],
    out: &mut [[u8; 4]],
    div: DivU32,
) {
    use std::arch::aarch64::*;
    let n = out.len();
    debug_assert_eq!(p_before.len(), n);
    debug_assert_eq!(p_last.len(), n);

    // SAFETY: `p_before`, `p_last`, and `out` all have length `n`.
    unsafe {
        let pb = p_before.as_ptr().cast::<u32>();
        let pe = p_last.as_ptr().cast::<u32>();
        let op = out.as_mut_ptr().cast::<u8>();
        let m_lo_d = vdup_n_u32(div.m_lo);
        let m_lo_q = vdupq_n_u32(div.m_lo);
        let neg_shift = vdupq_n_s32(-(div.post_shift as i32));
        let is_one = div.is_one;

        let mut k = 0usize;
        while k + 2 <= n {
            let off0 = k * 4;
            let s0 = vsubq_u32(vld1q_u32(pe.add(off0)), vld1q_u32(pb.add(off0)));
            let q0 = div_u32x4_neon(s0, m_lo_q, m_lo_d, neg_shift, is_one);
            let off1 = (k + 1) * 4;
            let s1 = vsubq_u32(vld1q_u32(pe.add(off1)), vld1q_u32(pb.add(off1)));
            let q1 = div_u32x4_neon(s1, m_lo_q, m_lo_d, neg_shift, is_one);
            let packed16 = vmovn_high_u32(vmovn_u32(q0), q1);
            vst1_u8(op.add(off0), vmovn_u16(packed16));
            k += 2;
        }
        if k < n {
            let off = k * 4;
            let s0 = vsubq_u32(vld1q_u32(pe.add(off)), vld1q_u32(pb.add(off)));
            let q0 = div_u32x4_neon(s0, m_lo_q, m_lo_d, neg_shift, is_one);
            let u16s = vmovn_u32(q0);
            let u8s = vmovn_u16(vcombine_u16(u16s, u16s));
            let px = vget_lane_u32::<0>(vreinterpret_u32_u8(u8s));
            out[k] = px.to_ne_bytes();
        }
    }
}

/// The row filter of modes 256 (`triangular`) and 512: samples at offsets -radius,
/// -radius + step, ... up to radius, weighted `radius - |offset| + 1` or 1, summed and
/// divided in wrapping 32-bit arithmetic as the original does. Sums over the strided
/// samples come from prefix sums along the same stride, so the cost per pixel does not
/// grow with the radius.
pub(crate) fn filter_rows(
    image: &RgbaImage,
    triangular: bool,
    extra: u32,
) -> Result<Vec<u8>, crate::FormatError> {
    let radius = i64::from((extra & 0xffff).max(1));
    let step = i64::from((extra >> 16).max(1));
    let width = image.width() as usize;
    let mut pixels = vec![0u8; image.pixels().len()];
    if width == 0 || image.height() == 0 {
        return Ok(pixels);
    }
    // Per channel: sums of v and (when triangular) of index * v over j, j - step, ...
    let mut plain = vec![[0u32; 4]; width];
    let mut indexed = if triangular {
        vec![[0u32; 4]; width]
    } else {
        Vec::new()
    };
    // Samples first..=last in steps of `step`; `first` is at least 0.
    let range = |sums: &[[u32; 4]], first: i64, last: i64| -> [u32; 4] {
        let mut sum = sums[last as usize];
        if first >= step {
            let before = sums[(first - step) as usize];
            for (sum, before) in sum.iter_mut().zip(before) {
                *sum = sum.wrapping_sub(before);
            }
        }
        sum
    };
    // The wrapped sum of `radius + 1 - |offset|` over offsets first..=last by `step`.
    let weights = |first: i64, last: i64| -> u32 {
        let count = (last - first) / step + 1;
        let distance = if last < 0 {
            -(first + last) * count / 2
        } else {
            (first + last) * count / 2
        };
        (count * (radius + 1) - distance) as u32
    };
    // The samples of pixel x: (first, last below x if any, last), all in bounds.
    let samples = |x: i64| -> Option<(i64, Option<i64>, i64)> {
        let skipped = ((radius - x).max(0) + step - 1) / step;
        let first = x - radius + skipped * step;
        let last = first + ((x + radius).min(width as i64 - 1) - first).div_euclid(step) * step;
        (last >= first).then(|| {
            let left = (first < x).then(|| first + (x - 1 - first) / step * step);
            (first, left, last)
        })
    };
    let weight = |x: i64, (first, left, last): (i64, Option<i64>, i64)| -> u32 {
        if !triangular {
            return ((last - first) / step + 1) as u32;
        }
        let right = left.map_or(first, |j| j + step);
        let mut weight = left.map_or(0, |left| weights(first - x, left - x));
        if right <= last {
            weight = weight.wrapping_add(weights(right - x, last - x));
        }
        weight
    };
    // Away from the row ends every pixel has the same relative sample layout and weight;
    // hoist this calculation and the exact u32 reciprocal divider outside the row loop.
    let inner = radius..width as i64 - radius;
    let inner_samples = samples(radius)
        .filter(|_| !inner.is_empty())
        .map(|(first, left, last)| (first - radius, left.map(|j| j - radius), last - radius));
    let inner_weight =
        inner_samples.map_or(0, |_| samples(radius).map_or(0, |at| weight(radius, at)));
    if inner_samples.is_some() && inner_weight == 0 {
        return Err(crate::FormatError(
            "horizontal image filter has no in-bounds samples",
        ));
    }
    let inner_div = (inner_weight != 0).then(|| DivU32::new(inner_weight));
    let step_usize = step as usize;

    let eval_pixel = |x: i64,
                      plain: &[[u32; 4]],
                      indexed: &[[u32; 4]],
                      (first, left, last): (i64, Option<i64>, i64),
                      w: u32,
                      div: Option<DivU32>|
     -> Result<[u8; 4], crate::FormatError> {
        if w == 0 {
            return Err(crate::FormatError(
                "horizontal image filter has no in-bounds samples",
            ));
        }
        let sums = if triangular {
            // Left of x the weight is radius + 1 - x + j, from x on radius + 1 + x - j.
            let mut sums = [0u32; 4];
            if let Some(left) = left {
                let (v, jv) = (range(plain, first, left), range(indexed, first, left));
                let factor = (radius + 1 - x) as u32;
                for c in 0..4 {
                    sums[c] = factor.wrapping_mul(v[c]).wrapping_add(jv[c]);
                }
            }
            let right = left.map_or(first, |j| j + step);
            if right <= last {
                let (v, jv) = (range(plain, right, last), range(indexed, right, last));
                let factor = (radius + 1 + x) as u32;
                for c in 0..4 {
                    sums[c] = sums[c]
                        .wrapping_add(factor.wrapping_mul(v[c]))
                        .wrapping_sub(jv[c]);
                }
            }
            sums
        } else {
            range(plain, first, last)
        };
        Ok(match div {
            Some(d) => [
                d.div(sums[0]) as u8,
                d.div(sums[1]) as u8,
                d.div(sums[2]) as u8,
                d.div(sums[3]) as u8,
            ],
            None => [
                (sums[0] / w) as u8,
                (sums[1] / w) as u8,
                (sums[2] / w) as u8,
                (sums[3] / w) as u8,
            ],
        })
    };

    for (source, target) in image
        .pixels()
        .chunks_exact(width * 4)
        .zip(pixels.chunks_exact_mut(width * 4))
    {
        let src_px = source.as_chunks::<4>().0;
        let dst_px = target.as_chunks_mut::<4>().0;
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        {
            // SAFETY: NEON is enabled on this target; slice lengths match `width`.
            #[allow(unsafe_code)]
            unsafe {
                build_prefix_sums_neon(src_px, &mut plain, &mut indexed, step_usize, triangular);
            }
        }
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )))]
        {
            if triangular {
                if step_usize == 1 {
                    let (mut a, mut b) = ([0u32; 4], [0u32; 4]);
                    for (j, texel) in src_px.iter().enumerate() {
                        let ju = j as u32;
                        for c in 0..4 {
                            let v = u32::from(texel[c]);
                            a[c] = a[c].wrapping_add(v);
                            b[c] = b[c].wrapping_add(v.wrapping_mul(ju));
                        }
                        plain[j] = a;
                        indexed[j] = b;
                    }
                } else {
                    let first = step_usize.min(width);
                    for (j, texel) in src_px[..first].iter().enumerate() {
                        let ju = j as u32;
                        for c in 0..4 {
                            let v = u32::from(texel[c]);
                            plain[j][c] = v;
                            indexed[j][c] = v.wrapping_mul(ju);
                        }
                    }
                    for j in first..width {
                        let texel = src_px[j];
                        let ju = j as u32;
                        let prev_a = plain[j - step_usize];
                        let prev_b = indexed[j - step_usize];
                        for c in 0..4 {
                            let v = u32::from(texel[c]);
                            plain[j][c] = prev_a[c].wrapping_add(v);
                            indexed[j][c] = prev_b[c].wrapping_add(v.wrapping_mul(ju));
                        }
                    }
                }
            } else if step_usize == 1 {
                let mut a = [0u32; 4];
                for (j, texel) in src_px.iter().enumerate() {
                    for c in 0..4 {
                        a[c] = a[c].wrapping_add(u32::from(texel[c]));
                    }
                    plain[j] = a;
                }
            } else {
                let first = step_usize.min(width);
                for (j, texel) in src_px[..first].iter().enumerate() {
                    for c in 0..4 {
                        plain[j][c] = u32::from(texel[c]);
                    }
                }
                for j in first..width {
                    let texel = src_px[j];
                    let prev_a = plain[j - step_usize];
                    for c in 0..4 {
                        plain[j][c] = prev_a[c].wrapping_add(u32::from(texel[c]));
                    }
                }
            }
        }

        if let (Some((first_off, left_off, last_off)), Some(div)) = (inner_samples, inner_div) {
            let inner_start = inner.start as usize;
            let inner_end = inner.end as usize;
            // Left border: 0..inner_start.
            for (x, pixel) in dst_px[..inner_start].iter_mut().enumerate() {
                let xi = x as i64;
                let at = samples(xi).ok_or(crate::FormatError(
                    "horizontal image filter has no in-bounds samples",
                ))?;
                *pixel = eval_pixel(xi, &plain, &indexed, at, weight(xi, at), None)?;
            }
            // Hot inner region: `x >= step - first_off` guarantees `x + first_off - step >= 0`.
            let hot_start = inner.start.max(step - first_off).min(inner.end) as usize;
            for (x, pixel) in (inner_start..hot_start).zip(&mut dst_px[inner_start..hot_start]) {
                let xi = x as i64;
                let at = (xi + first_off, left_off.map(|j| xi + j), xi + last_off);
                *pixel = eval_pixel(xi, &plain, &indexed, at, inner_weight, Some(div))?;
            }
            let hot_count = inner_end - hot_start;
            if hot_count > 0 {
                let before_off = first_off - step;
                let before_base = (hot_start as i64 + before_off) as usize;
                let last_base = (hot_start as i64 + last_off) as usize;
                if triangular {
                    if let Some(lo) = left_off
                        && lo + step <= last_off
                    {
                        let lo_base = (hot_start as i64 + lo) as usize;
                        let p_before = &plain[before_base..before_base + hot_count];
                        let p_lo = &plain[lo_base..lo_base + hot_count];
                        let p_last = &plain[last_base..last_base + hot_count];
                        let i_before = &indexed[before_base..before_base + hot_count];
                        let i_lo = &indexed[lo_base..lo_base + hot_count];
                        let i_last = &indexed[last_base..last_base + hot_count];
                        let out_slice = &mut dst_px[hot_start..inner_end];
                        #[cfg(all(
                            target_arch = "aarch64",
                            target_feature = "neon",
                            target_endian = "little"
                        ))]
                        {
                            // SAFETY: NEON enabled on this target; all 7 slices have length `hot_count`.
                            #[allow(unsafe_code)]
                            unsafe {
                                filter_inner_triangular_neon(
                                    [p_before, p_lo, p_last],
                                    [i_before, i_lo, i_last],
                                    out_slice,
                                    hot_start as i64,
                                    radius + 1,
                                    div,
                                );
                            }
                        }
                        #[cfg(not(all(
                            target_arch = "aarch64",
                            target_feature = "neon",
                            target_endian = "little"
                        )))]
                        {
                            let mut f_l = (radius + 1 - hot_start as i64) as u32;
                            let mut f_r = (radius + 1 + hot_start as i64) as u32;
                            for k in 0..hot_count {
                                let pb = p_before[k];
                                let pl = p_lo[k];
                                let pe = p_last[k];
                                let ib = i_before[k];
                                let il = i_lo[k];
                                let ie = i_last[k];
                                let mut px = [0u8; 4];
                                for c in 0..4 {
                                    let vl = pl[c].wrapping_sub(pb[c]);
                                    let jvl = il[c].wrapping_sub(ib[c]);
                                    let vr = pe[c].wrapping_sub(pl[c]);
                                    let jvr = ie[c].wrapping_sub(il[c]);
                                    let sum = f_l
                                        .wrapping_mul(vl)
                                        .wrapping_add(jvl)
                                        .wrapping_add(f_r.wrapping_mul(vr))
                                        .wrapping_sub(jvr);
                                    px[c] = div.div(sum) as u8;
                                }
                                out_slice[k] = px;
                                f_l = f_l.wrapping_sub(1);
                                f_r = f_r.wrapping_add(1);
                            }
                        }
                    } else {
                        for (x, pixel) in
                            (hot_start..inner_end).zip(&mut dst_px[hot_start..inner_end])
                        {
                            let xi = x as i64;
                            let at = (xi + first_off, left_off.map(|j| xi + j), xi + last_off);
                            *pixel = eval_pixel(xi, &plain, &indexed, at, inner_weight, Some(div))?;
                        }
                    }
                } else {
                    let p_before = &plain[before_base..before_base + hot_count];
                    let p_last = &plain[last_base..last_base + hot_count];
                    let out_slice = &mut dst_px[hot_start..inner_end];
                    #[cfg(all(
                        target_arch = "aarch64",
                        target_feature = "neon",
                        target_endian = "little"
                    ))]
                    {
                        // SAFETY: NEON enabled on this target; all 3 slices have length `hot_count`.
                        #[allow(unsafe_code)]
                        unsafe {
                            filter_inner_box_neon(p_before, p_last, out_slice, div);
                        }
                    }
                    #[cfg(not(all(
                        target_arch = "aarch64",
                        target_feature = "neon",
                        target_endian = "little"
                    )))]
                    {
                        for k in 0..hot_count {
                            let pb = p_before[k];
                            let pe = p_last[k];
                            out_slice[k] = [
                                div.div(pe[0].wrapping_sub(pb[0])) as u8,
                                div.div(pe[1].wrapping_sub(pb[1])) as u8,
                                div.div(pe[2].wrapping_sub(pb[2])) as u8,
                                div.div(pe[3].wrapping_sub(pb[3])) as u8,
                            ];
                        }
                    }
                }
            }
            // Right border: inner_end..width.
            for (x, pixel) in (inner_end..width).zip(&mut dst_px[inner_end..]) {
                let xi = x as i64;
                let at = samples(xi).ok_or(crate::FormatError(
                    "horizontal image filter has no in-bounds samples",
                ))?;
                *pixel = eval_pixel(xi, &plain, &indexed, at, weight(xi, at), None)?;
            }
        } else {
            for (x, pixel) in dst_px.iter_mut().enumerate() {
                let xi = x as i64;
                let at = samples(xi).ok_or(crate::FormatError(
                    "horizontal image filter has no in-bounds samples",
                ))?;
                *pixel = eval_pixel(xi, &plain, &indexed, at, weight(xi, at), None)?;
            }
        }
    }
    Ok(pixels)
}

impl ObjectImage {
    /// [`Self::apply_filter`] through the source's decoded-image cache, when it keeps
    /// one: the same image filtered again shares pixels (and the texture cache's
    /// content hash) with the first result.
    pub(crate) fn apply_filter_cached(
        &mut self,
        parameters: [u32; 3],
        source: &mut dyn ImageSource,
    ) -> Result<(), crate::FormatError> {
        if !source.caches_decodes() {
            return self.apply_filter(parameters);
        }
        let mut key = [0; 36];
        key[..16].copy_from_slice(&self.pixels.content_digest().to_le_bytes());
        key[16..24].copy_from_slice(
            &(u64::from(self.pixels.width()) << 32 | u64::from(self.pixels.height())).to_le_bytes(),
        );
        for (bytes, value) in key[24..].as_chunks_mut::<4>().0.iter_mut().zip(parameters) {
            *bytes = value.to_le_bytes();
        }
        let identity = crate::render::raster::content_hash(&key);
        if let Some(hit) = source.cached_decode(identity) {
            self.pixels = hit.pixels;
            self.filter = Some(parameters);
            return Ok(());
        }
        self.apply_filter(parameters)?;
        self.pixels.identify_content(identity);
        source.store_decode(
            identity,
            &crate::host::image::DecodedImage {
                pixels: self.pixels.clone(),
                alpha: self.alpha,
            },
        );
        Ok(())
    }
    pub(crate) fn apply_filter(&mut self, parameters: [u32; 3]) -> Result<(), crate::FormatError> {
        let [mode, color, extra] = parameters;
        if !matches!(mode, 1 | 2 | 17 | 256 | 512) {
            return Err(crate::FormatError(
                "image filter mode not implemented; only modes 1, 2, 17, 256 and 512 are verified",
            ));
        }
        // Hapymaher 0x14002c6e0: modes 256/512 filter rows with triangular/uniform
        // weights, including alpha. Sampling starts at -radius even if it skips the centre.
        if matches!(mode, 256 | 512) {
            let pixels = filter_rows(&self.pixels, mode == 256, extra)?;
            self.pixels = RgbaImage::new(self.pixels.width(), self.pixels.height(), pixels)?;
            self.filter = Some(parameters);
            return Ok(());
        }
        // Original BGRA, ours RGBA. Colour modes leave alpha untouched.
        let [b, g, r, _] = color.to_le_bytes();
        let src = self.pixels.pixels();
        let pixels = filter_color_pixels(src, mode, [r, g, b]);
        self.pixels = if self.pixels.is_opaque() {
            RgbaImage::new_opaque(self.pixels.width(), self.pixels.height(), pixels)?
        } else {
            RgbaImage::new(self.pixels.width(), self.pixels.height(), pixels)?
        };
        self.filter = Some(parameters);
        Ok(())
    }
}

pub(crate) fn filter_color_pixels(src: &[u8], mode: u32, [r, g, b]: [u8; 3]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(src.len());
    let done = match mode {
        2 => {
            #[cfg(target_arch = "x86_64")]
            {
                if src.len() >= 16 {
                    // SAFETY: `dst` has capacity `src.len()`; AVX2/SSE2 write `done`
                    // initialized bytes before `set_len`.
                    #[allow(unsafe_code)]
                    unsafe {
                        let ptr = dst.as_mut_ptr();
                        let mut done = if is_x86_feature_detected!("avx2") && src.len() >= 32 {
                            filter_mode2_avx2(src, ptr, r, g, b)
                        } else {
                            0
                        };
                        done += filter_mode2_sse2(&src[done..], ptr.add(done), r, g, b);
                        dst.set_len(done);
                        done
                    }
                } else {
                    0
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                if src.len() >= 64 {
                    // SAFETY: NEON is baseline on AArch64; `dst` has capacity `src.len()`.
                    #[allow(unsafe_code)]
                    unsafe {
                        let done = filter_mode2_neon(src, dst.as_mut_ptr(), r, g, b);
                        dst.set_len(done);
                        done
                    }
                } else {
                    0
                }
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                0
            }
        }
        17 => {
            #[cfg(target_arch = "x86_64")]
            {
                if src.len() >= 16 {
                    // SAFETY: `dst` has capacity `src.len()`; AVX2/SSE2 write `done`
                    // initialized bytes before `set_len`.
                    #[allow(unsafe_code)]
                    unsafe {
                        let ptr = dst.as_mut_ptr();
                        let mut done = if is_x86_feature_detected!("avx2") && src.len() >= 32 {
                            filter_mode17_avx2(src, ptr, r, g, b)
                        } else {
                            0
                        };
                        done += filter_mode17_sse2(&src[done..], ptr.add(done), r, g, b);
                        dst.set_len(done);
                        done
                    }
                } else {
                    0
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                if src.len() >= 64 {
                    // SAFETY: NEON is baseline on AArch64; `dst` has capacity `src.len()`.
                    #[allow(unsafe_code)]
                    unsafe {
                        let done = filter_mode17_neon(src, dst.as_mut_ptr(), r, g, b);
                        dst.set_len(done);
                        done
                    }
                } else {
                    0
                }
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                0
            }
        }
        _ => 0,
    };
    filter_color_tail(&src[done..], mode, [r, g, b], &mut dst);
    dst
}

fn filter_color_tail(src: &[u8], mode: u32, [r, g, b]: [u8; 3], dst: &mut Vec<u8>) {
    let (rf, gf, bf) = (u32::from(r), u32::from(g), u32::from(b));
    match mode {
        1 => {
            // cmvs-20071117 0x41c640: integer RGB mean + 1, then tint /256.
            // White maps exactly to the tint, and the original alpha is untouched.
            for pixel in src.as_chunks::<4>().0 {
                let gray =
                    (u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2])) / 3 + 1;
                dst.extend_from_slice(&[
                    ((gray * rf) >> 8) as u8,
                    ((gray * gf) >> 8) as u8,
                    ((gray * bf) >> 8) as u8,
                    pixel[3],
                ]);
            }
        }
        17 => {
            // Base 0x14003359e / Aoitori 0x140037b2e: truncate twice,
            // including the 255/256 colour factor for white.
            for pixel in src.as_chunks::<4>().0 {
                let gray = (76 * u32::from(pixel[0])
                    + 150 * u32::from(pixel[1])
                    + 29 * u32::from(pixel[2]))
                    >> 8;
                dst.extend_from_slice(&[
                    ((gray * rf) >> 8) as u8,
                    ((gray * gf) >> 8) as u8,
                    ((gray * bf) >> 8) as u8,
                    pixel[3],
                ]);
            }
        }
        _ => {
            for pixel in src.as_chunks::<4>().0 {
                dst.extend_from_slice(&[
                    ((u32::from(pixel[0]) * rf) >> 7).min(255) as u8,
                    ((u32::from(pixel[1]) * gf) >> 7).min(255) as u8,
                    ((u32::from(pixel[2]) * bf) >> 7).min(255) as u8,
                    pixel[3],
                ]);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn filter_mode2_avx2(src: &[u8], out: *mut u8, r: u8, g: u8, b: u8) -> usize {
    use std::arch::x86_64::*;
    let chunks = src.len() / 32;
    let zero = _mm256_setzero_si256();
    let (r, g, b) = (i16::from(r), i16::from(g), i16::from(b));
    let factor = _mm256_setr_epi16(r, g, b, 128, r, g, b, 128, r, g, b, 128, r, g, b, 128);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 32 <= src.len()` and `out` has capacity `src.len()`.
        unsafe {
            let v = _mm256_loadu_si256(src.as_ptr().add(i).cast::<__m256i>());
            let lo =
                _mm256_srli_epi16::<7>(_mm256_mullo_epi16(_mm256_unpacklo_epi8(v, zero), factor));
            let hi =
                _mm256_srli_epi16::<7>(_mm256_mullo_epi16(_mm256_unpackhi_epi8(v, zero), factor));
            _mm256_storeu_si256(out.add(i).cast::<__m256i>(), _mm256_packus_epi16(lo, hi));
        }
        i += 32;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn filter_mode2_sse2(src: &[u8], out: *mut u8, r: u8, g: u8, b: u8) -> usize {
    use std::arch::x86_64::*;
    let chunks = src.len() / 16;
    let zero = _mm_setzero_si128();
    let (r, g, b) = (i16::from(r), i16::from(g), i16::from(b));
    let factor = _mm_setr_epi16(r, g, b, 128, r, g, b, 128);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 16 <= src.len()` and `out` has capacity `src.len()`.
        unsafe {
            let v = _mm_loadu_si128(src.as_ptr().add(i).cast::<__m128i>());
            let lo = _mm_srli_epi16::<7>(_mm_mullo_epi16(_mm_unpacklo_epi8(v, zero), factor));
            let hi = _mm_srli_epi16::<7>(_mm_mullo_epi16(_mm_unpackhi_epi8(v, zero), factor));
            _mm_storeu_si128(out.add(i).cast::<__m128i>(), _mm_packus_epi16(lo, hi));
        }
        i += 16;
    }
    i
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn filter_mode2_neon(src: &[u8], out: *mut u8, r: u8, g: u8, b: u8) -> usize {
    use std::arch::aarch64::*;
    let chunks = src.len() / 64;
    let vr = vdup_n_u8(r);
    let vg = vdup_n_u8(g);
    let vb = vdup_n_u8(b);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 64 <= src.len()` and `out` has capacity `src.len()`.
        unsafe {
            let px = vld4q_u8(src.as_ptr().add(i));
            let scale = |ch: uint8x16_t, f: uint8x8_t| -> uint8x16_t {
                let lo = vqshrn_n_u16::<7>(vmull_u8(vget_low_u8(ch), f));
                let hi = vqshrn_n_u16::<7>(vmull_u8(vget_high_u8(ch), f));
                vcombine_u8(lo, hi)
            };
            vst4q_u8(
                out.add(i),
                uint8x16x4_t(scale(px.0, vr), scale(px.1, vg), scale(px.2, vb), px.3),
            );
        }
        i += 64;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn filter_mode17_avx2(src: &[u8], out: *mut u8, r: u8, g: u8, b: u8) -> usize {
    use std::arch::x86_64::*;
    let chunks = src.len() / 32;
    let zero = _mm256_setzero_si256();
    let weights = _mm256_setr_epi16(
        76, 150, 29, 0, 76, 150, 29, 0, 76, 150, 29, 0, 76, 150, 29, 0,
    );
    let (r, g, b) = (i16::from(r), i16::from(g), i16::from(b));
    let factor = _mm256_setr_epi16(r, g, b, 0, r, g, b, 0, r, g, b, 0, r, g, b, 0);
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 32 <= src.len()` and `out` has capacity `src.len()`.
        unsafe {
            let v = _mm256_loadu_si256(src.as_ptr().add(i).cast::<__m256i>());
            let half = |px16: __m256i| -> __m256i {
                let m = _mm256_madd_epi16(px16, weights);
                let sum = _mm256_add_epi32(m, _mm256_shuffle_epi32::<0xb1>(m));
                let gray = _mm256_srli_epi32::<8>(sum);
                let rep = _mm256_shufflehi_epi16::<0x00>(_mm256_shufflelo_epi16::<0x00>(gray));
                _mm256_srli_epi16::<8>(_mm256_mullo_epi16(rep, factor))
            };
            let lo = half(_mm256_unpacklo_epi8(v, zero));
            let hi = half(_mm256_unpackhi_epi8(v, zero));
            let rgb = _mm256_packus_epi16(lo, hi);
            let res = _mm256_or_si256(rgb, _mm256_and_si256(v, alpha_mask));
            _mm256_storeu_si256(out.add(i).cast::<__m256i>(), res);
        }
        i += 32;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn filter_mode17_sse2(src: &[u8], out: *mut u8, r: u8, g: u8, b: u8) -> usize {
    use std::arch::x86_64::*;
    let chunks = src.len() / 16;
    let zero = _mm_setzero_si128();
    let weights = _mm_setr_epi16(76, 150, 29, 0, 76, 150, 29, 0);
    let (r, g, b) = (i16::from(r), i16::from(g), i16::from(b));
    let factor = _mm_setr_epi16(r, g, b, 0, r, g, b, 0);
    let alpha_mask = _mm_set1_epi32(0xff00_0000u32 as i32);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 16 <= src.len()` and `out` has capacity `src.len()`.
        unsafe {
            let v = _mm_loadu_si128(src.as_ptr().add(i).cast::<__m128i>());
            let half = |px16: __m128i| -> __m128i {
                let m = _mm_madd_epi16(px16, weights);
                let sum = _mm_add_epi32(m, _mm_shuffle_epi32::<0xb1>(m));
                let gray = _mm_srli_epi32::<8>(sum);
                let rep = _mm_shufflehi_epi16::<0x00>(_mm_shufflelo_epi16::<0x00>(gray));
                _mm_srli_epi16::<8>(_mm_mullo_epi16(rep, factor))
            };
            let lo = half(_mm_unpacklo_epi8(v, zero));
            let hi = half(_mm_unpackhi_epi8(v, zero));
            let rgb = _mm_packus_epi16(lo, hi);
            let res = _mm_or_si128(rgb, _mm_and_si128(v, alpha_mask));
            _mm_storeu_si128(out.add(i).cast::<__m128i>(), res);
        }
        i += 16;
    }
    i
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn filter_mode17_neon(src: &[u8], out: *mut u8, r: u8, g: u8, b: u8) -> usize {
    use std::arch::aarch64::*;
    let chunks = src.len() / 64;
    let w_r = vdup_n_u8(76);
    let w_g = vdup_n_u8(150);
    let w_b = vdup_n_u8(29);
    let vr = vdup_n_u8(r);
    let vg = vdup_n_u8(g);
    let vb = vdup_n_u8(b);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 64 <= src.len()` and `out` has capacity `src.len()`.
        unsafe {
            let px = vld4q_u8(src.as_ptr().add(i));
            let gray_lo = vshrn_n_u16::<8>(vmlal_u8(
                vmlal_u8(vmull_u8(vget_low_u8(px.0), w_r), vget_low_u8(px.1), w_g),
                vget_low_u8(px.2),
                w_b,
            ));
            let gray_hi = vshrn_n_u16::<8>(vmlal_u8(
                vmlal_u8(vmull_u8(vget_high_u8(px.0), w_r), vget_high_u8(px.1), w_g),
                vget_high_u8(px.2),
                w_b,
            ));
            let tint = |f: uint8x8_t| -> uint8x16_t {
                vcombine_u8(
                    vshrn_n_u16::<8>(vmull_u8(gray_lo, f)),
                    vshrn_n_u16::<8>(vmull_u8(gray_hi, f)),
                )
            };
            vst4q_u8(out.add(i), uint8x16x4_t(tint(vr), tint(vg), tint(vb), px.3));
        }
        i += 64;
    }
    i
}

// A 0x38c8-byte object freshly built by 0x14003a3c0, including 768 child pointers.
/// A drawable scene object with an optional image, children, and effect state.
///
/// Owned by [`SceneHost`] or a message window. Renderers read its current state;
/// advancing it does not draw or allocate a device texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneObject {
    /// Optional collision mesh vertex buffer; each `[x, y, z]` vertex is stored as raw `f32` bit
    /// patterns, and every three consecutive vertices form a triangle.
    // Object +6208.
    pub collision_vertices: Option<Vec<[u32; 3]>>,
    /// Primary image attached to this object (`None` until loaded or after a silent decode miss).
    pub image: Option<ObjectImage>,
    /// Optional secondary texture bound alongside `image` (controlled by [`DrawState::texture_mode`],
    /// such as screen-space alpha masking in mode `4`).
    // Object +6184 (0x2035).
    pub secondary_image: Option<ObjectImage>,
    /// Child scene objects indexed by child slot (capacity depends on engine profile: `256`, `512`, `768`, or `1024`).
    // Child pointers at +8 (0x2022/0x2038/0x2050).
    pub children: BTreeMap<u16, SceneObject>,
    /// Draw parameters and attached animation/motion tracks.
    // Object +6192 (0x14001ee40).
    pub draw: Option<DrawState>,
    /// Bitmask of parent-to-child inheritance flags (bit 31 marks child-object creation).
    // Object +6248.
    pub flags: u32,
    /// Visibility flag; hidden objects are skipped during draw queue preparation.
    // Object +6244 (constructor 1; skipped by 0x14003de80 when 0; set by 0x2215).
    pub shown: bool,
    /// Logical reference canvas dimensions `[width, height]`; a zero width (`logical_size[0] == 0`)
    /// uses the active screen width (scale `1.0`).
    // Object +6256/+6260 (0x14003b350 scaling; set by 0x217c / 0x202a).
    pub logical_size: [u32; 2],
    /// Disposal mark set when a terminating animation or track ends with `-2`.
    // Object +14500 (set by 0x14003d0c0; parents then remove marked children).
    pub dispose: bool,
    /// Active crossfade image-replacement state and retained previous/overlap objects.
    // Object +14504/+14512/+14520.
    pub change: Option<Box<ImageChange>>,
    /// Optional per-object special effect (row wave or afterimages) and its independent child list
    /// (inactive when `words[0] == 0`).
    // Object +6264..+6304 and independent +6152 list.
    pub special_effect: Option<Box<ObjectEffect>>,
}
impl SceneObject {
    /// 0x14003d0c0 limited to scale (+112), rotation (+120), opacity (+128), frame animation (+136), XY (+144), and XYZ (+152) of
    /// 0x14001f5c0, in that order: with a draw state, advance each, freeing a channel when it
    /// ends and marking the object for disposal when it ended with -2; then, once children
    /// were created (+6248 bit 31), update each child and destroy the marked ones. The other
    /// effect types outside these channels are not modeled.
    pub(crate) fn advance_effects(&mut self, delta: u32) {
        if let Some(draw) = self.draw.as_mut() {
            if let Some(track) = draw.scale_motion.as_deref_mut()
                && let Some(end) = track.advance(delta, &mut draw.words)
            {
                draw.scale_motion = None;
                self.dispose |= end == -2;
            }
            if let Some(track) = draw.rotation_track.as_deref_mut()
                && let Some(end) = track.advance(delta, &mut draw.words)
            {
                draw.rotation_track = None;
                self.dispose |= end == -2;
            }
            if let Some(track) = draw.opacity_track.as_deref_mut()
                && let Some(end) = track.advance(delta, &mut draw.words)
            {
                draw.opacity_track = None;
                self.dispose |= end == -2;
            }
            if let Some(animation) = draw.animation.as_deref_mut()
                && let Some(end) = animation.advance(delta, &mut draw.words)
            {
                draw.animation = None;
                self.dispose |= end == -2;
            }
            if let Some(motion) = draw.position_motion.as_deref_mut()
                && let Some(end) = motion.advance(delta, &mut draw.words)
            {
                draw.position_motion = None;
                self.dispose |= end == -2;
            }
            if let Some(motion) = draw.world_motion.as_deref_mut()
                && let Some(end) = motion.advance(delta, &mut draw.words)
            {
                draw.world_motion = None;
                self.dispose |= end == -2;
            }
        }
        if (self.flags as i32) < 0 {
            for child in self.children.values_mut() {
                child.advance_effects(delta);
            }
            self.children.retain(|_, child| !child.dispose);
        }
        self.advance_change(delta);
        if let Some(effect) = self.special_effect.as_mut()
            && effect.words[0] != 0
            && let Some(draw) = self.draw.as_ref()
        {
            effect.advance(delta, draw);
        }
    }
}
impl Default for SceneObject {
    fn default() -> Self {
        Self {
            image: None,
            secondary_image: None,
            collision_vertices: None,
            children: BTreeMap::new(),
            draw: None,
            flags: 0x7fff_ffff,
            shown: true,
            logical_size: [0, 0],
            dispose: false,
            change: None,
            special_effect: None,
        }
    }
}

/// Drawing properties and active animation tracks for a scene object.
///
/// The internal 22-word block preserves the native engine representation; use the
/// typed accessors below (or [`Self::snapshot_words`] for read-only snapshot inspection)
/// rather than indexing raw words directly.
// Original fields are addressed by byte offset / 4; world XYZ: 0x2072..0x2074,
// projection parameters: 0x2070/0x2071. Unimplemented setters stay pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawState {
    pub(crate) words: [u32; 22],
    /// Secondary texture mapping mode.
    // DrawState +88 (0x2321).
    pub texture_mode: u32,
    /// Nonzero selects subtractive texture color blending (`SUBTRACT`) instead of `MODULATE`.
    // DrawState +104 (0x2322).
    pub texture_subtract: u32,
    /// Raw `f32` depth bias added to world Z when computing the projected draw-queue key.
    // DrawState +108 (0x2075; 0x14001f360; copied by 0x22c4 / 0x14001f520).
    pub depth_bias: u32,
    /// Optional floating-point XY scale interpolation track.
    // DrawState +112.
    pub scale_motion: Option<Box<ScaleMotion>>,
    /// Optional signed hundredth-degree rotation track.
    // DrawState +120.
    pub rotation_track: Option<Box<RotationTrack>>,
    /// Optional opacity interpolation track.
    // DrawState +128.
    pub opacity_track: Option<Box<OpacityTrack>>,
    /// Optional sprite-sheet frame animation.
    // DrawState +136.
    pub animation: Option<Box<Animation>>,
    /// Optional 2D integer XY keyframe motion track.
    // DrawState +144.
    pub position_motion: Option<Box<PositionMotion>>,
    /// Optional 3D floating-point world XYZ keyframe motion track.
    // DrawState +152 (0x21f9..0x21fd).
    pub world_motion: Option<Box<WorldMotion>>,
}

impl DrawState {
    /// Coordinate mode (`0` = 2D screen, `1`/`2` = screen-projected, `5` = float 2D).
    pub fn coordinate_mode(&self) -> u32 {
        self.words[0]
    }
    /// Set the coordinate mode.
    pub fn set_coordinate_mode(&mut self, mode: u32) {
        self.words[0] = mode;
    }
    /// Blend mode (`0` = opaque, `1` = alpha, `2` = additive, etc.).
    pub fn blend_mode(&self) -> u32 {
        self.words[1]
    }
    /// Set the blend mode.
    pub fn set_blend_mode(&mut self, mode: u32) {
        self.words[1] = mode;
    }
    /// Source rectangle `[x, y, width, height]` in texels.
    pub fn source_rect(&self) -> [u32; 4] {
        [self.words[2], self.words[3], self.words[4], self.words[5]]
    }
    /// Set the source rectangle `[x, y, width, height]` in texels.
    pub fn set_source_rect(&mut self, rect: [u32; 4]) {
        self.words[2..6].copy_from_slice(&rect);
    }
    /// Set only the source `[width, height]` while preserving source `[x, y]`.
    pub fn set_source_size(&mut self, width: u32, height: u32) {
        self.words[4] = width;
        self.words[5] = height;
    }
    /// Pivot/origin `[x, y]` as raw 32-bit words.
    pub fn origin_raw(&self) -> [u32; 2] {
        [self.words[6], self.words[7]]
    }
    /// Set the pivot/origin `[x, y]` as raw 32-bit words.
    pub fn set_origin_raw(&mut self, origin: [u32; 2]) {
        self.words[6..8].copy_from_slice(&origin);
    }
    /// 2D position `[x, y]` in signed logical pixels.
    pub fn position(&self) -> [i32; 2] {
        [self.words[8] as i32, self.words[9] as i32]
    }
    /// 2D position `[x, y]` as raw 32-bit words.
    pub fn position_raw(&self) -> [u32; 2] {
        [self.words[8], self.words[9]]
    }
    /// Set the 2D position `[x, y]` in signed logical pixels.
    pub fn set_position(&mut self, pos: [i32; 2]) {
        self.words[8] = pos[0] as u32;
        self.words[9] = pos[1] as u32;
    }
    /// Set the 2D position `[x, y]` as raw 32-bit words.
    pub fn set_position_raw(&mut self, pos: [u32; 2]) {
        self.words[8..10].copy_from_slice(&pos);
    }
    /// Integer screen-space offset for 2D (`0`) or floating-point 2D (`5`) coordinate modes.
    pub fn screen_offset(&self) -> Option<[i32; 2]> {
        match self.words[0] {
            0 => Some(self.position()),
            5 => {
                let values = [self.words[11], self.words[12]].map(f32::from_bits);
                if values
                    .iter()
                    .any(|v| !(-2147483648.0..2147483648.0).contains(v))
                {
                    return None;
                }
                Some(values.map(|v| v as i32))
            }
            _ => None,
        }
    }
    /// Layer ordering key.
    pub fn layer(&self) -> u32 {
        self.words[10]
    }
    /// Set the layer ordering key.
    pub fn set_layer(&mut self, layer: u32) {
        self.words[10] = layer;
    }
    /// World `[x, y, z]` coordinates as raw IEEE-754 `f32` bit patterns.
    pub fn world_position_bits(&self) -> [u32; 3] {
        [self.words[11], self.words[12], self.words[13]]
    }
    /// Set world `[x, y, z]` coordinates from raw `f32` bit patterns.
    pub fn set_world_position_bits(&mut self, bits: [u32; 3]) {
        self.words[11..14].copy_from_slice(&bits);
    }
    /// Solid-fill color word (`0x00RRGGBB`).
    pub fn color(&self) -> u32 {
        self.words[14]
    }
    /// Set the solid-fill color word (`0x00RRGGBB`).
    pub fn set_color(&mut self, color: u32) {
        self.words[14] = color;
    }
    /// Camera projection parameter words (`[0x2070, 0x2071]`) as raw `f32` bit patterns.
    pub fn projection_bits(&self) -> [u32; 2] {
        [self.words[15], self.words[16]]
    }
    /// Set camera projection parameter words from raw `f32` bit patterns.
    pub fn set_projection_bits(&mut self, bits: [u32; 2]) {
        self.words[15..17].copy_from_slice(&bits);
    }
    /// Object opacity word (`0..=255`, or engine-specific raw values).
    pub fn opacity(&self) -> u32 {
        self.words[17]
    }
    /// Set the raw object opacity word.
    pub fn set_opacity(&mut self, opacity: u32) {
        self.words[17] = opacity;
    }
    /// `[scale_x, scale_y]` as `f32` values.
    pub fn scale(&self) -> [f32; 2] {
        [
            f32::from_bits(self.words[18]),
            f32::from_bits(self.words[19]),
        ]
    }
    /// `[scale_x, scale_y]` as raw `f32` bit patterns.
    pub fn scale_bits(&self) -> [u32; 2] {
        [self.words[18], self.words[19]]
    }
    /// Set `[scale_x, scale_y]` from `f32` values.
    pub fn set_scale(&mut self, scale: [f32; 2]) {
        self.words[18] = scale[0].to_bits();
        self.words[19] = scale[1].to_bits();
    }
    /// Set `[scale_x, scale_y]` from raw `f32` bit patterns.
    pub fn set_scale_bits(&mut self, bits: [u32; 2]) {
        self.words[18..20].copy_from_slice(&bits);
    }
    /// Rotation angle in signed hundredths of a degree.
    pub fn rotation_hundredths(&self) -> i32 {
        self.words[20] as i32
    }
    /// Raw rotation word (hundredths of a degree as `u32`).
    pub fn rotation_raw(&self) -> u32 {
        self.words[20]
    }
    /// Set the rotation angle in signed hundredths of a degree.
    pub fn set_rotation_hundredths(&mut self, hundredths: i32) {
        self.words[20] = hundredths as u32;
    }
    /// Set the raw rotation word.
    pub fn set_rotation_raw(&mut self, raw: u32) {
        self.words[20] = raw;
    }
    /// Cross-fade factor (`0..=256`, default `256`).
    pub fn fade_factor(&self) -> u32 {
        self.words[21]
    }
    /// Set the cross-fade factor (`0..=256`).
    pub fn set_fade_factor(&mut self, factor: u32) {
        self.words[21] = factor;
    }
    /// Read-only copy of the 22 native draw-state words (snapshot `0x700` layout).
    pub fn snapshot_words(&self) -> [u32; 22] {
        self.words
    }
}
impl Default for DrawState {
    fn default() -> Self {
        let mut words = [0; 22];
        words[1] = 1;
        words[17] = 255;
        words[18] = 1.0f32.to_bits();
        words[19] = 1.0f32.to_bits();
        words[21] = 256;
        Self {
            words,
            texture_mode: 0,
            texture_subtract: 0,
            depth_bias: 0,
            scale_motion: None,
            rotation_track: None,
            opacity_track: None,
            animation: None,
            position_motion: None,
            world_motion: None,
        }
    }
}

/// Draw-state setters shared by 0x2044..0x2048 and the message window object commands.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DrawSetter {
    /// 0x14003b070: source x/y/width/height.
    Source([u32; 4]),
    /// 0x14003b0a0: origin x/y.
    Origin([u32; 2]),
    /// 0x14003b0b0: position x/y.
    Position([u32; 2]),
    /// 0x14003b0d0: layer.
    Layer(u32),
    /// 0x14003b0e0: opacity, capped at 255 as a signed value (negative values are kept).
    Opacity(u32),
}
impl DrawState {
    pub(crate) fn set(&mut self, setter: DrawSetter) {
        match setter {
            DrawSetter::Source(rect) => self.words[2..6].copy_from_slice(&rect),
            DrawSetter::Origin(point) => self.words[6..8].copy_from_slice(&point),
            DrawSetter::Position(point) => self.words[8..10].copy_from_slice(&point),
            DrawSetter::Layer(layer) => self.words[10] = layer,
            DrawSetter::Opacity(opacity) => self.words[17] = (opacity as i32).min(255) as u32,
        }
    }
}

/// Immutable engine-build scene configuration derived from [`crate::profile::EngineProfile`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SceneConfig {
    pub(crate) child_slots: ChildSlots,
    pub(crate) collision_x87_arithmetic: bool,
    pub(crate) allow_filter_mode_one: bool,
    pub(crate) allow_rotation_hold: bool,
    pub(crate) legacy_world_motion: bool,
    pub(crate) allow_legacy_sine_modes: bool,
    pub(crate) allow_screen_coordinates_one: bool,
    pub(crate) allow_logical_screen_scale: bool,
    pub(crate) allow_projected_parent_rotation: bool,
    /// HAROUSE 0x43b0b0 and MEMORIA 0x43e2f0: horizontal/vertical 0x100 triangle wave.
    pub(crate) allow_triangle_quake: bool,
    /// cmvs-20070119 0x42b9d0: every nonzero waveform nibble is the triangle wave.
    pub(crate) allow_legacy_triangle_quake: bool,
    /// cmvs-20070119 0x4076f0: a nonzero 0x22c4 selector loads from the stand table.
    pub(crate) allow_stand_change_table: bool,
}

impl SceneConfig {
    pub(crate) fn for_profile(profile: &crate::profile::EngineProfile) -> Self {
        use crate::profile::InspectedBuild;

        let build = profile.inspected_build();
        Self {
            child_slots: ChildSlots::for_profile(profile),
            collision_x87_arithmetic: matches!(
                build,
                Some(InspectedBuild::Cmvs20090815 | InspectedBuild::Cmvs20100314)
            ),
            allow_filter_mode_one: matches!(
                build,
                Some(
                    InspectedBuild::Cmvs20071117
                        | InspectedBuild::Cmvs20090815
                        | InspectedBuild::Cmvs20100314
                )
            ),
            allow_rotation_hold: build == Some(InspectedBuild::Cmvs20070119),
            legacy_world_motion: build == Some(InspectedBuild::Cmvs20070119),
            allow_legacy_sine_modes: profile.uses_legacy_sine_modes(),
            allow_screen_coordinates_one: matches!(
                build,
                Some(
                    InspectedBuild::Cmvs20070119
                        | InspectedBuild::Cmvs20080719
                        | InspectedBuild::Cmvs20080903
                        | InspectedBuild::Cmvs20090815
                        | InspectedBuild::Cmvs20100314
                )
            ),
            allow_logical_screen_scale: matches!(
                build,
                Some(InspectedBuild::Cmvs20101211 | InspectedBuild::Cmvs20100314)
            ),
            allow_projected_parent_rotation: build == Some(InspectedBuild::Cmvs20080719),
            allow_triangle_quake: matches!(
                build,
                Some(
                    InspectedBuild::Cmvs20080719
                        | InspectedBuild::Cmvs20090815
                        | InspectedBuild::Cmvs20100314
                )
            ),
            allow_legacy_triangle_quake: build == Some(InspectedBuild::Cmvs20070119),
            allow_stand_change_table: build == Some(InspectedBuild::Cmvs20070119),
        }
    }
}

/// Scene-object slots, retained transitions, and effects updated by script commands.
///
/// Read this state with [`crate::render::scene_render`] or a host renderer. It does not own
/// a graphics device. Frame progression is coordinated by [`crate::runtime::Runtime`].
#[derive(Debug, Default)]
pub struct SceneHost {
    pub(crate) config: SceneConfig,
    screen_size: crate::render::viewport::ScreenSize,
    pub(crate) legacy_flakes: BTreeMap<u8, effects::LegacyFlakes>,
    pub(crate) rain_effects: BTreeMap<u8, effects::RainEffect>,
    pub(crate) fragment_effects: BTreeMap<u8, effects::FragmentEffect>,
    pub(crate) collision_effects: BTreeMap<u8, effects::CollisionEffect>,
    pub(crate) particle_effects: BTreeMap<u8, effects::ParticleEffect>,
    pub(crate) falling_effects: BTreeMap<u8, effects::FallingEffect>,
    pub(crate) legacy_effects: BTreeMap<u8, effects::LegacyEffect>,
    clear: ClearState,
    objects: BTreeMap<u8, SceneObject>,
    fade: crate::render::fade::FadeHost,
    /// Engine +4632 and +4648; see `mask`.
    masks: [Option<MaskTransition>; 2],
    /// Engine +4624; see `quake`.
    quake: Option<Quake>,
    /// Engine +4640; see `strip`.
    strip: Option<StripWipe>,
    /// CVNS +5696 (`0x2008`): defaults to backdrop clear enabled (`false` = enabled).
    cvns_backdrop_disabled: bool,
    /// CVNS +5695 (`0x2009`): optional screen/layer fade mix `0..=256` (`None` = 256).
    cvns_layer_fade_alpha: Option<u16>,
    /// CVNS (`cvns-20090203`) 2D image buffers, 1536 sprites, fade, mask wipe, and quake.
    cvns: Option<Box<cvns::CvnsScene>>,
    /// Transient UI drawn over scene layers, outside the game's sprite slots.
    pub(crate) modal_panel: Option<([i64; 4], ObjectImage)>,
    pub(crate) modal_movie: Option<ObjectImage>,
}
impl SceneHost {
    /// Creates a [`SceneHost`] configured for `profile`'s engine family and child-slot capacity.
    pub fn for_profile(profile: &crate::profile::EngineProfile) -> Self {
        Self {
            config: SceneConfig::for_profile(profile),
            cvns: profile
                .is_cvns()
                .then(|| Box::new(cvns::CvnsScene::default())),
            ..Self::default()
        }
    }

    fn supports_image_filter_mode(&self, mode: u32) -> bool {
        matches!(mode, 2 | 17 | 256 | 512) || mode == 1 && self.config.allow_filter_mode_one
    }

    pub fn screen_size(&self) -> [u32; 2] {
        self.screen_size.pixels()
    }
    pub fn set_screen_size(&mut self, size: crate::render::viewport::ScreenSize) {
        self.screen_size = size;
    }
    pub(crate) fn snapshot_preview(clear: ClearState, objects: BTreeMap<u8, SceneObject>) -> Self {
        Self {
            clear,
            objects,
            ..Self::default()
        }
    }
    pub fn fade(&self) -> &crate::render::fade::FadeHost {
        &self.fade
    }
    pub fn fade_mut(&mut self) -> &mut crate::render::fade::FadeHost {
        &mut self.fade
    }
    /// Advances all scene object animations/tracks, removes disposed objects, and updates fade,
    /// strip wipe, mask transitions, screen quake, and active CVNS scene state by `delta`
    /// milliseconds.
    // Slot part of main frame update 0x140015900: each object runs 0x14003d0c0, disposal reads +14500 (0x14003a780);
    // quake also advances here (originally in render pass 0x140015da0).
    pub fn advance_frame(&mut self, delta: u32) {
        for object in self.objects.values_mut() {
            object.advance_effects(delta);
        }
        self.objects.retain(|_, object| !object.dispose);
        self.fade.advance(delta);
        self.advance_strip(delta);
        self.advance_mask(delta);
        self.advance_quake(delta);
        if let Some(cvns) = self.cvns.as_mut() {
            let before = self.cvns_layer_fade_alpha.unwrap_or(256);
            let mut level = before;
            let active_fade = cvns.fade.is_some();
            cvns.advance_frame(delta, &mut self.clear.color, &mut level);
            if active_fade || level != before {
                self.cvns_layer_fade_alpha = Some(level);
            }
        }
    }
    pub fn enable_cvns(&mut self) {
        self.cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsScene::default()));
    }
    pub fn cvns(&self) -> Option<&cvns::CvnsScene> {
        self.cvns.as_deref()
    }
    pub fn cvns_mut(&mut self) -> &mut cvns::CvnsScene {
        self.cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsScene::default()))
    }
    pub(crate) fn cvns_backdrop_disabled(&self) -> bool {
        self.cvns_backdrop_disabled
    }
    pub(crate) fn cvns_layer_fade_alpha(&self) -> Option<u16> {
        self.cvns_layer_fade_alpha
    }
    pub(crate) fn restore_cvns(
        &mut self,
        clear: ClearState,
        backdrop_disabled: bool,
        layer_fade_alpha: Option<u16>,
        cvns: cvns::CvnsScene,
    ) {
        *self = Self {
            screen_size: self.screen_size,
            config: self.config,
            clear,
            cvns_backdrop_disabled: backdrop_disabled,
            cvns_layer_fade_alpha: layer_fade_alpha,
            cvns: Some(Box::new(cvns)),
            ..Self::default()
        };
    }
    pub(crate) fn handle_cvns_image(
        &mut self,
        call: &mut Call<'_>,
        source: &mut dyn ImageSource,
    ) -> Result<Flow, Box<dyn Error + Send + Sync>> {
        let size = self.screen_size.pixels();
        let backdrop = (
            !self.cvns_backdrop_disabled,
            self.clear.color,
            self.cvns_layer_fade_alpha.unwrap_or(256),
        );
        self.cvns_mut().handle_image(call, source, size, backdrop)
    }
    pub(crate) fn handle_cvns(
        &mut self,
        call: &mut Call<'_>,
    ) -> Result<Flow, Box<dyn Error + Send + Sync>> {
        let mut level = self.cvns_layer_fade_alpha.unwrap_or(256);
        let mut color = self.clear.color;
        let flow = self.cvns_mut().handle(call, &mut color, &mut level)?;
        self.clear.color = color;
        if self.cvns_layer_fade_alpha.is_some() || level != 256 {
            self.cvns_layer_fade_alpha = Some(level);
        }
        Ok(flow)
    }
    pub(crate) fn wait_cvns(
        &mut self,
        call: &mut Call<'_>,
        input: &mut crate::host::input::ActionInput,
        gate: crate::render::fade::SkipGate,
    ) -> Result<Flow, Box<dyn Error + Send + Sync>> {
        let mut level = self.cvns_layer_fade_alpha.unwrap_or(256);
        let mut color = self.clear.color;
        let flow = self
            .cvns_mut()
            .wait(call, input, gate, &mut color, &mut level)?;
        self.clear.color = color;
        if self.cvns_layer_fade_alpha.is_some() || level != 256 {
            self.cvns_layer_fade_alpha = Some(level);
        }
        Ok(flow)
    }
    pub fn clear(&self) -> ClearState {
        self.clear
    }
    pub fn clear_enabled(&self) -> bool {
        !self.cvns_backdrop_disabled
    }
    pub fn layer_fade_alpha(&self) -> u16 {
        self.cvns_layer_fade_alpha.unwrap_or(256)
    }
    fn handle_cvns_backdrop(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let names = argument_names(call.command);
        match call.command {
            0x408 => {
                let enabled = call.argument(4, names[0])? != 0;
                call.complete(0x4004)?;
                self.cvns_backdrop_disabled = !enabled;
            }
            0x409 => {
                let alpha = call.argument(4, names[0])?;
                let color = call.argument(8, names[1])?;
                call.complete(0x4008)?;
                self.clear.color = color;
                self.cvns_layer_fade_alpha = Some(alpha.min(256) as u16);
                if let Some(cvns) = self.cvns.as_mut() {
                    cvns.fade = None;
                }
            }
            0x40c => {
                for (i, name) in names.iter().enumerate() {
                    call.argument(4 * (i + 1), name)?;
                }
                call.complete(0x4010)?;
            }
            0x40b => {
                let color = call.argument(4, names[0])?;
                call.complete(0x4004)?;
                self.clear.color = color;
            }
            0x40d => {
                call.complete(0x4000)?;
            }
            _ => unreachable!("handled CVNS backdrop command"),
        }
        Ok(())
    }
    pub fn object(&self, slot: u8) -> Option<&SceneObject> {
        self.objects.get(&slot)
    }
    pub fn objects(&self) -> &BTreeMap<u8, SceneObject> {
        &self.objects
    }
    pub(crate) fn take_object(&mut self, slot: u8) -> Option<SceneObject> {
        self.objects.remove(&slot)
    }
    /// For other verified command families that drive scene objects (0x2215).
    pub(crate) fn object_mut(&mut self, slot: u8) -> Option<&mut SceneObject> {
        self.objects.get_mut(&slot)
    }
    /// A fresh slot object, as 0x22bd creates for a negative child index.
    pub(crate) fn replace_object(&mut self, slot: u8, object: SceneObject) {
        self.objects.insert(slot, object);
    }
    /// 0x2308 creates a fresh object bound to the scene movie's first decoded frame.
    pub(crate) fn replace_movie_object(&mut self, slot: u8, object: SceneObject) {
        self.objects.insert(slot, object);
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        if command == 0x328 {
            return self.create_object_effect(call);
        }
        if command == 0x2ae {
            return self.query_fragments(call);
        }
        if matches!(call.command, 0x1e5..=0x1e9) {
            return self.rotation(call);
        }
        if matches!(call.command, 0x1e0..=0x1e4) {
            return self.handle_scale_motion(call);
        }
        if matches!(call.command, 0x1ef..=0x1f3) {
            return self.handle_frame_animation(call);
        }
        if matches!(call.command, 0x1f4..=0x1f8) {
            return self.handle_position_motion(call);
        }
        if matches!(call.command, 0x1f9..=0x1fd) {
            return self.handle_world_motion(call);
        }
        if matches!(call.command, 0x220..=0x223) {
            return self.fade.handle(call);
        }

        if command == 0x78 {
            return self.world_position(call);
        }
        if command == 0x329 {
            let slot = call.argument(4, argument_names(call.command)[0])?;
            let object = u8::try_from(slot)
                .ok()
                .and_then(|slot| self.objects.get_mut(&slot))
                .ok_or_else(|| {
                    error(
                        pc,
                        0x2329,
                        "effect reset needs an existing object in slots 0..255",
                    )
                })?;
            call.complete(0x4004)?;
            // 0x14003b6a0 -> 0x14003a880: resets the special-effect header and
            // destroys the independent +6152 list. Ordinary +8 child slots remain.
            if let Some(effect) = &mut object.special_effect {
                effect.reset();
            }
            return Ok(());
        }
        if matches!(command, 0x2c5 | 0x2c6) {
            return self.control_change(call);
        }
        if matches!(
            command,
            0x22 | 0x25 | 0x2d | 0x2e | 0x40 | 0x42..=0x4c | 0x50 | 0x70..=0x75 | 0x321 | 0x322
        ) {
            return self.handle_object(call);
        }
        if command == 0x23 {
            return self.destroy_child(call);
        }
        if command == 0x26 {
            return self.set_shown(call);
        }
        if matches!(command, 0x27 | 0x28) {
            return self.query_or_move(call);
        }
        if command == 0x33 {
            return self.image_info(call);
        }
        if command == 0x34 {
            return self.pixel(call);
        }
        if command == 0x2a {
            return self.set_logical_size(call);
        }
        if matches!(command, 0x1ea..=0x1ee) {
            return self.opacity(call);
        }
        if command == 0x2f {
            // 0x14006bc50 runs the 0x2021 destructor on all 256 slots and pops nothing.
            // The +4616 fade overlay owns its object outside this table, so it survives.
            call.complete(0x4000)?;
            self.objects.clear();
            return Ok(());
        }
        if matches!(command, 0x408 | 0x409 | 0x40b..=0x40d) {
            return self.handle_cvns_backdrop(call);
        }
        if !matches!(command, 0x2cb | 0x250 | 0x20 | 0x21) {
            return Err(call.error("unregistered command"));
        }
        let op = call.opcode();
        let value = call.argument(4, argument_names(call.command)[0])?;
        let slot = if matches!(command, 0x20 | 0x21) {
            // 0x14006bb00/0x14006bbc0 compare signed against 256: larger values only set
            // +12056 bit 0x10 (unmodeled) and negative values would index before the table.
            match u8::try_from(value as i32) {
                Ok(slot) => Some(slot),
                Err(_) => return Err(error(pc, op, "object slot outside 0..255")),
            }
        } else {
            None
        };
        call.complete(0x4004)?;
        match (command, slot) {
            (0x2cb, _) => self.clear.color = value,
            (0x250, _) => self.clear.depth = value != 0,
            // 0x2020 destroys any existing object in the slot before building a new one.
            (0x20, Some(slot)) => {
                self.objects.insert(slot, SceneObject::default());
            }
            (_, Some(slot)) => {
                self.objects.remove(&slot);
            }
            _ => unreachable!("slot is parsed for object commands"),
        }
        Ok(())
    }

    /// 0x2026: SP-4 object, SP-8 child (negative selects self), SP-12 boolean.
    /// Evidence and build-specific addresses: docs/games/chronoclock/vm-semantics.md.
    /// Missing/invalid targets stay explicit errors: VM +12056 bit 0x10 is unmodeled.
    fn set_shown(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2026, why);
        let slot = call.argument(4, argument_names(call.command)[0])?;
        let child = call.argument(8, argument_names(call.command)[1])? as i32;
        let shown = call.argument(12, argument_names(call.command)[2])? != 0;
        let parent = u8::try_from(slot)
            .ok()
            .and_then(|slot| self.objects.get_mut(&slot))
            .ok_or_else(|| fail("visibility needs an existing object in slots 0..255"))?;
        let target = if child < 0 {
            parent
        } else {
            u16::try_from(child)
                .ok()
                .filter(|id| *id < self.config.child_slots.count())
                .and_then(|id| parent.children.get_mut(&id))
                .ok_or_else(|| {
                    fail("visibility needs an existing child within this build's child table")
                })?
        };
        call.complete(0x400c)?;
        target.shown = shown;
        Ok(())
    }

    /// 0x2023 / 0x14006bd10 -> 0x14003a7d0: remove SP-8 from parent SP-4.
    /// The child index is unsigned: values >=768, including negative i32 bits, are no-ops.
    /// Drop owns the subtree, images and effect state; parent flags/state remain untouched.
    fn destroy_child(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2023, why);
        let raw = call.argument(4, argument_names(call.command)[0])?;
        let child = call.argument(8, argument_names(call.command)[1])?;
        let slot = u8::try_from(raw).map_err(|_| fail("object slot outside 0..255"))?;
        if !self.objects.contains_key(&slot) {
            return Err(fail("child deletion needs an existing parent object"));
        }
        call.complete(0x4008)?;
        if child < u32::from(self.config.child_slots.count()) {
            self.objects
                .get_mut(&slot)
                .expect("validated parent")
                .children
                .remove(&(child as u16));
        }
        Ok(())
    }

    /// SP-4 slot (signed < 256; larger values only set +12056 bit 0x10, negative ones would
    /// index before the table); both pop 8 bytes.
    /// - 0x2027 / 0x14006be00: system result 0 = whether the slot holds an object (negative
    ///   SP-8) or whether that object has child SP-8 (0x14003a760: none at 768 and above).
    /// - 0x2028 / 0x14006bea0: SP-8 is the source slot (same bounds). Destroys the target
    ///   object, moves the source pointer into the target and clears the source. With the
    ///   same occupied slot the original stores the pointer it just freed, which Rust rejects.
    fn query_or_move(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = call.opcode();
        let mut word = |distance| {
            call.argument(distance, argument_names(command)[distance / 4 - 1])
                .map(|value| value as i32)
        };
        let slot = |value: i32| {
            u8::try_from(value).map_err(|_| error(pc, op, "object slot outside 0..255"))
        };
        let target = slot(word(4)?)?;
        let second = word(8)?;
        if command == 0x27 {
            let exists = match self.objects.get(&target) {
                None => false,
                Some(_) if second < 0 => true,
                Some(object) => u16::try_from(second).is_ok_and(|id| {
                    id < self.config.child_slots.count() && object.children.contains_key(&id)
                }),
            };
            call.complete(0x4008)?;
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(exists))
                .expect("slot 0 exists");
            return Ok(());
        }
        let source = slot(second)?;
        if source == target && self.objects.contains_key(&target) {
            return Err(error(
                pc,
                op,
                "moving an object onto its own slot leaves a freed pointer",
            ));
        }
        call.complete(0x4008)?;
        self.objects.remove(&target);
        if let Some(object) = self.objects.remove(&source) {
            self.objects.insert(target, object);
        }
        Ok(())
    }

    /// 0x2033 / 0x14006c7c0: SP-4 slot (signed < 256 with an object; otherwise only +12056
    /// bit 0x10 is set). With an object image (+6176), its info block (vtable +0x18 returns
    /// image +1040) gives system results 1/2 = width/height (+1144/+1148) and 3 = the
    /// 32-bit flag (+1152), and result 0 = 1; without one only result 0 = 0 is written.
    /// Pops 4 bytes.
    fn image_info(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let raw = call.argument(4, argument_names(call.command)[0])? as i32;
        let object = u8::try_from(raw)
            .ok()
            .and_then(|slot| self.objects.get(&slot))
            .ok_or_else(|| {
                error(
                    pc,
                    0x2033,
                    "image query needs an existing object in slots 0..255",
                )
            })?;
        let info = object.image.as_ref().map(|image| {
            [
                image.pixels.width(),
                image.pixels.height(),
                u32::from(image.alpha),
            ]
        });
        call.complete(0x4004)?;
        let state = call.vm.state_mut();
        state
            .set_system_integer(0, u32::from(info.is_some()))
            .expect("slot 0 exists");
        if let Some(info) = info {
            for (slot, value) in (1..).zip(info) {
                state
                    .set_system_integer(slot, value)
                    .expect("slots 1..3 exist");
            }
        }
        Ok(())
    }

    /// 0x2034 / 0x14006ca80: SP-4 slot (as 0x2033), SP-8 child (negative selects the object,
    /// 0x14003a760 otherwise), SP-12/SP-16 signed x/y. Result 0 is image vtable +0x28
    /// (0x140030190): the BGRA dword of the CPU copy at +1160, or 0 outside +1144/+1148 or
    /// without an image. Only file-loaded, unfiltered images are verified to keep that copy
    /// equal to the decoded pixels. Pops 16.
    fn pixel(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2034, why);
        let mut args = [0; 4];
        for (i, arg) in args.iter_mut().enumerate() {
            *arg = call.argument(4 * (i + 1), argument_names(call.command)[i])?;
        }
        let [slot, child, x, y] = args;
        let object = u8::try_from(slot as i32)
            .ok()
            .and_then(|slot| self.objects.get(&slot))
            .ok_or_else(|| fail("pixel query needs an existing object in slots 0..255"))?;
        let target = if (child as i32) < 0 {
            object
        } else {
            u16::try_from(child)
                .ok()
                .filter(|id| *id < self.config.child_slots.count())
                .and_then(|id| object.children.get(&id))
                .ok_or_else(|| {
                    fail("pixel query needs an existing child within this build's child table")
                })?
        };
        let value = match &target.image {
            None => 0,
            Some(image) if image.surface || image.filter.is_some() || image.name.is_empty() => {
                return Err(fail(
                    "pixel reads are verified only for unfiltered file-loaded images",
                ));
            }
            Some(image) => {
                let pixels = &image.pixels;
                let (x, y) = (x as i32, y as i32);
                if x < 0 || y < 0 || x as u32 >= pixels.width() || y as u32 >= pixels.height() {
                    0
                } else {
                    let at = (y as usize * pixels.width() as usize + x as usize) * 4;
                    let [r, g, b, a] = pixels.pixels()[at..at + 4] else {
                        unreachable!("validated RGBA bounds")
                    };
                    u32::from_le_bytes([b, g, r, a])
                }
            }
        };
        call.complete(0x4010)?;
        call.vm
            .state_mut()
            .set_system_integer(0, value)
            .expect("slot 0 exists");
        Ok(())
    }

    /// 0x202a / 0x14006c160 -> 0x14003b410: SP-4 slot (signed; 256 and above only set +12056
    /// bit 0x10), SP-8 child (negative selects the object, 0x14003a760 otherwise), SP-12/SP-16
    /// logical width/height written to +6256/+6260. A missing object or child (none at 768
    /// and above) would be dereferenced. Pops 16.
    fn set_logical_size(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x202a, why);
        let mut args = [0; 4];
        for (i, arg) in args.iter_mut().enumerate() {
            *arg = call.argument(4 * (i + 1), argument_names(call.command)[i])?;
        }
        let [slot, child, width, height] = args;
        let object = u8::try_from(slot as i32)
            .ok()
            .and_then(|slot| self.objects.get_mut(&slot))
            .ok_or_else(|| fail("logical size needs an existing object in slots 0..255"))?;
        let target = if (child as i32) < 0 {
            object
        } else {
            u16::try_from(child)
                .ok()
                .filter(|id| *id < self.config.child_slots.count())
                .and_then(|id| object.children.get_mut(&id))
                .ok_or_else(|| {
                    fail("logical size needs an existing child within this build's child table")
                })?
        };
        call.complete(0x4010)?;
        target.logical_size = [width, height];
        Ok(())
    }

    /// cmvs-20070119 0x204f / 0x432d20: SP-4 slot below 256, SP-8 child (negative = the
    /// object). System results 0..3 = draw words 17 (opacity), 8, 9, 10; float results 8/9 =
    /// words 18/19 (scale), as the window query 0x218d. Returns 0x4008; a missing slot only
    /// sets +8108 bit 0x10 in the original and is an error here.
    pub(crate) fn draw_query(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x204f, why);
        let slot = call.argument(4, "object slot")?;
        let child = call.argument(8, "child slot")? as i32;
        let object = u8::try_from(slot)
            .ok()
            .and_then(|slot| self.objects.get(&slot))
            .ok_or_else(|| fail("draw query needs an existing object in slots 0..255"))?;
        let object = if child < 0 {
            object
        } else {
            u16::try_from(child)
                .ok()
                .filter(|id| *id < 256)
                .and_then(|id| object.children.get(&id))
                .ok_or_else(|| fail("draw query child is missing or outside 0..255"))?
        };
        let words = object
            .draw
            .as_ref()
            .ok_or_else(|| fail("draw query target has no draw state"))?
            .words;
        call.complete(0x4008)?;
        let state = call.vm.state_mut();
        for (index, word) in [(0, 17), (1, 8), (2, 9), (3, 10)] {
            state
                .set_system_integer(index, words[word])
                .expect("result exists");
        }
        for (index, word) in [(8, 18), (9, 19)] {
            state
                .set_system_float_bits(index, words[word])
                .expect("result exists");
        }
        Ok(())
    }

    /// HAROUSE x86 0x444ce0: select screen coordinate mode 0 or 1.
    pub(crate) fn screen_coordinates(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x204e, why);
        let slot = call.argument(4, "object slot")?;
        let child = call.argument(8, "child slot")? as i32;
        let mode = call.argument(12, "mode")?;
        let parent = u8::try_from(slot)
            .ok()
            .and_then(|slot| self.objects.get_mut(&slot))
            .ok_or_else(|| fail("object slot does not exist"))?;
        let object = if child < 0 {
            parent
        } else {
            u8::try_from(child)
                .ok()
                .and_then(|child| parent.children.get_mut(&u16::from(child)))
                .ok_or_else(|| fail("child object does not exist in slots 0..255"))?
        };
        let draw = object
            .draw
            .as_mut()
            .ok_or_else(|| fail("object has no draw state"))?;
        call.complete(0x400c)?;
        draw.words[0] = u32::from(mode != 0);
        Ok(())
    }

    fn handle_object(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = call.opcode();
        let fail = |why| error(pc, op, why);
        let count = match command {
            0x40 => 1,
            0x22 | 0x25 | 0x2d | 0x2e | 0x42 | 0x50 => 2,
            0x43 => 5,
            0x44 => 6,
            0x45 | 0x46 | 0x49 => 4,
            0x47 | 0x48 | 0x4a..=0x4c | 0x70..=0x75 | 0x321 | 0x322 => 3,
            _ => unreachable!(),
        };
        let mut args = Vec::with_capacity(count);
        for i in 1..=count {
            args.push(call.argument(i * 4, argument_names(call.command)[i - 1])?);
        }
        let slot = u8::try_from(args[0]).map_err(|_| fail("object slot outside 0..255"))?;
        let parent = self
            .objects
            .get(&slot)
            .ok_or_else(|| fail("object slot does not exist"))?;
        // Independently inspected create helpers ignore unsigned overflow of their table.
        if command == 0x22
            && self.config.child_slots != ChildSlots::Slots768
            && args[1] >= u32::from(self.config.child_slots.count())
        {
            call.complete(0x4008)?;
            return Ok(());
        }
        let child = if command == 0x40
            || (matches!(command, 0x25 | 0x2d | 0x2e | 0x42..=0x4c | 0x70..=0x75 | 0x321 | 0x322)
                && (args[1] as i32) < 0)
        {
            None
        } else {
            Some(
                u16::try_from(args[1])
                    .ok()
                    .filter(|v| *v < self.config.child_slots.count())
                    .ok_or_else(|| fail("child slot outside this build's table"))?,
            )
        };
        if command != 0x22 {
            let object = match child {
                Some(id) => parent
                    .children
                    .get(&id)
                    .ok_or_else(|| fail("child object does not exist"))?,
                None => parent,
            };
            if matches!(command, 0x42..=0x4c | 0x70..=0x75 | 0x321 | 0x322) && object.draw.is_none()
            {
                return Err(fail("object has no draw state"));
            }
        }
        call.complete(0x4000 | (count * 4) as u16)?;
        let parent = self.objects.get_mut(&slot).expect("validated");
        if command == 0x22 {
            let flags = if parent.draw.is_some() {
                0x7fff_ffff
            } else {
                0
            };
            parent.children.insert(
                child.expect("child"),
                SceneObject {
                    flags,
                    ..SceneObject::default()
                },
            );
            parent.flags |= 0x8000_0000;
        } else {
            let object = match child {
                Some(id) => parent.children.get_mut(&id).expect("validated"),
                None => parent,
            };
            let setter = match command {
                0x44 => Some(DrawSetter::Source([args[2], args[3], args[4], args[5]])),
                0x46 => Some(DrawSetter::Origin([args[2], args[3]])),
                0x45 => Some(DrawSetter::Position([args[2], args[3]])),
                0x47 => Some(DrawSetter::Layer(args[2])),
                0x48 => Some(DrawSetter::Opacity(args[2])),
                _ => None,
            };
            match command {
                // 0x202d / 0x14006bfe0 -> 0x14003a720: attach to the parent subqueue.
                0x2d => object.flags |= 2,
                // REALIVE 0x14008fa70 -> 0x14004ee10.
                0x25 => object.flags &= !2,
                // 0x202e / 0x14006c0a0 -> 0x14003a740: clear +6248 bit 0x100.
                0x2e => object.flags &= !0x100,
                0x40 | 0x50 => object.draw = Some(DrawState::default()),
                // 0x2042 / 0x14006d130 -> 0x14003b190 -> 0x14001f550:
                // set the existing draw state's coordinate mode without rebuilding it.
                0x42 => object.draw.as_mut().expect("validated").words[0] = 2,
                0x321 => object.draw.as_mut().expect("validated").texture_mode = args[2],
                0x322 => {
                    object.draw.as_mut().expect("validated").texture_subtract =
                        u32::from(args[2] != 0)
                }
                // 0x14006d220 -> 0x14003b150 -> 0x14001f3b0. Retain the image,
                // origin and animation tracks; only reset the source and fill fields.
                0x43 => {
                    let words = &mut object.draw.as_mut().expect("validated").words;
                    words[2..4].fill(0);
                    words[4..6].copy_from_slice(&args[2..4]);
                    words[14] = args[4] | 0xff00_0000;
                }
                // 0x204c / 0x14006d1a0 -> 0x14003b1a0 -> 0x14001f560: mode 3 for a
                // nonzero SP-12, else 2. 0x14003de80 projects mode 2 through camera 0
                // (0x140027070) and mode 3 through camera 1 (0x140027080).
                0x4c => {
                    object.draw.as_mut().expect("validated").words[0] =
                        if args[2] != 0 { 3 } else { 2 };
                }
                // 0x2070 / 0x14006f1a0 -> 0x14003b1b0 -> 0x14001f5a0:
                // 0x2071 / 0x14006f240 -> 0x14003b1c0 -> 0x14001f5b0:
                // movss preserves SP-12's bits in draw +60/+64, camera projection inputs.
                0x70..=0x71 => {
                    object.draw.as_mut().expect("validated").words
                        [15 + (command - 0x70) as usize] = args[2];
                }
                // 0x2072 / 0x14006f2e0 -> 0x14003b1d0 -> 0x14004ede0:
                // 0x2073 / 0x14006f380 -> 0x14003b1e0 -> 0x14001f570:
                // 0x2074 / 0x14006f420 -> 0x14003b1f0 -> 0x14001f580:
                // movss preserves SP-12's bits in draw +44/+48/+52 (world x/y/z).
                0x72..=0x74 => {
                    let index = 11 + usize::from(command - 0x72);
                    object.draw.as_mut().expect("validated").words[index] = args[2];
                }
                // 0x2075 / 0x14006f5b0 -> 0x14003b200 -> 0x14001f590:
                // movss preserves SP-12's bits in draw +108 (projected depth bias).
                0x75 => object.draw.as_mut().expect("validated").depth_bias = args[2],
                // 0x2049 / 0x14006d730 -> 0x14003b100 -> 0x14001f490:
                // SP-12/SP-16 pass through xmm1/xmm2 and movss to +72/+76.
                0x49 => object.draw.as_mut().expect("validated").words[18..20]
                    .copy_from_slice(&args[2..4]),
                // 0x204a / 0x14006d7f0 -> 0x14003b110 -> 0x14001f4a0:
                // cdq/xor/sub absolute value wraps for i32::MIN; remainder is signed.
                // +80 stores hundredths of a degree, independently of effect tracks.
                0x4a => {
                    object.draw.as_mut().expect("validated").words[20] =
                        ((args[2] as i32).wrapping_abs() % 360 * 100) as u32;
                }
                0x44..=0x48 => object
                    .draw
                    .as_mut()
                    .expect("validated")
                    .set(setter.expect("setter command")),
                0x4b => {
                    if args[2] <= 3 {
                        object.draw.as_mut().expect("validated").words[1] = args[2];
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    /// 0x2078 / 0x14006f4c0 -> 0x14003b210: raw XYZ to float results 8..10.
    fn world_position(&self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2078, why);
        let slot = call.argument(4, argument_names(call.command)[0])?;
        let child = call.argument(8, argument_names(call.command)[1])? as i32;
        let parent = u8::try_from(slot)
            .ok()
            .and_then(|slot| self.objects.get(&slot))
            .ok_or_else(|| fail("world query needs an existing object in slots 0..255"))?;
        let object = if child < 0 {
            parent
        } else {
            u16::try_from(child)
                .ok()
                .filter(|&id| id < self.config.child_slots.count())
                .and_then(|id| parent.children.get(&id))
                .ok_or_else(|| {
                    fail("world query needs an existing child within this build's child table")
                })?
        };
        let words = &object
            .draw
            .as_ref()
            .ok_or_else(|| fail("world query needs a draw state"))?
            .words;
        let xyz = [words[11], words[12], words[13]];
        call.complete(0x4008)?;
        for (index, bits) in (8..=10).zip(xyz) {
            call.vm
                .state_mut()
                .set_system_float_bits(index, bits)
                .expect("float result exists");
        }
        Ok(())
    }

    pub(crate) fn handle_image(
        &mut self,
        call: &mut Call<'_>,
        images: &mut dyn ImageSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if call.command == 0x32 {
            // cmvs-20070119 0x4329b0: arm the stand table's next-read cache (+5651), then
            // load like 0x2030; returns 0x400c although SP-12 is not read.
            call.argument(12, "unused stand argument")?;
            images.cache_next_read()?;
        }
        if call.command == 0x3f {
            // Dispatcher 0x1400827a7 -> 0x140035a90: arm, do not flush or load.
            images.cache_next_read()?;
            call.complete(0x4000)?;
            return Ok(());
        }
        let (pc, command) = (call.pc, call.command);
        let op = call.opcode();
        let fail = |why| error(pc, op, why);
        let raw_slot = call.argument(4, "object slot")?;
        let raw_name = call.argument(if command == 0x38 { 12 } else { 8 }, "image name")?;
        // Slots >= 256 or without an object only set +12056 bit 0x10 (unmodeled);
        // negative slots would index before the table.
        let slot = u8::try_from(raw_slot as i32)
            .ok()
            .filter(|slot| self.objects.contains_key(slot))
            .ok_or_else(|| fail("image load needs an existing object in slots 0..255"))?;
        let child = if command == 0x38 {
            let id = call.argument(8, "child slot")?;
            Some(
                u16::try_from(id)
                    .ok()
                    .filter(|id| {
                        *id < self.config.child_slots.count()
                            && self.objects[&slot].children.contains_key(id)
                    })
                    .ok_or_else(|| {
                        fail("image load needs an existing child within this build's child table")
                    })?,
            )
        } else {
            None
        };
        let filter = if command == 0x3b {
            let mode = call.argument(12, "filter mode")?;
            let color = call.argument(16, "filter color")?;
            // Modes 256/512 use low/high words as radius and sampling step.
            let extra = call.argument(20, "filter extra")?;
            if !self.supports_image_filter_mode(mode) {
                return Err(fail(
                    "image filter mode not implemented; only modes 2, 17, 256 and 512 are verified",
                )
                .into());
            }
            Some([mode, color, extra])
        } else {
            None
        };
        let name = call.vm.resolve_string(raw_name)?;
        if command == 0x35 {
            let first = call.argument(12, "first load flag")?;
            let second = call.argument(16, "second load flag")?;
            if first != 0 || second != 0 {
                return Err(fail("second texture nonzero load flags are not verified").into());
            }
            let decoded = load_image(images, name, pc, op)?;
            call.complete(0x4010)?;
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(decoded.is_some()))
                .expect("slot 0 exists");
            self.objects
                .get_mut(&slot)
                .expect("validated")
                .secondary_image = decoded;
            return Ok(());
        }
        let mut decoded = load_image(images, name, pc, op)?;
        if let Some(filter) = filter
            && let Some(image) = decoded.as_mut()
        {
            image.apply_filter_cached(filter, images)?;
        }
        call.complete(match command {
            0x38 | 0x32 => 0x400c,
            0x3b => 0x4014,
            _ => 0x4008,
        })?;
        call.vm
            .state_mut()
            .set_system_integer(0, u32::from(decoded.is_some()))
            .expect("slot 0 exists");
        let parent = self.objects.get_mut(&slot).expect("checked above");
        let object = match child {
            Some(id) => parent.children.get_mut(&id).expect("checked above"),
            None => parent,
        };
        object.image = decoded;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct ImageLoadError {
    pc: usize,
    opcode: u16,
    cause: Box<dyn Error + Send + Sync>,
}
impl ImageLoadError {
    pub(crate) fn fmt_at(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        pc: usize,
        opcode: u16,
    ) -> std::fmt::Result {
        write!(f, "PC=0x{pc:x} 0x{opcode:04x}: {}", self.cause)
    }
}
impl std::fmt::Display for ImageLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_at(f, self.pc, self.opcode)
    }
}
impl Error for ImageLoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// The 0x14003bb10 lookup shared by object image commands: the first 0x2011 entry holding
/// `name`, decoded by magic. Ok(None) is the quiet decode failure.
pub(crate) fn load_image(
    images: &mut dyn ImageSource,
    name: Vec<u8>,
    pc: usize,
    op: u16,
) -> Result<Option<ObjectImage>, Box<dyn Error + Send + Sync>> {
    if name.len() >= 64 {
        return Err(error(pc, op, "image name exceeds the original 64-byte buffers").into());
    }
    let decoded = image::load(images, &name).map_err(|cause| ImageLoadError {
        pc,
        opcode: op,
        cause,
    })?;
    Ok(decoded.map(|decoded| ObjectImage {
        filter: None,
        name,
        pixels: decoded.pixels,
        alpha: decoded.alpha,
        surface: false,
    }))
}

impl SceneHost {
    /// Record 0x620 while the +4632 mask transition exists; the +4648 one is never saved.
    pub(crate) fn saved_mask(&self) -> Option<Vec<u8>> {
        self.masks[0].as_ref().map(MaskTransition::saved)
    }
    /// Record 0x600 when a quake runs.
    pub(crate) fn saved_quake(&self) -> Option<Vec<u8>> {
        self.quake.as_ref().map(Quake::saved)
    }
    /// Record 0x610 while the +4616 fade exists.
    pub(crate) fn saved_fade(&self) -> Option<Vec<u8>> {
        self.fade.current().map(crate::render::fade::Fade::saved)
    }
    /// Record 0x630 while the +4640 strip wipe exists.
    pub(crate) fn saved_strip(&self) -> Option<Vec<u8>> {
        self.strip.as_ref().map(StripWipe::saved)
    }
    /// Loader 0x140081960 destroys the slot objects and the +4616/+4624/+4632/+4640/+4648
    /// effects; the reader then rebuilds the saved objects, clear state, quake, fade, mask
    /// transition and strip wipe.
    pub(crate) fn restore(
        &mut self,
        clear: ClearState,
        objects: BTreeMap<u8, SceneObject>,
        quake: Option<Quake>,
        fade: Option<crate::render::fade::Fade>,
        mask: Option<MaskTransition>,
        strip: Option<StripWipe>,
    ) {
        *self = Self {
            screen_size: self.screen_size,
            config: self.config,
            legacy_flakes: Default::default(),
            rain_effects: Default::default(),
            particle_effects: Default::default(),
            falling_effects: Default::default(),
            legacy_effects: Default::default(),
            collision_effects: Default::default(),
            fragment_effects: Default::default(),
            clear,
            objects,
            quake,
            fade: crate::render::fade::FadeHost::restored(fade),
            masks: [mask, None],
            strip,
            cvns_backdrop_disabled: false,
            cvns_layer_fade_alpha: None,
            cvns: None,
            modal_panel: None,
            modal_movie: None,
        };
    }
}

fn argument_names(command: u16) -> &'static [&'static str] {
    match command {
        0x2f | 0x221..=0x223 => &[],
        0x2cb => &["clear color"],
        0x250 => &["clear depth"],
        0x408 => &["backdrop clear enable"],
        0x409 => &["layer fade alpha", "fade color"],
        0x40b => &["fill color"],
        0x40c => &["left", "top", "width", "height"],
        0x40d => &[],
        0x20 | 0x21 | 0x33 | 0x40 | 0x329 | 0x2c5 | 0x2c6 => &["object slot"],
        0x22 | 0x23 | 0x25 | 0x27 | 0x2d | 0x2e | 0x42 | 0x50 | 0x78 => {
            &["object slot", "child slot"]
        }
        0x28 => &["target slot", "source slot"],
        0x26 => &["object slot", "child slot", "shown"],
        0x2a => &["object slot", "child slot", "width", "height"],
        0x34 => &["object slot", "child slot", "x", "y"],
        0x43 => &["object slot", "child slot", "width", "height", "color"],
        0x44 => &[
            "object slot",
            "child slot",
            "source x",
            "source y",
            "width",
            "height",
        ],
        0x45 | 0x46 | 0x49 => &["object slot", "child slot", "x", "y"],
        0x47 => &["object slot", "child slot", "layer"],
        0x48 => &["object slot", "child slot", "opacity"],
        0x4a => &["object slot", "child slot", "rotation"],
        0x4b | 0x4c | 0x321 => &["object slot", "child slot", "mode"],
        0x322 => &["object slot", "child slot", "subtract"],
        0x70 => &["object slot", "child slot", "reference depth"],
        0x71 => &["object slot", "child slot", "vertical offset"],
        0x72 => &["object slot", "child slot", "world x"],
        0x73 => &["object slot", "child slot", "world y"],
        0x74 => &["object slot", "child slot", "world z"],
        0x75 => &["object slot", "child slot", "depth bias"],
        0x1e0 => &["object slot", "child slot", "base x", "base y"],
        0x1e1 | 0x1f5 => &[
            "object slot",
            "child slot",
            "key",
            "next key",
            "mode",
            "duration",
            "x",
            "y",
        ],
        0x1e2 | 0x1e7 | 0x1ec | 0x1f1 | 0x1f6 | 0x1fb => {
            &["object slot", "child slot", "start key"]
        }
        0x1e5 => &["object slot", "child slot", "angle"],
        0x1e6 => &[
            "object slot",
            "child slot",
            "key",
            "next key",
            "mode",
            "duration",
            "angle",
        ],
        0x1ea => &["object slot", "child slot", "opacity"],
        0x1eb => &[
            "object slot",
            "child slot",
            "key",
            "next key",
            "hold",
            "duration",
            "opacity",
        ],
        0x1f0 => &[
            "object slot",
            "child slot",
            "frame",
            "next frame",
            "duration",
            "source x",
            "source y",
            "width",
            "height",
            "origin x",
            "origin y",
        ],
        0x1fa => &[
            "object slot",
            "child slot",
            "key",
            "next key",
            "mode",
            "duration",
            "x",
            "y",
            "z",
        ],
        0x1e3..=0x1e4
        | 0x1e8..=0x1e9
        | 0x1ed..=0x1ef
        | 0x1f2..=0x1f4
        | 0x1f7..=0x1f9
        | 0x1fc..=0x1fd => &["object slot", "child slot"],
        _ => unreachable!("registered scene argument schema"),
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    /// The direct form: every sample of every pixel, as the original loops.
    fn reference(image: &RgbaImage, triangular: bool, extra: u32) -> Option<Vec<u8>> {
        let radius = (extra & 0xffff).max(1) as i32;
        let step = (extra >> 16).max(1) as usize;
        let width = image.width() as usize;
        let mut pixels = image.pixels().to_vec();
        for (source, target) in image
            .pixels()
            .chunks_exact(width * 4)
            .zip(pixels.chunks_exact_mut(width * 4))
        {
            for (x, pixel) in target.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (mut sums, mut weights) = ([0u32; 4], 0u32);
                for offset in (-radius..=radius).step_by(step) {
                    let sample = x as i64 + i64::from(offset);
                    if !(0..width as i64).contains(&sample) {
                        continue;
                    }
                    let weight = if triangular {
                        (radius - offset.abs() + 1) as u32
                    } else {
                        1
                    };
                    weights = weights.wrapping_add(weight);
                    for (channel, sum) in sums.iter_mut().enumerate() {
                        *sum = sum.wrapping_add(
                            weight.wrapping_mul(u32::from(source[sample as usize * 4 + channel])),
                        );
                    }
                }
                if weights == 0 {
                    return None;
                }
                for (channel, sum) in pixel.iter_mut().zip(sums) {
                    *channel = (sum / weights) as u8;
                }
            }
        }
        Some(pixels)
    }

    #[test]
    fn row_filters_match_the_direct_sums_for_every_radius_step_and_edge() {
        let mut state = 0x2545_f491u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for width in [1u32, 2, 3, 5, 8, 17, 40, 65] {
            let pixels = (0..width * 2 * 4).map(|_| next() as u8).collect();
            let image = RgbaImage::new(width, 2, pixels).unwrap();
            for radius in [0u32, 1, 2, 3, 7, 16, 39, 40, 41, 200, 0xffff] {
                for step in [0u32, 1, 2, 3, 5, 16, 41, 300] {
                    let extra = step << 16 | radius;
                    for triangular in [true, false] {
                        assert_eq!(
                            filter_rows(&image, triangular, extra).ok(),
                            reference(&image, triangular, extra),
                            "width {width} radius {radius} step {step} triangular {triangular}"
                        );
                    }
                }
            }
        }
    }

    #[derive(Default)]
    struct CachingSource(std::collections::HashMap<u128, image::DecodedImage>, bool);
    impl ImageSource for CachingSource {
        fn read(&mut self, _: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
            Ok(None)
        }
        fn caches_decodes(&self) -> bool {
            self.1
        }
        fn cached_decode(&mut self, identity: u128) -> Option<image::DecodedImage> {
            self.0.get(&identity).cloned()
        }
        fn store_decode(&mut self, identity: u128, image: &image::DecodedImage) {
            self.0.insert(identity, image.clone());
        }
    }

    #[test]
    fn a_cached_filter_result_is_shared_per_image_and_parameters() {
        let image = |value: u8| ObjectImage {
            filter: None,
            name: Vec::new(),
            pixels: RgbaImage::new(4, 1, vec![value; 16]).unwrap(),
            alpha: true,
            surface: false,
        };
        let mut source = CachingSource(Default::default(), true);
        let filtered = |source: &mut CachingSource, value, parameters| {
            let mut direct = image(value);
            direct.apply_filter(parameters).unwrap();
            let mut cached = image(value);
            cached.apply_filter_cached(parameters, source).unwrap();
            assert_eq!(cached, direct);
            cached
        };
        let first = filtered(&mut source, 200, [2, 0x40_4040, 0]);
        let again = filtered(&mut source, 200, [2, 0x40_4040, 0]);
        assert_eq!(source.0.len(), 1);
        assert_eq!(again, first);
        filtered(&mut source, 200, [2, 0x20_2020, 0]);
        filtered(&mut source, 100, [2, 0x40_4040, 0]);
        assert_eq!(source.0.len(), 3);
        // An unsupported mode fails the same way and stores nothing.
        assert!(
            image(1)
                .apply_filter_cached([3, 0, 0], &mut source)
                .is_err()
        );
        // Without a decoded cache the filter runs directly.
        let mut plain = CachingSource::default();
        filtered(&mut plain, 200, [2, 0x40_4040, 0]);
        assert!(plain.0.is_empty());
    }

    #[test]
    fn filter_color_simd_matches_scalar_across_modes_and_tails() {
        let mut pixels = Vec::new();
        // 37 pixels covers AVX2 (32B), SSE2 (16B), NEON (64B), and odd scalar tail.
        let mut seed = 0x517c_c1b7_2722_0a95u64;
        for i in 0..37usize {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let p = match i {
                0 => [0, 0, 0, 0],
                1 => [255, 255, 255, 255],
                2 => [255, 128, 1, 77],
                _ => [
                    (seed >> 56) as u8,
                    (seed >> 48) as u8,
                    (seed >> 40) as u8,
                    (seed >> 32) as u8,
                ],
            };
            pixels.extend_from_slice(&p);
        }
        for mode in [1u32, 2, 17] {
            for factors in [
                [0, 0, 0],
                [128, 128, 128],
                [255, 255, 255],
                [1, 127, 254],
                [200, 95, 180],
            ] {
                let actual = filter_color_pixels(&pixels, mode, factors);
                let mut expected = Vec::with_capacity(pixels.len());
                filter_color_tail(&pixels, mode, factors, &mut expected);
                assert_eq!(actual, expected, "mode={mode}, factors={factors:?}");
            }
        }
    }

    #[test]
    fn div_u32_matches_exact_division_across_edge_divisors_and_dividends() {
        let divisors = [
            1u32,
            2,
            3,
            4,
            5,
            6,
            7,
            8,
            9,
            15,
            16,
            17,
            255,
            256,
            257,
            1023,
            1024,
            1025,
            65535,
            65536,
            65537,
            0x7fff_ffff,
            0x8000_0000,
            0x8000_0001,
            u32::MAX - 1,
            u32::MAX,
        ];
        let mut seed = 0x243f_6a88_85a3_08d3u64;
        for d in divisors {
            let fast = DivU32::new(d);
            let mut edges = vec![
                0u32,
                1,
                2,
                d.saturating_sub(1),
                d,
                d.saturating_add(1),
                d.saturating_mul(2).saturating_sub(1),
                d.saturating_mul(2),
                u32::MAX / 2,
                u32::MAX - 1,
                u32::MAX,
            ];
            for _ in 0..64 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                edges.push((seed >> 32) as u32);
            }
            for n in edges {
                assert_eq!(fast.div(n), n / d, "n={n}, d={d}");
            }
        }
    }
}
