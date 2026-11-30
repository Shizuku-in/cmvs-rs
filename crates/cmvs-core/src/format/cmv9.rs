//! CMV9 scene movies with a shared background and per-frame dynamic blocks.
//!
//! The decoder reconstructs frames from the static bitmap and independently
//! coded blocks. Playback timing belongs to [`crate::host::movie`].

// Evidence: hash-bound 0x140039c90, 0x1400388c0, 0x140038640, and 0x1400b19c0.
use crate::{
    FormatError, MAX_PAYLOAD, format::cmv::CmvEntry, format::jbpd, render::raster::RgbaImage,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmv9Index {
    pub width: u32,
    pub height: u32,
    pub max_sequence: u32,
    pub rate: u32,
    pub rate_time: u32,
    pub resource_offset: usize,
    pub entries: Vec<CmvEntry>,
    base_offset: usize,
    base_size: usize,
    /// Precomputed disjoint dirty bands `[x, y, w, h]` covering all dynamic MCUs
    /// when their combined area is at most 75% of the full frame.
    patch_layout: Option<PatchLayout>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatchLayout {
    dimensions: [u32; 2],
    mask: Box<[u8]>,
    bands: Vec<[u32; 4]>,
}

fn compute_patch_layout(
    data: &[u8],
    base_offset: usize,
    base_size: usize,
    width: u32,
    height: u32,
) -> Option<PatchLayout> {
    let base = data.get(base_offset..base_offset + base_size)?;
    let grid = jbpd::word(base, 4).ok()?;
    let (w, h) = (width as usize, height as usize);
    let (cols, rows) = ((grid & 65535) as usize, (grid >> 16) as usize);
    if cols != w.div_ceil(16) || rows != h.div_ceil(16) {
        return None;
    }
    let mask_end = 8 + (cols * rows).div_ceil(8);
    let mask = base.get(8..mask_end)?;

    let mut row_bounds = vec![(w, 0usize); rows];
    let tile_rows = h.div_ceil(256);
    let tile_cols = w.div_ceil(256);
    let mut mcu_index = 0usize;
    for tile_row in 0..tile_rows {
        let ty = tile_row * 256;
        let nr = (h - ty).min(256).div_ceil(16);
        for tile_col in 0..tile_cols {
            let tx = tile_col * 256;
            let nc = (w - tx).min(256).div_ceil(16);
            for by in 0..nr {
                let my = tile_row * 16 + by;
                let (lo, hi) = &mut row_bounds[my];
                for bx in 0..nc {
                    let is_static = (mask[mcu_index / 8] & (128 >> (mcu_index % 8))) != 0;
                    mcu_index += 1;
                    if !is_static {
                        let x0 = tx + bx * 16;
                        let x1 = (x0 + 16).min(w);
                        if x0 < *lo {
                            *lo = x0;
                        }
                        if x1 > *hi {
                            *hi = x1;
                        }
                    }
                }
            }
        }
    }

    // Merge consecutive non-empty MCU rows into tight disjoint horizontal bands.
    let mut bands: Vec<[u32; 4]> = Vec::new();
    let mut cur: Option<(usize, usize, usize, usize)> = None; // (x0, x1, y0, y1)
    for (my, &(lo, hi)) in row_bounds.iter().enumerate() {
        if lo >= hi {
            if let Some((x0, x1, y0, y1)) = cur.take() {
                bands.push([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]);
            }
            continue;
        }
        let y0 = my * 16;
        let y1 = (y0 + 16).min(h);
        if let Some((cx0, cx1, cy0, _cy1)) = cur {
            let mlo = cx0.min(lo);
            let mhi = cx1.max(hi);
            let mw = mhi - mlo;
            if mw <= (cx1 - cx0) + 128 && mw <= (hi - lo) + 128 {
                cur = Some((mlo, mhi, cy0, y1));
            } else {
                bands.push([
                    cx0 as u32,
                    cy0 as u32,
                    (cx1 - cx0) as u32,
                    (_cy1 - cy0) as u32,
                ]);
                cur = Some((lo, hi, y0, y1));
            }
        } else {
            cur = Some((lo, hi, y0, y1));
        }
    }
    if let Some((x0, x1, y0, y1)) = cur {
        bands.push([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]);
    }
    let dirty_pixels: u64 = bands
        .iter()
        .map(|&[_, _, bw, bh]| u64::from(bw) * u64::from(bh))
        .sum();
    let full_pixels = u64::from(width) * u64::from(height);
    if dirty_pixels * 4 <= full_pixels * 3 {
        Some(PatchLayout {
            dimensions: [width, height],
            mask: mask.into(),
            bands,
        })
    } else {
        None
    }
}

impl Cmv9Index {
    /// Parses a bounded opaque, silent CMV9 scene movie.
    ///
    /// Returns [`FormatError`] for unsupported bit depths, embedded audio, or out-of-bounds payloads.
    // Only the verified opaque, silent CMV9 branch is supported; other versions/audio stay explicit.
    pub fn parse(data: &[u8]) -> Result<Self, FormatError> {
        if data.len() > MAX_PAYLOAD || data.get(..4) != Some(b"CMV9") {
            return Err(FormatError("expected bounded CMV9 scene movie"));
        }
        let word = |at| jbpd::word(data, at);
        if word(8)? as usize != data.len() || word(36)? != 24 || word(40)? != 0 {
            return Err(FormatError("unsupported CMV9 size, bit depth or audio"));
        }
        let max_sequence = word(16)?;
        let count = max_sequence
            .checked_add(1)
            .filter(|&n| n <= 1 << 20)
            .ok_or(FormatError("CMV9 index count outside research limit"))?
            as usize;
        let base_offset = 44 + count * 20;
        let resource_offset = word(4)? as usize;
        let base_size = word(base_offset)? as usize;
        if base_size < 8
            || base_offset.checked_add(base_size) != Some(resource_offset)
            || resource_offset > data.len()
        {
            return Err(FormatError("CMV9 static block outside header"));
        }
        let (width, height, rate, rate_time) = (word(28)?, word(32)?, word(20)?, word(24)?);
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > (MAX_PAYLOAD / 4) as u64
            || rate == 0
            || rate_time == 0
        {
            return Err(FormatError("invalid CMV9 dimensions or rate"));
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let at = 44 + i * 20;
            let entry = CmvEntry {
                sequence: word(at)?,
                stored_size: word(at + 4)?,
                decoded_size: word(at + 8)?,
                kind: word(at + 12)?,
                offset: word(at + 16)?,
            };
            if resource_offset as u64 + u64::from(entry.offset) + u64::from(entry.stored_size)
                > data.len() as u64
            {
                return Err(FormatError("CMV9 entry outside file"));
            }
            entries.push(entry);
        }
        let patch_layout = compute_patch_layout(data, base_offset, base_size, width, height);
        Ok(Self {
            width,
            height,
            max_sequence,
            rate,
            rate_time,
            resource_offset,
            entries,
            base_offset,
            base_size,
            patch_layout,
        })
    }

    pub(crate) fn index_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<CmvEntry>()
            + self.patch_layout.as_ref().map_or(0, |p| {
                p.mask.len() + p.bands.capacity() * size_of::<[u32; 4]>()
            })
    }

    /// Non-consecutive-frame path: rebuild the static base and decode all dynamic MCUs.
    pub fn decode_frame(&self, data: &[u8], frame: u32) -> Result<RgbaImage, FormatError> {
        let _entry = self
            .entries
            .get(frame as usize)
            .filter(|e| frame < self.max_sequence && e.sequence == frame && e.kind == 2)
            .ok_or(FormatError("CMV9 frame is not a video entry"))?;
        let base = self.decode_base(data)?;
        self.decode_with_base(data, frame, &base)
    }

    pub(crate) fn decode_base(&self, data: &[u8]) -> Result<RgbaImage, FormatError> {
        self.decode_base_with_threads(data, crate::host::image::DecodeThreads::default())
    }

    pub(crate) fn decode_base_with_threads(
        &self,
        data: &[u8],
        threads: crate::host::image::DecodeThreads,
    ) -> Result<RgbaImage, FormatError> {
        let base = data
            .get(self.base_offset..self.base_offset + self.base_size)
            .ok_or(FormatError("CMV9 static block truncated"))?;
        let grid = jbpd::word(base, 4)?;
        let (cols, rows) = ((grid & 65535) as usize, (grid >> 16) as usize);
        if cols != (self.width as usize).div_ceil(16) || rows != (self.height as usize).div_ceil(16)
        {
            return Err(FormatError("CMV9 static grid differs from dimensions"));
        }
        let mask_end = 8 + (cols * rows).div_ceil(8);
        let mask = base
            .get(8..mask_end)
            .ok_or(FormatError("CMV9 static bitmap truncated"))?;
        let image = jbpd::decode_masked_with(
            base.get(mask_end..)
                .ok_or(FormatError("CMV9 static image truncated"))?,
            mask,
            true,
            None,
            threads,
        )?;
        if (image.width(), image.height()) != (self.width, self.height) {
            return Err(FormatError("CMV9 static image dimensions differ"));
        }
        Ok(image)
    }

    pub(crate) fn decode_with_base(
        &self,
        data: &[u8],
        frame: u32,
        image: &RgbaImage,
    ) -> Result<RgbaImage, FormatError> {
        self.decode_with_base_threads(
            data,
            frame,
            image,
            crate::host::image::DecodeThreads::default(),
        )
    }

    pub(crate) fn decode_with_base_threads(
        &self,
        data: &[u8],
        frame: u32,
        image: &RgbaImage,
        threads: crate::host::image::DecodeThreads,
    ) -> Result<RgbaImage, FormatError> {
        let entry = self
            .entries
            .get(frame as usize)
            .filter(|e| frame < self.max_sequence && e.sequence == frame && e.kind == 2)
            .ok_or(FormatError("CMV9 frame is not a video entry"))?;
        let count = (self.width as usize).div_ceil(16) * (self.height as usize).div_ceil(16);
        let mask = data
            .get(self.base_offset + 8..self.base_offset + 8 + count.div_ceil(8))
            .ok_or(FormatError("CMV9 static bitmap truncated"))?;
        let start = self.resource_offset + entry.offset as usize;
        let frame_data = data
            .get(start..start + entry.stored_size as usize)
            .ok_or(FormatError("CMV9 frame truncated"))?;
        if let Some(layout) = &self.patch_layout {
            if layout.mask.as_ref() != mask || layout.dimensions != [image.width(), image.height()]
            {
                return Err(FormatError("CMV9 static layout differs from index"));
            }
            return jbpd::decode_masked_patch(frame_data, mask, image, &layout.bands);
        }
        jbpd::decode_masked_with(frame_data, mask, false, Some(image), threads)
    }

    /// Decodes the static base image and initial frame concurrently inside a single flat
    /// worker scope, overlapping both entropy streams and all IDCT tile rows, then copies
    /// the complementary static MCUs from `base` into the initial frame.
    pub(crate) fn decode_base_and_frame_threads(
        &self,
        data: &[u8],
        frame: u32,
        threads: crate::host::image::DecodeThreads,
    ) -> Result<(RgbaImage, RgbaImage), FormatError> {
        if threads.extra == 0 {
            let base = self.decode_base_with_threads(data, threads)?;
            let first = self.decode_with_base_threads(data, frame, &base, threads)?;
            return Ok((base, first));
        }
        // Validate base block metadata before frame metadata to match sequential error order.
        let base_block = data
            .get(self.base_offset..self.base_offset + self.base_size)
            .ok_or(FormatError("CMV9 static block truncated"))?;
        let grid = jbpd::word(base_block, 4)?;
        let (mcu_cols, mcu_rows) = ((grid & 65535) as usize, (grid >> 16) as usize);
        let (w, h) = (self.width as usize, self.height as usize);
        if mcu_cols != w.div_ceil(16) || mcu_rows != h.div_ceil(16) {
            return Err(FormatError("CMV9 static grid differs from dimensions"));
        }
        let mask_end = 8 + (mcu_cols * mcu_rows).div_ceil(8);
        let mask = base_block
            .get(8..mask_end)
            .ok_or(FormatError("CMV9 static bitmap truncated"))?;
        let base_jbpd = base_block
            .get(mask_end..)
            .ok_or(FormatError("CMV9 static image truncated"))?;
        let entry = self
            .entries
            .get(frame as usize)
            .filter(|e| frame < self.max_sequence && e.sequence == frame && e.kind == 2);
        let Some(entry) = entry else {
            // Defer frame error until after base validation, matching sequential open + decode.
            let base = self.decode_base_with_threads(data, threads)?;
            let first = self.decode_with_base_threads(data, frame, &base, threads)?;
            return Ok((base, first));
        };
        let frame_start = self.resource_offset + entry.offset as usize;
        let Some(frame_jbpd) = data.get(frame_start..frame_start + entry.stored_size as usize)
        else {
            let base = self.decode_base_with_threads(data, threads)?;
            let first = self.decode_with_base_threads(data, frame, &base, threads)?;
            return Ok((base, first));
        };

        let tile_rows = h.div_ceil(256);
        let expected_dims = (self.width, self.height);

        if let Some(layout) = &self.patch_layout {
            if layout.mask.as_ref() != mask || layout.dimensions != [self.width, self.height] {
                let base = self.decode_base_with_threads(data, threads)?;
                let first = self.decode_with_base_threads(data, frame, &base, threads)?;
                return Ok((base, first));
            }
            let mut base_pixels = vec![0u8; w * h * 4];
            let mut base_band_errors = vec![Ok(()); tile_rows];
            let mut base_phase1: Result<(), FormatError> = Ok(());

            let frame_result = threads.bounded(1 + tile_rows).scope(|scope| {
                let base_pixels_ref = base_pixels.as_mut_slice();
                let base_band_errors_ref = base_band_errors.as_mut_slice();
                let base_phase1_ref = &mut base_phase1;
                scope.spawn(move |inner| {
                    *base_phase1_ref = jbpd::decode_masked_in_scope(
                        inner,
                        base_jbpd,
                        mask,
                        true,
                        expected_dims,
                        base_pixels_ref,
                        base_band_errors_ref,
                    );
                });
                jbpd::decode_masked_patch_bands(
                    frame_jbpd,
                    mask,
                    expected_dims,
                    None,
                    &layout.bands,
                )
            });

            base_phase1?;
            for err in base_band_errors {
                err?;
            }
            let (mut bands, row_to_band) = frame_result?;

            // Fill only static MCUs (mask bit == 1) that lie inside dirty patch bands.
            let tile_cols = w.div_ceil(256);
            let mut mcu_index = 0usize;
            for tile_row in 0..tile_rows {
                let ty = tile_row * 256;
                let nr = (h - ty).min(256).div_ceil(16);
                for tile_col in 0..tile_cols {
                    let tx = tile_col * 256;
                    let nc = (w - tx).min(256).div_ceil(16);
                    for by in 0..nr {
                        let y0 = ty + by * 16;
                        let bh = (h - y0).min(16);
                        let band_idx = usize::from(row_to_band[y0 / 16]);
                        let Some(band) = bands.get_mut(band_idx) else {
                            mcu_index += nc;
                            continue;
                        };
                        let bx_lo = band.x as usize;
                        let bx_hi = bx_lo + band.width as usize;
                        let band_stride = band.width as usize * 4;
                        let band_y_off = y0 - band.y as usize;
                        let mut bx = 0usize;
                        while bx < nc {
                            let x0 = tx + bx * 16;
                            if (mask[mcu_index / 8] & (128 >> (mcu_index % 8))) == 0
                                || x0 < bx_lo
                                || x0 >= bx_hi
                            {
                                mcu_index += 1;
                                bx += 1;
                                continue;
                            }
                            let run_start = bx;
                            while bx < nc
                                && (mask[mcu_index / 8] & (128 >> (mcu_index % 8))) != 0
                                && tx + bx * 16 < bx_hi
                            {
                                mcu_index += 1;
                                bx += 1;
                            }
                            let rx0 = tx + run_start * 16;
                            let rx1 = (tx + bx * 16).min(bx_hi);
                            let row_bytes = (rx1 - rx0) * 4;
                            for dy in 0..bh {
                                let src_off = ((y0 + dy) * w + rx0) * 4;
                                let dst_off = (band_y_off + dy) * band_stride + (rx0 - bx_lo) * 4;
                                band.pixels[dst_off..dst_off + row_bytes]
                                    .copy_from_slice(&base_pixels[src_off..src_off + row_bytes]);
                            }
                        }
                    }
                }
            }

            let base = RgbaImage::new(self.width, self.height, base_pixels)?;
            let first = RgbaImage::new_patched_opaque(base.clone(), bands)?;
            return Ok((base, first));
        }

        let mut base_pixels = vec![0u8; w * h * 4];
        let mut frame_pixels = vec![0u8; w * h * 4];
        let mut base_band_errors = vec![Ok(()); tile_rows];
        let mut frame_band_errors = vec![Ok(()); tile_rows];
        let mut base_phase1: Result<(), FormatError> = Ok(());

        let frame_phase1 = threads.bounded(1 + 2 * tile_rows).scope(|scope| {
            let base_pixels_ref = base_pixels.as_mut_slice();
            let base_band_errors_ref = base_band_errors.as_mut_slice();
            let base_phase1_ref = &mut base_phase1;
            scope.spawn(move |inner| {
                *base_phase1_ref = jbpd::decode_masked_in_scope(
                    inner,
                    base_jbpd,
                    mask,
                    true,
                    expected_dims,
                    base_pixels_ref,
                    base_band_errors_ref,
                );
            });
            jbpd::decode_masked_in_scope(
                scope,
                frame_jbpd,
                mask,
                false,
                expected_dims,
                frame_pixels.as_mut_slice(),
                frame_band_errors.as_mut_slice(),
            )
        });

        base_phase1?;
        for err in base_band_errors {
            err?;
        }
        frame_phase1?;
        for err in frame_band_errors {
            err?;
        }

        // Copy complementary static MCUs (mask bit == 1) in CMV9 256x256 tile-major order.
        let tile_cols = w.div_ceil(256);
        let mut mcu_index = 0usize;
        for tile_row in 0..tile_rows {
            let ty = tile_row * 256;
            let nr = (h - ty).min(256).div_ceil(16);
            for tile_col in 0..tile_cols {
                let tx = tile_col * 256;
                let nc = (w - tx).min(256).div_ceil(16);
                for by in 0..nr {
                    let y0 = ty + by * 16;
                    let bh = (h - y0).min(16);
                    let mut bx = 0usize;
                    while bx < nc {
                        if (mask[mcu_index / 8] & (128 >> (mcu_index % 8))) == 0 {
                            mcu_index += 1;
                            bx += 1;
                            continue;
                        }
                        let run_start = bx;
                        while bx < nc && (mask[mcu_index / 8] & (128 >> (mcu_index % 8))) != 0 {
                            mcu_index += 1;
                            bx += 1;
                        }
                        let x0 = tx + run_start * 16;
                        let x1 = (tx + bx * 16).min(w);
                        let row_bytes = (x1 - x0) * 4;
                        for y in y0..y0 + bh {
                            let off = (y * w + x0) * 4;
                            frame_pixels[off..off + row_bytes]
                                .copy_from_slice(&base_pixels[off..off + row_bytes]);
                        }
                    }
                }
            }
        }

        let base = RgbaImage::new(self.width, self.height, base_pixels)?;
        // Every MCU is either static (written by base with alpha=255) or dynamic (written by frame with alpha=255).
        let first = RgbaImage::new_opaque(self.width, self.height, frame_pixels)?;
        Ok((base, first))
    }
}

#[cfg(test)]
mod tests {
    use super::Cmv9Index;
    use crate::host::image::DecodeThreads;

    fn put_u32(buf: &mut [u8], at: usize, val: u32) {
        buf[at..at + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn push_bits(bits: &mut Vec<u8>, n: u8, count: u8) {
        for i in (0..count).rev() {
            bits.push((n >> i) & 1);
        }
    }

    fn push_dc_value(bits: &mut Vec<u8>, v: i16) {
        let n = 16 - v.unsigned_abs().leading_zeros() as u8;
        push_bits(bits, n, 4);
        if n != 0 {
            let raw = if v < 0 {
                (i32::from(v) + (1 << n) - 1) as u16
            } else {
                v as u16
            };
            for i in (0..n).rev() {
                bits.push(((raw >> i) & 1) as u8);
            }
        }
    }

    fn pack_bits(bits: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; bits.len().div_ceil(32) * 4];
        for (i, &v) in bits.iter().enumerate() {
            out[i / 8] |= v << (i % 8);
        }
        out
    }

    fn synthetic_jbpd(base: bool, width: u32, height: u32, mcu_lumas: &[i16]) -> Vec<u8> {
        let mut dc_bits = Vec::new();
        let mut prev = 0i16;
        for &luma in mcu_lumas {
            for v in [luma, luma, luma, luma, 0, 0] {
                push_dc_value(&mut dc_bits, v - prev);
                prev = v;
            }
        }
        let dc = pack_bits(&dc_bits);
        let ac = pack_bits(&vec![1u8; mcu_lumas.len() * 24]);
        let mut b = vec![0u8; if base { 44 } else { 48 }];
        b[..4].copy_from_slice(b"JBPD");
        for (at, v) in [
            (4, 44),
            (8, 0x58c0_0002),
            (16, width | (height << 16)),
            (20, 24),
            (28, dc.len() as u32),
            (32, ac.len() as u32),
            (36, (mcu_lumas.len() * 6) as u32),
        ] {
            put_u32(&mut b, at, v);
        }
        for _ in 0..32 {
            b.extend(1u32.to_le_bytes());
        }
        b.extend([0; 16]);
        b.extend([1; 128]);
        let nr = height.div_ceil(16) as u8;
        let nc = width.div_ceil(16) as u8;
        b.extend([1, 1, 1, 0, nr, nc, 0, 0]);
        b.extend(dc);
        b.extend(ac);
        b
    }

    /// 64x32 CMV9 (4x2 MCUs):
    /// Row 0: [static, dynamic, static, dynamic] -> 1 band covering x=16..64 with a static hole at x=32..48
    /// Row 1: [static, static, static, static]   -> completely static row outside bands
    fn synthetic_cmv9_with_static_hole() -> Vec<u8> {
        let mask_byte = 0b1010_1111u8;
        let mut base = vec![0u8; 9];
        base[4..8].copy_from_slice(&[4, 0, 2, 0]);
        base[8] = mask_byte;
        let base_jbpd = synthetic_jbpd(true, 64, 32, &[32, 64, 96, 128, 160, 192]);
        base.extend(&base_jbpd);
        let base_len = base.len() as u32;
        put_u32(&mut base, 0, base_len);

        let frame_jbpd = synthetic_jbpd(false, 64, 32, &[-64, 224]);
        let header_size = 44 + 2 * 20;
        let resource_offset = header_size + base.len();
        let mut out = vec![0u8; header_size];
        out[..4].copy_from_slice(b"CMV9");
        for (at, v) in [
            (4, resource_offset as u32),
            (16, 1),
            (20, 15),
            (24, 1),
            (28, 64),
            (32, 32),
            (36, 24),
            (40, 0),
        ] {
            put_u32(&mut out, at, v);
        }
        for (n, v) in [0u32, frame_jbpd.len() as u32, 64 * 32 * 3, 2, 0]
            .into_iter()
            .enumerate()
        {
            put_u32(&mut out, 44 + n * 4, v);
        }
        put_u32(&mut out, 44 + 20, 1);
        put_u32(&mut out, 44 + 20 + 16, frame_jbpd.len() as u32);
        out.extend(&base);
        out.extend(&frame_jbpd);
        let total = out.len() as u32;
        put_u32(&mut out, 8, total);
        out
    }

    #[test]
    fn parallel_first_frame_produces_compact_frame_patch_matching_sequential() {
        let data = synthetic_cmv9_with_static_hole();
        let index = Cmv9Index::parse(&data).unwrap();
        let (seq_base, seq_first) = index
            .decode_base_and_frame_threads(&data, 0, DecodeThreads::default())
            .unwrap();
        let (par_base, par_first) = index
            .decode_base_and_frame_threads(
                &data,
                0,
                DecodeThreads {
                    extra: 2,
                    on_start: None,
                },
            )
            .unwrap();

        let patch = par_first
            .frame_patch()
            .expect("parallel first frame uses FramePatch");
        assert_eq!(patch.bands.len(), 1);
        assert_eq!(
            (
                patch.bands[0].x,
                patch.bands[0].y,
                patch.bands[0].width,
                patch.bands[0].height,
                patch.bands[0].pixels.len(),
            ),
            (16, 0, 48, 16, 48 * 16 * 4)
        );
        assert_eq!(par_base.pixels(), seq_base.pixels());
        assert_eq!(par_first.pixels(), seq_first.pixels());

        // Mismatched mask on caller-supplied bytes still returns an explicit error.
        let mut swapped = data.clone();
        swapped[index.base_offset + 8] = 0b0101_1111;
        assert!(
            index
                .decode_base_and_frame_threads(
                    &swapped,
                    0,
                    DecodeThreads {
                        extra: 2,
                        on_start: None,
                    },
                )
                .is_err()
        );
    }
}
