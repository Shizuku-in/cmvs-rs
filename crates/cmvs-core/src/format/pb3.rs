//! PB3B image decoding and deterministic type-1 encoding.
//!
//! Use [`decode`] for self-contained types 1, 2, 3, 5, and 7. Types 6 and 8 need
//! [`decode_with_base`] or [`crate::host::image::load`] to supply their reference image.
//! Use [`encode`] or [`encode_rgba`] with [`EncodeDepth`] to write lossless,
//! deterministic PB3B type-1 images (`24`-bit RGB or `32`-bit RGBA).
//! Unsupported codecs return errors.

// Format reference: pinned MIT CMVS-Engine PB3B.cpp/CPB.cpp/JBP1.cpp;
// implementation checked against the analyzed binary.
use crate::{
    FormatError, MAX_PAYLOAD, format::jbp1, host::image::DecodeThreads, render::raster::RgbaImage,
};
use std::ops::Range;

const NAME_KEY: [u8; 16] = [
    0xa6, 0x75, 0xf3, 0x9c, 0xc5, 0x69, 0x78, 0xa3, 0x3e, 0xa5, 0x4f, 0x79, 0x59, 0xfe, 0x3a, 0xc7,
];

#[cfg(feature = "encode")]
mod write;
#[cfg(feature = "encode")]
pub use crate::format::pb_write::Compression;
#[cfg(feature = "encode")]
pub use write::{ImageType, encode_image};

pub(crate) fn u16_at(b: &[u8], at: usize) -> Result<u16, FormatError> {
    let v = b.get(at..at + 2).ok_or(FormatError("truncated PB3 u16"))?;
    Ok(u16::from_le_bytes([v[0], v[1]]))
}
pub(crate) fn u32_at(b: &[u8], at: usize) -> Result<u32, FormatError> {
    let v = b.get(at..at + 4).ok_or(FormatError("truncated PB3 u32"))?;
    Ok(u32::from_le_bytes(v.try_into().expect("four bytes")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub kind: u16,
    pub width: u16,
    pub height: u16,
    pub bpp: u16,
    pub block: u32,
    pub flags_offset: u32,
    pub data_offset: u32,
    pub field08: u32,
}
impl Header {
    pub fn parse(raw: &[u8]) -> Result<Self, FormatError> {
        let header = plain_header(raw)?;
        let h = Self {
            kind: u16_at(&header, 28)?,
            width: u16_at(&header, 30)?,
            height: u16_at(&header, 32)?,
            bpp: u16_at(&header, 34)?,
            block: u32_at(&header, 24)?,
            flags_offset: u32_at(&header, 44)?,
            data_offset: u32_at(&header, 48)?,
            field08: u32_at(&header, 8)?,
        };
        let size = u64::from(h.width) * u64::from(h.height) * 4;
        if h.width == 0 || h.height == 0 || size > MAX_PAYLOAD as u64 {
            return Err(FormatError("PB3 dimensions exceed research bounds"));
        }
        Ok(h)
    }
}

fn plain_header(raw: &[u8]) -> Result<Vec<u8>, FormatError> {
    if raw.len() < 99 || raw.len() > MAX_PAYLOAD || &raw[..4] != b"PB3B" {
        return Err(FormatError("expected bounded PB3B header and key data"));
    }
    let mut header = raw[..52].to_vec();
    for i in 0..44 {
        header[8 + i] =
            (header[8 + i] ^ raw[raw.len() - 3 + i % 2]).wrapping_sub(raw[raw.len() - 47 + i]);
    }
    Ok(header)
}

fn chunks(raw: &[u8], base: u32, count: usize) -> Result<Vec<Range<usize>>, FormatError> {
    let base = base as usize;
    if base < 52 || base > raw.len() || count * 4 > raw.len() - base {
        return Err(FormatError("PB3 channel table outside file"));
    }
    let mut at = base + count * 4;
    let mut ranges = Vec::with_capacity(count);
    for i in 0..count {
        let n = u32_at(raw, base + i * 4)? as usize;
        let end = at
            .checked_add(n)
            .ok_or(FormatError("PB3 channel length overflow"))?;
        if end > raw.len() {
            return Err(FormatError("PB3 channel data outside file"));
        }
        ranges.push(at..end);
        at = end;
    }
    Ok(ranges)
}

fn split_lzss(flags: &[u8], data: &[u8], expected: usize) -> Result<Vec<u8>, FormatError> {
    let (output, tokens, bytes) = lzss_prefix(flags, data, expected)?;
    if bytes != data.len() || tokens.div_ceil(8) != flags.len() {
        return Err(FormatError("unused PB3 LZSS stream bytes"));
    }
    Ok(output)
}

// Types 5/6 store starting offsets rather than exact stream lengths. The trailing
// header-key sample may also be compressed data; stop at the declared output length.
pub(crate) fn lzss_prefix(
    flags: &[u8],
    data: &[u8],
    expected: usize,
) -> Result<(Vec<u8>, usize, usize), FormatError> {
    if expected > MAX_PAYLOAD {
        return Err(FormatError("PB3 LZSS output exceeds research bounds"));
    }
    // The original keeps a 2048-byte ring, zeroed, whose writes start at 2014: output byte
    // i lands in slot (2014 + i) & 2047. Reading slot `offset` is therefore reading the
    // output `distance` bytes back (2048 for the slot about to be written), or zero
    // before the first write reached that slot. No ring is kept.
    let mut output = vec![0u8; expected];
    let out = output.as_mut_slice();
    let mut at = 0usize;
    let mut pos = 0usize;
    let mut flag_idx = 0usize;
    let mut token = 0usize;

    while pos < expected {
        // Inner bounds-hoisted loop once past the 2048-byte ring warm-up, with enough
        // output slack for 8 max-length matches plus 8-byte wild-copy overshoot (280 bytes)
        // and enough input data for 8 two-byte match tokens (16 bytes).
        while pos >= 2048
            && expected - pos >= 280
            && data.len() - at >= 16
            && flag_idx < flags.len()
        {
            let mut flag = flags[flag_idx];
            flag_idx += 1;
            token += 8;
            if flag == 0 {
                let lit: [u8; 8] = data[at..at + 8].try_into().unwrap();
                out[pos..pos + 8].copy_from_slice(&lit);
                pos += 8;
                at += 8;
                continue;
            }
            for _ in 0..8 {
                if flag & 0x80 == 0 {
                    out[pos] = data[at];
                    pos += 1;
                    at += 1;
                } else {
                    let pair = u16::from_le_bytes([data[at], data[at + 1]]);
                    at += 2;
                    let offset = usize::from(pair >> 5);
                    let n = usize::from(pair & 31) + 3;
                    let distance = match (2014 + pos).wrapping_sub(offset) & 2047 {
                        0 => 2048,
                        d => d,
                    };
                    let start = pos - distance;
                    if distance >= 8 {
                        // 8-byte wild-copy: safe because `start + copied + 8 <= pos + copied`
                        // and `pos + 280 <= expected` guarantees slack beyond `pos + n`.
                        let w0: [u8; 8] = out[start..start + 8].try_into().unwrap();
                        out[pos..pos + 8].copy_from_slice(&w0);
                        if n > 8 {
                            let mut copied = 8;
                            while copied < n {
                                let w: [u8; 8] =
                                    out[start + copied..start + copied + 8].try_into().unwrap();
                                out[pos + copied..pos + copied + 8].copy_from_slice(&w);
                                copied += 8;
                            }
                        }
                    } else if distance == 1 {
                        let fill = [out[start]; 8];
                        let mut copied = 0;
                        while copied < n {
                            out[pos + copied..pos + copied + 8].copy_from_slice(&fill);
                            copied += 8;
                        }
                    } else if distance == 2 {
                        let a = out[start];
                        let b = out[start + 1];
                        let fill = [a, b, a, b, a, b, a, b];
                        let mut copied = 0;
                        while copied < n {
                            out[pos + copied..pos + copied + 8].copy_from_slice(&fill);
                            copied += 8;
                        }
                    } else if distance == 4 {
                        let a = out[start];
                        let b = out[start + 1];
                        let c = out[start + 2];
                        let d = out[start + 3];
                        let fill = [a, b, c, d, a, b, c, d];
                        let mut copied = 0;
                        while copied < n {
                            out[pos + copied..pos + copied + 8].copy_from_slice(&fill);
                            copied += 8;
                        }
                    } else {
                        for k in 0..n {
                            out[pos + k] = out[start + k];
                        }
                    }
                    pos += n;
                }
                flag <<= 1;
            }
        }
        if pos >= expected {
            break;
        }

        // Checked prefix (< 2048 bytes) and tail path.
        let flag = *flags
            .get(flag_idx)
            .ok_or(FormatError("truncated PB3 LZSS flag plane"))?;
        flag_idx += 1;
        if flag == 0
            && expected - pos >= 8
            && let Some(values) = data.get(at..at + 8)
        {
            out[pos..pos + 8].copy_from_slice(values);
            token += 8;
            pos += 8;
            at += 8;
            continue;
        }
        // A flag byte covers up to eight tokens; stop early once the output is complete.
        for bit in 0..8 {
            if pos == expected {
                break;
            }
            token += 1;
            if flag & (128 >> bit) == 0 {
                out[pos] = *data
                    .get(at)
                    .ok_or(FormatError("truncated PB3 LZSS literal"))?;
                pos += 1;
                at += 1;
            } else {
                let pair = u16_at(data, at)?;
                at += 2;
                let offset = usize::from(pair >> 5);
                let n = usize::from(pair & 31) + 3;
                if n > expected - pos {
                    return Err(FormatError("PB3 LZSS reference exceeds output"));
                }
                let distance = match (2014 + pos).wrapping_sub(offset) & 2047 {
                    0 => 2048,
                    d => d,
                };
                if pos >= distance {
                    let start = pos - distance;
                    if distance == 1 {
                        let byte = out[start];
                        out[pos..pos + n].fill(byte);
                    } else {
                        for k in 0..n {
                            out[pos + k] = out[start + k];
                        }
                    }
                    pos += n;
                } else {
                    // Unwritten ring bytes are zero; `out` is zero-initialized before fast-path
                    // entry (which only runs once `pos >= 2048`).
                    let zeros = (distance - pos).min(n);
                    pos += zeros;
                    let rem = n - zeros;
                    if rem > 0 {
                        let start = pos - distance;
                        for k in 0..rem {
                            out[pos + k] = out[start + k];
                        }
                        pos += rem;
                    }
                }
            }
        }
    }
    Ok((output, token, at))
}

/// In-place wrapping byte prefix sum (`out[i] = sum_{k<=i} values[k] mod 256`).
fn prefix_sum_u8(values: &mut [u8]) {
    let (done, mut carry) = {
        #[cfg(target_arch = "x86_64")]
        {
            if values.len() >= 16 {
                // SAFETY: SSSE3 checked dynamically; SSE2 is baseline on x86-64.
                #[allow(unsafe_code)]
                if is_x86_feature_detected!("ssse3") {
                    unsafe { prefix_sum_u8_ssse3(values) }
                } else {
                    unsafe { prefix_sum_u8_sse2(values) }
                }
            } else {
                (0, 0)
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            if values.len() >= 16 {
                // SAFETY: NEON is baseline on AArch64.
                #[allow(unsafe_code)]
                unsafe {
                    prefix_sum_u8_neon(values)
                }
            } else {
                (0, 0)
            }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )))]
        {
            (0usize, 0u8)
        }
    };

    for delta in &mut values[done..] {
        carry = carry.wrapping_add(*delta);
        *delta = carry;
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "ssse3")]
unsafe fn prefix_sum_u8_ssse3(values: &mut [u8]) -> (usize, u8) {
    use std::arch::x86_64::*;
    let chunks = values.len() / 16;
    let mut carry = _mm_setzero_si128();
    let broadcast15 = _mm_set1_epi8(15);
    let ptr = values.as_mut_ptr();
    for i in 0..chunks {
        // SAFETY: `i * 16 + 16 <= values.len()` and SSSE3 is enabled.
        unsafe {
            let p = ptr.add(i * 16).cast::<__m128i>();
            let mut v = _mm_loadu_si128(p);
            v = _mm_add_epi8(v, _mm_slli_si128::<1>(v));
            v = _mm_add_epi8(v, _mm_slli_si128::<2>(v));
            v = _mm_add_epi8(v, _mm_slli_si128::<4>(v));
            v = _mm_add_epi8(v, _mm_slli_si128::<8>(v));
            v = _mm_add_epi8(v, carry);
            _mm_storeu_si128(p, v);
            carry = _mm_shuffle_epi8(v, broadcast15);
        }
    }
    let last = _mm_cvtsi128_si32(carry) as u8;
    (chunks * 16, last)
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn prefix_sum_u8_sse2(values: &mut [u8]) -> (usize, u8) {
    use std::arch::x86_64::*;
    let chunks = values.len() / 16;
    let mut carry = _mm_setzero_si128();
    let ptr = values.as_mut_ptr();
    for i in 0..chunks {
        // SAFETY: `i * 16 + 16 <= values.len()` and SSE2 is baseline on x86-64.
        unsafe {
            let p = ptr.add(i * 16).cast::<__m128i>();
            let mut v = _mm_loadu_si128(p);
            v = _mm_add_epi8(v, _mm_slli_si128::<1>(v));
            v = _mm_add_epi8(v, _mm_slli_si128::<2>(v));
            v = _mm_add_epi8(v, _mm_slli_si128::<4>(v));
            v = _mm_add_epi8(v, _mm_slli_si128::<8>(v));
            v = _mm_add_epi8(v, carry);
            _mm_storeu_si128(p, v);
            let b15 = _mm_srli_si128::<15>(v);
            let b15_2 = _mm_unpacklo_epi8(b15, b15);
            let b15_8 = _mm_shufflelo_epi16::<0>(b15_2);
            carry = _mm_shuffle_epi32::<0>(b15_8);
        }
    }
    let last = _mm_cvtsi128_si32(carry) as u8;
    (chunks * 16, last)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn prefix_sum_u8_neon(values: &mut [u8]) -> (usize, u8) {
    use std::arch::aarch64::*;
    let chunks = values.len() / 16;
    let zero = vdupq_n_u8(0);
    let mut carry = zero;
    let ptr = values.as_mut_ptr();
    for i in 0..chunks {
        // SAFETY: `i * 16 + 16 <= values.len()` and NEON is baseline on AArch64.
        unsafe {
            let p = ptr.add(i * 16);
            let mut v = vld1q_u8(p);
            v = vaddq_u8(v, vextq_u8::<15>(zero, v));
            v = vaddq_u8(v, vextq_u8::<14>(zero, v));
            v = vaddq_u8(v, vextq_u8::<12>(zero, v));
            v = vaddq_u8(v, vextq_u8::<8>(zero, v));
            v = vaddq_u8(v, carry);
            vst1q_u8(p, v);
            carry = vdupq_laneq_u8::<15>(v);
        }
    }
    let last = vgetq_lane_u8::<0>(carry);
    (chunks * 16, last)
}

/// 0x14009fad0: four independently compressed delta planes, cumulative across rows.
fn decode_delta(raw: &[u8], h: &Header, threads: DecodeThreads) -> Result<RgbaImage, FormatError> {
    if h.bpp != 32 {
        return Err(FormatError("PB3 type 5 requires 32 bits per pixel"));
    }
    let count = usize::from(h.width) * usize::from(h.height);
    let mut specs = Vec::with_capacity(4);
    for plane in 0..4 {
        let flag_at = offset(84, u32_at(raw, 52 + plane * 8)?)?;
        let data_at = offset(84, u32_at(raw, 56 + plane * 8)?)?;
        if raw.get(flag_at..data_at).is_none() {
            return Err(FormatError("invalid PB3 type-5 flag offsets"));
        }
        if raw.get(data_at..).is_none() {
            return Err(FormatError("invalid PB3 type-5 data offset"));
        }
        specs.push((flag_at, data_at));
    }
    let decode_one = move |flags: &[u8], data: &[u8]| -> Result<Vec<u8>, FormatError> {
        let (mut values, _, _) = lzss_prefix(flags, data, count)?;
        prefix_sum_u8(&mut values);
        Ok(values)
    };
    let planes: Vec<Vec<u8>> = if threads.extra > 0 && count >= 1 << 16 {
        threads
            .map(&specs, |&(flag_at, data_at)| {
                decode_one(&raw[flag_at..data_at], &raw[data_at..])
            })
            .into_iter()
            .collect::<Result<Vec<_>, FormatError>>()?
    } else {
        specs
            .into_iter()
            .map(|(flag_at, data_at)| decode_one(&raw[flag_at..data_at], &raw[data_at..]))
            .collect::<Result<Vec<_>, FormatError>>()?
    };
    RgbaImage::new(
        u32::from(h.width),
        u32::from(h.height),
        interleave(&planes, count),
    )
}

/// Decodes the planes of an image, in file order (blue, green, red, alpha), on the
/// calling thread and on `threads` when the image is large enough to gain from it.
/// The first failing plane in file order decides the error, as when decoding in turn.
pub(crate) fn map_planes(
    threads: DecodeThreads,
    pixels: usize,
    planes: &[usize],
    decode: impl Fn(&usize) -> Result<Vec<u8>, FormatError> + Sync,
) -> Result<Vec<Vec<u8>>, FormatError> {
    let threads = if pixels >= 1 << 16 {
        threads
    } else {
        DecodeThreads::default()
    };
    threads.map(planes, decode).into_iter().collect()
}

/// RGBA from planes in file order (B, G, R[, A]); a missing alpha plane is opaque.
pub(crate) fn interleave(planes: &[Vec<u8>], count: usize) -> Vec<u8> {
    let (blue, green, red) = (
        &planes[0][..count],
        &planes[1][..count],
        &planes[2][..count],
    );
    let alpha = planes.get(3).map(|a| &a[..count]);

    #[cfg(target_arch = "x86_64")]
    {
        if count >= 16 {
            let mut pixels = Vec::with_capacity(count * 4);
            // SAFETY: `pixels` has capacity `count * 4`; AVX2 + SSE2 write `done * 4`
            // initialized bytes before `set_len`, and `interleave_tail` appends the rest.
            #[allow(unsafe_code)]
            unsafe {
                let mut done = if is_x86_feature_detected!("avx2") && count >= 32 {
                    interleave_avx2(blue, green, red, alpha, pixels.as_mut_ptr())
                } else {
                    0
                };
                done += interleave_sse2(
                    &blue[done..],
                    &green[done..],
                    &red[done..],
                    alpha.map(|a| &a[done..]),
                    pixels.as_mut_ptr().add(done * 4),
                );
                pixels.set_len(done * 4);
            }
            let done = pixels.len() / 4;
            interleave_tail(
                &blue[done..],
                &green[done..],
                &red[done..],
                alpha.map(|a| &a[done..]),
                &mut pixels,
            );
            return pixels;
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        if count >= 16 {
            let mut pixels = Vec::with_capacity(count * 4);
            // SAFETY: NEON is baseline on AArch64; `pixels` has capacity `count * 4` and
            // `interleave_neon` writes `done * 4` initialized bytes before `set_len`.
            #[allow(unsafe_code)]
            unsafe {
                let done = interleave_neon(blue, green, red, alpha, pixels.as_mut_ptr());
                pixels.set_len(done * 4);
            }
            let done = pixels.len() / 4;
            interleave_tail(
                &blue[done..],
                &green[done..],
                &red[done..],
                alpha.map(|a| &a[done..]),
                &mut pixels,
            );
            return pixels;
        }
    }

    let mut pixels = Vec::with_capacity(count * 4);
    interleave_tail(blue, green, red, alpha, &mut pixels);
    pixels
}

fn interleave_tail(
    blue: &[u8],
    green: &[u8],
    red: &[u8],
    alpha: Option<&[u8]>,
    pixels: &mut Vec<u8>,
) {
    let count = blue.len();
    if let Some(alpha) = alpha {
        let mut i = 0;
        let chunks = count / 8 * 8;
        while i < chunks {
            let mut block = [0u8; 32];
            for k in 0..8 {
                let p = i + k;
                let off = k * 4;
                block[off] = red[p];
                block[off + 1] = green[p];
                block[off + 2] = blue[p];
                block[off + 3] = alpha[p];
            }
            pixels.extend_from_slice(&block);
            i += 8;
        }
        for p in chunks..count {
            pixels.extend_from_slice(&[red[p], green[p], blue[p], alpha[p]]);
        }
    } else {
        let mut i = 0;
        let chunks = count / 8 * 8;
        while i < chunks {
            let mut block = [0u8; 32];
            for k in 0..8 {
                let p = i + k;
                let off = k * 4;
                block[off] = red[p];
                block[off + 1] = green[p];
                block[off + 2] = blue[p];
                block[off + 3] = 255;
            }
            pixels.extend_from_slice(&block);
            i += 8;
        }
        for p in chunks..count {
            pixels.extend_from_slice(&[red[p], green[p], blue[p], 255]);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn interleave_avx2(
    blue: &[u8],
    green: &[u8],
    red: &[u8],
    alpha: Option<&[u8]>,
    out: *mut u8,
) -> usize {
    use std::arch::x86_64::*;
    let chunks = blue.len() / 32;
    let opaque = _mm256_set1_epi8(-1);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 32 <= blue.len()`, all planes have equal length, and `out` has
        // space for `blue.len() * 4` bytes.
        unsafe {
            let vr = _mm256_loadu_si256(red.as_ptr().add(i).cast::<__m256i>());
            let vg = _mm256_loadu_si256(green.as_ptr().add(i).cast::<__m256i>());
            let vb = _mm256_loadu_si256(blue.as_ptr().add(i).cast::<__m256i>());
            let va = match alpha {
                Some(a) => _mm256_loadu_si256(a.as_ptr().add(i).cast::<__m256i>()),
                None => opaque,
            };
            let rg_lo = _mm256_unpacklo_epi8(vr, vg);
            let rg_hi = _mm256_unpackhi_epi8(vr, vg);
            let ba_lo = _mm256_unpacklo_epi8(vb, va);
            let ba_hi = _mm256_unpackhi_epi8(vb, va);
            let p0 = _mm256_unpacklo_epi16(rg_lo, ba_lo);
            let p1 = _mm256_unpackhi_epi16(rg_lo, ba_lo);
            let p2 = _mm256_unpacklo_epi16(rg_hi, ba_hi);
            let p3 = _mm256_unpackhi_epi16(rg_hi, ba_hi);
            let dst = out.add(i * 4);
            _mm256_storeu_si256(
                dst.cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x20>(p0, p1),
            );
            _mm256_storeu_si256(
                dst.add(32).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x20>(p2, p3),
            );
            _mm256_storeu_si256(
                dst.add(64).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x31>(p0, p1),
            );
            _mm256_storeu_si256(
                dst.add(96).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x31>(p2, p3),
            );
        }
        i += 32;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn interleave_sse2(
    blue: &[u8],
    green: &[u8],
    red: &[u8],
    alpha: Option<&[u8]>,
    out: *mut u8,
) -> usize {
    use std::arch::x86_64::*;
    let chunks = blue.len() / 16;
    let opaque = _mm_set1_epi8(-1);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 16 <= blue.len()`, all planes have equal length, and `out` has
        // space for `blue.len() * 4` bytes.
        unsafe {
            let vr = _mm_loadu_si128(red.as_ptr().add(i).cast::<__m128i>());
            let vg = _mm_loadu_si128(green.as_ptr().add(i).cast::<__m128i>());
            let vb = _mm_loadu_si128(blue.as_ptr().add(i).cast::<__m128i>());
            let va = match alpha {
                Some(a) => _mm_loadu_si128(a.as_ptr().add(i).cast::<__m128i>()),
                None => opaque,
            };
            let rg_lo = _mm_unpacklo_epi8(vr, vg);
            let rg_hi = _mm_unpackhi_epi8(vr, vg);
            let ba_lo = _mm_unpacklo_epi8(vb, va);
            let ba_hi = _mm_unpackhi_epi8(vb, va);
            let dst = out.add(i * 4);
            _mm_storeu_si128(dst.cast::<__m128i>(), _mm_unpacklo_epi16(rg_lo, ba_lo));
            _mm_storeu_si128(
                dst.add(16).cast::<__m128i>(),
                _mm_unpackhi_epi16(rg_lo, ba_lo),
            );
            _mm_storeu_si128(
                dst.add(32).cast::<__m128i>(),
                _mm_unpacklo_epi16(rg_hi, ba_hi),
            );
            _mm_storeu_si128(
                dst.add(48).cast::<__m128i>(),
                _mm_unpackhi_epi16(rg_hi, ba_hi),
            );
        }
        i += 16;
    }
    i
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn interleave_neon(
    blue: &[u8],
    green: &[u8],
    red: &[u8],
    alpha: Option<&[u8]>,
    out: *mut u8,
) -> usize {
    use std::arch::aarch64::*;
    let chunks = blue.len() / 16;
    let opaque = vdupq_n_u8(255);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 16 <= blue.len()`, all planes have equal length, and `out` has
        // space for `blue.len() * 4` bytes.
        unsafe {
            let vr = vld1q_u8(red.as_ptr().add(i));
            let vg = vld1q_u8(green.as_ptr().add(i));
            let vb = vld1q_u8(blue.as_ptr().add(i));
            let va = match alpha {
                Some(a) => vld1q_u8(a.as_ptr().add(i)),
                None => opaque,
            };
            vst4q_u8(out.add(i * 4), uint8x16x4_t(vr, vg, vb, va));
        }
        i += 16;
    }
    i
}

fn offset(base: usize, relative: u32) -> Result<usize, FormatError> {
    base.checked_add(relative as usize)
        .ok_or(FormatError("PB3 offset overflow"))
}

/// HASSAKU x64 0x140091f00: one split LZSS stream of interleaved BGRA bytes.
fn decode_interleaved(raw: &[u8], h: &Header) -> Result<RgbaImage, FormatError> {
    if h.bpp != 32 {
        return Err(FormatError("PB3 type 7 requires 32 bits per pixel"));
    }
    let flag_at = offset(60, u32_at(raw, 52)?)?;
    let data_at = offset(60, u32_at(raw, 56)?)?;
    let flags = raw
        .get(flag_at..data_at)
        .ok_or(FormatError("invalid PB3 type-7 flag offsets"))?;
    let data = raw
        .get(data_at..)
        .ok_or(FormatError("invalid PB3 type-7 data offset"))?;
    let (mut pixels, _, _) = lzss_prefix(
        flags,
        data,
        usize::from(h.width) * usize::from(h.height) * 4,
    )?;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    RgbaImage::new(u32::from(h.width), u32::from(h.height), pixels)
}

/// Extracts the referenced `.pb3` base image name from a PB3 type-6 or type-8 delta image.
///
/// Returns `Ok(None)` for PB3 types other than `6` and `8` (does not validate standalone codec support).
// 0x140036ae0 case 6: encrypted, NUL-terminated 32-byte stem plus `.pb3`.
pub fn reference_name(raw: &[u8]) -> Result<Option<Vec<u8>>, FormatError> {
    let h = Header::parse(raw)?;
    if !matches!(h.kind, 6 | 8) {
        return Ok(None);
    }
    if h.bpp != 32 {
        return Err(FormatError("PB3 types 6/8 require 32 bits per pixel"));
    }
    let stem: Vec<_> = raw[52..84]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ NAME_KEY[i % 16])
        .collect();
    let end = stem
        .iter()
        .position(|b| *b == 0)
        .ok_or(FormatError("unterminated PB3 reference name"))?;
    if end == 0 {
        return Err(FormatError("empty PB3 reference name"));
    }
    let mut name = stem[..end].to_vec();
    name.extend(b".pb3");
    crate::format::cpz::lookup_key(&name)?;
    Ok(Some(name))
}

/// Decodes a 32-bit PB3 type-6 or type-8 delta image on top of `base`.
///
/// Replaces 8x8 tiles whose mask bit is `0` with decoded BGRA pixels; mask bits of `1`
/// preserve `base` verbatim (including its alpha channel, with no alpha blending).
// Original delta composite: 0x14009f820.
pub fn decode_with_base(raw: &[u8], base: RgbaImage) -> Result<RgbaImage, FormatError> {
    let h = Header::parse(raw)?;
    if !matches!(h.kind, 6 | 8) || h.bpp != 32 {
        return Err(FormatError("expected a 32-bit PB3 type-6/8 image"));
    }
    if base.width() != u32::from(h.width) || base.height() != u32::from(h.height) {
        return Err(FormatError(
            "PB3 reference dimensions differ from the overlay",
        ));
    }
    let header = plain_header(raw)?;
    let flag_at = offset(32, u32_at(&header, 12)?)?;
    if flag_at < 84 {
        return Err(FormatError("PB3 type-6 flags overlap the reference name"));
    }
    let data_at = offset(flag_at, h.flags_offset)?;
    let flags = raw
        .get(flag_at..data_at)
        .ok_or(FormatError("invalid PB3 type-6 flag offsets"))?;
    let data = raw
        .get(data_at..)
        .ok_or(FormatError("invalid PB3 type-6 data offset"))?;
    let width = usize::from(h.width);
    let height = usize::from(h.height);
    let tiles = width.div_ceil(8) * height.div_ceil(8);
    if h.block as usize > 8 + tiles.div_ceil(8) + width * height * 4 {
        return Err(FormatError("PB3 type-6 patch exceeds the image byte bound"));
    }
    let (patch, _, _) = lzss_prefix(flags, data, h.block as usize)?;
    let masks = u32_at(&patch, 0)? as usize;
    if masks != tiles.div_ceil(8) || masks > patch.len().saturating_sub(8) {
        return Err(FormatError("invalid PB3 type-6 tile mask length"));
    }
    let mut at = 8 + masks;
    let mut pixels = base.pixels().to_vec();
    let mut tile = 0;
    for y in (0..height).step_by(8) {
        for x in (0..width).step_by(8) {
            if patch[8 + tile / 8] & (128 >> (tile % 8)) == 0 {
                let columns = width.min(x + 8) - x;
                for yy in y..height.min(y + 8) {
                    let bgra = patch
                        .get(at..at + columns * 4)
                        .ok_or(FormatError("truncated PB3 type-6 replacement pixels"))?;
                    let to = (yy * width + x) * 4;
                    for (target, source) in pixels[to..to + columns * 4]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(bgra.as_chunks::<4>().0)
                    {
                        *target = [source[2], source[1], source[0], source[3]];
                    }
                    at += columns * 4;
                }
            }
            tile += 1;
        }
    }
    if at != patch.len() {
        return Err(FormatError("unused PB3 type-6 replacement pixels"));
    }
    RgbaImage::new(u32::from(h.width), u32::from(h.height), pixels)
}

/// 0x1400a0700 for types 2/3: JBP1 data at offset 52 decodes to padded samples cropped to
/// the PB3 size (the JBP1 decoder stores only the cropped rows), and alpha is 255 for 24 bits or run-length coded at the +44
/// offset for 32 bits: 0x00/0xff bytes are followed by a repeat count, others stand alone.
/// The original does not stop a run at the last pixel; Rust rejects such runs. The JBP1
/// size must match the PB3 size, which the original uses unchecked for cropping.
fn decode_jbp1(raw: &[u8], h: &Header, threads: DecodeThreads) -> Result<RgbaImage, FormatError> {
    if !matches!(h.bpp, 24 | 32) {
        return Err(FormatError("invalid PB3 JBP1 bit depth"));
    }
    let image = jbp1::decode_with(&raw[52..], threads)?;
    if image.width != h.width || image.height != h.height {
        return Err(FormatError("JBP1 size differs from the PB3 header"));
    }
    let (width, height) = (usize::from(h.width), usize::from(h.height));
    let mut pixels = image.rgba;
    if h.bpp == 32 {
        let stream = raw
            .get(h.flags_offset as usize..)
            .ok_or(FormatError("truncated PB3 JBP1 alpha runs"))?;
        apply_jbp1_alpha(stream, &mut pixels, width, height)?;
        RgbaImage::new(u32::from(h.width), u32::from(h.height), pixels)
    } else {
        RgbaImage::new_opaque(u32::from(h.width), u32::from(h.height), pixels)
    }
}

/// Applies JBP1 run-length coded alpha (`0x00`/`0xff` followed by count byte) into RGBA pixels.
pub(crate) fn apply_jbp1_alpha(
    stream: &[u8],
    pixels: &mut [u8],
    width: usize,
    height: usize,
) -> Result<(), FormatError> {
    let mut at = 0;
    let mut pixel = 0;
    let total = width * height;
    let pixels = pixels.as_chunks_mut::<4>().0;
    while pixel < total {
        let value = *stream
            .get(at)
            .ok_or(FormatError("truncated PB3 JBP1 alpha runs"))?;
        let count = if matches!(value, 0 | 255) {
            let count = *stream
                .get(at + 1)
                .ok_or(FormatError("truncated PB3 JBP1 alpha runs"))?;
            at += 2;
            usize::from(count)
        } else {
            at += 1;
            1
        };
        if count > total - pixel {
            return Err(FormatError("PB3 JBP1 alpha run passes the last pixel"));
        }
        for rgba in &mut pixels[pixel..pixel + count] {
            rgba[3] = value;
        }
        pixel += count;
    }
    Ok(())
}

/// Decode a self-contained PB3B image into top-down RGBA pixels.
///
/// Returns an error for malformed input, unsupported codecs, allocation limits,
/// or contextual types 6/8 that need a reference image. Use [`decode_with_base`]
/// or [`crate::host::image::load`] for those types.
pub fn decode(raw: &[u8]) -> Result<RgbaImage, FormatError> {
    decode_with(raw, DecodeThreads::default())
}

/// [`decode`], spreading independently coded planes (types 1 and 5) over `threads`.
pub fn decode_with(raw: &[u8], threads: DecodeThreads) -> Result<RgbaImage, FormatError> {
    let h = Header::parse(raw)?;
    if matches!(h.kind, 2 | 3) {
        return decode_jbp1(raw, &h, threads);
    }
    if h.kind == 7 {
        return decode_interleaved(raw, &h);
    }
    if h.kind == 5 {
        return decode_delta(raw, &h, threads);
    }
    if matches!(h.kind, 6 | 8) {
        return Err(FormatError(
            "PB3 types 6/8 require a reference image source",
        ));
    }
    if h.kind != 1 {
        return Err(FormatError(
            "PB3 codec not implemented; standalone types 1, 2, 3, 5 and 7 are supported",
        ));
    }
    if !matches!(h.bpp, 24 | 32) || h.block == 0 {
        return Err(FormatError("invalid PB3 type-1 bit depth or block size"));
    }
    let channels = usize::from(h.bpp / 8);
    let width = usize::from(h.width);
    let height = usize::from(h.height);
    let count = width * height;
    let flags = chunks(raw, h.flags_offset, channels)?;
    let data = chunks(raw, h.data_offset, channels)?;
    if flags.last().expect("channels").end > h.data_offset as usize {
        return Err(FormatError("overlapping PB3 channel regions"));
    }
    let block = h.block as usize;
    let tiles = width.div_ceil(block) * height.div_ceil(block);
    let decode_channel = move |f: &[u8], c: &[u8]| -> Result<Vec<u8>, FormatError> {
        let flag_bytes = u32_at(f, 0)? as usize;
        let solid_bytes = u32_at(f, 4)? as usize;
        let literal_count = u32_at(f, 8)? as usize;
        let solid_at = 12usize
            .checked_add(flag_bytes)
            .ok_or(FormatError("PB3 block table overflow"))?;
        let lzss_at = solid_at
            .checked_add(solid_bytes)
            .ok_or(FormatError("PB3 block table overflow"))?;
        if flag_bytes != tiles.div_ceil(8) || lzss_at > f.len() || literal_count > count {
            return Err(FormatError("PB3 block metadata exceeds bounds"));
        }
        let literals = split_lzss(&f[lzss_at..], c, literal_count)?;
        let mut plane = vec![0; count];
        let mut literal = 0;
        let mut solid = 0;
        let mut tile = 0;
        for y in (0..height).step_by(block) {
            for x in (0..width).step_by(block) {
                let is_solid = f[12 + tile / 8] & (128 >> (tile % 8)) != 0;
                tile += 1;
                let constant = if is_solid {
                    if solid >= solid_bytes {
                        return Err(FormatError("PB3 solid block values exhausted"));
                    }
                    let value = f[solid_at + solid];
                    solid += 1;
                    value
                } else {
                    0
                };
                let columns = width.min(x.saturating_add(block)) - x;
                for yy in y..height.min(y.saturating_add(block)) {
                    let row = &mut plane[yy * width + x..][..columns];
                    if is_solid {
                        row.fill(constant);
                    } else {
                        let values = literals
                            .get(literal..literal + columns)
                            .ok_or(FormatError("PB3 literal pixels exhausted"))?;
                        literal += columns;
                        row.copy_from_slice(values);
                    }
                }
            }
        }
        if solid != solid_bytes || literal != literal_count {
            return Err(FormatError("unused PB3 block values"));
        }
        Ok(plane)
    };
    let planes: Vec<Vec<u8>> = if threads.extra > 0 && count >= 1 << 16 {
        let indices: Vec<usize> = (0..channels).collect();
        threads
            .map(&indices, |&ch| {
                decode_channel(&raw[flags[ch].clone()], &raw[data[ch].clone()])
            })
            .into_iter()
            .collect::<Result<Vec<_>, FormatError>>()?
    } else {
        (0..channels)
            .map(|ch| decode_channel(&raw[flags[ch].clone()], &raw[data[ch].clone()]))
            .collect::<Result<Vec<_>, FormatError>>()?
    };
    let pixels = interleave(&planes, count);
    if h.bpp == 24 {
        RgbaImage::new_opaque(u32::from(h.width), u32::from(h.height), pixels)
    } else {
        RgbaImage::new(u32::from(h.width), u32::from(h.height), pixels)
    }
}

/// Channel depth for deterministic PB3B type-1 encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeDepth {
    /// Three planes (`B`, `G`, `R`; `bpp = 24`). Every pixel must have `alpha == 255`.
    Rgb24,
    /// Four planes (`B`, `G`, `R`, `A`; `bpp = 32`).
    Rgba32,
}

impl EncodeDepth {
    /// Convert a PB3 header bit depth (`24` or `32`) into an [`EncodeDepth`].
    pub fn from_bpp(bpp: u16) -> Result<Self, FormatError> {
        match bpp {
            24 => Ok(Self::Rgb24),
            32 => Ok(Self::Rgba32),
            _ => Err(FormatError("unsupported PB3 encode bit depth")),
        }
    }

    /// Return the PB3 header bit depth (`24` or `32`).
    pub const fn bpp(self) -> u16 {
        match self {
            Self::Rgb24 => 24,
            Self::Rgba32 => 32,
        }
    }
}

/// Encode an [`RgbaImage`] as a deterministic, self-contained PB3B type-1 image.
///
/// [`EncodeDepth::Rgb24`] writes 24-bit planes and requires every pixel to be opaque
/// (`alpha == 255`). [`EncodeDepth::Rgba32`] writes all four planes, preserving both
/// opaque and translucent images as 32-bit PB3B.
pub fn encode(image: &RgbaImage, depth: EncodeDepth) -> Result<Vec<u8>, FormatError> {
    encode_rgba(image.pixels(), image.width(), image.height(), depth)
}

/// Encode top-down straight-alpha RGBA8 bytes as a deterministic PB3B type-1 image.
///
/// Rejects zero or `> 65535` dimensions, mismatched byte counts, non-opaque pixels
/// when `depth` is [`EncodeDepth::Rgb24`], and outputs exceeding [`MAX_PAYLOAD`].
pub fn encode_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    depth: EncodeDepth,
) -> Result<Vec<u8>, FormatError> {
    if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return Err(FormatError("PB3 dimensions exceed format bounds"));
    }
    let count = u64::from(width) * u64::from(height);
    if count * 4 > MAX_PAYLOAD as u64 || count * 4 != rgba.len() as u64 {
        return Err(FormatError("invalid or oversized PB3 RGBA buffer"));
    }
    if depth == EncodeDepth::Rgb24 && rgba.iter().skip(3).step_by(4).any(|&a| a != 255) {
        return Err(FormatError("24-bit PB3 encoding requires opaque RGBA"));
    }
    let count = count as usize;
    let bpp = depth.bpp();
    let channels = usize::from(bpp / 8);
    let flags_len = 13 + count.div_ceil(8);
    let data_at = 52 + channels * 4 + flags_len * channels;
    let total_size = data_at + channels * 4 + count * channels + 47;
    if total_size > MAX_PAYLOAD {
        return Err(FormatError("PB3 encoded image exceeds research bounds"));
    }
    // Store the requested channels in one literal tile with a zero header-key trailer.
    let mut flags = Vec::with_capacity(flags_len);
    for value in [1u32, 0, count as u32] {
        flags.extend(value.to_le_bytes());
    }
    flags.resize(flags_len, 0);
    let mut out = Vec::with_capacity(total_size);
    out.resize(52, 0);
    out[..4].copy_from_slice(b"PB3B");
    out[4..8].copy_from_slice(&(total_size as u32).to_le_bytes());
    out[8..12].copy_from_slice(&1u32.to_le_bytes());
    out[24..28].copy_from_slice(&width.max(height).to_le_bytes());
    for (i, value) in [1u16, width as u16, height as u16, bpp]
        .into_iter()
        .enumerate()
    {
        out[28 + i * 2..30 + i * 2].copy_from_slice(&value.to_le_bytes());
    }
    out[44..48].copy_from_slice(&52u32.to_le_bytes());
    out[48..52].copy_from_slice(&(data_at as u32).to_le_bytes());
    for _ in 0..channels {
        out.extend((flags.len() as u32).to_le_bytes());
    }
    for _ in 0..channels {
        out.extend(&flags);
    }
    for _ in 0..channels {
        out.extend((count as u32).to_le_bytes());
    }
    for &channel in &[2, 1, 0, 3][..channels] {
        out.extend(rgba.iter().skip(channel).step_by(4).copied());
    }
    out.extend([0u8; 47]);
    debug_assert_eq!(out.len(), total_size);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_roundtrips_24bit_and_32bit_and_is_deterministic() -> Result<(), FormatError> {
        // 5x3 = 15 pixels spans two LZSS flag bytes without filling the second byte.
        let mut opaque_pixels = Vec::with_capacity(15 * 4);
        for i in 0..15u8 {
            opaque_pixels.extend([i.wrapping_mul(17), i.wrapping_mul(31), 250 - i * 10, 255]);
        }
        let opaque = RgbaImage::new(5, 3, opaque_pixels)?;
        for (depth, expected_bpp) in [(EncodeDepth::Rgb24, 24), (EncodeDepth::Rgba32, 32)] {
            let first = encode(&opaque, depth)?;
            let second = encode_rgba(opaque.pixels(), 5, 3, depth)?;
            assert_eq!(first, second);
            assert_eq!(EncodeDepth::from_bpp(expected_bpp)?, depth);
            let header = Header::parse(&first)?;
            assert_eq!(
                (header.kind, header.width, header.height, header.bpp),
                (1, 5, 3, expected_bpp)
            );
            let decoded = decode(&first)?;
            assert_eq!(decoded, opaque);
        }

        let translucent = RgbaImage::new(
            2,
            2,
            vec![
                255, 0, 10, 0, 20, 255, 30, 128, 40, 50, 255, 255, 60, 70, 80, 1,
            ],
        )?;
        let encoded = encode(&translucent, EncodeDepth::Rgba32)?;
        assert_eq!(Header::parse(&encoded)?.bpp, 32);
        assert_eq!(decode(&encoded)?, translucent);
        assert!(encode(&translucent, EncodeDepth::Rgb24).is_err());
        Ok(())
    }

    #[test]
    fn encode_rejects_invalid_depths_dimensions_and_buffer_lengths() {
        assert!(EncodeDepth::from_bpp(8).is_err());
        assert!(EncodeDepth::from_bpp(16).is_err());
        assert!(encode_rgba(&[], 0, 1, EncodeDepth::Rgba32).is_err());
        assert!(encode_rgba(&[], 1, 0, EncodeDepth::Rgba32).is_err());
        assert!(encode_rgba(&[255; 4], 65536, 1, EncodeDepth::Rgba32).is_err());
        assert!(encode_rgba(&[255; 4], 1, 65536, EncodeDepth::Rgba32).is_err());
        assert!(encode_rgba(&[255; 3], 1, 1, EncodeDepth::Rgba32).is_err());
        assert!(encode_rgba(&[255; 8], 1, 1, EncodeDepth::Rgba32).is_err());
        // 4096x4096 RGBA is exactly MAX_PAYLOAD bytes, so adding PB3 headers/flags exceeds MAX_PAYLOAD.
        let max_rgba = vec![255; MAX_PAYLOAD];
        assert!(encode_rgba(&max_rgba, 4096, 4096, EncodeDepth::Rgba32).is_err());
    }
}

#[cfg(test)]
mod interleave_tests {
    use super::*;

    #[test]
    fn interleave_simd_matches_scalar_across_lengths_and_alpha_modes() {
        for count in [
            0usize, 1, 7, 8, 15, 16, 17, 31, 32, 33, 47, 48, 63, 64, 95, 129,
        ] {
            let b: Vec<u8> = (0..count).map(|i| (i * 13 + 5) as u8).collect();
            let g: Vec<u8> = (0..count).map(|i| (i * 29 + 11) as u8).collect();
            let r: Vec<u8> = (0..count).map(|i| (i * 47 + 3) as u8).collect();
            let a: Vec<u8> = (0..count).map(|i| (i * 71 + 19) as u8).collect();

            let mut expected_opaque = Vec::with_capacity(count * 4);
            interleave_tail(&b, &g, &r, None, &mut expected_opaque);
            assert_eq!(
                interleave(&[b.clone(), g.clone(), r.clone()], count),
                expected_opaque,
                "opaque mismatch at count={count}"
            );

            let mut expected_alpha = Vec::with_capacity(count * 4);
            interleave_tail(&b, &g, &r, Some(&a), &mut expected_alpha);
            assert_eq!(
                interleave(&[b, g, r, a], count),
                expected_alpha,
                "alpha mismatch at count={count}"
            );
        }
    }

    #[test]
    fn prefix_sum_u8_simd_matches_scalar() {
        for len in 0..=200usize {
            let input: Vec<u8> = (0..len)
                .map(|i| (i as u8).wrapping_mul(73).wrapping_add(19))
                .collect();
            let mut expected = input.clone();
            let mut acc = 0u8;
            for v in &mut expected {
                acc = acc.wrapping_add(*v);
                *v = acc;
            }
            let mut actual = input.clone();
            prefix_sum_u8(&mut actual);
            assert_eq!(actual, expected, "prefix_sum_u8 mismatch at len={len}");

            #[cfg(target_arch = "x86_64")]
            {
                let mut sse2 = input;
                // SAFETY: SSE2 is baseline on x86-64.
                #[allow(unsafe_code)]
                let (done, mut carry) = unsafe { prefix_sum_u8_sse2(&mut sse2) };
                for v in &mut sse2[done..] {
                    carry = carry.wrapping_add(*v);
                    *v = carry;
                }
                assert_eq!(sse2, expected, "prefix_sum_u8_sse2 mismatch at len={len}");
            }
        }
    }

    #[test]
    fn lzss_prefix_fast_path_matches_reference_across_ring_and_tail_boundaries() {
        fn reference_lzss(
            flags: &[u8],
            data: &[u8],
            expected: usize,
        ) -> Result<(Vec<u8>, usize, usize), FormatError> {
            let mut out = Vec::with_capacity(expected);
            let mut at = 0usize;
            let mut token = 0usize;
            for &flag in flags {
                for bit in 0..8 {
                    if out.len() == expected {
                        return Ok((out, token, at));
                    }
                    token += 1;
                    if flag & (128 >> bit) == 0 {
                        out.push(*data.get(at).ok_or(FormatError("literal"))?);
                        at += 1;
                    } else {
                        let pair = u16_at(data, at)?;
                        at += 2;
                        let offset = usize::from(pair >> 5);
                        let n = usize::from(pair & 31) + 3;
                        let distance = match (2014 + out.len()).wrapping_sub(offset) & 2047 {
                            0 => 2048,
                            d => d,
                        };
                        for _ in 0..n {
                            let b = if out.len() >= distance {
                                out[out.len() - distance]
                            } else {
                                0
                            };
                            out.push(b);
                        }
                    }
                }
            }
            Ok((out, token, at))
        }

        // Build a synthetic stream spanning <2048 prefix (including ring-zero references),
        // fast-path all-literal flags, all short/overlapping/long match distances
        // (1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 1024, 2047, 2048), and exact tail slack.
        let mut flags = Vec::new();
        let mut data = Vec::new();
        let mut cur_flag = 0u8;
        let mut cur_bit = 0u8;
        let mut produced = 0usize;

        let push_lit = |b: u8,
                        flags: &mut Vec<u8>,
                        data: &mut Vec<u8>,
                        cur_flag: &mut u8,
                        cur_bit: &mut u8,
                        produced: &mut usize| {
            data.push(b);
            *cur_bit += 1;
            *produced += 1;
            if *cur_bit == 8 {
                flags.push(*cur_flag);
                *cur_flag = 0;
                *cur_bit = 0;
            }
        };
        let push_match = |distance: usize,
                          n: usize,
                          flags: &mut Vec<u8>,
                          data: &mut Vec<u8>,
                          cur_flag: &mut u8,
                          cur_bit: &mut u8,
                          produced: &mut usize| {
            let offset = (2014 + *produced).wrapping_sub(distance) & 2047;
            let pair = ((offset as u16) << 5) | ((n - 3) as u16);
            data.extend_from_slice(&pair.to_le_bytes());
            *cur_flag |= 128 >> *cur_bit;
            *cur_bit += 1;
            *produced += n;
            if *cur_bit == 8 {
                flags.push(*cur_flag);
                *cur_flag = 0;
                *cur_bit = 0;
            }
        };

        // Prefix: zero-ring reference + varied literals to fill past 2048 bytes.
        push_match(
            100,
            11,
            &mut flags,
            &mut data,
            &mut cur_flag,
            &mut cur_bit,
            &mut produced,
        );
        for i in 0..2100usize {
            push_lit(
                (i.wrapping_mul(37).wrapping_add(13)) as u8,
                &mut flags,
                &mut data,
                &mut cur_flag,
                &mut cur_bit,
                &mut produced,
            );
        }
        // Exercise all distance branches and lengths 3..=34 inside the fast path.
        let distances = [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 63, 255, 1024, 2047, 2048,
        ];
        for (idx, &dist) in distances.iter().enumerate() {
            for &len in &[3, 4, 7, 8, 9, 16, 23, 34] {
                push_match(
                    dist,
                    len,
                    &mut flags,
                    &mut data,
                    &mut cur_flag,
                    &mut cur_bit,
                    &mut produced,
                );
                if (idx + len) % 5 == 0 {
                    push_lit(
                        (idx as u8).wrapping_mul(19).wrapping_add(len as u8),
                        &mut flags,
                        &mut data,
                        &mut cur_flag,
                        &mut cur_bit,
                        &mut produced,
                    );
                }
            }
        }
        // All-literal flag byte inside fast path, then final matches into the tail.
        for i in 0..32u8 {
            push_lit(
                i.wrapping_mul(11).wrapping_add(7),
                &mut flags,
                &mut data,
                &mut cur_flag,
                &mut cur_bit,
                &mut produced,
            );
        }
        push_match(
            1,
            20,
            &mut flags,
            &mut data,
            &mut cur_flag,
            &mut cur_bit,
            &mut produced,
        );
        push_match(
            3,
            19,
            &mut flags,
            &mut data,
            &mut cur_flag,
            &mut cur_bit,
            &mut produced,
        );
        push_match(
            8,
            34,
            &mut flags,
            &mut data,
            &mut cur_flag,
            &mut cur_bit,
            &mut produced,
        );
        if cur_bit != 0 {
            flags.push(cur_flag);
        }

        let expected = reference_lzss(&flags, &data, produced).unwrap();
        let actual = lzss_prefix(&flags, &data, produced).unwrap();
        assert_eq!(actual, expected);
    }
}
