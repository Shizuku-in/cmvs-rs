//! CMV9 scene movies with a shared background and per-frame dynamic blocks.
//!
//! The decoder reconstructs frames from the static bitmap and independently
//! coded blocks. Playback timing belongs to [`crate::movie`].

// Evidence: hash-bound 0x140039c90, 0x1400388c0, 0x140038640, and 0x1400b19c0.
use crate::{FormatError, MAX_PAYLOAD, cmv::CmvEntry, jbpd, raster::RgbaImage};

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
    /// Only the verified opaque, silent CMV9 branch. Other versions/audio stay explicit.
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
        self.decode_base_with_threads(data, crate::image::DecodeThreads::default())
    }

    pub(crate) fn decode_base_with_threads(
        &self,
        data: &[u8],
        threads: crate::image::DecodeThreads,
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
        self.decode_with_base_threads(data, frame, image, crate::image::DecodeThreads::default())
    }

    pub(crate) fn decode_with_base_threads(
        &self,
        data: &[u8],
        frame: u32,
        image: &RgbaImage,
        threads: crate::image::DecodeThreads,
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
        threads: crate::image::DecodeThreads,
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
        let mut base_pixels = vec![0u8; w * h * 4];
        let mut frame_pixels = vec![0u8; w * h * 4];
        let mut base_band_errors = vec![Ok(()); tile_rows];
        let mut frame_band_errors = vec![Ok(()); tile_rows];
        let mut base_phase1: Result<(), FormatError> = Ok(());
        let expected_dims = (self.width, self.height);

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
