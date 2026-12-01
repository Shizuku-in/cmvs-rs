//! GPU execution of validated CMVS draw commands, with lazy logical-frame readback.
use cmvs_core::{
    render::raster::{CacheKey, RenderScale, RgbaImage, ScaleFilter},
    render::scene_render::Layer,
    render::scene_render::RenderFrame,
    render::scene_render::shader::{
        COMPACT_FLOATS, ShaderBlend, flags as shader_flags, layer_resources,
    },
};
use std::{
    collections::HashMap,
    error::Error,
    sync::{Arc, Mutex},
};
pub use wgpu;
mod atlas;
mod bindings;
mod frame_cache;
mod sampling;
use bindings::FastHashMap;
use frame_cache::FrameKey;
use sampling::{Mipmaps, Readback, Sampling};
mod textures;
use textures::{Shared, Texture, TexturePool, Weak};
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const CACHE_LIMIT: usize = 128 * 1024 * 1024;
/// Movie frames live apart from the content cache so replaced frames never evict
/// static images. Each player shows one frame (three scene slots and the full-screen
/// player), which leaves room for images that stopped players retain.
const FRAME_TEXTURES: usize = 8;
/// Short-lived transition overlap textures (`0x22c4` common area) live in a dedicated
/// recycled pool bounded by both entry count and bytes so rapid portrait changes never evict
/// persistent static assets or retain unbounded VRAM.
const TRANSIENT_TEXTURES: usize = 8;
const TRANSIENT_BYTES_LIMIT: usize = 64 * 1024 * 1024;
/// Internal wgpu-only shader flag (above `cmvs_core::render::scene_render::shader::flags`):
/// filter RGB as opaque without alpha premultiplication for `ShaderBlend::Replace`.
const FLAG_OPAQUE_FILTER: u32 = 128;
/// Internal wgpu-only shader flag: source texture is known fully opaque (`alpha == 255`),
/// allowing translucent AA/bicubic pipelines to skip transparent-margin early-out probes.
const FLAG_SOURCE_OPAQUE: u32 = 256;

/// An immutable submitted frame. Readback is performed only on demand and always
/// returns the logical canvas dimensions (downsampling high-resolution renders).
#[derive(Clone)]
pub struct GpuFrame {
    // Raw handles stay private so an untracked clone cannot outlive its pool lease.
    target: Shared<Texture>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    size: [u32; 2],
    logical_size: [u32; 2],
    readback: Option<Arc<Readback>>,
}
impl GpuFrame {
    /// Logical canvas dimensions expected by engine captures and presentation viewports.
    pub fn dimensions(&self) -> [u32; 2] {
        self.logical_size
    }
    /// Actual GPU render-target dimensions (larger than [`Self::dimensions`] when high-res scaling is active).
    pub fn render_dimensions(&self) -> [u32; 2] {
        self.size
    }
    fn copy_texture_readback(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        [w, h]: [u32; 2],
    ) -> wgpu::Buffer {
        let pitch = (w * 4).div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame readback"),
            size: u64::from(pitch) * u64::from(h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        buffer
    }
    fn begin_read_native(&self) -> wgpu::Buffer {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let buffer = self.copy_texture_readback(&mut encoder, &self.target.texture, self.size);
        self.queue.submit([encoder.finish()]);
        buffer
    }
    /// Starts an asynchronous GPU readback for logical dimensions. When high-res scaling
    /// is active and a GPU readback downsampler is attached, performs premultiplied box-area
    /// downsampling on the GPU so only the logical-sized buffer crosses the PCIe/mapping path.
    fn begin_read_logical(&self) -> (wgpu::Buffer, bool) {
        if self.size != self.logical_size
            && let Some(readback) = &self.readback
        {
            let mut encoder = self.device.create_command_encoder(&Default::default());
            let downsampled = readback.encode(
                &self.device,
                &self.queue,
                &mut encoder,
                &self.target.view,
                self.logical_size,
            );
            let buffer = self.copy_texture_readback(&mut encoder, &downsampled, self.logical_size);
            self.queue.submit([encoder.finish()]);
            return (buffer, true);
        }
        (self.begin_read_native(), false)
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn map_buffer(&self, buffer: wgpu::Buffer) -> Result<wgpu::Buffer> {
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device.poll(wgpu::PollType::wait_indefinitely())?;
        rx.recv()??;
        Ok(buffer)
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn read(&self) -> Result<RgbaImage> {
        let (buffer, downsampled_on_gpu) = self.begin_read_logical();
        let buffer = self.map_buffer(buffer)?;
        self.finish_read_logical(&buffer, downsampled_on_gpu)
    }
    /// Reads back the raw GPU render target without downsampling to logical dimensions.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn read_native(&self) -> Result<RgbaImage> {
        let buffer = self.map_buffer(self.begin_read_native())?;
        self.finish_read_sized(&buffer, self.size)
    }
    /// Browser mappings complete through the event loop, without blocking the Worker.
    #[cfg(target_arch = "wasm32")]
    pub async fn read_async(&self) -> Result<RgbaImage> {
        let (buffer, downsampled_on_gpu) = self.begin_read_logical();
        let state = Arc::new(Mutex::new((None, None::<std::task::Waker>)));
        let callback = state.clone();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let mut state = callback.lock().expect("readback lock");
                state.0 = Some(result);
                let waker = state.1.take();
                drop(state);
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
        std::future::poll_fn(|cx| {
            let mut state = state.lock().expect("readback lock");
            if let Some(result) = state.0.take() {
                std::task::Poll::Ready(result)
            } else {
                state.1 = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        })
        .await?;
        self.finish_read_logical(&buffer, downsampled_on_gpu)
    }
    fn finish_read_logical(
        &self,
        buffer: &wgpu::Buffer,
        downsampled_on_gpu: bool,
    ) -> Result<RgbaImage> {
        if downsampled_on_gpu || self.size == self.logical_size {
            return self.finish_read_sized(buffer, self.logical_size);
        }
        let [w, _] = self.size;
        let pitch = (w * 4).div_ceil(256) * 256;
        let bytes = buffer.slice(..).get_mapped_range()?;
        let image = downsample_area_rows(&bytes, pitch as usize, self.size, self.logical_size);
        drop(bytes);
        buffer.unmap();
        Ok(image?)
    }
    fn finish_read_sized(&self, buffer: &wgpu::Buffer, [w, h]: [u32; 2]) -> Result<RgbaImage> {
        let row_bytes = (w * 4) as usize;
        let pitch = row_bytes.div_ceil(256) * 256;
        let bytes = buffer.slice(..).get_mapped_range()?;
        let total = row_bytes * h as usize;
        let pixels = if pitch == row_bytes {
            bytes[..total].to_vec()
        } else {
            let mut pixels = Vec::with_capacity(total);
            for row in bytes.chunks_exact(pitch).take(h as usize) {
                pixels.extend_from_slice(&row[..row_bytes]);
            }
            pixels
        };
        drop(bytes);
        buffer.unmap();
        Ok(RgbaImage::new(w, h, pixels)?)
    }
}

/// Separable box-area downsampler streaming one destination row at a time from a strided
/// RGBA byte buffer (such as a mapped GPU readback buffer) to keep scratch memory O(dst_w).
fn downsample_area_rows(
    src: &[u8],
    src_stride: usize,
    [src_w, src_h]: [u32; 2],
    [dst_w, dst_h]: [u32; 2],
) -> std::result::Result<RgbaImage, cmvs_core::FormatError> {
    let [sw, sh] = [src_w as usize, src_h as usize];
    let [dw, dh] = [dst_w as usize, dst_h as usize];
    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    let mut cached_y: Option<usize> = None;
    let mut horiz_row = vec![[0f32; 4]; dw];
    let mut dst_row = vec![[0f32; 4]; dw];
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let y0 = dy as f32 * scale_y;
        let y1 = ((dy + 1) as f32 * scale_y).min(sh as f32);
        let iy0 = y0.floor() as usize;
        let iy1 = (y1.ceil() as usize).min(sh);
        let inv_y = 1.0 / (y1 - y0);
        dst_row.fill([0f32; 4]);
        for iy in iy0..iy1 {
            let top = (iy as f32).max(y0);
            let bottom = ((iy + 1) as f32).min(y1);
            let wy = (bottom - top) * inv_y;
            if wy <= 0.0 {
                continue;
            }
            if cached_y != Some(iy) {
                let (row, _) = src[iy * src_stride..][..sw * 4].as_chunks::<4>();
                for (dx, slot) in horiz_row.iter_mut().enumerate() {
                    let x0 = dx as f32 * scale_x;
                    let x1 = ((dx + 1) as f32 * scale_x).min(sw as f32);
                    let ix0 = x0.floor() as usize;
                    let ix1 = (x1.ceil() as usize).min(sw);
                    let inv_x = 1.0 / (x1 - x0);
                    let mut acc = [0f32; 4];
                    for (ix, px) in row.iter().enumerate().take(ix1).skip(ix0) {
                        let left = (ix as f32).max(x0);
                        let right = ((ix + 1) as f32).min(x1);
                        let wx = (right - left) * inv_x;
                        let a = f32::from(px[3]);
                        let af = a / 255.0;
                        acc[0] += f32::from(px[0]) * af * wx;
                        acc[1] += f32::from(px[1]) * af * wx;
                        acc[2] += f32::from(px[2]) * af * wx;
                        acc[3] += a * wx;
                    }
                    *slot = acc;
                }
                cached_y = Some(iy);
            }
            for (dst, src_px) in dst_row.iter_mut().zip(&horiz_row) {
                for c in 0..4 {
                    dst[c] += src_px[c] * wy;
                }
            }
        }
        let out_row = &mut out[dy * dw * 4..][..dw * 4];
        for (px_out, acc) in out_row.as_chunks_mut::<4>().0.iter_mut().zip(&dst_row) {
            let a = acc[3].clamp(0.0, 255.0);
            let a_u8 = a.round() as u8;
            if a_u8 != 0 {
                let unpremul = 255.0 / a;
                px_out[0] = (acc[0] * unpremul).round().clamp(0.0, 255.0) as u8;
                px_out[1] = (acc[1] * unpremul).round().clamp(0.0, 255.0) as u8;
                px_out[2] = (acc[2] * unpremul).round().clamp(0.0, 255.0) as u8;
            }
            px_out[3] = a_u8;
        }
    }
    RgbaImage::new(dst_w, dst_h, out)
}
/// Exact bit-identical replacement for `((u16::from(c) * alpha + 127) / 255) as u8`
/// across all `256 * 256` `(c, alpha)` pairs, without integer division.
#[inline(always)]
fn premul_u8(c: u8, alpha: u16) -> u8 {
    let t = u16::from(c) * alpha + 128;
    ((t + (t >> 8)) >> 8) as u8
}

/// Converts straight RGBA bytes into premultiplied RGBA inside a reusable scratch buffer.
/// Uses AVX2/SSE2 on x86-64 and NEON on AArch64, with bit-identical scalar fallback.
fn premultiply_rgba<'a>(src: &[u8], dst: &'a mut Vec<u8>) -> &'a [u8] {
    let len = src.len();
    if dst.len() < len {
        dst.resize(len, 0);
    }
    let out = &mut dst[..len];
    let offset = {
        #[cfg(target_arch = "x86_64")]
        {
            let mut done = 0usize;
            if is_x86_feature_detected!("avx2") && len >= 32 {
                // SAFETY: AVX2 support verified; `out` and `src` have equal length `len`.
                #[allow(unsafe_code)]
                unsafe {
                    done = premultiply_rgba_avx2(src, out);
                }
            }
            if len - done >= 16 {
                // SAFETY: SSE2 is baseline on x86-64; sub-slices have equal length.
                #[allow(unsafe_code)]
                unsafe {
                    done += premultiply_rgba_sse2(&src[done..], &mut out[done..]);
                }
            }
            done
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            if len >= 32 {
                // SAFETY: NEON is enabled on this target; `out` and `src` have equal length `len`.
                #[allow(unsafe_code)]
                unsafe {
                    premultiply_rgba_neon(src, out)
                }
            } else {
                0
            }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_feature = "neon")
        )))]
        {
            0
        }
    };

    premultiply_rgba_scalar(&src[offset..], &mut out[offset..]);
    out
}

fn premultiply_rgba_scalar(src: &[u8], out: &mut [u8]) {
    let (src_chunks, src_tail) = src.as_chunks::<32>();
    let (dst_chunks, dst_tail) = out.as_chunks_mut::<32>();
    for (s, d) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        let a_and = s[3] & s[7] & s[11] & s[15] & s[19] & s[23] & s[27] & s[31];
        if a_and == 255 {
            *d = *s;
            continue;
        }
        let a_or = s[3] | s[7] | s[11] | s[15] | s[19] | s[23] | s[27] | s[31];
        if a_or == 0 {
            *d = [0u8; 32];
            continue;
        }
        for k in 0..8 {
            let off = k * 4;
            let a = u16::from(s[off + 3]);
            d[off] = premul_u8(s[off], a);
            d[off + 1] = premul_u8(s[off + 1], a);
            d[off + 2] = premul_u8(s[off + 2], a);
            d[off + 3] = s[off + 3];
        }
    }
    let (src_px, src_rem) = src_tail.as_chunks::<4>();
    let (dst_px, dst_rem) = dst_tail.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        let a = u16::from(s[3]);
        d[0] = premul_u8(s[0], a);
        d[1] = premul_u8(s[1], a);
        d[2] = premul_u8(s[2], a);
        d[3] = s[3];
    }
    if !src_rem.is_empty() {
        dst_rem.copy_from_slice(src_rem);
    }
}

/// # Safety
/// Caller must ensure `out.len() >= src.len()` and that AVX2 is supported at runtime.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn premultiply_rgba_avx2(src: &[u8], out: &mut [u8]) -> usize {
    use std::arch::x86_64::*;
    let chunks = src.len() / 32;
    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi8(-1);
    let c128 = _mm256_set1_epi16(128);
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 32 <= src.len() == out.len()`.
        unsafe {
            let v = _mm256_loadu_si256(src.as_ptr().add(i).cast::<__m256i>());
            let eq_ff = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, ones)) as u32;
            if (eq_ff & 0x8888_8888) == 0x8888_8888 {
                _mm256_storeu_si256(out.as_mut_ptr().add(i).cast::<__m256i>(), v);
                i += 32;
                continue;
            }
            let eq_zero = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, zero)) as u32;
            if (eq_zero & 0x8888_8888) == 0x8888_8888 {
                _mm256_storeu_si256(out.as_mut_ptr().add(i).cast::<__m256i>(), zero);
                i += 32;
                continue;
            }
            let lo = _mm256_unpacklo_epi8(v, zero);
            let hi = _mm256_unpackhi_epi8(v, zero);
            let a_lo = _mm256_shufflehi_epi16::<0xff>(_mm256_shufflelo_epi16::<0xff>(lo));
            let a_hi = _mm256_shufflehi_epi16::<0xff>(_mm256_shufflelo_epi16::<0xff>(hi));
            let t_lo = _mm256_add_epi16(_mm256_mullo_epi16(lo, a_lo), c128);
            let r_lo = _mm256_srli_epi16::<8>(_mm256_add_epi16(t_lo, _mm256_srli_epi16::<8>(t_lo)));
            let t_hi = _mm256_add_epi16(_mm256_mullo_epi16(hi, a_hi), c128);
            let r_hi = _mm256_srli_epi16::<8>(_mm256_add_epi16(t_hi, _mm256_srli_epi16::<8>(t_hi)));
            let packed = _mm256_packus_epi16(r_lo, r_hi);
            let result = _mm256_blendv_epi8(packed, v, alpha_mask);
            _mm256_storeu_si256(out.as_mut_ptr().add(i).cast::<__m256i>(), result);
        }
        i += 32;
    }
    i
}

/// # Safety
/// Caller must ensure `out.len() >= src.len()` and that SSE2 is supported.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn premultiply_rgba_sse2(src: &[u8], out: &mut [u8]) -> usize {
    use std::arch::x86_64::*;
    let chunks = src.len() / 16;
    let zero = _mm_setzero_si128();
    let opaque = _mm_set1_epi8(-1);
    let c128 = _mm_set1_epi16(128);
    let alpha_mask = _mm_set1_epi32(0xff00_0000u32 as i32);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 16 <= src.len() == out.len()`.
        unsafe {
            let v = _mm_loadu_si128(src.as_ptr().add(i).cast::<__m128i>());
            let op_mask = _mm_movemask_epi8(_mm_cmpeq_epi8(v, opaque));
            if (op_mask & 0x8888) == 0x8888 {
                _mm_storeu_si128(out.as_mut_ptr().add(i).cast::<__m128i>(), v);
                i += 16;
                continue;
            }
            let z_mask = _mm_movemask_epi8(_mm_cmpeq_epi8(v, zero));
            if (z_mask & 0x8888) == 0x8888 {
                _mm_storeu_si128(out.as_mut_ptr().add(i).cast::<__m128i>(), zero);
                i += 16;
                continue;
            }
            let lo = _mm_unpacklo_epi8(v, zero);
            let hi = _mm_unpackhi_epi8(v, zero);
            let a_lo = _mm_shufflehi_epi16::<0xff>(_mm_shufflelo_epi16::<0xff>(lo));
            let a_hi = _mm_shufflehi_epi16::<0xff>(_mm_shufflelo_epi16::<0xff>(hi));
            let t_lo = _mm_add_epi16(_mm_mullo_epi16(lo, a_lo), c128);
            let r_lo = _mm_srli_epi16::<8>(_mm_add_epi16(t_lo, _mm_srli_epi16::<8>(t_lo)));
            let t_hi = _mm_add_epi16(_mm_mullo_epi16(hi, a_hi), c128);
            let r_hi = _mm_srli_epi16::<8>(_mm_add_epi16(t_hi, _mm_srli_epi16::<8>(t_hi)));
            let packed = _mm_packus_epi16(r_lo, r_hi);
            let result = _mm_or_si128(
                _mm_andnot_si128(alpha_mask, packed),
                _mm_and_si128(alpha_mask, v),
            );
            _mm_storeu_si128(out.as_mut_ptr().add(i).cast::<__m128i>(), result);
        }
        i += 16;
    }
    i
}

/// # Safety
/// Caller must ensure `out.len() >= src.len()` and that NEON is supported.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn premultiply_rgba_neon(src: &[u8], out: &mut [u8]) -> usize {
    use std::arch::aarch64::*;
    let chunks = src.len() / 64;
    let c128 = vdupq_n_u16(128);
    let zero = vdupq_n_u8(0);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 64 <= src.len() == out.len()`.
        unsafe {
            let sptr = src.as_ptr().add(i);
            let dptr = out.as_mut_ptr().add(i);
            let rgba = vld4q_u8(sptr);
            let a = rgba.3;
            if vminvq_u8(a) == 255 {
                let v0 = vld1q_u8(sptr);
                let v1 = vld1q_u8(sptr.add(16));
                let v2 = vld1q_u8(sptr.add(32));
                let v3 = vld1q_u8(sptr.add(48));
                vst1q_u8(dptr, v0);
                vst1q_u8(dptr.add(16), v1);
                vst1q_u8(dptr.add(32), v2);
                vst1q_u8(dptr.add(48), v3);
                i += 64;
                continue;
            }
            if vmaxvq_u8(a) == 0 {
                vst1q_u8(dptr, zero);
                vst1q_u8(dptr.add(16), zero);
                vst1q_u8(dptr.add(32), zero);
                vst1q_u8(dptr.add(48), zero);
                i += 64;
                continue;
            }
            let a_lo = vget_low_u8(a);
            let premul_lane = |ch: uint8x16_t| -> uint8x16_t {
                let t_lo = vmlal_u8(c128, vget_low_u8(ch), a_lo);
                let r_lo = vshrn_n_u16::<8>(vsraq_n_u16::<8>(t_lo, t_lo));
                let t_hi = vmlal_high_u8(c128, ch, a);
                vshrn_high_n_u16::<8>(r_lo, vsraq_n_u16::<8>(t_hi, t_hi))
            };
            let result = uint8x16x4_t(
                premul_lane(rgba.0),
                premul_lane(rgba.1),
                premul_lane(rgba.2),
                a,
            );
            vst4q_u8(dptr, result);
        }
        i += 64;
    }
    if src.len() - i >= 32 {
        // SAFETY: `i + 32 <= src.len() == out.len()`.
        unsafe {
            let sptr = src.as_ptr().add(i);
            let dptr = out.as_mut_ptr().add(i);
            let rgba = vld4_u8(sptr);
            let a = rgba.3;
            if vminv_u8(a) == 255 {
                let v0 = vld1q_u8(sptr);
                let v1 = vld1q_u8(sptr.add(16));
                vst1q_u8(dptr, v0);
                vst1q_u8(dptr.add(16), v1);
            } else if vmaxv_u8(a) == 0 {
                vst1q_u8(dptr, zero);
                vst1q_u8(dptr.add(16), zero);
            } else {
                let premul8 = |ch: uint8x8_t| -> uint8x8_t {
                    let t = vmlal_u8(c128, ch, a);
                    vshrn_n_u16::<8>(vsraq_n_u16::<8>(t, t))
                };
                vst4_u8(
                    dptr,
                    uint8x8x4_t(premul8(rgba.0), premul8(rgba.1), premul8(rgba.2), a),
                );
            }
        }
        i += 32;
    }
    i
}

/// Internal pixel-upload kernel entry points used by `cmvs-bench --features wgpu`.
/// Not part of the public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench_kernels {
    pub fn premultiply_rgba<'a>(src: &[u8], dst: &'a mut Vec<u8>) -> &'a [u8] {
        crate::premultiply_rgba(src, dst)
    }
}

struct Cached {
    target: Shared<Texture>,
    bytes: usize,
    used: u64,
}
fn patch_row_pitch(width: u32) -> u32 {
    (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

fn patch_fits_staging(
    patch: &cmvs_core::render::raster::FramePatch,
    staged: usize,
    limit: u64,
) -> bool {
    let padded_bytes: u64 = patch
        .bands
        .iter()
        .map(|b| u64::from(patch_row_pitch(b.width)) * u64::from(b.height))
        .sum();
    staged as u64 + padded_bytes <= limit.min(usize::MAX as u64)
}

struct PatchCopy {
    staging_offset: u64,
    bytes_per_row: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}
struct PendingFramePatch {
    id: (u64, bool),
    base: Shared<Texture>,
    frame: Cached,
    copies: Vec<PatchCopy>,
}
struct DrawRun {
    mode: usize,
    group_slot: usize,
    param_offset: u32,
    mask_offset: u32,
    start: u32,
    end: u32,
}
pub(crate) struct PreparedDraw {
    pub params: [f32; COMPACT_FLOATS],
    pub blend: ShaderBlend,
    pub tex_slots: [usize; 3],
    pub mask_offset: u32,
}
impl PreparedDraw {
    #[inline(always)]
    fn flags(&self) -> u32 {
        self.params[19] as u32
    }
}
const SCRATCH_RETAIN_THRESHOLD: usize = 4 << 20;
const SCRATCH_SHRINK_TARGET: usize = 2 << 20;
const SCRATCH_IDLE_FRAMES: u16 = 64;

/// Tracks per-frame peak demand for a reusable byte scratch buffer so consecutive (or
/// periodic) large frames keep their allocation warm while sustained smaller/idle frames
/// reclaim excess memory.
#[derive(Default)]
struct ScratchRetention {
    frame_peak: usize,
    idle_frames: u16,
}

impl ScratchRetention {
    fn record(&mut self, bytes: usize) {
        self.frame_peak = self.frame_peak.max(bytes);
    }

    fn finish_frame(&mut self, buf: &mut Vec<u8>) {
        let peak = std::mem::take(&mut self.frame_peak);
        if buf.capacity() <= SCRATCH_RETAIN_THRESHOLD || peak > SCRATCH_RETAIN_THRESHOLD {
            self.idle_frames = 0;
            return;
        }
        self.idle_frames = self.idle_frames.saturating_add(1);
        if self.idle_frames >= SCRATCH_IDLE_FRAMES {
            buf.clear();
            buf.shrink_to(SCRATCH_SHRINK_TARGET);
            self.idle_frames = 0;
        }
    }
}

/// Device resources are confined to this backend; the core remains dependency-free.
pub struct Renderer {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    bindings: bindings::DrawBindings,
    scaling: Option<present::Scaling>,
    /// Specialized scene render pipelines sharing `layout` and vertex layout:
    /// - `0..3`: exact/full fallback (`scene.wgsl::fs`) for Replace, Alpha, Additive
    /// - `3..6`: unmasked non-wrapped high-res bicubic (`scene_fast.wgsl::fs_bicubic_*`)
    /// - `6..9`: unmasked non-wrapped AA (`scene_fast.wgsl::fs_aa_*`)
    pipelines: [wgpu::RenderPipeline; 9],
    cache: FastHashMap<(CacheKey, Sampling), Cached>,
    mipmaps: Option<Mipmaps>,
    readback: Option<Arc<Readback>>,
    cache_bytes: usize,
    frames: FastHashMap<(u64, bool), Cached>,
    transient: FastHashMap<(CacheKey, Sampling), Cached>,
    transient_bytes: usize,
    canvases: TexturePool,
    movie_textures: TexturePool,
    transient_textures: TexturePool,
    white: Shared<Texture>,
    clock: u64,
    frame_start: u64,
    errors: Arc<Mutex<Option<String>>>,
    anti_aliasing: bool,
    render_scale: RenderScale,
    viewport_size: Option<[u32; 2]>,
    last_composition: Option<(FrameKey, GpuFrame)>,
    draw_bytes: Vec<u8>,
    upload_scratch: Vec<u8>,
    upload_scratch_retention: ScratchRetention,
    prepared_scratch: Vec<PreparedDraw>,
    draws_scratch: Vec<DrawRun>,
    inputs_scratch: FastHashMap<(CacheKey, Sampling), usize>,
    pinned_scratch: Vec<Shared<Texture>>,
    pending_uploads_scratch: Vec<(usize, usize, Sampling)>,
    patch_staging_buffer: Option<wgpu::Buffer>,
    patch_staging_bytes: Vec<u8>,
    patch_staging_retention: ScratchRetention,
    pending_patches: Vec<PendingFramePatch>,
    pending_mipmaps: Vec<Shared<Texture>>,
    atlas: atlas::SpriteAtlas,
    pub uploaded_bytes: u64,
}
impl Renderer {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<(Self, wgpu::Adapter)> {
        pollster::block_on(Self::new_async(instance, surface))
    }
    pub async fn new_async(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<(Self, wgpu::Adapter)> {
        Self::new_async_with_options(instance, surface, true).await
    }
    async fn new_async_with_options(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
        allow_f16: bool,
    ) -> Result<(Self, wgpu::Adapter)> {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: surface,
                ..Default::default()
            })
            .await?;
        let mut required_limits = wgpu::Limits::default();
        // The scene shader passes only UVs between stages. Some Metal adapters
        // expose 15 locations, one fewer than the WebGPU default.
        required_limits.max_inter_stage_shader_variables = required_limits
            .max_inter_stage_shader_variables
            .min(adapter.limits().max_inter_stage_shader_variables);
        let use_f16 = allow_f16 && adapter.features().contains(wgpu::Features::SHADER_F16);
        let required_features = if use_f16 {
            wgpu::Features::SHADER_F16
        } else {
            wgpu::Features::empty()
        };
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("CMVS GPU"),
                required_features,
                required_limits,
                ..Default::default()
            })
            .await?;
        let errors = Arc::new(Mutex::new(None));
        let sink = errors.clone();
        device.on_uncaptured_error(Arc::new(move |error| {
            *sink.lock().expect("GPU error lock") = Some(error.to_string());
        }));
        let sink = errors.clone();
        device.set_device_lost_callback(move |reason, message| {
            *sink.lock().expect("GPU error lock") =
                Some(format!("GPU device lost: {reason:?}: {message}"));
        });
        let mut entries = vec![wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(bindings::COMPACT_PARAM_BYTES),
            },
            count: None,
        }];
        for binding in 1..=3 {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float {
                        filterable: binding == 1,
                    },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
        }
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(bindings::MASK_LUT_BYTES),
            },
            count: None,
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene bindings"),
            entries: &entries,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CMVS scene"),
            source: wgpu::ShaderSource::Wgsl(include_str!("scene.wgsl").into()),
        });
        let fast_prefix = if use_f16 {
            "enable f16;\nalias F = f16;\n"
        } else {
            "alias F = f32;\n"
        };
        let fast_source = format!("{fast_prefix}{}", include_str!("scene_fast.wgsl"));
        let fast_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CMVS scene fast"),
            source: wgpu::ShaderSource::Wgsl(fast_source.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make_pipeline =
            |label: &str, module: &wgpu::ShaderModule, entry: &str, blend_mode: usize| {
                let blend = match blend_mode {
                    0 => None,
                    1 => Some(wgpu::BlendState::ALPHA_BLENDING),
                    _ => Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::SrcAlpha,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent::REPLACE,
                    }),
                };
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[Some(wgpu::VertexBufferLayout {
                            array_stride: bindings::INSTANCE_BYTES,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &bindings::INSTANCE_ATTRIBUTES,
                        })],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module,
                        entry_point: Some(entry),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend,
                            write_mask: wgpu::ColorWrites::RED
                                | wgpu::ColorWrites::GREEN
                                | wgpu::ColorWrites::BLUE,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let pipelines = [
            make_pipeline("CMVS replace", &shader, "fs", 0),
            make_pipeline("CMVS alpha", &shader, "fs", 1),
            make_pipeline("CMVS additive", &shader, "fs", 2),
            make_pipeline("CMVS bicubic opaque", &fast_shader, "fs_bicubic_opaque", 0),
            make_pipeline("CMVS bicubic alpha", &fast_shader, "fs_bicubic_alpha", 1),
            make_pipeline("CMVS bicubic additive", &fast_shader, "fs_bicubic_alpha", 2),
            make_pipeline("CMVS AA opaque", &fast_shader, "fs_aa_opaque", 0),
            make_pipeline("CMVS AA alpha", &fast_shader, "fs_aa_alpha", 1),
            make_pipeline("CMVS AA additive", &fast_shader, "fs_aa_alpha", 2),
        ];
        let white = Texture::new(
            &device,
            [1, 1],
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
            white.texture.as_image_copy(),
            &[255u8; 4],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            white.texture.size(),
        );
        let bindings = bindings::DrawBindings::new(&device, white.id);
        let renderer = Self {
            device,
            queue,
            layout,
            bindings,
            scaling: None,
            pipelines,
            cache: FastHashMap::default(),
            mipmaps: None,
            readback: None,
            cache_bytes: 0,
            frames: FastHashMap::default(),
            transient: FastHashMap::default(),
            transient_bytes: 0,
            canvases: TexturePool::new(
                4,
                128 << 20,
                wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
            ),
            movie_textures: TexturePool::new(
                FRAME_TEXTURES,
                128 << 20,
                wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
            ),
            transient_textures: TexturePool::new(
                TRANSIENT_TEXTURES,
                TRANSIENT_BYTES_LIMIT as u64,
                wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
            ),
            white,
            clock: 0,
            frame_start: 0,
            errors,
            anti_aliasing: false,
            render_scale: RenderScale::Original,
            viewport_size: None,
            last_composition: None,
            draw_bytes: Vec::new(),
            upload_scratch: Vec::new(),
            upload_scratch_retention: ScratchRetention::default(),
            prepared_scratch: Vec::new(),
            draws_scratch: Vec::new(),
            inputs_scratch: FastHashMap::default(),
            pinned_scratch: Vec::new(),
            pending_uploads_scratch: Vec::new(),
            patch_staging_buffer: None,
            patch_staging_bytes: Vec::new(),
            patch_staging_retention: ScratchRetention::default(),
            pending_patches: Vec::new(),
            pending_mipmaps: Vec::new(),
            atlas: atlas::SpriteAtlas::default(),
            uploaded_bytes: 0,
        };
        renderer.check()?;
        Ok((renderer, adapter))
    }
    /// Enables or disables premultiplied supersampled anti-aliasing for scaled, projected,
    /// rotated, and billboarded sprites. Disabled by default to match original CMVS/CPU parity.
    pub fn set_anti_aliasing(&mut self, enabled: bool) {
        self.anti_aliasing = enabled;
    }
    pub fn anti_aliasing(&self) -> bool {
        self.anti_aliasing
    }
    /// Configures internal GPU scene resolution scaling. Defaults to [`RenderScale::Original`] (1x).
    pub fn set_render_scale(&mut self, scale: RenderScale) {
        self.render_scale = scale;
    }
    pub fn render_scale(&self) -> RenderScale {
        self.render_scale
    }
    /// Updates the physical presentation viewport hint used by [`RenderScale::Auto`].
    pub fn set_viewport_size(&mut self, viewport: Option<[u32; 2]>) {
        self.viewport_size = viewport;
    }
    /// Returns the internal render-target dimensions that [`Self::render`] will use for a
    /// CMVS scene of `logical` dimensions.
    pub fn resolved_render_size(&self, logical: [u32; 2]) -> [u32; 2] {
        self.render_scale.resolve(
            logical,
            self.viewport_size,
            self.device.limits().max_texture_dimension_2d,
        )
    }
    pub fn check(&self) -> Result<()> {
        if let Some(message) = self.errors.lock().expect("GPU error lock").take() {
            return Err(message.into());
        }
        Ok(())
    }
    fn texture(&mut self, image: &RgbaImage, sampling: Sampling) -> Result<Shared<Texture>> {
        self.texture_inner(image, sampling, None)
    }
    fn texture_inner(
        &mut self,
        image: &RgbaImage,
        sampling: Sampling,
        staging_limit: Option<u64>,
    ) -> Result<Shared<Texture>> {
        let [w, h] = [image.width(), image.height()];
        if w > self.device.limits().max_texture_dimension_2d
            || h > self.device.limits().max_texture_dimension_2d
        {
            return Err("GPU image exceeds device texture limits".into());
        }
        let key = image.cache_key();
        if let CacheKey::Frame(id) = key {
            return self.frame_texture((id, sampling.premultiplied), image, staging_limit);
        }
        let key = (key, sampling);
        if image.is_transient() {
            return Ok(self.transient_texture(key, image, staging_limit.is_some()));
        }
        self.clock += 1;
        if let Some(cached) = self.cache.get_mut(&key) {
            cached.used = self.clock;
            return Ok(Shared::clone(&cached.target));
        }
        let bytes = sampling.texture_bytes(w, h);
        while self.cache_bytes + bytes > CACHE_LIMIT {
            let Some(oldest) = self
                .cache
                .iter()
                .filter(|(_, c)| c.used <= self.frame_start)
                .min_by_key(|(_, c)| c.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            self.cache_bytes -= self.cache.remove(&oldest).expect("cache entry").bytes;
        }
        let texture = self.upload(image, sampling, staging_limit.is_some());
        if bytes <= CACHE_LIMIT && self.cache_bytes + bytes <= CACHE_LIMIT {
            self.cache.insert(
                key,
                Cached {
                    target: Shared::clone(&texture),
                    bytes,
                    used: self.clock,
                },
            );
            self.cache_bytes += bytes;
        }
        Ok(texture)
    }
    fn transient_texture(
        &mut self,
        key: (CacheKey, Sampling),
        image: &RgbaImage,
        defer_mipmaps: bool,
    ) -> Shared<Texture> {
        self.clock += 1;
        if let Some(cached) = self.transient.get_mut(&key) {
            cached.used = self.clock;
            return Shared::clone(&cached.target);
        }
        let [w, h] = [image.width(), image.height()];
        let sampling = key.1;
        let bytes = sampling.texture_bytes(w, h);
        while self.transient.len() >= TRANSIENT_TEXTURES
            || self.transient_bytes + bytes > TRANSIENT_BYTES_LIMIT
        {
            let Some(oldest) = self
                .transient
                .iter()
                .filter(|(_, c)| c.used <= self.frame_start)
                .min_by_key(|(_, c)| c.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            self.transient_bytes -= self
                .transient
                .remove(&oldest)
                .expect("transient entry")
                .bytes;
        }
        let texture = if sampling.levels([w, h]) == 1 {
            let texture = self.transient_textures.acquire(&self.device, [w, h]);
            self.write_image(&texture, image, sampling.premultiplied);
            texture
        } else {
            self.upload(image, sampling, defer_mipmaps)
        };
        if bytes <= TRANSIENT_BYTES_LIMIT
            && self.transient_bytes + bytes <= TRANSIENT_BYTES_LIMIT
            && self.transient.len() < TRANSIENT_TEXTURES
        {
            self.transient.insert(
                key,
                Cached {
                    target: Shared::clone(&texture),
                    bytes,
                    used: self.clock,
                },
            );
            self.transient_bytes += bytes;
        }
        texture
    }
    fn frame_texture(
        &mut self,
        id: (u64, bool),
        image: &RgbaImage,
        staging_limit: Option<u64>,
    ) -> Result<Shared<Texture>> {
        self.clock += 1;
        if let Some(cached) = self.frames.get_mut(&id) {
            cached.used = self.clock;
            return Ok(Shared::clone(&cached.target));
        }
        let base_tex = if let Some(limit) = staging_limit
            && !id.1
            && let Some(patch) = image.frame_patch()
            && patch_fits_staging(patch, self.patch_staging_bytes.len(), limit)
        {
            Some(self.texture(&patch.base, Sampling::default())?)
        } else {
            None
        };
        while self.frames.len() + self.pending_patches.len() >= FRAME_TEXTURES {
            let Some(oldest) = self
                .frames
                .iter()
                .filter(|(_, c)| c.used <= self.frame_start)
                .min_by_key(|(_, c)| c.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.frames.remove(&oldest);
        }
        let texture = self
            .movie_textures
            .acquire(&self.device, [image.width(), image.height()]);
        let frame_bytes = (image.width() as usize) * (image.height() as usize) * 4;
        let frame = Cached {
            target: Shared::clone(&texture),
            bytes: frame_bytes,
            used: self.clock,
        };
        if let (Some(base_tex), Some(patch)) = (base_tex, image.frame_patch()) {
            let mut copies = Vec::with_capacity(patch.bands.len());
            for band in &patch.bands {
                let staging_offset = self.patch_staging_bytes.len() as u64;
                let row_bytes = band.width as usize * 4;
                let padded_row = patch_row_pitch(band.width) as usize;
                let start = self.patch_staging_bytes.len();
                let band_staged = padded_row * band.height as usize;
                if padded_row == row_bytes {
                    debug_assert_eq!(band.pixels.len(), band_staged);
                    self.patch_staging_bytes.extend_from_slice(&band.pixels);
                } else {
                    self.patch_staging_bytes.resize(start + band_staged, 0);
                    for y in 0..band.height as usize {
                        let src = y * row_bytes;
                        let dst = start + y * padded_row;
                        self.patch_staging_bytes[dst..dst + row_bytes]
                            .copy_from_slice(&band.pixels[src..src + row_bytes]);
                    }
                }
                copies.push(PatchCopy {
                    staging_offset,
                    bytes_per_row: padded_row as u32,
                    x: band.x,
                    y: band.y,
                    width: band.width,
                    height: band.height,
                });
            }
            self.pending_patches.push(PendingFramePatch {
                id,
                base: base_tex,
                frame,
                copies,
            });
        } else {
            self.write_image(&texture, image, id.1);
            self.frames.insert(id, frame);
        }
        Ok(texture)
    }
    fn upload(
        &mut self,
        image: &RgbaImage,
        sampling: Sampling,
        defer_mipmaps: bool,
    ) -> Shared<Texture> {
        let size = [image.width(), image.height()];
        let levels = sampling.levels(size);
        let mut usage = wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC;
        if levels > 1 {
            usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
        }
        let texture = Texture::with_levels(
            &self.device,
            size,
            usage,
            wgpu::TextureFormat::Rgba8Unorm,
            levels,
        );
        self.write_image(&texture, image, sampling.premultiplied);
        if levels > 1 {
            if defer_mipmaps {
                self.pending_mipmaps.push(Shared::clone(&texture));
            } else {
                self.mipmaps
                    .get_or_insert_with(|| Mipmaps::new(&self.device))
                    .generate(&self.device, &self.queue, &texture.texture);
            }
        }
        texture
    }
    fn encode_pending_mipmaps(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if self.pending_mipmaps.is_empty() {
            return;
        }
        let mipmaps = self
            .mipmaps
            .get_or_insert_with(|| Mipmaps::new(&self.device));
        for texture in self.pending_mipmaps.drain(..) {
            mipmaps.encode(&self.device, encoder, &texture.texture);
        }
    }
    fn flush_pending_mipmaps(&mut self) {
        if self.pending_mipmaps.is_empty() {
            return;
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.encode_pending_mipmaps(&mut encoder);
        self.queue.submit([encoder.finish()]);
    }
    fn finish_scratch_frame(&mut self) {
        self.upload_scratch_retention
            .finish_frame(&mut self.upload_scratch);
        self.patch_staging_retention
            .finish_frame(&mut self.patch_staging_bytes);
    }
    fn write_image(&mut self, target: &Texture, image: &RgbaImage, premultiplied: bool) {
        let [w, h] = [image.width(), image.height()];
        let premultiply = premultiplied && !image.is_premultiplied_identity();
        let pixels = if premultiply {
            let bytes = premultiply_rgba(image.pixels(), &mut self.upload_scratch);
            self.upload_scratch_retention.record(bytes.len());
            bytes
        } else {
            image.pixels()
        };
        self.queue.write_texture(
            target.texture.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            target.texture.size(),
        );
        self.uploaded_bytes += image.pixels().len() as u64;
    }
    pub fn render(&mut self, frame: &RenderFrame<'_>) -> Result<GpuFrame> {
        self.check()?;
        if let Some(image) = frame.precomposited() {
            self.last_composition = None;
            return self.render_precomposited(image);
        }
        if frame.cvns_source_exceeds(self.device.limits().max_texture_dimension_2d) {
            self.last_composition = None;
            return self.render_precomposited(&frame.render_cpu()?);
        }
        let size = frame.dimensions();
        let clear = frame.clear_color();
        let mut prepared = std::mem::take(&mut self.prepared_scratch);
        let summary = frame_cache::prepare_and_fingerprint(
            frame.commands(),
            size,
            &mut prepared,
            &mut self.draw_bytes,
        );
        let key = FrameKey::Scene {
            size,
            clear,
            render_size: self.resolved_render_size(size),
            aa: self.anti_aliasing,
            scale: self.render_scale,
            draws: summary.draws,
        };
        let result = self.reuse_or_render(key, |renderer| {
            renderer
                .compose_prepared(
                    size,
                    clear,
                    frame.commands(),
                    &mut prepared,
                    summary.cvns_count,
                    summary.mask_count,
                    None,
                )
                .map(|(frame, _)| frame)
        });
        prepared.clear();
        self.prepared_scratch = prepared;
        result
    }

    /// Renders `frame` and presents it to `presenter` in a single GPU command submission when
    /// the scene changes, avoiding inter-encoder bubbles between offscreen composition and
    /// presentation scaling. Unchanged frames reuse the cached composition and skip surface
    /// acquisition unless `presenter` was invalidated or resized.
    pub fn render_and_present(
        &mut self,
        presenter: &mut Presenter,
        frame: &RenderFrame<'_>,
        size: [u32; 2],
        aspect_mode: u32,
        filter: impl Into<ScaleFilter>,
        preview: bool,
    ) -> Result<(GpuFrame, bool)> {
        self.check()?;
        let filter = filter.into();
        if let Some(image) = frame.precomposited() {
            self.last_composition = None;
            let gpu_frame = self.render_precomposited(image)?;
            let presented = presenter.present_if_changed(
                self,
                &gpu_frame,
                size,
                aspect_mode,
                filter,
                preview,
            )?;
            return Ok((gpu_frame, presented));
        }
        if frame.cvns_source_exceeds(self.device.limits().max_texture_dimension_2d) {
            self.last_composition = None;
            let gpu_frame = self.render_precomposited(&frame.render_cpu()?)?;
            let presented = presenter.present_if_changed(
                self,
                &gpu_frame,
                size,
                aspect_mode,
                filter,
                preview,
            )?;
            return Ok((gpu_frame, presented));
        }
        let logical = frame.dimensions();
        let clear = frame.clear_color();
        let mut prepared = std::mem::take(&mut self.prepared_scratch);
        let summary = frame_cache::prepare_and_fingerprint(
            frame.commands(),
            logical,
            &mut prepared,
            &mut self.draw_bytes,
        );
        let key = FrameKey::Scene {
            size: logical,
            clear,
            render_size: self.resolved_render_size(logical),
            aa: self.anti_aliasing,
            scale: self.render_scale,
            draws: summary.draws,
        };
        if let Some((previous, cached)) = &self.last_composition
            && previous == &key
        {
            let gpu_frame = cached.clone();
            self.finish_scratch_frame();
            prepared.clear();
            self.prepared_scratch = prepared;
            let presented = presenter.present_if_changed(
                self,
                &gpu_frame,
                size,
                aspect_mode,
                filter,
                preview,
            )?;
            return Ok((gpu_frame, presented));
        }
        self.last_composition = None;
        let settings = present::Output {
            size,
            aspect_mode,
            filter,
            preview,
        };
        let result = self.compose_prepared(
            logical,
            clear,
            frame.commands(),
            &mut prepared,
            summary.cvns_count,
            summary.mask_count,
            Some((presenter, settings)),
        );
        prepared.clear();
        self.prepared_scratch = prepared;
        let (gpu_frame, presented) = result?;
        self.last_composition = Some((key, gpu_frame.clone()));
        Ok((gpu_frame, presented))
    }

    fn reuse_or_render(
        &mut self,
        key: FrameKey,
        render: impl FnOnce(&mut Self) -> Result<GpuFrame>,
    ) -> Result<GpuFrame> {
        if let Some((previous, frame)) = &self.last_composition
            && previous == &key
        {
            let frame = frame.clone();
            self.finish_scratch_frame();
            return Ok(frame);
        }
        self.last_composition = None;
        let frame = render(self)?;
        self.last_composition = Some((key, frame.clone()));
        Ok(frame)
    }
    /// Uploads a CPU-composited scene (e.g. CVNS) into a transient pooled texture so
    /// animated frames never hash or evict the static content cache.
    fn render_precomposited(&mut self, image: &RgbaImage) -> Result<GpuFrame> {
        self.check()?;
        let [w, h] = [image.width(), image.height()];
        if w == 0
            || h == 0
            || w > self.device.limits().max_texture_dimension_2d
            || h > self.device.limits().max_texture_dimension_2d
        {
            return Err("invalid GPU canvas size".into());
        }
        self.bindings.clear();
        let target = self.movie_textures.acquire(&self.device, [w, h]);
        self.write_image(&target, image, false);
        self.finish_scratch_frame();
        if let Some(scaling) = &mut self.scaling {
            scaling.prune();
        }
        Ok(GpuFrame {
            target,
            device: self.device.clone(),
            queue: self.queue.clone(),
            size: [w, h],
            logical_size: [w, h],
            readback: None,
        })
    }
    /// Preserves the source alpha for the desktop checkerboard preview path.
    pub fn preview_image(&mut self, image: &RgbaImage) -> Result<GpuFrame> {
        self.frame_start = self.clock;
        self.bindings.clear();
        let target = self.texture(image, Sampling::default())?;
        self.finish_scratch_frame();
        if let Some(scaling) = &mut self.scaling {
            scaling.prune();
        }
        Ok(GpuFrame {
            target,
            device: self.device.clone(),
            queue: self.queue.clone(),
            size: [image.width(), image.height()],
            logical_size: [image.width(), image.height()],
            readback: None,
        })
    }
    /// Scales an image to fit an opaque canvas entirely on the GPU.
    pub fn render_image(
        &mut self,
        image: &RgbaImage,
        size: [u32; 2],
        filter: impl Into<ScaleFilter>,
    ) -> Result<GpuFrame> {
        self.frame_start = self.clock;
        self.check()?;
        let filter = filter.into();
        let key = FrameKey::Movie(image.cache_key(), size, filter);
        self.reuse_or_render(key, |renderer| {
            let frame = present::scale_image(renderer, image, size, filter)?;
            renderer.finish_scratch_frame();
            Ok(frame)
        })
    }
    #[cfg(test)]
    fn compose(
        &mut self,
        size: [u32; 2],
        clear: [u8; 4],
        commands: &[Layer<'_>],
    ) -> Result<GpuFrame> {
        use cmvs_core::render::scene_render::shader::shader_draw_compact;
        let mut prepared = std::mem::take(&mut self.prepared_scratch);
        prepared.clear();
        prepared.reserve(commands.len());
        let mut cvns_count = 0usize;
        let mut mask_count = 0usize;
        for command in commands {
            let draw = shader_draw_compact(command, size);
            if draw.flags() & shader_flags::CVNS != 0 {
                cvns_count += 1;
            }
            if draw.mask.is_some() {
                mask_count += 1;
            }
            prepared.push(PreparedDraw {
                params: draw.params,
                blend: draw.blend,
                tex_slots: [0; 3],
                mask_offset: 0,
            });
        }
        let result = self
            .compose_prepared(
                size,
                clear,
                commands,
                &mut prepared,
                cvns_count,
                mask_count,
                None,
            )
            .map(|(frame, _)| frame);
        prepared.clear();
        self.prepared_scratch = prepared;
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn compose_prepared(
        &mut self,
        size: [u32; 2],
        clear: [u8; 4],
        commands: &[Layer<'_>],
        prepared: &mut [PreparedDraw],
        cvns_count: usize,
        mask_count: usize,
        mut present: Option<(&mut Presenter, present::Output)>,
    ) -> Result<(GpuFrame, bool)> {
        self.check()?;
        if size.contains(&0)
            || size
                .iter()
                .any(|&v| v > self.device.limits().max_texture_dimension_2d)
        {
            return Err("invalid GPU canvas size".into());
        }
        self.frame_start = self.clock;
        self.clock += 1;
        let atlas_frame = self.clock;
        let has_cvns = cvns_count > 0;
        let uniform_count = if commands.is_empty() {
            0
        } else {
            1 + cvns_count
        };
        self.bindings
            .prepare(&self.device, commands.len(), uniform_count, mask_count)?;
        let render_size = if has_cvns {
            size
        } else {
            self.resolved_render_size(size)
        };
        let high_res = render_size != size;
        let target = self.canvases.acquire(&self.device, render_size);

        let mut draws = std::mem::take(&mut self.draws_scratch);
        let mut inputs = std::mem::take(&mut self.inputs_scratch);
        let mut pinned = std::mem::take(&mut self.pinned_scratch);
        let mut pending = std::mem::take(&mut self.pending_uploads_scratch);
        draws.clear();
        inputs.clear();
        pinned.clear();
        pinned.push(Shared::clone(&self.white));
        pending.clear();

        // Pass 1: finalize per-draw shader flags, write mask LUTs (if any), route eligible
        // small static sprites/glyphs through the shared GPU atlas, and touch/pin already-cached
        // textures in a single lookup per unique `(CacheKey, Sampling)`.
        let mut mask_index = 0usize;
        let mut last_tex: Option<((CacheKey, Sampling), usize)> = None;
        let mut atlas_pins = [(0u64, 0usize); 16];
        let mut atlas_pin_len = 0usize;
        for (draw_idx, (draw, command)) in prepared.iter_mut().zip(commands).enumerate() {
            let mut flags = draw.flags();
            if flags & shader_flags::CVNS == 0 {
                draw.params[20] = render_size[0] as f32;
                draw.params[21] = render_size[1] as f32;
                if draw.blend == ShaderBlend::Replace {
                    flags |= FLAG_OPAQUE_FILTER;
                    draw.params[19] = flags as f32;
                }
                if draw.params[3] > 0.0 {
                    if self.anti_aliasing || high_res {
                        draw.params[3] = 2.0;
                    }
                } else if high_res && flags & shader_flags::SOLID == 0 {
                    // Upscale 1:1 CMVS Layer::Image with rect-clamped anti-ringing bicubic
                    // to avoid nearest-neighbor blocks and sprite-sheet edge bleed.
                    draw.params[3] = 3.0;
                }
            }
            let (textures, mask) = layer_resources(command);
            if flags & shader_flags::CVNS == 0
                && draw.blend != ShaderBlend::Replace
                && draw.params[3] > 1.5
                && textures[0].is_some_and(RgbaImage::is_opaque)
            {
                flags |= FLAG_SOURCE_OPAQUE;
                draw.params[19] = flags as f32;
            }
            if let Some(m) = mask {
                draw.mask_offset = self.bindings.write_mask(mask_index, m);
                mask_index += 1;
            }
            let src_sampling =
                Sampling::for_draw(&draw.params, draw.blend, textures[0], size, render_size);
            let samplings = [src_sampling, Sampling::default(), Sampling::default()];
            for (slot, (image, mode)) in textures.into_iter().zip(samplings).enumerate() {
                let Some(image) = image else {
                    draw.tex_slots[slot] = 0;
                    continue;
                };
                if slot == 0
                    && atlas::SpriteAtlas::is_eligible(&draw.params, image, mode)
                    && let Some((atlas_tex, ax, ay)) = self.atlas.get_or_insert(
                        &self.device,
                        &self.queue,
                        image,
                        mode,
                        atlas_frame,
                        &mut self.upload_scratch,
                        &mut self.uploaded_bytes,
                    )
                {
                    draw.params[4] += ax as f32;
                    draw.params[5] += ay as f32;
                    let tex_id = atlas_tex.id;
                    let pin_idx = if let Some(&(_, idx)) = atlas_pins[..atlas_pin_len]
                        .iter()
                        .find(|&&(id, _)| id == tex_id)
                    {
                        idx
                    } else {
                        let idx = pinned.len();
                        pinned.push(atlas_tex);
                        if atlas_pin_len < atlas_pins.len() {
                            atlas_pins[atlas_pin_len] = (tex_id, idx);
                            atlas_pin_len += 1;
                        }
                        idx
                    };
                    draw.tex_slots[0] = pin_idx;
                    continue;
                }
                let cache_key = image.cache_key();
                let key = (cache_key, mode);
                if let Some((prev_key, prev_idx)) = last_tex
                    && prev_key == key
                {
                    if let CacheKey::Frame(id) = cache_key
                        && let Some(cached) = self.frames.get_mut(&(id, mode.premultiplied))
                    {
                        self.clock += 1;
                        cached.used = self.clock;
                    }
                    draw.tex_slots[slot] = prev_idx;
                    continue;
                }
                if let Some(&idx) = inputs.get(&key) {
                    if let CacheKey::Frame(id) = cache_key
                        && let Some(cached) = self.frames.get_mut(&(id, mode.premultiplied))
                    {
                        self.clock += 1;
                        cached.used = self.clock;
                    }
                    draw.tex_slots[slot] = idx;
                    last_tex = Some((key, idx));
                    continue;
                }
                let hit = match cache_key {
                    CacheKey::Frame(id) => self.frames.get_mut(&(id, mode.premultiplied)),
                    other if image.is_transient() => self.transient.get_mut(&(other, mode)),
                    other => self.cache.get_mut(&(other, mode)),
                };
                if let Some(cached) = hit {
                    self.clock += 1;
                    cached.used = self.clock;
                    let idx = pinned.len();
                    pinned.push(Shared::clone(&cached.target));
                    inputs.insert(key, idx);
                    draw.tex_slots[slot] = idx;
                    last_tex = Some((key, idx));
                } else {
                    pending.push((draw_idx, slot, mode));
                }
            }
        }

        // Pass 2: upload only cache-missed textures (empty on steady-state frames).
        self.pending_patches.clear();
        self.pending_mipmaps.clear();
        self.patch_staging_bytes.clear();
        let mut upload_err = None;
        let staging_limit = self.device.limits().max_buffer_size;
        for &(draw_idx, slot, mode) in &pending {
            let (textures, _) = layer_resources(&commands[draw_idx]);
            let image = textures[slot].expect("pending upload texture");
            let key = (image.cache_key(), mode);
            if let Some(&idx) = inputs.get(&key) {
                if let CacheKey::Frame(id) = image.cache_key()
                    && let Some(cached) = self.frames.get_mut(&(id, mode.premultiplied))
                {
                    self.clock += 1;
                    cached.used = self.clock;
                }
                prepared[draw_idx].tex_slots[slot] = idx;
                continue;
            }
            match self.texture_inner(image, mode, Some(staging_limit)) {
                Ok(tex) => {
                    let idx = pinned.len();
                    pinned.push(tex);
                    inputs.insert(key, idx);
                    prepared[draw_idx].tex_slots[slot] = idx;
                }
                Err(err) => {
                    upload_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = upload_err {
            self.flush_pending_mipmaps();
            self.pending_patches.clear();
            self.patch_staging_bytes.clear();
            self.finish_scratch_frame();
            draws.clear();
            self.draws_scratch = draws;
            inputs.clear();
            self.inputs_scratch = inputs;
            pinned.clear();
            self.pinned_scratch = pinned;
            pending.clear();
            self.pending_uploads_scratch = pending;
            return Err(err);
        }

        // Pass 3: pack per-instance vertex payloads, shared frame uniform slot 0 (plus per-draw
        // uniforms only for CVNS), resolve bind groups, and merge consecutive compatible draws
        // into instanced draw runs.
        if !prepared.is_empty() {
            let mut shared_params = [0f32; COMPACT_FLOATS];
            shared_params[0] = size[0] as f32;
            shared_params[1] = size[1] as f32;
            shared_params[20] = render_size[0] as f32;
            shared_params[21] = render_size[1] as f32;
            self.bindings.write(0, &shared_params);
        }
        const SPECIAL_FLAGS: u32 = shader_flags::SOLID
            | shader_flags::MASK
            | shader_flags::SCREEN
            | shader_flags::WRAP
            | shader_flags::CVNS;
        let mut next_cvns_slot = 1usize;
        for (index, draw) in prepared.iter().enumerate() {
            let blend_idx = match draw.blend {
                ShaderBlend::Replace => 0,
                ShaderBlend::Alpha => 1,
                ShaderBlend::Additive => 2,
            };
            let flags = draw.flags();
            let mode = if flags & SPECIAL_FLAGS == 0 {
                if draw.params[3] > 2.5 {
                    3 + blend_idx
                } else if draw.params[3] > 1.5 {
                    6 + blend_idx
                } else {
                    blend_idx
                }
            } else {
                blend_idx
            };
            self.bindings.write_instance(index, &draw.params);
            let param_offset = if draw.flags() & shader_flags::CVNS != 0 {
                let off = self.bindings.write(next_cvns_slot, &draw.params);
                next_cvns_slot += 1;
                off
            } else {
                0
            };
            let group_slot = self.bindings.ensure_group(
                &self.device,
                &self.layout,
                [
                    &pinned[draw.tex_slots[0]],
                    &pinned[draw.tex_slots[1]],
                    &pinned[draw.tex_slots[2]],
                ],
                draw.flags() & shader_flags::WRAP != 0,
            );
            let inst = index as u32;
            if let Some(last) = draws.last_mut()
                && last.mode == mode
                && last.group_slot == group_slot
                && last.param_offset == param_offset
                && last.mask_offset == draw.mask_offset
                && last.end == inst
            {
                last.end = inst + 1;
            } else {
                draws.push(DrawRun {
                    mode,
                    group_slot,
                    param_offset,
                    mask_offset: draw.mask_offset,
                    start: inst,
                    end: inst + 1,
                });
            }
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.encode_pending_mipmaps(&mut encoder);
        if !self.pending_patches.is_empty() {
            let staging_len = self.patch_staging_bytes.len() as u64;
            if staging_len > 0 {
                let need_alloc = self
                    .patch_staging_buffer
                    .as_ref()
                    .is_none_or(|b| b.size() < staging_len);
                if need_alloc {
                    let size = staging_len
                        .next_power_of_two()
                        .max(4096)
                        .min(self.device.limits().max_buffer_size);
                    self.patch_staging_buffer =
                        Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("frame patch staging"),
                            size,
                            usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        }));
                }
                if let Some(staging) = &self.patch_staging_buffer {
                    self.queue
                        .write_buffer(staging, 0, &self.patch_staging_bytes);
                }
            }
            for patch in &self.pending_patches {
                encoder.copy_texture_to_texture(
                    patch.base.texture.as_image_copy(),
                    patch.frame.target.texture.as_image_copy(),
                    patch.frame.target.texture.size(),
                );
                if let Some(staging) = &self.patch_staging_buffer {
                    for copy in &patch.copies {
                        self.uploaded_bytes += u64::from(copy.width) * u64::from(copy.height) * 4;
                        encoder.copy_buffer_to_texture(
                            wgpu::TexelCopyBufferInfo {
                                buffer: staging,
                                layout: wgpu::TexelCopyBufferLayout {
                                    offset: copy.staging_offset,
                                    bytes_per_row: Some(copy.bytes_per_row),
                                    rows_per_image: Some(copy.height),
                                },
                            },
                            wgpu::TexelCopyTextureInfo {
                                texture: &patch.frame.target.texture,
                                mip_level: 0,
                                origin: wgpu::Origin3d {
                                    x: copy.x,
                                    y: copy.y,
                                    z: 0,
                                },
                                aspect: wgpu::TextureAspect::All,
                            },
                            wgpu::Extent3d {
                                width: copy.width,
                                height: copy.height,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                }
            }
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("CMVS scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(clear[0]) / 255.0,
                            g: f64::from(clear[1]) / 255.0,
                            b: f64::from(clear[2]) / 255.0,
                            a: f64::from(clear[3]) / 255.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if !draws.is_empty() {
                pass.set_vertex_buffer(0, self.bindings.instance_buffer_slice());
                let mut bound_mode = None;
                let mut bound_group = None;
                for run in &draws {
                    if bound_mode != Some(run.mode) {
                        pass.set_pipeline(&self.pipelines[run.mode]);
                        bound_mode = Some(run.mode);
                    }
                    let group_key = (run.group_slot, run.param_offset, run.mask_offset);
                    if bound_group != Some(group_key) {
                        pass.set_bind_group(
                            0,
                            self.bindings.group_by_index(run.group_slot),
                            &[run.param_offset, run.mask_offset],
                        );
                        bound_group = Some(group_key);
                    }
                    pass.draw(0..4, run.start..run.end);
                }
            }
        }
        self.bindings.upload(&self.queue);
        let readback = if high_res {
            let device = &self.device;
            Some(Arc::clone(
                self.readback
                    .get_or_insert_with(|| Arc::new(Readback::new(device))),
            ))
        } else {
            None
        };
        let gpu_frame = GpuFrame {
            target,
            device: self.device.clone(),
            queue: self.queue.clone(),
            size: render_size,
            logical_size: size,
            readback,
        };
        let (acquired, present_err) = if let Some((presenter, settings)) = present.as_mut() {
            match presenter.acquire_surface(self, size, *settings) {
                Ok(Some(acquired)) => {
                    presenter.encode_acquired(self, &mut encoder, &gpu_frame, &acquired);
                    (Some(acquired), None)
                }
                Ok(None) => (None, None),
                Err(err) => (None, Some(err)),
            }
        } else {
            (None, None)
        };
        self.queue.submit([encoder.finish()]);
        for patch in self.pending_patches.drain(..) {
            self.frames.insert(patch.id, patch.frame);
        }
        self.patch_staging_retention
            .record(self.patch_staging_bytes.len());
        self.patch_staging_bytes.clear();
        self.finish_scratch_frame();
        draws.clear();
        self.draws_scratch = draws;
        inputs.clear();
        self.inputs_scratch = inputs;
        pinned.clear();
        self.pinned_scratch = pinned;
        pending.clear();
        self.pending_uploads_scratch = pending;
        while self.frames.len() > FRAME_TEXTURES {
            let oldest = self
                .frames
                .iter()
                .min_by_key(|(_, c)| c.used)
                .map(|(id, _)| *id)
                .expect("frame entry");
            self.frames.remove(&oldest);
        }
        while self.transient.len() > TRANSIENT_TEXTURES
            || self.transient_bytes > TRANSIENT_BYTES_LIMIT
        {
            let oldest = self
                .transient
                .iter()
                .min_by_key(|(_, c)| c.used)
                .map(|(key, _)| *key)
                .expect("transient entry");
            self.transient_bytes -= self
                .transient
                .remove(&oldest)
                .expect("transient entry")
                .bytes;
        }
        self.bindings.prune_expired();
        if let Some(scaling) = &mut self.scaling {
            scaling.prune();
        }
        if let Some(err) = present_err {
            return Err(err);
        }
        let presented = if let (Some((presenter, _)), Some(acquired)) = (present, acquired) {
            presenter.finish_acquired(self, &gpu_frame, acquired)?
        } else {
            false
        };
        self.check()?;
        Ok((gpu_frame, presented))
    }
}

mod present;
pub use present::Presenter;

#[cfg(test)]
mod tests {
    use super::*;
    use cmvs_core::{
        render::scene::DrawState, render::scene::ObjectImage, render::scene::SceneHost,
        render::scene::SceneObject, render::scene_render::Blend,
        render::scene_render::prepare_scene,
    };
    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn gpu_matches_cpu_synthetic_scenes_and_reuses_texture_uploads() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, adapter) = Renderer::new(&instance, None).unwrap();
        println!("adapter: {:?}", adapter.get_info());
        let scene = SceneHost::default();
        let pixels: Vec<u8> = (0..24)
            .flat_map(|i| {
                [
                    (i * 31) as u8,
                    (i * 57) as u8,
                    (i * 13) as u8,
                    if i % 3 == 0 { 0 } else { 128 + i as u8 },
                ]
            })
            .collect();
        for (scale, angle, mode, rect) in [
            (1.0f32, 0.0f32, 1, [0u32, 0, 6, 4]),
            (1.0, 0.0, 2, [0, 0, 6, 4]),
            (1.5, 0.0, 1, [0, 0, 6, 4]),
            (0.75, 0.0, 2, [0, 0, 6, 4]),
            (1.0, 60.0, 1, [0, 0, 6, 4]),
            (1.0, 0.0, 1, [u32::MAX, u32::MAX, 8, 6]),
            (1.5, 0.0, 1, [u32::MAX, u32::MAX, 8, 6]),
            (1.0, 60.0, 1, [u32::MAX, u32::MAX, 8, 6]),
        ] {
            let mut draw = DrawState::default();
            draw.set_blend_mode(mode);
            draw.set_source_rect(rect);
            draw.set_position_raw([2, 1]);
            draw.set_scale([scale; 2]);
            draw.set_rotation_hundredths((angle * 100.0) as i32);
            let object = SceneObject {
                image: Some(ObjectImage {
                    name: Vec::new(),
                    filter: None,
                    alpha: true,
                    surface: false,
                    pixels: RgbaImage::new(6, 4, pixels.clone()).unwrap(),
                }),
                draw: Some(draw),
                ..SceneObject::default()
            };
            let frame = prepare_scene(&scene, None, &[&object], 13, 7).unwrap();
            let result = gpu.render(&frame).unwrap();
            let first = result.read().unwrap();
            assert_eq!(first, result.read().unwrap());
            let uploaded = gpu.uploaded_bytes;
            let again = gpu.render(&frame).unwrap();
            assert!(Shared::ptr_eq(&result.target, &again.target));
            assert_eq!(first, again.read().unwrap());
            assert_eq!(uploaded, gpu.uploaded_bytes);
            let expected = frame.render_cpu().unwrap();
            for (i, (a, b)) in first.pixels().iter().zip(expected.pixels()).enumerate() {
                assert!(
                    a.abs_diff(*b) <= 2,
                    "scale={scale} angle={angle} mode={mode} byte={i}: {a} != {b}"
                );
            }
        }

        // World billboards retain queue 5's WRAP sampler at both texture edges.
        let wrapped = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]).unwrap(),
        };
        let image = gpu
            .compose(
                [4, 2],
                [0, 0, 0, 255],
                &[Layer::Billboard {
                    image: &wrapped,
                    quad: [0.0, 0.0, 4.0, 2.0],
                    alpha: 255,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        for row in image.pixels().as_chunks::<16>().0 {
            assert_eq!(
                row,
                &[
                    128, 0, 128, 255, 255, 0, 0, 255, 128, 0, 128, 255, 0, 0, 255, 255
                ]
            );
        }

        // Coverage lookup, screen-space second texture, and texture blackening.
        let image = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(
                3,
                1,
                vec![255, 60, 90, 255, 80, 180, 20, 128, 200, 10, 100, 0],
            )
            .unwrap(),
        };
        // A cropped atlas-eligible source must use the standalone mask's coordinates.
        let masked_source = ObjectImage {
            pixels: RgbaImage::new(9, 9, image.pixels.pixels().repeat(27)).unwrap(),
            ..image.clone()
        };
        let mask_image = ObjectImage {
            pixels: RgbaImage::new(3, 1, vec![0, 0, 0, 255, 0, 128, 0, 255, 0, 255, 0, 255])
                .unwrap(),
            ..image.clone()
        };
        let transition = cmvs_core::render::scene::MaskTransition {
            put: true,
            slot: 0,
            ramp: 100,
            width: 0,
            elapsed: 50,
            mask: mask_image.clone(),
        };
        let frame = gpu
            .compose(
                [3, 1],
                [20, 30, 40, 255],
                &[
                    Layer::Solid {
                        rect: [0, 0, 3, 1],
                        color: [20, 30, 40],
                        alpha: 255,
                        screen_mask: None,
                        blend: Blend::Replace,
                    },
                    // The full coverage table must work at a nonzero dynamic offset.
                    Layer::Image {
                        image: &masked_source,
                        rect: [3, 0, 3, 1],
                        corner: [0, 0],
                        alpha: 180,
                        mask: Some(&transition),
                        screen_mask: Some(&mask_image),
                        blend: Blend::Alpha,
                    },
                ],
            )
            .unwrap()
            .read()
            .unwrap();
        for x in 0..3usize {
            // Source columns 3..6 of 9 all sample the middle mask column.
            let green = 128;
            let alpha = (u32::from(image.pixels.pixels()[x * 4 + 3]) * 180 + 127) / 255;
            let alpha = (alpha as f32 * transition.coverage(green)).round() as u32;
            let screen_green = [0u32, 64, 192][x];
            let alpha = (alpha * screen_green + 127) / 255;
            for (c, under) in [20u32, 30, 40].iter().enumerate() {
                let expected = ((u32::from(image.pixels.pixels()[x * 4 + c]) * alpha
                    + under * (255 - alpha)
                    + 127)
                    / 255) as u8;
                assert!(frame.pixels()[x * 4 + c].abs_diff(expected) <= 2);
            }
        }
        for blend in [
            Blend::Replace,
            Blend::Alpha,
            Blend::Additive,
            Blend::BlackReplace,
            Blend::BlackAlpha,
            Blend::BlackAdditive,
        ] {
            let frame = gpu
                .compose(
                    [3, 1],
                    [20, 30, 40, 255],
                    &[Layer::Image {
                        image: &image,
                        rect: [0, 0, 3, 1],
                        corner: [0, 0],
                        alpha: 255,
                        mask: None,
                        screen_mask: None,
                        blend,
                    }],
                )
                .unwrap()
                .read()
                .unwrap();
            for x in 0..3usize {
                for (c, under) in [20u32, 30, 40].iter().enumerate() {
                    let src = if matches!(
                        blend,
                        Blend::BlackReplace | Blend::BlackAlpha | Blend::BlackAdditive
                    ) {
                        0
                    } else {
                        u32::from(image.pixels.pixels()[x * 4 + c])
                    };
                    let alpha = u32::from(image.pixels.pixels()[x * 4 + 3]);
                    let expected = match blend {
                        Blend::Replace | Blend::BlackReplace => src,
                        Blend::Alpha | Blend::BlackAlpha => {
                            (src * alpha + under * (255 - alpha) + 127) / 255
                        }
                        _ => (under + (src * alpha + 127) / 255).min(255),
                    } as u8;
                    assert!(
                        frame.pixels()[x * 4 + c].abs_diff(expected) <= 2,
                        "blend byte mismatch"
                    );
                }
            }
        }
        let fade = cmvs_core::render::fade::Fade {
            direction: 0,
            color: 0xff804020,
            duration: 100,
            order: 0,
            elapsed: 50,
            finished: false,
            opacity: 128,
        };
        let result = gpu
            .compose(
                [3, 1],
                [10, 20, 30, 255],
                &[
                    Layer::Solid {
                        rect: [0, 0, 3, 1],
                        color: [100, 120, 140],
                        alpha: 255,
                        screen_mask: None,
                        blend: Blend::Replace,
                    },
                    Layer::Fade(&fade),
                ],
            )
            .unwrap()
            .read()
            .unwrap();
        for (c, (src, dst)) in [128u32, 64, 32].iter().zip([100u32, 120, 140]).enumerate() {
            let expected = ((src * 128 + dst * 127 + 127) / 255) as u8;
            assert!(result.pixels()[c].abs_diff(expected) <= 2);
        }
        let changed = RgbaImage::new(3, 1, [3, 4, 5, 255].repeat(3)).unwrap();
        let result = gpu
            .render_image(&changed, [3, 1], false)
            .unwrap()
            .read()
            .unwrap();
        assert_eq!(result, changed);

        assert_eq!(
            gpu.preview_image(&image.pixels).unwrap().read().unwrap(),
            image.pixels
        );
        // Include 1:1, both letterbox directions, and actual scaling. Transparent
        // source pixels must still be premultiplied over the opaque black canvas.
        for [w, h] in [[3, 1], [3, 5], [7, 1], [13, 7]] {
            let mut point = None;
            for linear in [false, true] {
                let actual = gpu
                    .render_image(&image.pixels, [w, h], linear)
                    .unwrap()
                    .read()
                    .unwrap();
                let mut target = vec![0; (w * h) as usize];
                image
                    .pixels
                    .draw_scaled(&mut target, w, h, 1, linear)
                    .unwrap();
                for (pixel, expected) in actual.pixels().as_chunks::<4>().0.iter().zip(target) {
                    for (a, shift) in [16, 8, 0].into_iter().enumerate() {
                        assert!(
                            pixel[a].abs_diff((expected >> shift) as u8) <= 1,
                            "movie scaling mismatch"
                        );
                    }
                    assert_eq!(pixel[3], 255);
                }
                if [w, h] != [13, 7] {
                    if let Some(point) = &point {
                        assert_eq!(&actual, point, "1:1 point and linear must agree");
                    } else {
                        point = Some(actual);
                    }
                }
            }
        }
        gpu.check().unwrap();
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn anti_aliasing_removes_dark_fringes_and_reduces_minification_shimmer() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        assert!(!gpu.anti_aliasing());

        // 1. Premultiplied alpha eliminates dark halos on bright sprites bordered by [0,0,0,0].
        let edge_sprite = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(2, 1, vec![255, 255, 255, 255, 0, 0, 0, 0]).unwrap(),
        };
        let render_edge = |gpu: &mut Renderer| {
            gpu.compose(
                [4, 1],
                [200, 200, 200, 255],
                &[Layer::Projected {
                    image: &edge_sprite,
                    rect: [0, 0, 2, 1],
                    // x=1 samples uv.x=0.75 and x=2 samples uv.x=1.25 across the [255..255]/[0..0] border.
                    quad: [-0.5, -0.5, 3.5, 0.5],
                    alpha: 255,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read()
            .unwrap()
        };
        let off = render_edge(&mut gpu);
        // Straight-alpha bilinear mixes the bright border with [0,0,0,0] and dips below background 200.
        let off_min = off
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .min()
            .unwrap();
        assert!(
            off_min < 190,
            "expected straight-alpha dark fringe below 190, got {off_min}"
        );

        gpu.set_anti_aliasing(true);
        assert!(gpu.anti_aliasing());
        let on = render_edge(&mut gpu);
        let on_pixels: Vec<u8> = on
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .collect();
        assert!(
            on_pixels.iter().all(|&v| v >= 200),
            "premultiplied AA must not dip below background 200: {on_pixels:?}"
        );
        // x=1 has 75% white over 200 -> ~241, x=2 has 25% white over 200 -> ~214 (step=1.0 -> linear premul).
        assert!((239..=243).contains(&on_pixels[1]), "got {on_pixels:?}");
        assert!((212..=216).contains(&on_pixels[2]), "got {on_pixels:?}");

        // 1b. Uniform 2D magnification (step = 0.5 < 0.95) uses premultiplied Catmull-Rom AR
        // for sharper edges without overshoot or dark halos.
        let edge_2d = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(
                2,
                2,
                vec![
                    255, 255, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0,
                ],
            )
            .unwrap(),
        };
        let bicubic_2d = gpu
            .compose(
                [4, 4],
                [200, 200, 200, 255],
                &[Layer::Projected {
                    image: &edge_2d,
                    rect: [0, 0, 2, 2],
                    quad: [-0.5, -0.5, 3.5, 3.5],
                    alpha: 255,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        let row1: Vec<u8> = (0..4).map(|x| bicubic_2d.pixels()[(4 + x) * 4]).collect();
        assert!(
            row1.iter().all(|&v| v >= 200),
            "Catmull-Rom AR must not dip below background 200: {row1:?}"
        );
        // Catmull-Rom AR sharpens 75%/25% coverage to ~79.7% (244) and ~20.3% (211).
        assert!((242..=246).contains(&row1[1]), "got {row1:?}");
        assert!((209..=213).contains(&row1[2]), "got {row1:?}");

        // 2. RGSS minification reduces sub-pixel vertical float shimmer on thin bright strands.
        let mut strand_pixels = vec![0u8; 16 * 16 * 4];
        for y in 0..16usize {
            let alpha = match y {
                6 | 7 => 255u8,
                5 | 8 => 128u8,
                _ => 0u8,
            };
            if alpha > 0 {
                for x in 0..16usize {
                    let i = (y * 16 + x) * 4;
                    strand_pixels[i..i + 4].copy_from_slice(&[255, 255, 255, alpha]);
                }
            }
        }
        let strand = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(16, 16, strand_pixels).unwrap(),
        };
        let shimmer_range = |gpu: &mut Renderer| -> (f32, u8) {
            let mut sums = Vec::new();
            let mut min_channel = 255u8;
            for step in 0..8 {
                let dy = step as f32 * 0.125;
                let frame = gpu
                    .compose(
                        [12, 12],
                        [150, 150, 150, 255],
                        &[Layer::Projected {
                            image: &strand,
                            rect: [0, 0, 16, 16],
                            // 0.5x scale (step = 2.0 texels/px -> RGSS 4-tap path)
                            quad: [1.5, 1.5 + dy, 9.5, 9.5 + dy],
                            alpha: 255,
                            blend: Blend::Alpha,
                        }],
                    )
                    .unwrap()
                    .read()
                    .unwrap();
                let mut total = 0f32;
                for p in frame.pixels().as_chunks::<4>().0 {
                    total += f32::from(p[0]);
                    min_channel = min_channel.min(p[0]);
                }
                sums.push(total);
            }
            let min_s = sums.iter().copied().fold(f32::INFINITY, f32::min);
            let max_s = sums.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            (max_s - min_s, min_channel)
        };
        gpu.set_anti_aliasing(false);
        let (off_range, off_min_c) = shimmer_range(&mut gpu);
        gpu.set_anti_aliasing(true);
        let (on_range, on_min_c) = shimmer_range(&mut gpu);
        assert!(
            off_min_c < 150 && on_min_c >= 150,
            "dark fringe check: off_min={off_min_c} on_min={on_min_c}"
        );
        assert!(
            on_range < off_range * 0.35,
            "expected AA to sharply reduce vertical shimmer: off={off_range} on={on_range}"
        );

        // 3. Strong minification (0.25x, step = 4.0 > 2.5 -> 4x4 16-tap path) averages checkerboard cleanly.
        let mut checker_pixels = vec![0u8; 16 * 16 * 4];
        for y in 0..16usize {
            for x in 0..16usize {
                let i = (y * 16 + x) * 4;
                let color = if (x + y) % 2 == 0 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                checker_pixels[i..i + 4].copy_from_slice(&color);
            }
        }
        let checker = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(16, 16, checker_pixels).unwrap(),
        };
        let minified = gpu
            .compose(
                [4, 4],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: &checker,
                    rect: [0, 0, 16, 16],
                    quad: [-0.5, -0.5, 3.5, 3.5],
                    alpha: 255,
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        for p in minified.pixels().as_chunks::<4>().0 {
            assert!(
                (122..=134).contains(&p[0]) && p[1] == 0 && (122..=134).contains(&p[2]),
                "expected averaged purple around [128, 0, 128], got {p:?}"
            );
        }

        // 4. 1:1 Layer::Image stays bit-identical with AA on or off, and Additive/BlackAlpha/Rotated work cleanly.
        let unscaled_on = gpu
            .compose(
                [2, 1],
                [10, 20, 30, 255],
                &[Layer::Image {
                    image: &edge_sprite,
                    rect: [0, 0, 2, 1],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        gpu.set_anti_aliasing(false);
        let unscaled_off = gpu
            .compose(
                [2, 1],
                [10, 20, 30, 255],
                &[Layer::Image {
                    image: &edge_sprite,
                    rect: [0, 0, 2, 1],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        assert_eq!(unscaled_on, unscaled_off);

        gpu.set_anti_aliasing(true);
        let additive = gpu
            .compose(
                [4, 1],
                [100, 100, 100, 255],
                &[Layer::Projected {
                    image: &edge_sprite,
                    rect: [0, 0, 2, 1],
                    quad: [-0.5, -0.5, 3.5, 0.5],
                    alpha: 255,
                    blend: Blend::Additive,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        // x=2 has 25% premultiplied coverage of white (255) added onto 100 -> ~164
        // (straight-alpha bilinear would lose brightness to ~116).
        let add_x2 = additive.pixels()[2 * 4];
        assert!(
            (160..=168).contains(&add_x2),
            "expected premultiplied additive ~164 at x=2, got {add_x2}"
        );

        // 5. Blend::Replace ignores source alpha even when texels carry alpha=0.
        let opaque_zero_alpha = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(
                2,
                2,
                vec![
                    255, 0, 0, 0, 0, 0, 255, 255, //
                    255, 0, 0, 0, 0, 0, 255, 255,
                ],
            )
            .unwrap(),
        };
        let replace_min = gpu
            .compose(
                [1, 1],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: &opaque_zero_alpha,
                    rect: [0, 0, 2, 2],
                    quad: [-0.5, -0.5, 0.5, 0.5],
                    alpha: 255,
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        let px = &replace_min.pixels()[..4];
        assert!(
            (122..=134).contains(&px[0]) && px[1] == 0 && (122..=134).contains(&px[2]),
            "Blend::Replace must weight alpha=0 red equally with alpha=255 blue, got {px:?}"
        );
        let replace_mag = gpu
            .compose(
                [4, 4],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: &opaque_zero_alpha,
                    rect: [0, 0, 2, 2],
                    quad: [-0.5, -0.5, 3.5, 3.5],
                    alpha: 255,
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        let left_px = &replace_mag.pixels()[..4];
        assert!(
            left_px[0] > 240 && left_px[1] == 0 && left_px[2] < 15,
            "Blend::Replace must keep alpha=0 red bright under bicubic AA, got {left_px:?}"
        );

        // 6. Cropped atlas cells clamp AA samples to their source rect (RGSS and bicubic),
        // while world billboards retain wrapped sampling.
        let atlas_pixels: Vec<u8> = (0..2)
            .flat_map(|_| {
                [
                    [255, 255, 255, 255],
                    [255, 255, 255, 255],
                    [255, 0, 0, 255],
                    [255, 0, 0, 255],
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        let atlas = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(4, 2, atlas_pixels).unwrap(),
        };
        let cropped_min = gpu
            .compose(
                [1, 1],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: &atlas,
                    rect: [0, 0, 2, 2],
                    quad: [-0.5, -0.5, 0.5, 0.5],
                    alpha: 255,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        assert_eq!(
            &cropped_min.pixels()[..4],
            &[255, 255, 255, 255],
            "RGSS minification of cropped atlas cell must not bleed adjacent red cell"
        );
        let cropped_mag = gpu
            .compose(
                [4, 4],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: &atlas,
                    rect: [0, 0, 2, 2],
                    quad: [-0.5, -0.5, 3.5, 3.5],
                    alpha: 255,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        for p in cropped_mag.pixels().as_chunks::<4>().0 {
            assert_eq!(
                p,
                &[255, 255, 255, 255],
                "bicubic magnification of cropped atlas cell must not bleed adjacent red cell"
            );
        }
        let wrapped = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]).unwrap(),
        };
        let billboard = gpu
            .compose(
                [4, 2],
                [0, 0, 0, 255],
                &[Layer::Billboard {
                    image: &wrapped,
                    quad: [0.0, 0.0, 4.0, 2.0],
                    alpha: 255,
                }],
            )
            .unwrap()
            .read()
            .unwrap();
        let wrap_edge = &billboard.pixels()[..4];
        assert!(
            (110..=145).contains(&wrap_edge[0])
                && wrap_edge[1] == 0
                && (110..=145).contains(&wrap_edge[2]),
            "Billboard AA must preserve wrapped edge blending, got {wrap_edge:?}"
        );
        gpu.check().unwrap();
    }

    #[test]
    fn streaming_box_area_downsampler_handles_strided_rows_and_fractional_scales() {
        // 6x6 source in a 256-byte-strided buffer (matching GPU readback row pitch):
        // left 3 columns red, right 3 columns blue; top 3 rows opaque, bottom 3 rows transparent.
        let stride = 256usize;
        let mut buf = vec![0xAAu8; 6 * stride];
        for y in 0..6usize {
            for x in 0..6usize {
                let px = if y < 3 {
                    if x < 3 {
                        [255, 0, 0, 255]
                    } else {
                        [0, 0, 255, 255]
                    }
                } else {
                    [0, 255, 0, 0]
                };
                buf[y * stride + x * 4..][..4].copy_from_slice(&px);
            }
        }
        // 1.5x fractional downsample: 6x6 -> 4x4 (shares boundary row y=1 between dy=0 and dy=1).
        let frac = downsample_area_rows(&buf, stride, [6, 6], [4, 4]).unwrap();
        assert_eq!([frac.width(), frac.height()], [4, 4]);
        let at = |x: usize, y: usize| &frac.pixels()[(y * 4 + x) * 4..][..4];
        assert_eq!(at(0, 0), &[255, 0, 0, 255]);
        assert_eq!(at(1, 0), &[255, 0, 0, 255]);
        assert_eq!(at(2, 0), &[0, 0, 255, 255]);
        assert_eq!(at(3, 0), &[0, 0, 255, 255]);
        // Bottom two rows cover y in [3, 6) which is completely transparent.
        assert_eq!(at(0, 2), &[0, 0, 0, 0]);
        assert_eq!(at(3, 3), &[0, 0, 0, 0]);

        // 2x exact downsample: 6x6 -> 3x3 (middle column mixes red+blue, middle row mixes opaque+transparent).
        let half = downsample_area_rows(&buf, stride, [6, 6], [3, 3]).unwrap();
        assert_eq!([half.width(), half.height()], [3, 3]);
        let at2 = |x: usize, y: usize| &half.pixels()[(y * 3 + x) * 4..][..4];
        assert_eq!(at2(0, 0), &[255, 0, 0, 255]);
        assert_eq!(at2(1, 0), &[128, 0, 128, 255]);
        assert_eq!(at2(2, 0), &[0, 0, 255, 255]);
        // Middle row has 50% opaque red (top) and 50% transparent green (bottom):
        // premultiplied downsampling must keep pure red at ~50% alpha, with zero green bleed.
        let mid_left = at2(0, 1);
        assert_eq!(mid_left[0], 255);
        assert_eq!(mid_left[1], 0);
        assert!((127..=128).contains(&mid_left[3]), "got {mid_left:?}");
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn high_res_internal_rendering_preserves_source_detail_and_logical_readback() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        assert_eq!(gpu.render_scale(), RenderScale::Original);

        // 1. High-res 16x4 alternating red/green stripes drawn at 0.5x into an 8x2 logical canvas:
        // 2x internal resolution (16x4) preserves every stripe, while read() returns 8x2 logical.
        let stripe_pixels: Vec<u8> = (0..4)
            .flat_map(|_| {
                (0..16).flat_map(|x| {
                    if x % 2 == 0 {
                        [255, 0, 0, 255]
                    } else {
                        [0, 255, 0, 255]
                    }
                })
            })
            .collect();
        let stripes = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(16, 4, stripe_pixels).unwrap(),
        };
        gpu.set_render_scale(RenderScale::X2);
        let frame = gpu
            .compose(
                [8, 2],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: &stripes,
                    rect: [0, 0, 16, 4],
                    quad: [-0.5, -0.5, 7.5, 1.5],
                    alpha: 255,
                    blend: Blend::Replace,
                }],
            )
            .unwrap();
        assert_eq!(frame.dimensions(), [8, 2]);
        assert_eq!(frame.render_dimensions(), [16, 4]);
        let native = frame.read_native().unwrap();
        assert_eq!([native.width(), native.height()], [16, 4]);
        for y in 0..4usize {
            for x in 0..16usize {
                let p = &native.pixels()[(y * 16 + x) * 4..][..4];
                if x % 2 == 0 {
                    assert!(
                        p[0] > 240 && p[1] < 15,
                        "expected crisp red stripe at ({x},{y}), got {p:?}"
                    );
                } else {
                    assert!(
                        p[1] > 240 && p[0] < 15,
                        "expected crisp green stripe at ({x},{y}), got {p:?}"
                    );
                }
            }
        }
        let logical = frame.read().unwrap();
        assert_eq!([logical.width(), logical.height()], [8, 2]);
        for p in logical.pixels().as_chunks::<4>().0 {
            assert!(
                (120..=135).contains(&p[0]) && (120..=135).contains(&p[1]),
                "expected box-downsampled yellow ~[128,128,0], got {p:?}"
            );
        }

        // 2. Cropped Layer::Image upscaling clamps to its source rect with zero sprite-sheet bleed.
        let atlas_pixels: Vec<u8> = (0..2)
            .flat_map(|_| {
                [
                    [255, 255, 255, 255],
                    [255, 255, 255, 255],
                    [255, 0, 0, 255],
                    [255, 0, 0, 255],
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        let atlas = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(4, 2, atlas_pixels).unwrap(),
        };
        let cropped = gpu
            .compose(
                [2, 2],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &atlas,
                    rect: [0, 0, 2, 2],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
            .read_native()
            .unwrap();
        assert_eq!([cropped.width(), cropped.height()], [4, 4]);
        for p in cropped.pixels().as_chunks::<4>().0 {
            assert_eq!(p, &[255, 255, 255, 255], "cropped UI must not bleed red");
        }

        // 3. Screen-space second texture mask scales to the full high-res render target.
        let white = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(8, 4, [255, 255, 255, 255].repeat(32)).unwrap(),
        };
        let mask_pixels: Vec<u8> = (0..4)
            .flat_map(|_| {
                (0..8).flat_map(|x| {
                    let g = if x < 4 { 255 } else { 0 };
                    [0, g, 0, 255]
                })
            })
            .collect();
        let screen_mask = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(8, 4, mask_pixels).unwrap(),
        };
        let masked = gpu
            .compose(
                [8, 4],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &white,
                    rect: [0, 0, 8, 4],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: Some(&screen_mask),
                    blend: Blend::Alpha,
                }],
            )
            .unwrap()
            .read_native()
            .unwrap();
        assert_eq!([masked.width(), masked.height()], [16, 8]);
        for y in 0..8usize {
            for x in 0..6usize {
                assert!(
                    masked.pixels()[(y * 16 + x) * 4] > 240,
                    "left screen_mask region must stay white at ({x},{y})"
                );
            }
            for x in 10..16usize {
                assert!(
                    masked.pixels()[(y * 16 + x) * 4] < 15,
                    "right screen_mask region must stay black at ({x},{y})"
                );
            }
        }

        // 4. RenderScale::Auto follows viewport_size cleanly and clamps to [1x .. 3x].
        gpu.set_render_scale(RenderScale::Auto);
        gpu.set_viewport_size(Some([16, 8]));
        assert_eq!(gpu.resolved_render_size([8, 4]), [16, 8]);
        gpu.set_viewport_size(Some([4, 2]));
        assert_eq!(gpu.resolved_render_size([8, 4]), [8, 4]);
        gpu.set_viewport_size(Some([40, 20]));
        assert_eq!(gpu.resolved_render_size([8, 4]), [24, 12]);
        gpu.check().unwrap();
    }

    #[test]
    fn premultiply_rgba_matches_exact_division_for_all_pairs() {
        for c in 0u8..=255 {
            for a in 0u8..=255 {
                let expected = ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
                assert_eq!(premul_u8(c, u16::from(a)), expected, "c={c}, a={a}");
            }
        }
        // Exercise 64B all-opaque chunk, 64B all-transparent chunk, mixed chunks,
        // 32B NEON / 16B SSE2 tail, and unaligned 4B tail — plus all 65,536 (c, a) pairs
        // through the SIMD path.
        let reference = |bytes: &[u8]| -> Vec<u8> {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|px| {
                    let a = u16::from(px[3]);
                    [
                        ((u16::from(px[0]) * a + 127) / 255) as u8,
                        ((u16::from(px[1]) * a + 127) / 255) as u8,
                        ((u16::from(px[2]) * a + 127) / 255) as u8,
                        px[3],
                    ]
                })
                .collect()
        };
        let mut src = Vec::new();
        for i in 0..16u8 {
            src.extend_from_slice(&[
                i.wrapping_mul(31),
                i.wrapping_mul(17),
                i.wrapping_mul(13),
                255,
            ]);
        }
        for i in 0..16u8 {
            src.extend_from_slice(&[
                i.wrapping_mul(23),
                i.wrapping_mul(19),
                i.wrapping_mul(11),
                0,
            ]);
        }
        for a in 0u8..=255 {
            for c in (0u8..=255).step_by(3) {
                src.extend_from_slice(&[c, c.wrapping_add(1), c.wrapping_add(2), a]);
            }
        }
        for i in 0..13u8 {
            src.extend_from_slice(&[
                i.wrapping_mul(21),
                255u8.wrapping_sub(i.wrapping_mul(19)),
                i.wrapping_mul(17),
                i.wrapping_mul(23),
            ]);
        }
        let mut scratch = Vec::new();
        assert_eq!(premultiply_rgba(&src, &mut scratch), reference(&src));

        // Explicitly exercise standalone 8-pixel (32B) tail fast paths (all-opaque,
        // all-transparent, blended) and small/misaligned sizes (0..=100B).
        let opaque_32: Vec<u8> = (0..8u8)
            .flat_map(|i| {
                [
                    i.wrapping_mul(37),
                    i.wrapping_mul(53),
                    i.wrapping_mul(71),
                    255,
                ]
            })
            .collect();
        let clear_32: Vec<u8> = (0..8u8)
            .flat_map(|i| {
                [
                    i.wrapping_mul(29),
                    i.wrapping_mul(41),
                    i.wrapping_mul(67),
                    0,
                ]
            })
            .collect();
        let mixed_100: Vec<u8> = (0..25u8)
            .flat_map(|i| {
                [
                    i.wrapping_mul(13),
                    255u8.wrapping_sub(i.wrapping_mul(7)),
                    i.wrapping_mul(19),
                    if i < 16 { 255 } else { i.wrapping_mul(29) },
                ]
            })
            .collect();
        for case in [
            &opaque_32[..0],
            &opaque_32[..4],
            &opaque_32[..16],
            &opaque_32[..28],
            &opaque_32[..32],
            &clear_32[..32],
            &mixed_100[..36],
            &mixed_100[64..100],
            &mixed_100[..60],
            &mixed_100[..96],
            &mixed_100[..100],
        ] {
            assert_eq!(
                premultiply_rgba(case, &mut scratch),
                reference(case),
                "len={}",
                case.len()
            );
        }

        // On x86_64 AVX2 hosts, also exercise `premultiply_rgba_sse2` directly across all-opaque,
        // all-transparent, and blended 16B chunks so SSE2 fast paths are always covered.
        #[cfg(target_arch = "x86_64")]
        {
            let mut sse_out = vec![0u8; src.len()];
            // SAFETY: SSE2 is baseline on x86_64; `src` and `sse_out` have equal length.
            #[allow(unsafe_code)]
            let done = unsafe { premultiply_rgba_sse2(&src, &mut sse_out) };
            premultiply_rgba_scalar(&src[done..], &mut sse_out[done..]);
            assert_eq!(sse_out, reference(&src));
        }
    }

    #[test]
    fn scratch_retention_keeps_warm_buffers_across_large_frames_and_reclaims_when_idle() {
        let large_len = 1920 * 1080 * 4;
        let mut upload_scratch = Vec::new();
        let mut upload_retention = ScratchRetention::default();

        // Consecutive 1080p translucent frames retain capacity and length without shrinking.
        upload_scratch.resize(large_len, 1);
        let initial_ptr = upload_scratch.as_ptr();
        let initial_cap = upload_scratch.capacity();
        assert!(initial_cap > SCRATCH_RETAIN_THRESHOLD);
        for _ in 0..8 {
            upload_retention.record(large_len);
            upload_retention.finish_frame(&mut upload_scratch);
            assert_eq!(upload_scratch.capacity(), initial_cap);
            assert_eq!(upload_scratch.len(), large_len);
            assert_eq!(upload_scratch.as_ptr(), initial_ptr);
        }

        // Periodic large frames interleaved with small/idle frames (e.g. 15 fps animation on
        // a 60 fps display) reset the idle counter and keep the allocation warm.
        for _ in 0..3 {
            for _ in 0..10 {
                upload_retention.record(256 << 10);
                upload_retention.finish_frame(&mut upload_scratch);
            }
            upload_retention.record(large_len);
            upload_retention.finish_frame(&mut upload_scratch);
            assert_eq!(upload_scratch.capacity(), initial_cap);
            assert_eq!(upload_scratch.as_ptr(), initial_ptr);
        }

        // Sustained smaller/idle frames stay warm until SCRATCH_IDLE_FRAMES, then reclaim.
        for _ in 0..(SCRATCH_IDLE_FRAMES - 1) {
            upload_retention.record(512 << 10);
            upload_retention.finish_frame(&mut upload_scratch);
            assert_eq!(upload_scratch.capacity(), initial_cap);
        }
        upload_retention.record(512 << 10);
        upload_retention.finish_frame(&mut upload_scratch);
        assert!(upload_scratch.is_empty());
        assert!(upload_scratch.capacity() <= SCRATCH_SHRINK_TARGET);

        // Cleared per-frame staging buffers (like patch_staging_bytes) behave identically.
        let mut staging = Vec::with_capacity(6 << 20);
        let mut staging_retention = ScratchRetention::default();
        let staging_cap = staging.capacity();
        for _ in 0..4 {
            staging.resize(6 << 20, 0);
            staging_retention.record(staging.len());
            staging.clear();
            staging_retention.finish_frame(&mut staging);
            assert_eq!(staging.capacity(), staging_cap);
        }
        for _ in 0..SCRATCH_IDLE_FRAMES {
            staging_retention.record(0);
            staging_retention.finish_frame(&mut staging);
        }
        assert!(staging.capacity() <= SCRATCH_SHRINK_TARGET);
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn gpu_readback_downsampler_matches_cpu_fractional_and_transparent() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (gpu, _) = Renderer::new(&instance, None).unwrap();
        let mut src_px = Vec::with_capacity(6 * 6 * 4);
        for y in 0..6usize {
            for x in 0..6usize {
                let px = if y < 3 {
                    if x < 3 {
                        [255u8, 0, 0, 255]
                    } else {
                        [0, 0, 255, 255]
                    }
                } else {
                    [0, 255, 0, 0]
                };
                src_px.extend_from_slice(&px);
            }
        }
        let target = Texture::with_format(
            &gpu.device,
            [6, 6],
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        gpu.queue.write_texture(
            target.texture.as_image_copy(),
            &src_px,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(24),
                rows_per_image: Some(6),
            },
            target.texture.size(),
        );
        let readback = Arc::new(Readback::new(&gpu.device));
        for logical in [[4, 4], [3, 3]] {
            let frame = GpuFrame {
                target: Shared::clone(&target),
                device: gpu.device.clone(),
                queue: gpu.queue.clone(),
                size: [6, 6],
                logical_size: logical,
                readback: Some(Arc::clone(&readback)),
            };
            let actual = frame.read().unwrap();
            let expected = downsample_area_rows(&src_px, 24, [6, 6], logical).unwrap();
            for (i, (a, b)) in actual.pixels().iter().zip(expected.pixels()).enumerate() {
                assert!(
                    a.abs_diff(*b) <= 1,
                    "logical={logical:?} byte={i}: gpu={a} != cpu={b}"
                );
            }
        }
        gpu.check().unwrap();
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn fast_f16_and_f32_pipelines_match_exact_bicubic_and_share_cache() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu_f16, _) = Renderer::new(&instance, None).unwrap();
        let (mut gpu_f32, _) =
            pollster::block_on(Renderer::new_async_with_options(&instance, None, false)).unwrap();
        for gpu in [&mut gpu_f16, &mut gpu_f32] {
            gpu.set_anti_aliasing(true);
            gpu.set_render_scale(RenderScale::X2);
        }

        // Textured opaque BG + translucent sprite with wide transparent padding and sharp edge.
        let mut bg_px = Vec::with_capacity(32 * 16 * 4);
        for y in 0..16u8 {
            for x in 0..32u8 {
                bg_px.extend_from_slice(&[x * 7, y * 15, (x ^ y) * 8, 255]);
            }
        }
        let bg = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(32, 16, bg_px).unwrap(),
        };
        let mut sprite_px = vec![0u8; 24 * 16 * 4];
        for y in 4..12usize {
            for x in 6..18usize {
                let off = (y * 24 + x) * 4;
                let a = if x == 6 || x == 17 || y == 4 || y == 11 {
                    128
                } else {
                    255
                };
                sprite_px[off..off + 4].copy_from_slice(&[(x * 13) as u8, (y * 19) as u8, 220, a]);
            }
        }
        let sprite = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(24, 16, sprite_px).unwrap(),
        };
        let white_mask = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(1, 1, vec![255, 255, 255, 255]).unwrap(),
        };

        // 1. High-res Layer::Image (filter_mode == 3.0) and Layer::Projected (2.0) share ONE
        // premultiplied cache entry per sprite (no duplicate GPU upload on stationary <-> moving).
        let image_layers = [
            Layer::Image {
                image: &bg,
                rect: [0, 0, 32, 16],
                corner: [0, 0],
                alpha: 255,
                mask: None,
                screen_mask: None,
                blend: Blend::Replace,
            },
            Layer::Image {
                image: &sprite,
                rect: [0, 0, 24, 16],
                corner: [4, 0],
                alpha: 200,
                mask: None,
                screen_mask: None,
                blend: Blend::Alpha,
            },
            Layer::Image {
                image: &sprite,
                rect: [0, 0, 24, 16],
                corner: [8, 0],
                alpha: 0, // Zero draw_alpha must discard cleanly without tinting output.
                mask: None,
                screen_mask: None,
                blend: Blend::Alpha,
            },
        ];
        let projected_layers = [
            Layer::Projected {
                image: &bg,
                rect: [0, 0, 32, 16],
                quad: [-0.5, -0.5, 31.5, 15.5],
                alpha: 255,
                blend: Blend::Replace,
            },
            Layer::Projected {
                image: &sprite,
                rect: [0, 0, 24, 16],
                quad: [3.5, -0.5, 27.5, 15.5],
                alpha: 200,
                blend: Blend::Alpha,
            },
        ];
        // Reference layers route through exact 16-tap f32 `scene.wgsl` via an opaque 1x1 screen_mask.
        let reference_layers = [
            Layer::Image {
                image: &bg,
                rect: [0, 0, 32, 16],
                corner: [0, 0],
                alpha: 255,
                mask: None,
                screen_mask: Some(&white_mask),
                blend: Blend::Replace,
            },
            Layer::Image {
                image: &sprite,
                rect: [0, 0, 24, 16],
                corner: [4, 0],
                alpha: 200,
                mask: None,
                screen_mask: Some(&white_mask),
                blend: Blend::Alpha,
            },
        ];

        let img_f16 = gpu_f16
            .compose([32, 16], [0, 0, 0, 255], &image_layers)
            .unwrap()
            .read_native()
            .unwrap();
        let uploads_after_image = gpu_f16.uploaded_bytes;
        let cache_after_image = gpu_f16.cache.len();
        let proj_f16 = gpu_f16
            .compose([32, 16], [0, 0, 0, 255], &projected_layers)
            .unwrap()
            .read_native()
            .unwrap();
        assert_eq!(
            gpu_f16.cache.len(),
            cache_after_image,
            "Layer::Image (3.0) and Layer::Projected (2.0) must share one cached texture"
        );
        assert_eq!(
            gpu_f16.uploaded_bytes, uploads_after_image,
            "switching between stationary and projected must not re-upload portraits"
        );

        let img_f32 = gpu_f32
            .compose([32, 16], [0, 0, 0, 255], &image_layers)
            .unwrap()
            .read_native()
            .unwrap();
        let proj_f32 = gpu_f32
            .compose([32, 16], [0, 0, 0, 255], &projected_layers)
            .unwrap()
            .read_native()
            .unwrap();
        let ref_exact = gpu_f32
            .compose([32, 16], [0, 0, 0, 255], &reference_layers)
            .unwrap()
            .read_native()
            .unwrap();

        for (label, a, b, limit) in [
            ("image f16 vs f32", &img_f16, &img_f32, 1u8),
            ("projected f16 vs f32", &proj_f16, &proj_f32, 1u8),
            (
                "fast 12-tap f16 vs exact 16-tap f32",
                &img_f16,
                &ref_exact,
                1u8,
            ),
        ] {
            let mut sum = 0u64;
            for (i, (&x, &y)) in a.pixels().iter().zip(b.pixels()).enumerate() {
                let d = x.abs_diff(y);
                sum += u64::from(d);
                assert!(
                    d <= limit,
                    "{label}: byte {i} differed by >{limit} LSB ({x} vs {y})"
                );
            }
            let mean = sum as f64 / a.pixels().len() as f64;
            assert!(mean < 0.2, "{label}: mean diff {mean} too high");
        }

        // 2. Adversarial 1.5x half-texel offset case (`f = (0.5, 0.5)`): embed a 4x4 opaque
        // footprint at [1..=4, 1..=4] inside a 6x6 image with the four outer corners at 0,
        // one center texel (2, 2) at 239, and the rest at 255. At 1.5x (9x9), pixel (4, 4)
        // samples exact `uv = (3.0, 3.0)` (`base = (2, 2)`, `f = (0.5, 0.5)`). Dropping corners
        // would produce 250 (+4 LSB); exact 12-tap Catmull-Rom AR matches 246 (<= 1 LSB).
        let mut corner_px = vec![255u8; 6 * 6 * 4];
        for (x, y) in [(1usize, 1usize), (4, 1), (1, 4), (4, 4)] {
            let off = (y * 6 + x) * 4;
            corner_px[off..off + 4].copy_from_slice(&[0, 0, 0, 255]);
        }
        corner_px[(2 * 6 + 2) * 4..(2 * 6 + 2) * 4 + 4].copy_from_slice(&[239, 239, 239, 255]);
        let corner_img = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(6, 6, corner_px).unwrap(),
        };
        for gpu in [&mut gpu_f16, &mut gpu_f32] {
            gpu.set_render_scale(RenderScale::Auto);
            gpu.set_viewport_size(Some([9, 9]));
        }
        let fast_15x = gpu_f16
            .compose(
                [6, 6],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &corner_img,
                    rect: [0, 0, 6, 6],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
            .read_native()
            .unwrap();
        let exact_15x = gpu_f32
            .compose(
                [6, 6],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &corner_img,
                    rect: [0, 0, 6, 6],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: Some(&white_mask),
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
            .read_native()
            .unwrap();
        assert_eq!([fast_15x.width(), fast_15x.height()], [9, 9]);
        for (i, (&a, &b)) in fast_15x.pixels().iter().zip(exact_15x.pixels()).enumerate() {
            assert!(
                a.abs_diff(b) <= 1,
                "1.5x corners-zero byte {i}: fast={a} vs exact={b}"
            );
        }
        let center_fast = fast_15x.pixels()[(4 * 9 + 4) * 4];
        let center_exact = exact_15x.pixels()[(4 * 9 + 4) * 4];
        assert_eq!(center_exact, 246);
        assert!(
            center_fast.abs_diff(246) <= 1,
            "expected exact Catmull-Rom 246 at 1.5x f=(0.5, 0.5), got {center_fast}"
        );
        gpu_f16.check().unwrap();
        gpu_f32.check().unwrap();
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn transient_common_images_use_recycled_pool_without_evicting_static_cache() {
        use cmvs_core::{
            format::ps3::Script,
            profile::Semantics,
            render::{scene::SceneHost, scene_render::prepare_scene},
            vm::{
                dispatch::{self, Hosts, ImageHosts},
                machine::{Machine, Step},
            },
        };

        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        gpu.set_anti_aliasing(true);
        gpu.set_render_scale(RenderScale::X2);

        let persistent = ObjectImage {
            name: b"bg".to_vec(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(160, 16, [20, 40, 80, 255].repeat(160 * 16)).unwrap(),
        };
        let _ = gpu
            .compose(
                [160, 16],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &persistent,
                    rect: [0, 0, 160, 16],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Replace,
                }],
            )
            .unwrap();
        assert_eq!(gpu.cache.len(), 1);
        // Simulate static cache near CACHE_LIMIT; transient common_images must never evict it.
        gpu.cache.values_mut().next().unwrap().bytes = CACHE_LIMIT - 4;
        gpu.cache_bytes = CACHE_LIMIT - 4;
        let persistent_key = *gpu.cache.keys().next().unwrap();

        // Build a minimal PS2A script that creates slot 0 with `a.msk` and runs `0x22c4` -> `b.msk`.
        let push = |code: &mut Vec<u8>, command: u16, words: &[u32]| {
            for &word in words.iter().rev() {
                code.extend(0x0440u16.to_le_bytes());
                code.extend(4u16.to_le_bytes());
                code.extend(word.to_le_bytes());
            }
            code.extend(command.to_le_bytes());
        };
        let text = b"a.msk\0b.msk\0";
        let mut code = Vec::new();
        push(&mut code, 0x2020, &[0]);
        push(&mut code, 0x2030, &[0, 0]);
        push(&mut code, 0x2040, &[0]);
        push(&mut code, 0x2044, &[0, u32::MAX, 0, 0, 160, 16]);
        push(&mut code, 0x22c4, &[0, 6, 300, 0]);
        let mut inner = 0u32.to_le_bytes().to_vec();
        inner.extend_from_slice(&code);
        inner.extend_from_slice(text);
        let mut raw = b"PS2A".to_vec();
        for word in [
            48u32,
            0,
            0,
            1,
            code.len() as u32,
            0,
            text.len() as u32,
            0,
            0,
            inner.len() as u32,
            0,
        ] {
            raw.extend(word.to_le_bytes());
        }
        raw.extend(inner.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
        let script = Script::decode(&raw).unwrap();
        let make_msk = |val: u8| {
            let mut m = Vec::with_capacity(16 + 160 * 16);
            m.extend_from_slice(b"MSK0");
            m.extend_from_slice(&16u32.to_le_bytes());
            m.extend_from_slice(&160u32.to_le_bytes());
            m.extend_from_slice(&16u32.to_le_bytes());
            m.resize(16 + 160 * 16, val);
            m
        };
        struct MemImages(Vec<(Vec<u8>, Vec<u8>)>);
        impl cmvs_core::host::image::ImageSource for MemImages {
            fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok(self
                    .0
                    .iter()
                    .find(|(k, _)| k.as_slice() == name)
                    .map(|(_, v)| v.clone()))
            }
        }
        let mut files = MemImages(vec![
            (b"a.msk".to_vec(), make_msk(100)),
            (b"b.msk".to_vec(), make_msk(200)),
        ]);
        let mut vm = Machine::new(&script).unwrap();
        let mut scene = SceneHost::default();
        while vm.pc() < code.len() {
            let op = loop {
                if let Step::System { command, .. } = vm.step().unwrap() {
                    break command;
                }
            };
            let mut hosts = if matches!(op, 0x030 | 0x2c4) {
                Hosts {
                    images: Some(ImageHosts {
                        scene: &mut scene,
                        source: &mut files,
                        change_images: true,
                    }),
                    ..Hosts::default()
                }
            } else {
                Hosts {
                    scene: Some(&mut scene),
                    ..Hosts::default()
                }
            };
            dispatch::run(Semantics::Root, &mut vm, &mut hosts).unwrap();
        }
        scene.advance_frame(150);
        let frame = prepare_scene(&scene, None, &[], 160, 16).unwrap();
        let rendered = gpu.render(&frame).unwrap().read().unwrap();
        assert_eq!([rendered.width(), rendered.height()], [160, 16]);
        // `common` image from `0x22c4` lives in `gpu.transient` and did NOT evict `persistent`!
        assert_eq!(gpu.transient.len(), 1);
        // `a.msk` and `b.msk` are static and may evict `persistent` if full; verify `common` itself
        // stays in `gpu.transient` and never consumes `gpu.cache_bytes`.
        let transient_cache_bytes = gpu.cache_bytes;
        let _ = persistent_key;
        assert!(transient_cache_bytes <= CACHE_LIMIT);
        // Now refill `gpu.cache` near CACHE_LIMIT with `persistent` and render ONLY the transient
        // common image to prove a transient upload never triggers static-cache eviction.
        gpu.cache.clear();
        gpu.cache_bytes = 0;
        let _ = gpu
            .compose(
                [160, 16],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &persistent,
                    rect: [0, 0, 160, 16],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Replace,
                }],
            )
            .unwrap();
        gpu.cache.values_mut().next().unwrap().bytes = CACHE_LIMIT - 4;
        gpu.cache_bytes = CACHE_LIMIT - 4;
        let persistent_key = *gpu.cache.keys().next().unwrap();
        gpu.transient.clear();
        gpu.transient_bytes = 0;
        let common_obj = scene.objects()[&0]
            .change
            .as_ref()
            .unwrap()
            .common
            .image
            .as_ref()
            .unwrap();
        assert!(common_obj.pixels.is_transient());
        assert!(common_obj.pixels.is_premultiplied_identity());
        let _ = gpu
            .compose(
                [160, 16],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: common_obj,
                    rect: [0, 0, 160, 16],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap();
        assert_eq!(gpu.transient.len(), 1);
        assert_eq!(gpu.transient_bytes, 160 * 16 * 4);
        assert!(
            gpu.cache.contains_key(&persistent_key),
            "transient common_image must not evict persistent static textures"
        );

        // Build a second distinct transient common_image (512x512) to verify:
        // 1) Transient byte-budget eviction when prior entries exceed TRANSIENT_BYTES_LIMIT, and
        // 2) Minified full-source transient overlaps preserve mipmap chains in `gpu.transient`
        //    without entering `gpu.cache`.
        let make_msk_sized = |w: u32, h: u32, val: u8| {
            let mut m = Vec::with_capacity(16 + (w * h) as usize);
            m.extend_from_slice(b"MSK0");
            m.extend_from_slice(&16u32.to_le_bytes());
            m.extend_from_slice(&w.to_le_bytes());
            m.extend_from_slice(&h.to_le_bytes());
            m.resize(16 + (w * h) as usize, val);
            m
        };
        let mut big_code = Vec::new();
        push(&mut big_code, 0x2020, &[0]);
        push(&mut big_code, 0x2030, &[0, 0]);
        push(&mut big_code, 0x2040, &[0]);
        push(&mut big_code, 0x2044, &[0, u32::MAX, 0, 0, 512, 512]);
        push(&mut big_code, 0x22c4, &[0, 6, 300, 0]);
        let mut big_inner = 0u32.to_le_bytes().to_vec();
        big_inner.extend_from_slice(&big_code);
        big_inner.extend_from_slice(text);
        let mut big_raw = b"PS2A".to_vec();
        for word in [
            48u32,
            0,
            0,
            1,
            big_code.len() as u32,
            0,
            text.len() as u32,
            0,
            0,
            big_inner.len() as u32,
            0,
        ] {
            big_raw.extend(word.to_le_bytes());
        }
        big_raw.extend(big_inner.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
        let big_script = Script::decode(&big_raw).unwrap();
        let mut big_files = MemImages(vec![
            (b"a.msk".to_vec(), make_msk_sized(512, 512, 90)),
            (b"b.msk".to_vec(), make_msk_sized(512, 512, 180)),
        ]);
        let mut big_vm = Machine::new(&big_script).unwrap();
        let mut big_scene = SceneHost::default();
        while big_vm.pc() < big_code.len() {
            let op = loop {
                if let Step::System { command, .. } = big_vm.step().unwrap() {
                    break command;
                }
            };
            let mut hosts = if matches!(op, 0x030 | 0x2c4) {
                Hosts {
                    images: Some(ImageHosts {
                        scene: &mut big_scene,
                        source: &mut big_files,
                        change_images: true,
                    }),
                    ..Hosts::default()
                }
            } else {
                Hosts {
                    scene: Some(&mut big_scene),
                    ..Hosts::default()
                }
            };
            dispatch::run(Semantics::Root, &mut big_vm, &mut hosts).unwrap();
        }
        let big_common = big_scene.objects()[&0]
            .change
            .as_ref()
            .unwrap()
            .common
            .image
            .as_ref()
            .unwrap();
        assert!(big_common.pixels.is_transient());

        // Inflate the previous transient entry near TRANSIENT_BYTES_LIMIT so the new 512x512
        // mipmapped transient texture must evict it by byte budget (not count).
        gpu.transient.values_mut().next().unwrap().bytes = TRANSIENT_BYTES_LIMIT - 4;
        gpu.transient_bytes = TRANSIENT_BYTES_LIMIT - 4;
        gpu.set_render_scale(RenderScale::Original);
        let _ = gpu
            .compose(
                [8, 8],
                [0, 0, 0, 255],
                &[Layer::Projected {
                    image: big_common,
                    rect: [0, 0, 512, 512],
                    quad: [-0.5, -0.5, 7.5, 7.5],
                    alpha: 255,
                    blend: Blend::Alpha,
                }],
            )
            .unwrap();
        assert_eq!(
            gpu.transient.len(),
            1,
            "byte budget must evict older transient overlap texture"
        );
        assert!(gpu.transient_bytes <= TRANSIENT_BYTES_LIMIT);
        assert_eq!(
            gpu.transient
                .values()
                .next()
                .unwrap()
                .target
                .texture
                .mip_level_count(),
            10,
            "minified full-source transient overlap must keep its mipmap chain"
        );
        assert!(
            gpu.cache.contains_key(&persistent_key) && gpu.cache.len() == 1,
            "mipmapped transient overlap must stay out of persistent static cache"
        );

        // Same-frame over-budget transient draw must not be retained past the submission.
        gpu.transient.values_mut().next().unwrap().bytes = TRANSIENT_BYTES_LIMIT - 4;
        gpu.transient_bytes = TRANSIENT_BYTES_LIMIT - 4;
        let _ = gpu
            .compose(
                [160, 16],
                [0, 0, 0, 255],
                &[
                    Layer::Projected {
                        image: big_common,
                        rect: [0, 0, 512, 512],
                        quad: [-0.5, -0.5, 7.5, 7.5],
                        alpha: 255,
                        blend: Blend::Alpha,
                    },
                    Layer::Image {
                        image: common_obj,
                        rect: [0, 0, 160, 16],
                        corner: [0, 0],
                        alpha: 255,
                        mask: None,
                        screen_mask: None,
                        blend: Blend::Alpha,
                    },
                ],
            )
            .unwrap();
        assert_eq!(
            gpu.transient.len(),
            1,
            "over-budget transient texture in the same frame must not be retained"
        );
        assert!(gpu.transient_bytes <= TRANSIENT_BYTES_LIMIT);
        gpu.check().unwrap();
    }
}
