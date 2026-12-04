//! Explicit OpenType font preview. Script layout stays in core; this backend replaces
//! the original GDI mask rasterizer, so its pixels are not claimed to match GDI.
use crate::composition::SceneComposition;
use crate::font_library::FontLibrary;
use crate::glyph_cache::GlyphCache;
use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use cmvs_core::{
    FormatError, TextEncoding,
    render::camera::CameraHost,
    render::message::{
        AUXILIARY_TEXTS, GlyphMask, GlyphRasterizer, MessageHost, RecordedGlyph, TEXT_OBJECTS,
    },
    render::raster::RgbaImage,
    render::scene::{SceneHost, SceneObject},
};
use std::{
    collections::HashMap,
    error::Error,
    fs::File,
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::MAX_FONT_BYTES;

#[derive(Clone)]
struct CachedGlyphScene {
    fingerprint: u128,
    objects: Arc<[SceneObject]>,
}

/// Deterministic two-lane 128-bit streaming hasher for visible glyph-scene state.
struct GlyphSceneHasher {
    lo: u64,
    hi: u64,
}

impl GlyphSceneHasher {
    fn new() -> Self {
        Self {
            lo: 0xcbf2_9ce4_8422_2325,
            hi: 0x8422_2325_cbf2_9ce4,
        }
    }

    fn mix64(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    fn finish128(self) -> u128 {
        let lo = Self::mix64(self.lo);
        let hi = Self::mix64(self.hi ^ lo.rotate_left(17));
        (u128::from(hi) << 64) | u128::from(lo)
    }
}

impl Hasher for GlyphSceneHasher {
    fn finish(&self) -> u64 {
        Self::mix64(self.lo ^ self.hi)
    }

    fn write(&mut self, bytes: &[u8]) {
        let (chunks, tail) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let word = u64::from_le_bytes(*chunk);
            self.lo = (self.lo ^ word)
                .rotate_left(23)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add(0x517c_c1b7_2722_0a95);
            self.hi = (self.hi.wrapping_add(word ^ 0xa076_1d64_78bd_642f))
                .rotate_right(19)
                .wrapping_mul(0xe703_7ed1_a0b4_28db);
        }
        if !tail.is_empty() {
            let mut last = 0u64;
            for (i, &b) in tail.iter().enumerate() {
                last |= u64::from(b) << (i * 8);
            }
            last |= (tail.len() as u64) << 56;
            self.lo = (self.lo ^ last)
                .rotate_left(11)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
            self.hi = (self.hi ^ last.rotate_left(32)).wrapping_mul(0xe703_7ed1_a0b4_28db);
        }
    }
}

/// The explicit font file (TTC face selected explicitly) serves the built-in default
/// face; faces named by glyphs are resolved through `FontLibrary`.
#[derive(Clone)]
pub struct FontRenderer {
    encoding: TextEncoding,
    library: Arc<Mutex<FontLibrary>>,
    library_generation: Arc<AtomicU64>,
    cached_generation: u64,
    raster_scale: f32,
    cache: GlyphCache,
    scene_cache: Option<CachedGlyphScene>,
    scene_used_transient_fallback: bool,
    #[cfg(test)]
    scene_cache_hits: u64,
    #[cfg(test)]
    glyph_build_calls: u64,
}

// ab_glyph expresses PxScale relative to ascent minus descent.
fn em_scale_f32(font: &FontVec, size: f32) -> Result<PxScale, &'static str> {
    let em = font.units_per_em().ok_or("invalid font em size")?;
    let height = font.height_unscaled();
    if !height.is_finite() || height <= 0.0 {
        return Err("invalid font height");
    }
    Ok(PxScale::from(size * height / em))
}

fn em_scale(font: &FontVec, size: u32) -> Result<PxScale, &'static str> {
    em_scale_f32(font, size as f32)
}

fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    Some(u16::from_be_bytes(bytes.get(at..end)?.try_into().ok()?))
}

fn be_i16(bytes: &[u8], at: usize) -> Option<i16> {
    let end = at.checked_add(2)?;
    Some(i16::from_be_bytes(bytes.get(at..end)?.try_into().ok()?))
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_be_bytes(bytes.get(at..end)?.try_into().ok()?))
}

/// Reads `OS/2` typographic `(ascender, descender)` when valid, avoiding inflated
/// `hhea` line-box headroom (e.g. Noto Sans CJK) that would push the baseline too low.
fn typographic_vertical_metrics(font: &FontVec) -> Option<(f32, f32)> {
    let data = font.as_slice();
    let is_ttc = data.get(..4) == Some(b"ttcf");
    let face_offsets: Vec<usize> = if is_ttc {
        let count = be_u32(data, 8)? as usize;
        if count == 0 || count > 256 {
            return None;
        }
        (0..count)
            .map(|i| Some(be_u32(data, 12 + 4 * i)? as usize))
            .collect::<Option<Vec<_>>>()?
    } else {
        vec![0]
    };

    let expected_em = font.units_per_em()?;
    let expected_glyphs = font.glyph_count();
    let expected_ascent = font.ascent_unscaled();
    let expected_descent = font.descent_unscaled();
    let mut matched: Option<Option<(i16, i16)>> = None;

    for offset in face_offsets {
        let Some(tables) = offset
            .checked_add(4)
            .and_then(|at| be_u16(data, at))
            .map(usize::from)
        else {
            continue;
        };
        if tables > 512 {
            continue;
        }
        let Some(records) = offset.checked_add(12) else {
            continue;
        };
        let table = |tag: &[u8; 4]| -> Option<&[u8]> {
            for i in 0..tables {
                let rec = records.checked_add(16 * i)?;
                if data.get(rec..rec.checked_add(4)?)? == tag {
                    let start = be_u32(data, rec.checked_add(8)?)? as usize;
                    let len = be_u32(data, rec.checked_add(12)?)? as usize;
                    return data.get(start..start.checked_add(len)?);
                }
            }
            None
        };

        let os2 = table(b"OS/2").filter(|t| t.len() >= 72);
        let typo = os2
            .and_then(|t| Some((be_i16(t, 68)?, be_i16(t, 70)?)))
            .filter(|&(asc, desc)| asc > 0 && desc <= 0);

        if is_ttc {
            let (Some(head), Some(maxp), Some(hhea)) =
                (table(b"head"), table(b"maxp"), table(b"hhea"))
            else {
                continue;
            };
            let (Some(em), Some(glyphs), Some(hhea_asc), Some(hhea_desc)) = (
                be_u16(head, 18),
                be_u16(maxp, 4),
                be_i16(hhea, 4),
                be_i16(hhea, 6),
            ) else {
                continue;
            };
            if f32::from(em) != expected_em || usize::from(glyphs) != expected_glyphs {
                continue;
            }
            let use_typo = os2
                .and_then(|t| be_u16(t, 62))
                .is_some_and(|flags| flags & (1 << 7) != 0);
            let (eff_asc, eff_desc) = if let (true, Some(t)) = (use_typo, os2) {
                let (Some(asc), Some(desc)) = (be_i16(t, 68), be_i16(t, 70)) else {
                    continue;
                };
                (asc, desc)
            } else {
                let mut asc = hhea_asc;
                let mut desc = hhea_desc;
                if let Some(t) = os2 {
                    if asc == 0 {
                        asc = be_i16(t, 68).unwrap_or(0);
                    }
                    if desc == 0 {
                        desc = be_i16(t, 70).unwrap_or(0);
                    }
                }
                (asc, desc)
            };
            if f32::from(eff_asc) != expected_ascent || f32::from(eff_desc) != expected_descent {
                continue;
            }
        }

        match matched {
            None => matched = Some(typo),
            Some(prev) if prev == typo => {}
            Some(_) => return None,
        }
    }

    matched
        .flatten()
        .map(|(asc, desc)| (f32::from(asc), f32::from(desc)))
}

fn em_baseline_f32(font: &FontVec, size: f32) -> Result<f32, &'static str> {
    let (ascent, descent) = typographic_vertical_metrics(font)
        .unwrap_or_else(|| (font.ascent_unscaled(), font.descent_unscaled()));
    let height = ascent - descent;
    if !height.is_finite() || height <= 0.0 {
        return Err("invalid font height");
    }
    Ok(size * (ascent / height).clamp(0.0, 1.0))
}

fn em_baseline(font: &FontVec, size: u32) -> Result<f32, &'static str> {
    em_baseline_f32(font, size as f32)
}

const METRICS_CACHE_CAP: usize = 4096;
const METRICS_FACE_CAP: usize = 16;

struct FaceMetricsCache {
    face: Box<[u8]>,
    /// `(code, size)` -> `(Option<advance_width>, Option<ink_width>)`
    glyphs: HashMap<(u16, u8), (Option<u32>, Option<u32>)>,
}

#[derive(Default)]
struct MetricsCache {
    generation: u64,
    total_entries: usize,
    faces: Vec<FaceMetricsCache>,
}

impl MetricsCache {
    /// Advances cache generation monotonically; returns `false` if `generation` is stale.
    fn sync(&mut self, generation: u64) -> bool {
        if generation < self.generation {
            return false;
        }
        if generation > self.generation {
            self.generation = generation;
            self.total_entries = 0;
            self.faces.clear();
        }
        true
    }

    fn get(&self, face: &[u8], code: u16, size: u8) -> Option<(Option<u32>, Option<u32>)> {
        self.faces
            .iter()
            .find(|entry| entry.face.as_ref() == face)
            .and_then(|entry| entry.glyphs.get(&(code, size)).copied())
    }

    fn insert(&mut self, face: &[u8], code: u16, size: u8, advance: Option<u32>, ink: Option<u32>) {
        if self.total_entries >= METRICS_CACHE_CAP {
            self.total_entries = 0;
            self.faces.clear();
        }
        let bucket = if let Some(idx) = self.faces.iter().position(|e| e.face.as_ref() == face) {
            &mut self.faces[idx]
        } else {
            if self.faces.len() >= METRICS_FACE_CAP {
                self.total_entries = 0;
                self.faces.clear();
            }
            self.faces.push(FaceMetricsCache {
                face: Box::from(face),
                glyphs: HashMap::new(),
            });
            self.faces.last_mut().expect("pushed face bucket")
        };
        let entry = bucket.glyphs.entry((code, size)).or_insert_with(|| {
            self.total_entries += 1;
            (None, None)
        });
        if let Some(v) = advance {
            entry.0 = Some(v);
        }
        if let Some(v) = ink {
            entry.1 = Some(v);
        }
    }
}

struct PreviewMetrics {
    library: Arc<Mutex<FontLibrary>>,
    library_generation: Arc<AtomicU64>,
    encoding: TextEncoding,
    cache: Mutex<MetricsCache>,
}
impl PreviewMetrics {
    fn new(
        library: Arc<Mutex<FontLibrary>>,
        library_generation: Arc<AtomicU64>,
        encoding: TextEncoding,
    ) -> Self {
        let generation = library_generation.load(Ordering::Acquire);
        Self {
            library,
            library_generation,
            encoding,
            cache: Mutex::new(MetricsCache {
                generation,
                total_entries: 0,
                faces: Vec::new(),
            }),
        }
    }
    fn font(&self, face: &[u8], ch: char) -> Result<(Arc<FontVec>, bool), &'static str> {
        self.library
            .lock()
            .map_err(|_| "font library lock poisoned")
            .map(|mut library| {
                let (font, _, cacheable) = library.resolve_character(face, self.encoding, ch);
                (font, cacheable)
            })
    }
    fn cached_advance(&self, face: &[u8], code: u16, size: u8, generation: u64) -> Option<u32> {
        let mut cache = self.cache.lock().ok()?;
        if !cache.sync(generation) {
            return None;
        }
        cache.get(face, code, size).and_then(|(adv, _)| adv)
    }
    fn cached_ink(&self, face: &[u8], code: u16, size: u8, generation: u64) -> Option<u32> {
        let mut cache = self.cache.lock().ok()?;
        if !cache.sync(generation) {
            return None;
        }
        cache.get(face, code, size).and_then(|(_, ink)| ink)
    }
    fn store_metric(
        &self,
        face: &[u8],
        code: u16,
        size: u8,
        generation: u64,
        advance: Option<u32>,
        ink: Option<u32>,
    ) {
        if let Ok(mut cache) = self.cache.lock() {
            if self.library_generation.load(Ordering::Acquire) != generation {
                return;
            }
            if cache.sync(generation) {
                cache.insert(face, code, size, advance, ink);
            }
        }
    }
}
impl std::fmt::Debug for PreviewMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenType preview metrics")
    }
}
impl cmvs_core::render::message::GlyphMetrics for PreviewMetrics {
    fn display_face_name(&self, face: &[u8]) -> Option<Vec<u8>> {
        if !face.starts_with(b"CMVS-U-") && !face.starts_with(b"CMVS-R-") {
            return None;
        }
        // Missing mappings and names outside the game's character set still get
        // a readable label, without exposing a storage handle to the player.
        let name = self
            .library
            .lock()
            .ok()
            .and_then(|mut library| library.family_name(face, self.encoding).ok());
        Some(
            name.and_then(|name| {
                if name.chars().any(|ch| ch as u32 > 0xffff) {
                    return None;
                }
                let (bytes, _, bad) = codec(self.encoding).ok()?.encode(&name);
                (!bad).then(|| bytes.into_owned())
            })
            .unwrap_or_else(|| b"Selected font".to_vec()),
        )
    }

    fn advance_width(
        &self,
        face: &[u8],
        code: u16,
        size: u32,
        _bold: bool,
    ) -> Result<u32, &'static str> {
        if !(1..=128).contains(&size) {
            return Err("glyph size outside 1..128 preview range");
        }
        let generation = self.library_generation.load(Ordering::Acquire);
        let size_key = size as u8;
        if let Some(width) = self.cached_advance(face, code, size_key, generation) {
            return Ok(width);
        }
        let ch = character(self.encoding, code).map_err(|e| e.0)?;
        let (font, cacheable) = self.font(face, ch)?;
        let advance = font
            .as_scaled(em_scale(&font, size)?)
            .h_advance(font.glyph_id(ch));
        if !advance.is_finite() || advance < 0.0 || advance > u16::MAX as f32 {
            return Err("invalid proportional font advance");
        }
        let width = advance.round() as u32;
        if cacheable {
            self.store_metric(face, code, size_key, generation, Some(width), None);
        }
        Ok(width)
    }
    fn styled_ink_width(
        &self,
        face: &[u8],
        code: u16,
        size: u32,
        bold: bool,
    ) -> Result<u32, &'static str> {
        let width = self.ink_width(face, code, size)?;
        Ok(if bold && width != 0 {
            (width + 1).min(size)
        } else {
            width
        })
    }
    fn ink_width(&self, face: &[u8], code: u16, size: u32) -> Result<u32, &'static str> {
        if !(1..=128).contains(&size) {
            return Err("glyph size outside 1..128 preview range");
        }
        let generation = self.library_generation.load(Ordering::Acquire);
        let size_key = size as u8;
        if let Some(width) = self.cached_ink(face, code, size_key, generation) {
            return Ok(width);
        }
        let ch = character(self.encoding, code).map_err(|e| e.0)?;
        let (font, cacheable) = self.font(face, ch)?;
        let id = font.glyph_id(ch);
        let scale = em_scale(&font, size)?;
        let Some(outline) = font.outline_glyph(id.with_scale_and_position(scale, point(0.0, 0.0)))
        else {
            return if ch.is_whitespace() {
                if cacheable {
                    self.store_metric(face, code, size_key, generation, None, Some(0));
                }
                Ok(0)
            } else {
                Err("selected font lacks a supported outline")
            };
        };
        let bounds = outline.px_bounds();
        if !bounds.min.x.is_finite() || !bounds.max.x.is_finite() {
            return Err("nonfinite font metrics");
        }
        let width = if bounds.max.x > bounds.min.x {
            bounds.max.x.clamp(0.0, size as f32) as u32
        } else {
            0
        };
        if cacheable {
            self.store_metric(face, code, size_key, generation, None, Some(width));
        }
        Ok(width)
    }
}

// Keep backend codec selection here, outside core's dependency-free byte scanners.
// New core encodings must be explicitly supported before rendering their glyphs.
// Glyph codes and legacy font face names share this codec.
pub(crate) fn codec(encoding: TextEncoding) -> Result<&'static encoding_rs::Encoding, FormatError> {
    match encoding {
        TextEncoding::ShiftJis => Ok(encoding_rs::SHIFT_JIS),
        TextEncoding::Gbk => Ok(encoding_rs::GBK),
        TextEncoding::Utf8 => Ok(encoding_rs::UTF_8),
        _ => Err(FormatError("unsupported font text encoding")),
    }
}

/// Decodes a recorded glyph using the same rules as the font rasterizer.
pub fn character(encoding: TextEncoding, code: u16) -> Result<char, FormatError> {
    if encoding == TextEncoding::Utf8 {
        // UTF-8 glyph codes are Unicode scalar values (see TextEncoding).
        return char::from_u32(u32::from(code))
            .filter(|&ch| ch != '\0')
            .ok_or(FormatError("invalid UTF-8 glyph code"));
    }
    let pair = code.to_be_bytes();
    let bytes = if code <= 0x7f || (encoding == TextEncoding::ShiftJis && code >= 0xff80) {
        &pair[1..]
    } else {
        &pair[..]
    };
    let text = codec(encoding)?
        .decode_without_bom_handling_and_without_replacement(bytes)
        .ok_or(FormatError(match encoding {
            TextEncoding::ShiftJis => "invalid Shift-JIS glyph code",
            TextEncoding::Gbk => "invalid GBK glyph code",
            _ => "invalid encoded glyph code",
        }))?;
    let mut chars = text.chars();
    let ch = chars.next().ok_or(FormatError("empty glyph code"))?;
    if chars.next().is_some() || ch == '\0' {
        return Err(FormatError(
            "glyph code must decode to one non-NUL character",
        ));
    }
    Ok(ch)
}

fn rgb(color: u32) -> [u8; 3] {
    let [b, g, r, _] = color.to_le_bytes();
    [r, g, b]
}

// GGO_GRAY4_BITMAP coverage curve from 0x14006b4e0. Portable coverage
// is quantized to the native table's 17 levels; raster shapes remain backend-specific.
fn revise_alpha(alpha: u8) -> u8 {
    const TABLE: [u8; 17] = [
        0, 31, 60, 87, 112, 135, 156, 175, 192, 207, 220, 231, 240, 247, 252, 254, 255,
    ];
    TABLE[(usize::from(alpha) * 16 + 127) / 255]
}

/// Preview weight synthesis: extend ink by one pixel to the right before painting
/// gradients and outlines. This is not GDI's weight-600 rasterizer.
fn embolden(mask: &mut [u8], width: usize) {
    embolden_by(mask, width, 1);
}

fn embolden_by(mask: &mut [u8], width: usize, shift: usize) {
    for row in mask.chunks_exact_mut(width) {
        for x in (1..width).rev() {
            let start = x.saturating_sub(shift);
            let mut max_v = row[x];
            for &v in &row[start..x] {
                max_v = max_v.max(v);
            }
            row[x] = max_v;
        }
    }
}

/// 0x140059d20: signed 10-bit fixed-point color steps over the glyph's size.
/// Mode 1 is vertical, 2 horizontal, 3 diagonal (halve each axis step separately).
/// The final row/column stops one step before the second endpoint.
#[inline(always)]
fn gradient_color(colors: [u32; 2], mode: u32, size: usize, x: usize, y: usize) -> [u8; 3] {
    let first = rgb(colors[0]);
    if !matches!(mode, 1..=3) || colors[0] == colors[1] {
        return first;
    }
    let last = rgb(colors[1]);
    std::array::from_fn(|c| {
        let base = i32::from(first[c]) << 10;
        let step = ((i32::from(last[c]) << 10) - base) / size as i32;
        let offset = match mode {
            1 => step * y as i32,
            2 => step * x as i32,
            3 => (step / 2) * (x + y) as i32,
            _ => 0,
        };
        ((base + offset) >> 10) as u8
    })
}

/// Composite one straight-alpha foreground/outline pixel pair, bit-identical to the
/// general formula while skipping divisions on empty, opaque, and pure-outline pixels.
#[inline(always)]
fn composite_glyph_pixel(fg: [u8; 3], bg: [u8; 3], a: u8, b: u8) -> [u8; 4] {
    if a == 255 {
        return [fg[0], fg[1], fg[2], 255];
    }
    if a == 0 {
        return if b == 0 {
            [0, 0, 0, 0]
        } else {
            [bg[0], bg[1], bg[2], b]
        };
    }
    let a32 = u32::from(a);
    if b == 0 {
        return [fg[0], fg[1], fg[2], a];
    }
    let behind = (u32::from(b) * (255 - a32) + 127) / 255;
    let alpha = a32 + behind;
    if behind == 0 {
        return [fg[0], fg[1], fg[2], a];
    }
    let half = alpha / 2;
    [
        ((u32::from(fg[0]) * a32 + u32::from(bg[0]) * behind + half) / alpha) as u8,
        ((u32::from(fg[1]) * a32 + u32::from(bg[1]) * behind + half) / alpha) as u8,
        ((u32::from(fg[2]) * a32 + u32::from(bg[2]) * behind + half) / alpha) as u8,
        alpha as u8,
    ]
}

struct GlyphStyle {
    colors: [u32; 2],
    gradient: u32,
    bg: [u8; 3],
}

/// Composite a mask + dilation pair into RGBA using precomputed 1D coordinate maps.
fn composite_glyph_grid(
    mask: &[u8],
    dilation: &[u8],
    width: usize,
    logical_size: usize,
    x_map: &[usize],
    y_map: &[usize],
    style: GlyphStyle,
) -> Vec<u8> {
    let GlyphStyle {
        colors,
        gradient,
        bg,
    } = style;
    let mut pixels = vec![0u8; mask.len() * 4];
    let solid = !matches!(gradient, 1..=3) || colors[0] == colors[1];
    let solid_fg = rgb(colors[0]);
    let horiz_fg: Vec<[u8; 3]> = if !solid && gradient == 2 {
        x_map
            .iter()
            .map(|&gx| gradient_color(colors, 2, logical_size, gx, 0))
            .collect()
    } else {
        Vec::new()
    };

    for (row_idx, &gy) in y_map.iter().enumerate() {
        let row_start = row_idx * width;
        let m_row = &mask[row_start..row_start + width];
        let d_row = &dilation[row_start..row_start + width];
        let out_row = &mut pixels[row_start * 4..(row_start + width) * 4];
        let out_px = out_row.as_chunks_mut::<4>().0;

        if solid || gradient == 1 {
            let fg = if solid {
                solid_fg
            } else {
                gradient_color(colors, 1, logical_size, 0, gy)
            };
            for ((dst, &a), &b) in out_px.iter_mut().zip(m_row).zip(d_row) {
                if (a | b) == 0 {
                    continue;
                }
                *dst = composite_glyph_pixel(fg, bg, a, b);
            }
        } else if gradient == 2 {
            for (((dst, &a), &b), &fg) in out_px.iter_mut().zip(m_row).zip(d_row).zip(&horiz_fg) {
                if (a | b) == 0 {
                    continue;
                }
                *dst = composite_glyph_pixel(fg, bg, a, b);
            }
        } else {
            for (((dst, &a), &b), &gx) in out_px.iter_mut().zip(m_row).zip(d_row).zip(x_map) {
                if (a | b) == 0 {
                    continue;
                }
                let fg = gradient_color(colors, gradient, logical_size, gx, gy);
                *dst = composite_glyph_pixel(fg, bg, a, b);
            }
        }
    }
    pixels
}

/// Computes the mask height (at least `width`) needed so descenders and their bottom
/// outline dilation fit without clipping, leaving one transparent edge row when expanded.
fn descender_height(width: usize, ink_bottom: i32, outline_margin: usize) -> usize {
    let needed = (ink_bottom.max(0) as usize).saturating_add(outline_margin);
    if needed > width {
        needed.saturating_add(1)
    } else {
        width
    }
}

/// Straight-alpha foreground over a dilation outline. Glyph shapes/baselines and
/// outline compositing follow this preview backend, not Windows GDI hinting.
fn paint(
    mask: &[u8],
    width: usize,
    height: usize,
    colors: [u32; 2],
    gradient: u32,
    outline: [u32; 2],
    offset_shadow: bool,
) -> Result<RgbaImage, FormatError> {
    let radius = match outline[0] {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => return Err(FormatError("unsupported glyph outline mode")),
    };
    let mut dilation = vec![0u8; mask.len()];
    if radius != 0 && offset_shadow {
        // CVNS draws the same bitmap shifted one pixel down and right for the shadow.
        for y in 1..height {
            let row = (y - 1) * width;
            dilation[y * width + 1..(y + 1) * width].copy_from_slice(&mask[row..row + width - 1]);
        }
    } else if radius != 0 {
        // Separable 1D horizontal + vertical max dilation is bit-identical to square max.
        let mut horiz = vec![0u8; mask.len()];
        for y in 0..height {
            let row = &mask[y * width..(y + 1) * width];
            let dst = &mut horiz[y * width..(y + 1) * width];
            for (x, slot) in dst.iter_mut().enumerate() {
                let lo = x.saturating_sub(radius);
                let hi = (x + radius).min(width - 1);
                let mut best = 0u8;
                for &v in &row[lo..=hi] {
                    best = best.max(v);
                }
                *slot = best;
            }
        }
        for y in 0..height {
            let lo = y.saturating_sub(radius);
            let hi = (y + radius).min(height - 1);
            let dst = &mut dilation[y * width..(y + 1) * width];
            dst.copy_from_slice(&horiz[lo * width..(lo + 1) * width]);
            for yy in (lo + 1)..=hi {
                let src = &horiz[yy * width..(yy + 1) * width];
                for (d, &s) in dst.iter_mut().zip(src) {
                    *d = (*d).max(s);
                }
            }
        }
    }
    let size = width - 4;
    let bg = rgb(outline[1]);
    // The mask has two padding pixels on every side; height may expand downward for
    // descenders. Clamp overhanging coordinates to the nominal GDI color grid.
    let x_map: Vec<usize> = (0..width)
        .map(|i| i.saturating_sub(2).min(size - 1))
        .collect();
    let y_map: Vec<usize> = (0..height)
        .map(|i| i.saturating_sub(2).min(size - 1))
        .collect();
    let pixels = composite_glyph_grid(
        mask,
        &dilation,
        width,
        size,
        &x_map,
        &y_map,
        GlyphStyle {
            colors,
            gradient,
            bg,
        },
    );
    RgbaImage::new(width as u32, height as u32, pixels)
}

/// High-DPI variant of [`paint`]: scales outline radius with circular dilation and maps
/// gradient coordinates back to the logical glyph grid.
#[allow(clippy::too_many_arguments)]
fn paint_scaled(
    mask: &[u8],
    width: usize,
    height: usize,
    logical_size: usize,
    exact_scale: f32,
    colors: [u32; 2],
    gradient: u32,
    outline: [u32; 2],
) -> Result<RgbaImage, FormatError> {
    let radius = match outline[0] {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => return Err(FormatError("unsupported glyph outline mode")),
    };
    let mut dilation = vec![0u8; mask.len()];
    if radius != 0 {
        let r_f = radius as f32 * exact_scale;
        let r_ceil = r_f.ceil() as usize;
        let r2 = (r_f + 0.35) * (r_f + 0.35);
        // Exact horizontal half-span for each vertical distance `dy in 0..=r_ceil`.
        let mut max_r = 0usize;
        let half_spans: Vec<Option<usize>> = (0..=r_ceil)
            .map(|ady| {
                let dy = ady as f32;
                if dy * dy > r2 {
                    return None;
                }
                let mut max_dx = 0usize;
                for dx in 1..=r_ceil {
                    let df = dx as f32;
                    if df * df + dy * dy <= r2 {
                        max_dx = dx;
                    }
                }
                max_r = max_r.max(max_dx);
                Some(max_dx)
            })
            .collect();
        // Reuse a tiny `(max_r + 1) * width` L1-resident ring to compute exact 1D
        // horizontal max dilation `h[k][x] = max_{dx in -k..=k} m_row[x + dx]` via
        // contiguous vectorizable slice passes, then scatter row-wise into `dilation`.
        let mut horiz = vec![0u8; (max_r + 1) * width];
        for y in 0..height {
            let m_row = &mask[y * width..(y + 1) * width];
            if !m_row.iter().any(|&v| v != 0) {
                continue;
            }
            horiz[..width].copy_from_slice(m_row);
            for k in 1..=max_r {
                let (prev_all, rest) = horiz.split_at_mut(k * width);
                let prev = &prev_all[(k - 1) * width..k * width];
                let cur = &mut rest[..width];
                cur.copy_from_slice(prev);
                if k < width {
                    for (dst, &src) in cur[k..].iter_mut().zip(&m_row[..width - k]) {
                        *dst = (*dst).max(src);
                    }
                    for (dst, &src) in cur[..width - k].iter_mut().zip(&m_row[k..]) {
                        *dst = (*dst).max(src);
                    }
                }
            }
            let yy_lo = y.saturating_sub(r_ceil);
            let yy_hi = (y + r_ceil).min(height - 1);
            for yy in yy_lo..=yy_hi {
                let Some(max_dx) = half_spans[yy.abs_diff(y)] else {
                    continue;
                };
                let src_h = &horiz[max_dx * width..(max_dx + 1) * width];
                let d_row = &mut dilation[yy * width..(yy + 1) * width];
                for (d, &s) in d_row.iter_mut().zip(src_h) {
                    *d = (*d).max(s);
                }
            }
        }
    }
    let pad = 2.0 * exact_scale;
    let bg = rgb(outline[1]);
    let map_axis = |len: usize| -> Vec<usize> {
        (0..len)
            .map(|i| {
                (((i as f32 - pad) / exact_scale).floor().max(0.0) as usize).min(logical_size - 1)
            })
            .collect()
    };
    let x_map = map_axis(width);
    let y_map = map_axis(height);
    let pixels = composite_glyph_grid(
        mask,
        &dilation,
        width,
        logical_size,
        &x_map,
        &y_map,
        GlyphStyle {
            colors,
            gradient,
            bg,
        },
    );
    RgbaImage::new(width as u32, height as u32, pixels)
}

impl FontRenderer {
    pub fn read(path: &Path, face: u32) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_FONT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(Self::from_bytes(bytes, face)?)
    }
    pub fn from_bytes(bytes: Vec<u8>, face: u32) -> Result<Self, FormatError> {
        if bytes.len() > MAX_FONT_BYTES {
            return Err(FormatError("font exceeds 256 MiB limit"));
        }
        let font = FontVec::try_from_vec_and_index(bytes, face)
            .map_err(|_| FormatError("invalid OpenType font or collection face index"))?;
        let (cap, bytes) = Self::cache_limits(1.0);
        Ok(Self {
            encoding: TextEncoding::default(),
            library: Arc::new(Mutex::new(FontLibrary::new(Arc::new(font)))),
            library_generation: Arc::new(AtomicU64::new(0)),
            cached_generation: 0,
            raster_scale: 1.0,
            cache: GlyphCache::with_limits(cap, bytes),
            scene_cache: None,
            scene_used_transient_fallback: false,
            #[cfg(test)]
            scene_cache_hits: 0,
            #[cfg(test)]
            glyph_build_calls: 0,
        })
    }
    /// Adds a font for characters the selected face and the default font lack.
    pub fn add_fallback(&self, bytes: Vec<u8>, face: u32) -> Result<(), FormatError> {
        if bytes.len() > MAX_FONT_BYTES {
            return Err(FormatError("font exceeds 256 MiB limit"));
        }
        let font = FontVec::try_from_vec_and_index(bytes, face)
            .map_err(|_| FormatError("invalid OpenType font or collection face index"))?;
        self.library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?
            .add_fallback(Arc::new(font));
        self.library_generation.fetch_add(1, Ordering::Release);
        Ok(())
    }
    /// Cache entry and byte limits scaled to the current rasterization density.
    /// Keeps the historical 512-entry / 9 MiB budget at 1x while scaling capacity
    /// and memory for high-DPI (`> 1x`) rendering where each glyph uses `scale^2` bytes.
    fn cache_limits(scale: f32) -> (usize, usize) {
        if scale <= 1.0 {
            (512, 9 * 1024 * 1024)
        } else {
            let byte_limit =
                ((9.0 * 1024.0 * 1024.0) * scale * scale).min(36.0 * 1024.0 * 1024.0) as usize;
            (1024, byte_limit)
        }
    }
    /// Uses `library` (sharing its explicit default font) for every face.
    pub fn with_library(library: FontLibrary) -> Self {
        let (cap, bytes) = Self::cache_limits(1.0);
        Self {
            encoding: TextEncoding::default(),
            library: Arc::new(Mutex::new(library)),
            library_generation: Arc::new(AtomicU64::new(0)),
            cached_generation: 0,
            raster_scale: 1.0,
            cache: GlyphCache::with_limits(cap, bytes),
            scene_cache: None,
            scene_used_transient_fallback: false,
            #[cfg(test)]
            scene_cache_hits: 0,
            #[cfg(test)]
            glyph_build_calls: 0,
        }
    }
    /// Select the game text encoding before installing this renderer's metrics.
    /// It applies to glyph codes and to legacy font face names of this renderer
    /// only; clones sharing the font library keep their own encoding. Changing it
    /// discards cached glyph images; existing metrics retain their encoding.
    pub fn with_text_encoding(mut self, encoding: TextEncoding) -> Self {
        self.encoding = encoding;
        self.cached_generation = self.library_generation.load(Ordering::Acquire);
        let (cap, bytes) = Self::cache_limits(self.raster_scale);
        self.cache = GlyphCache::with_limits(cap, bytes);
        self.scene_cache = None;
        self
    }
    /// Sets the vector glyph rasterization density (clamped to `1.0..=4.0`, quantized
    /// to quarter-steps) for high-resolution GPU compositing. Layout metrics remain at 1x.
    pub fn set_raster_scale(&mut self, scale: f32) {
        let clamped = if scale.is_finite() {
            scale.clamp(1.0, 4.0)
        } else {
            1.0
        };
        let quantized = (clamped * 4.0).round() / 4.0;
        if quantized.to_bits() != self.raster_scale.to_bits() {
            self.raster_scale = quantized;
            let (cap, bytes) = Self::cache_limits(quantized);
            self.cache.set_limits(cap, bytes);
            self.scene_cache = None;
        }
    }
    pub fn raster_scale(&self) -> f32 {
        self.raster_scale
    }
    fn sync_library_generation(&mut self) {
        let generation = self.library_generation.load(Ordering::Acquire);
        if self.cached_generation != generation {
            self.cached_generation = generation;
            let (cap, bytes) = Self::cache_limits(self.raster_scale);
            self.cache = GlyphCache::with_limits(cap, bytes);
            self.scene_cache = None;
        }
    }
    /// Matches this renderer's fonts; OpenType ink bounds replace GDI's
    /// device metrics. Whitespace deterministically has zero ink extent.
    pub fn metrics(&self) -> Box<dyn cmvs_core::render::message::GlyphMetrics> {
        Box::new(PreviewMetrics::new(
            Arc::clone(&self.library),
            Arc::clone(&self.library_generation),
            self.encoding,
        ))
    }
    /// Whether a face in the game encoding resolves to a font (startup check).
    pub fn has_face(&self, face: &[u8]) -> bool {
        self.library
            .lock()
            .is_ok_and(|mut library| library.contains(face, self.encoding))
    }
    pub fn set_user_directory(&self, directory: &Path) -> Result<(), FormatError> {
        self.library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?
            .set_user_directory(directory);
        self.library_generation.fetch_add(1, Ordering::Release);
        Ok(())
    }
    pub fn family_name(&self, face: &[u8]) -> Result<String, FormatError> {
        self.library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?
            .family_name(face, self.encoding)
    }
    /// Binds a save's font reference. An unavailable file uses the default font
    /// while preserving the reference for a later session.
    pub fn bind_face_reference(
        &self,
        key: Vec<u8>,
        name: String,
        source: Option<(PathBuf, u32)>,
    ) -> Result<(), FormatError> {
        self.library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?
            .bind_face_reference(key, name, source);
        self.library_generation.fetch_add(1, Ordering::Release);
        Ok(())
    }
    pub fn select_unicode_face(&self, name: &str) -> Result<Vec<u8>, FormatError> {
        let mut library = self
            .library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?;
        let face = library.register_unicode(name)?;
        library.face(&face, self.encoding)?;
        self.library_generation.fetch_add(1, Ordering::Release);
        Ok(face)
    }
    pub fn import_font(
        &self,
        path: &Path,
        index: u32,
    ) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_FONT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        // An imported font is named in the game's face field only when it fits there.
        let encoder = codec(self.encoding)?;
        let name = crate::font_library::family_names(path)?
            .into_iter()
            .find(|(face, _)| *face == index)
            .and_then(|(_, names)| {
                names.into_iter().find_map(|name| {
                    if name.chars().any(char::is_control) {
                        return None;
                    }
                    let (encoded, _, unmappable) = encoder.encode(&name);
                    (!unmappable
                        && !encoded.is_empty()
                        && encoded.len() <= 31
                        && !encoded.contains(&0)
                        && !encoded.starts_with(b"CMVS-F-")
                        && !encoded.starts_with(b"CMVS-U-"))
                    .then(|| encoded.into_owned())
                })
            });
        let mut library = self
            .library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?;
        let key = library.import_file(bytes, index)?;
        let out = if let Some(name) = name {
            library.name_imported_font(&name, &key)?;
            name
        } else {
            key
        };
        self.library_generation.fetch_add(1, Ordering::Release);
        Ok(out)
    }
    fn glyph(
        &mut self,
        glyph: &RecordedGlyph,
        external: Option<&GlyphMask>,
        raster_scale: f32,
    ) -> Result<RgbaImage, FormatError> {
        self.sync_library_generation();
        if !(1..=128).contains(&glyph.size) {
            return Err(FormatError("glyph size outside 1..128 preview range"));
        }
        if glyph.gradient > 3 {
            return Err(FormatError("unsupported glyph gradient mode"));
        }
        if glyph.outline[0] > 2 {
            return Err(FormatError("unsupported glyph outline mode"));
        }
        let scale = if external.is_some() || raster_scale <= 1.0 {
            1.0
        } else {
            raster_scale
        };
        let scale_key = (scale * 100.0).round() as u32;
        let key = [
            u32::from(glyph.code),
            glyph.size,
            glyph.colors[0],
            glyph.colors[1],
            glyph.gradient,
            glyph.outline[0],
            glyph.outline[1],
            u32::from(glyph.bold),
            u32::from(glyph.revision_alpha),
            scale_key,
        ];
        let key = (
            glyph.face.clone(),
            key,
            external.map(GlyphMask::content_digest),
        );
        if let Some(image) = self.cache.get(&key) {
            return Ok(image.clone());
        }
        let size = glyph.size as usize;
        let logical_side = size + 4;
        let (image, cacheable) = if scale > 1.0 {
            let width = ((logical_side as f32) * scale).round() as usize;
            let exact_scale = width as f32 / logical_side as f32;
            let (mask, height, cacheable) = self.outline_mask_scaled(glyph, width, exact_scale)?;
            let image = paint_scaled(
                &mask,
                width,
                height,
                size,
                exact_scale,
                glyph.colors,
                glyph.gradient,
                glyph.outline,
            )?;
            (image, cacheable)
        } else {
            let width = logical_side;
            let (mask, height, cacheable) = if let Some(external) = external {
                let mut mask = vec![0u8; width * width];
                let coverage = external.coverage();
                if coverage.len() != size * size {
                    return Err(FormatError("bitmap glyph coverage does not match its size"));
                }
                for (y, row) in coverage.chunks_exact(size).enumerate() {
                    let start = (y + 2) * width + 2;
                    mask[start..start + size].copy_from_slice(row);
                }
                (mask, width, true)
            } else {
                self.outline_mask(glyph, width)?
            };
            let image = paint(
                &mask,
                width,
                height,
                glyph.colors,
                glyph.gradient,
                glyph.outline,
                external.is_some(),
            )?;
            (image, cacheable)
        };
        if cacheable {
            self.cache.insert(key, image.clone());
        } else {
            self.scene_used_transient_fallback = true;
        }
        Ok(image)
    }

    fn outline_mask_scaled(
        &self,
        glyph: &RecordedGlyph,
        width: usize,
        exact_scale: f32,
    ) -> Result<(Vec<u8>, usize, bool), FormatError> {
        let ch = character(self.encoding, glyph.code)?;
        let (font, primary, cacheable) = self
            .library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?
            .resolve_character(&glyph.face, self.encoding, ch);
        let id = font.glyph_id(ch);
        let size_px = glyph.size as f32 * exact_scale;
        let pad = 2.0 * exact_scale;
        let scale = em_scale_f32(&font, size_px).map_err(FormatError)?;
        let baseline = em_baseline_f32(&primary, size_px)
            .or_else(|_| em_baseline_f32(&font, size_px))
            .map_err(FormatError)?;
        let (mut mask, height) = if let Some(outline) =
            font.outline_glyph(id.with_scale_and_position(scale, point(pad, pad + baseline)))
        {
            let bounds = outline.px_bounds();
            let cap = size_px * 4.0 + 16.0 * exact_scale;
            if ![bounds.min.x, bounds.min.y, bounds.max.x, bounds.max.y]
                .iter()
                .all(|v| v.is_finite() && v.abs() <= cap)
            {
                return Err(FormatError("glyph outline exceeds preview bounds"));
            }
            let min_x = bounds.min.x.floor() as i32;
            let min_y = bounds.min.y.floor() as i32;
            let ink_bottom = min_y + (bounds.max.y - bounds.min.y).ceil().max(0.0) as i32;
            let outline_margin = if glyph.outline[0] == 0 {
                0
            } else {
                (glyph.outline[0] as f32 * exact_scale + 0.35).floor() as usize
            };
            let height = descender_height(width, ink_bottom, outline_margin);
            let mut mask = vec![0u8; width * height];
            outline.draw(|x, y, coverage| {
                let x = x as i32 + min_x;
                let y = y as i32 + min_y;
                if x >= 0 && y >= 0 && x < width as i32 && y < height as i32 {
                    mask[y as usize * width + x as usize] =
                        (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            });
            (mask, height)
        } else if !ch.is_whitespace() {
            return Err(FormatError(
                "selected font lacks a supported outline for a character",
            ));
        } else {
            (vec![0u8; width * width], width)
        };
        if glyph.revision_alpha {
            for alpha in mask.iter_mut() {
                *alpha = revise_alpha(*alpha);
            }
        }
        if glyph.bold {
            embolden_by(&mut mask, width, exact_scale.round().max(1.0) as usize);
        }
        Ok((mask, height, cacheable))
    }

    fn outline_mask(
        &self,
        glyph: &RecordedGlyph,
        width: usize,
    ) -> Result<(Vec<u8>, usize, bool), FormatError> {
        let ch = character(self.encoding, glyph.code)?;
        let (font, primary, cacheable) = self
            .library
            .lock()
            .map_err(|_| FormatError("font library lock poisoned"))?
            .resolve_character(&glyph.face, self.encoding, ch);
        let id = font.glyph_id(ch);
        let scale = em_scale(&font, glyph.size).map_err(FormatError)?;
        let baseline = em_baseline(&primary, glyph.size)
            .or_else(|_| em_baseline(&font, glyph.size))
            .map_err(FormatError)?;
        let (mut mask, height) = if let Some(outline) =
            font.outline_glyph(id.with_scale_and_position(scale, point(0.0, baseline)))
        {
            let bounds = outline.px_bounds();
            let cap = glyph.size as f32 * 4.0 + 16.0;
            if ![bounds.min.x, bounds.min.y, bounds.max.x, bounds.max.y]
                .iter()
                .all(|v| v.is_finite() && v.abs() <= cap)
            {
                return Err(FormatError("glyph outline exceeds preview bounds"));
            }
            let min_x = bounds.min.x.floor() as i32 + 2;
            let min_y = bounds.min.y.floor() as i32 + 2;
            let ink_bottom = min_y + (bounds.max.y - bounds.min.y).ceil().max(0.0) as i32;
            let height = descender_height(width, ink_bottom, glyph.outline[0] as usize);
            let mut mask = vec![0u8; width * height];
            outline.draw(|x, y, coverage| {
                let x = x as i32 + min_x;
                let y = y as i32 + min_y;
                if x >= 0 && y >= 0 && x < width as i32 && y < height as i32 {
                    mask[y as usize * width + x as usize] =
                        (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            });
            (mask, height)
        } else if !ch.is_whitespace() {
            return Err(FormatError(
                "selected font lacks a supported outline for a character",
            ));
        } else {
            (vec![0u8; width * width], width)
        };
        if glyph.revision_alpha {
            for alpha in mask.iter_mut() {
                *alpha = revise_alpha(*alpha);
            }
        }
        if glyph.bold {
            embolden(&mut mask, width);
        }
        Ok((mask, height, cacheable))
    }

    /// Adds glyph images and visible message-window objects to the core's layer queue.
    /// Text coordinates match the logical device canvas; scales must be finite and nonnegative.
    pub fn render(
        &mut self,
        scene: &SceneHost,
        cameras: &CameraHost,
        messages: &MessageHost,
    ) -> Result<RgbaImage, FormatError> {
        let saved = self.raster_scale;
        self.set_raster_scale(1.0);
        let result = self
            .compose(scene, cameras, messages)
            .and_then(|c| c.prepare()?.render_cpu());
        self.set_raster_scale(saved);
        result
    }

    /// Combine scene state, rasterized glyphs and visible message windows.
    /// Prepare the returned composition for either CPU or GPU rendering.
    pub fn compose<'a>(
        &mut self,
        scene: &'a SceneHost,
        cameras: &'a CameraHost,
        messages: &'a MessageHost,
    ) -> Result<SceneComposition<'a>, FormatError> {
        Ok(SceneComposition {
            scene,
            cameras,
            messages,
            glyphs: self.prepare_objects_shared(messages)?,
        })
    }

    /// Builds shared glyph objects without cloning cached `SceneObject` entries on hit or miss.
    pub fn prepare_objects_shared(
        &mut self,
        messages: &MessageHost,
    ) -> Result<Arc<[SceneObject]>, FormatError> {
        self.sync_library_generation();
        let fingerprint = self.glyph_scene_fingerprint(messages);
        if let (Some(fp), Some(cached)) = (fingerprint, self.scene_cache.as_ref())
            && cached.fingerprint == fp
        {
            #[cfg(test)]
            {
                self.scene_cache_hits += 1;
            }
            return Ok(Arc::clone(&cached.objects));
        }
        #[cfg(test)]
        {
            self.glyph_build_calls += 1;
        }
        self.scene_used_transient_fallback = false;
        let objects: Arc<[SceneObject]> = Arc::from(messages.build_glyph_objects(self)?);
        if let Some(fingerprint) = fingerprint
            && !self.scene_used_transient_fallback
        {
            self.scene_cache = Some(CachedGlyphScene {
                fingerprint,
                objects: Arc::clone(&objects),
            });
        }
        Ok(objects)
    }

    /// Builds glyph objects without compositing a frame.
    /// Visible message windows must also be passed to the shared scene queue.
    /// Prefer [`Self::compose`] when preparing a complete game scene.
    pub fn prepare_objects(
        &mut self,
        messages: &MessageHost,
    ) -> Result<Vec<SceneObject>, FormatError> {
        Ok(self.prepare_objects_shared(messages)?.to_vec())
    }

    fn glyph_scene_fingerprint(&self, messages: &MessageHost) -> Option<u128> {
        let mut h = GlyphSceneHasher::new();
        let is_cvns = messages.cvns().is_some();
        let effective_scale = if is_cvns { 1.0f32 } else { self.raster_scale };
        (
            self.encoding,
            self.library_generation.load(Ordering::Acquire),
            effective_scale.to_bits(),
            is_cvns,
            messages.screen_size(),
            messages.allows_logical_text_scale(),
        )
            .hash(&mut h);

        let mut visible_glyphs = 0usize;
        for slot in 0..TEXT_OBJECTS {
            let Some(text) = messages
                .text(slot)
                .filter(|t| t.visible && !t.glyphs.is_empty())
            else {
                continue;
            };
            let scale = f32::from_bits(text.scale_bits);
            if !scale.is_finite() || scale < 0.0 {
                return None;
            }
            (
                0x11u8,
                slot as u8,
                text.scale_bits,
                text.logical_size,
                text.position,
                text.layer,
            )
                .hash(&mut h);
            for glyph in text.glyphs.iter().filter(|g| g.shown && g.opacity != 0) {
                visible_glyphs += 1;
                if visible_glyphs > 512 {
                    return None;
                }
                (
                    0x12u8,
                    glyph.face.as_ref(),
                    glyph.bold,
                    glyph.revision_alpha,
                    glyph.code,
                    glyph.position,
                    glyph.size,
                    glyph.colors,
                    glyph.gradient,
                    glyph.outline,
                    glyph.opacity,
                    glyph.reveal_width,
                )
                    .hash(&mut h);
                if let Some(mask) = messages.glyph_mask(glyph) {
                    (0x13u8, mask.content_digest()).hash(&mut h);
                }
            }
            0x1fu8.hash(&mut h);
        }

        for slot in 0..AUXILIARY_TEXTS {
            let Some(group) = messages.auxiliary_text(slot) else {
                continue;
            };
            let mut attached = group.attached_glyphs().peekable();
            if attached.peek().is_none() {
                continue;
            }
            let Ok(origin) = group.glyph_origin() else {
                return None;
            };
            let texture_mode = group
                .object
                .draw
                .as_ref()
                .map_or(0, |draw| draw.texture_mode);
            (0x21u8, slot as u8, origin, texture_mode).hash(&mut h);
            match &group.secondary_image {
                None => 0u8.hash(&mut h),
                Some(img) => (
                    1u8,
                    img.filter,
                    img.name.as_slice(),
                    img.pixels.cache_key(),
                    img.alpha,
                    img.surface,
                )
                    .hash(&mut h),
            }
            for glyph in attached {
                (
                    0x22u8,
                    glyph.face.as_ref(),
                    glyph.revision_alpha,
                    glyph.code,
                    glyph.position,
                    glyph.size,
                    glyph.colors,
                    glyph.gradient,
                    glyph.outline,
                    glyph.layer,
                )
                    .hash(&mut h);
            }
            0x2fu8.hash(&mut h);
        }

        Some(h.finish128())
    }
}

impl GlyphRasterizer for FontRenderer {
    fn rasterize_glyph(&mut self, glyph: &RecordedGlyph) -> Result<RgbaImage, FormatError> {
        let scale = self.raster_scale;
        self.glyph(glyph, None, scale)
    }

    fn rasterize_glyph_unscaled(
        &mut self,
        glyph: &RecordedGlyph,
    ) -> Result<RgbaImage, FormatError> {
        self.glyph(glyph, None, 1.0)
    }

    fn rasterize_bitmap_glyph(
        &mut self,
        glyph: &RecordedGlyph,
        mask: &GlyphMask,
    ) -> Result<RgbaImage, FormatError> {
        self.glyph(glyph, Some(mask), 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires CMVS_FONT_PATH; external font"]
    fn display_names_resolve_handles_in_the_game_encoding() {
        let path = std::env::var_os("CMVS_FONT_PATH").expect("CMVS_FONT_PATH");
        let default = FontRenderer::read(Path::new(&path), 0).unwrap();
        let shared = default.library.clone();
        let mut library = shared.lock().unwrap();
        let handle = library.register_unicode("Noto Sans CJK JP").unwrap();
        let chinese = library.register_unicode("黑体").unwrap();
        let unsupported = library.register_unicode("😀").unwrap();
        drop(library);
        let library = shared;
        use cmvs_core::render::message::GlyphMetrics;
        let metrics = PreviewMetrics::new(
            library.clone(),
            Arc::clone(&default.library_generation),
            TextEncoding::Gbk,
        );
        assert_eq!(
            metrics.display_face_name(&handle).unwrap(),
            b"Noto Sans CJK JP"
        );
        assert_eq!(
            metrics.display_face_name(&chinese).unwrap(),
            encoding_rs::GBK.encode("黑体").0.as_ref()
        );
        assert_eq!(
            metrics.display_face_name(&unsupported).unwrap(),
            b"Selected font"
        );
        assert!(metrics.display_face_name(b"SimHei").is_none());
        let utf8 = PreviewMetrics::new(
            library,
            Arc::clone(&default.library_generation),
            TextEncoding::Utf8,
        );
        assert_eq!(utf8.display_face_name(&chinese).unwrap(), "黑体".as_bytes());
    }

    fn recorded_glyph(code: u16) -> RecordedGlyph {
        RecordedGlyph {
            snapshot_indices: None,
            face: Arc::from(cmvs_core::host::settings::DEFAULT_FONT_FACE),
            bold: false,
            revision_alpha: false,
            code,
            position: [0, 0],
            size: 27,
            colors: [0xffffff; 2],
            gradient: 0,
            outline: [0, 0],
            delay_ms: 0,
            elapsed_ms: 0,
            duration_ms: 0,
            active: false,
            shown: true,
            opacity: 255,
            reveal_mode: 0,
            reveal_width: 31,
        }
    }

    #[test]
    #[ignore = "requires CMVS_FONT_PATH; external font"]
    fn clones_keep_their_own_face_encoding() {
        let path = std::env::var_os("CMVS_FONT_PATH").expect("CMVS_FONT_PATH");
        let sjis = FontRenderer::read(Path::new(&path), 0).unwrap();
        let gbk = sjis.clone().with_text_encoding(TextEncoding::Gbk);
        let name = encoding_rs::GBK.encode("黑体").0;
        assert_eq!(gbk.family_name(&name).unwrap(), "黑体");
        assert_ne!(sjis.family_name(&name).ok().as_deref(), Some("黑体"));
        let meiryo = encoding_rs::SHIFT_JIS.encode("メイリオ").0;
        assert_eq!(sjis.family_name(&meiryo).unwrap(), "メイリオ");
    }

    #[test]
    #[ignore = "requires CMVS_FONT_PATH; synthetic glyphs and external font"]
    fn bold_glyph_uses_a_distinct_cache_entry_and_increases_ink() {
        let path = std::env::var_os("CMVS_FONT_PATH").expect("CMVS_FONT_PATH");
        let mut font = FontRenderer::read(Path::new(&path), 0).unwrap();
        let mut glyph = recorded_glyph(0x82a0);
        let normal = font.rasterize_glyph(&glyph).unwrap();
        glyph.bold = true;
        let bold = font.rasterize_glyph(&glyph).unwrap();
        let ink = |image: &RgbaImage| {
            image
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u64::from(p[3]))
                .sum::<u64>()
        };
        assert!(ink(&bold) > ink(&normal));
        for (before, after) in normal
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(bold.pixels().as_chunks::<4>().0.iter())
        {
            assert!(after[3] >= before[3]);
        }
        glyph.revision_alpha = true;
        let revised = font.rasterize_glyph(&glyph).unwrap();
        assert!(ink(&revised) > ink(&bold));
        glyph.revision_alpha = false;
        assert_eq!(font.rasterize_glyph(&glyph).unwrap(), bold);
        glyph.bold = false;
        assert_eq!(font.rasterize_glyph(&glyph).unwrap(), normal);
        assert_eq!(font.cache.len(), 3);
        let metrics = font.metrics();
        let face = cmvs_core::host::settings::DEFAULT_FONT_FACE;
        let width = metrics.ink_width(face, 65, 27).unwrap();
        assert_eq!(
            metrics.styled_ink_width(face, 65, 27, true).unwrap(),
            (width + 1).min(27)
        );
        assert_eq!(metrics.styled_ink_width(face, 32, 27, true).unwrap(), 0);
        // An unavailable selected face must use the same fallback for measuring
        // and painting, including glyphs already cached under the default face.
        glyph.face = Arc::from(&b"CMVS unavailable regression font"[..]);
        assert_eq!(font.rasterize_glyph(&glyph).unwrap(), normal);
        assert_eq!(
            metrics.ink_width(&glyph.face, glyph.code, glyph.size),
            metrics.ink_width(face, glyph.code, glyph.size)
        );
        // Keep one style hot while more than a cacheful of other colors is painted.
        // Sharing its original pixel allocation proves it was not rasterized again.
        let hot = font.rasterize_glyph(&glyph).unwrap();
        for color in 0..1024 {
            glyph.colors = [color; 2];
            font.rasterize_glyph(&glyph).unwrap();
            glyph.colors = [0xffffff; 2];
            let hit = font.rasterize_glyph(&glyph).unwrap();
            assert!(std::ptr::eq(hit.pixels(), hot.pixels()));
        }
        assert_eq!(font.cache.len(), 512);
    }

    #[test]
    #[ignore = "requires CMVS_FONT_PATH; synthetic full page and external font"]
    fn repeated_full_page_reuses_styled_glyph_pixels() {
        let path = std::env::var_os("CMVS_FONT_PATH").expect("CMVS_FONT_PATH");
        let mut font = FontRenderer::read(Path::new(&path), 0).unwrap();
        let mut glyph = recorded_glyph(u16::from(b'A'));
        let originals: Vec<_> = (0..512)
            .map(|color| {
                glyph.colors = [color; 2];
                font.rasterize_glyph(&glyph).unwrap()
            })
            .collect();
        for _ in 0..3 {
            for (color, original) in originals.iter().enumerate() {
                glyph.colors = [color as u32; 2];
                let hit = font.rasterize_glyph(&glyph).unwrap();
                assert!(std::ptr::eq(hit.pixels(), original.pixels()));
            }
        }
    }

    #[test]
    fn alpha_revision_preserves_endpoints_and_increases_partial_coverage() {
        assert_eq!(revise_alpha(0), 0);
        assert_eq!(revise_alpha(255), 255);
        assert_eq!(revise_alpha(128), 192);
        for level in 1..16 {
            let alpha = (level * 255 / 16) as u8;
            assert!(revise_alpha(alpha) > alpha);
        }
    }
    #[test]
    fn bold_mask_extends_ink_once_without_crossing_rows() {
        let mut mask = vec![0, 20, 200, 0, 0, 0, 0, 0, 255];
        embolden(&mut mask, 3);
        assert_eq!(mask, [0, 20, 200, 0, 0, 0, 0, 0, 255]);
        let mut mask = vec![0, 180, 0, 0, 0, 0, 0, 0, 0];
        embolden(&mut mask, 3);
        assert_eq!(mask, [0, 180, 180, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn scaled_paint_expands_outline_circularly_without_corner_artifacts() {
        let side = 20usize;
        let mut mask = vec![0u8; side * side];
        mask[10 * side + 10] = 255;
        let image = paint_scaled(
            &mask,
            side,
            side,
            6,
            2.0,
            [0xffffff; 2],
            0,
            [1, 0x0010_2030],
        )
        .unwrap();
        assert_eq!([image.width(), image.height()], [20, 20]);
        // Center pixel keeps white foreground; 2px axial neighbor is outlined; diagonal (2,2) stays clear.
        assert_eq!(
            &image.pixels()[(10 * side + 10) * 4..][..4],
            &[255, 255, 255, 255]
        );
        assert_eq!(
            &image.pixels()[(10 * side + 12) * 4..][..4],
            &[0x10, 0x20, 0x30, 255]
        );
        assert_eq!(image.pixels()[(12 * side + 12) * 4 + 3], 0);
    }
    #[test]
    fn glyph_codes_decode_strictly_including_sign_extended_halfwidth() {
        assert_eq!(character(TextEncoding::ShiftJis, 0x82a0).unwrap(), 'あ');
        assert_eq!(character(TextEncoding::ShiftJis, 0xffb1).unwrap(), 'ｱ');
        assert_eq!(character(TextEncoding::ShiftJis, 65).unwrap(), 'A');
        assert!(character(TextEncoding::ShiftJis, 0).is_err());
        assert!(character(TextEncoding::ShiftJis, 0x817f).is_err());
    }
    #[test]
    fn gbk_glyph_codes_decode_without_changing_the_u16_model() {
        assert_eq!(character(TextEncoding::Gbk, 0xd6d0).unwrap(), '中');
        assert_eq!(character(TextEncoding::Gbk, 0xcec4).unwrap(), '文');
        assert_eq!(character(TextEncoding::Gbk, 65).unwrap(), 'A');
        assert!(character(TextEncoding::Gbk, 0).is_err());
        assert!(character(TextEncoding::Gbk, 0x817f).is_err());
        // A GBK pair remains two bytes even in the sign-extended SJIS range.
        assert!(character(TextEncoding::Gbk, 0xffb1).is_err());
    }

    #[test]
    fn utf8_glyph_codes_are_unicode_scalars() {
        assert_eq!(character(TextEncoding::Utf8, 0x3042).unwrap(), 'あ');
        assert_eq!(character(TextEncoding::Utf8, 0x00e9).unwrap(), 'é');
        assert_eq!(character(TextEncoding::Utf8, 65).unwrap(), 'A');
        assert!(character(TextEncoding::Utf8, 0).is_err());
        assert!(character(TextEncoding::Utf8, 0xd800).is_err());
    }
    #[test]
    fn synthetic_mask_has_transparent_padding_and_a_one_pixel_outline() {
        let mut mask = vec![0; 25];
        mask[12] = 255;
        let image = paint(&mask, 5, 5, [0xffffff; 2], 0, [1, 0x123456], false).unwrap();
        assert_eq!(&image.pixels()[48..52], &[255, 255, 255, 255]);
        assert_eq!(&image.pixels()[24..28], &[0x12, 0x34, 0x56, 255]);
        assert_eq!(&image.pixels()[..4], &[0, 0, 0, 0]);
        assert!(paint(&mask, 5, 5, [0; 2], 0, [3, 0], false).is_err());
    }
    #[test]
    fn invalid_font_data_or_collection_face_is_an_error() {
        assert!(FontRenderer::from_bytes(vec![], 0).is_err());
        assert!(FontRenderer::from_bytes(b"ttcf".to_vec(), 1).is_err());
    }

    #[test]
    fn optimized_paint_and_paint_scaled_match_reference_across_modes() {
        fn ref_composite(fg: [u8; 3], bg: [u8; 3], a: u8, b: u8) -> [u8; 4] {
            let a = u32::from(a);
            let behind = (u32::from(b) * (255 - a) + 127) / 255;
            let alpha = a + behind;
            if alpha == 0 {
                return [0, 0, 0, 0];
            }
            let half = alpha / 2;
            [
                ((u32::from(fg[0]) * a + u32::from(bg[0]) * behind + half) / alpha) as u8,
                ((u32::from(fg[1]) * a + u32::from(bg[1]) * behind + half) / alpha) as u8,
                ((u32::from(fg[2]) * a + u32::from(bg[2]) * behind + half) / alpha) as u8,
                alpha as u8,
            ]
        }

        fn ref_paint(
            mask: &[u8],
            side: usize,
            colors: [u32; 2],
            gradient: u32,
            outline: [u32; 2],
            offset_shadow: bool,
        ) -> RgbaImage {
            let size = side - 4;
            let bg = rgb(outline[1]);
            let r = outline[0] as isize;
            let mut pixels = vec![0u8; side * side * 4];
            for y in 0..side {
                let gy = y.saturating_sub(2).min(size - 1);
                for x in 0..side {
                    let gx = x.saturating_sub(2).min(size - 1);
                    let a = mask[y * side + x];
                    let b = if r == 0 {
                        0
                    } else if offset_shadow {
                        if x > 0 && y > 0 {
                            mask[(y - 1) * side + (x - 1)]
                        } else {
                            0
                        }
                    } else {
                        let mut best = 0u8;
                        for dy in -r..=r {
                            for dx in -r..=r {
                                let nx = x as isize + dx;
                                let ny = y as isize + dy;
                                if nx >= 0 && ny >= 0 && nx < side as isize && ny < side as isize {
                                    best = best.max(mask[ny as usize * side + nx as usize]);
                                }
                            }
                        }
                        best
                    };
                    let fg = gradient_color(colors, gradient, size, gx, gy);
                    pixels[(y * side + x) * 4..][..4].copy_from_slice(&ref_composite(fg, bg, a, b));
                }
            }
            RgbaImage::new(side as u32, side as u32, pixels).unwrap()
        }

        let side = 23usize;
        let mut mask = vec![0u8; side * side];
        for y in 2..side - 2 {
            for x in 2..side - 2 {
                if (x + y) % 3 == 0 || (x * 7 + y * 5) % 11 == 0 {
                    mask[y * side + x] = ((x * 29 + y * 43) % 256) as u8;
                }
            }
        }
        for outline_r in [0u32, 1, 2] {
            for gradient in [0u32, 1, 2, 3] {
                for offset_shadow in [false, true] {
                    let actual = paint(
                        &mask,
                        side,
                        side,
                        [0x12_34_56, 0xfe_dc_ba],
                        gradient,
                        [outline_r, 0x20_40_60],
                        offset_shadow,
                    )
                    .unwrap();
                    let expected = ref_paint(
                        &mask,
                        side,
                        [0x12_34_56, 0xfe_dc_ba],
                        gradient,
                        [outline_r, 0x20_40_60],
                        offset_shadow,
                    );
                    assert_eq!(
                        actual, expected,
                        "paint mismatch: r={outline_r}, gradient={gradient}, shadow={offset_shadow}"
                    );
                }
            }
        }

        // Verify paint_scaled circular dilation (including fractional radii where `r_ceil > r_f + 0.35`)
        // and coordinate mapping against the direct unoptimized reference loop.
        for scale in [1.25f32, 1.5, 2.0, 2.1, 2.5] {
            let logical_size = 12usize;
            let s_side = ((logical_size + 4) as f32 * scale).round() as usize;
            let exact_scale = s_side as f32 / (logical_size + 4) as f32;
            let mut smask = vec![0u8; s_side * s_side];
            for y in 4..s_side - 4 {
                for x in 4..s_side - 4 {
                    if (x * 5 + y * 3) % 13 == 0 {
                        smask[y * s_side + x] = ((x * 37 + y * 19) % 256) as u8;
                    }
                }
            }
            for outline_r in [0u32, 1, 2] {
                for gradient in [0u32, 1, 2, 3] {
                    let actual = paint_scaled(
                        &smask,
                        s_side,
                        s_side,
                        logical_size,
                        exact_scale,
                        [0xaa_33_11, 0x11_88_ee],
                        gradient,
                        [outline_r, 0x05_10_20],
                    )
                    .unwrap();
                    let r_f = outline_r as f32 * exact_scale;
                    let r_ceil = r_f.ceil() as isize;
                    let r2 = (r_f + 0.35) * (r_f + 0.35);
                    let mut bg_ref = vec![0u8; s_side * s_side];
                    if outline_r != 0 {
                        for y in 0..s_side {
                            for x in 0..s_side {
                                let mut best = 0u8;
                                for dy in -r_ceil..=r_ceil {
                                    let ny = y as isize + dy;
                                    if ny < 0 || ny >= s_side as isize {
                                        continue;
                                    }
                                    for dx in -r_ceil..=r_ceil {
                                        let df = dx as f32;
                                        let dyf = dy as f32;
                                        if df * df + dyf * dyf > r2 {
                                            continue;
                                        }
                                        let nx = x as isize + dx;
                                        if nx >= 0 && nx < s_side as isize {
                                            best =
                                                best.max(smask[ny as usize * s_side + nx as usize]);
                                        }
                                    }
                                }
                                bg_ref[y * s_side + x] = best;
                            }
                        }
                    }
                    let pad = 2.0 * exact_scale;
                    let bg = rgb(0x05_10_20);
                    let mut expected_px = vec![0u8; s_side * s_side * 4];
                    for y in 0..s_side {
                        let ly = (((y as f32 - pad) / exact_scale).floor().max(0.0) as usize)
                            .min(logical_size - 1);
                        for x in 0..s_side {
                            let lx = (((x as f32 - pad) / exact_scale).floor().max(0.0) as usize)
                                .min(logical_size - 1);
                            let fg = gradient_color(
                                [0xaa_33_11, 0x11_88_ee],
                                gradient,
                                logical_size,
                                lx,
                                ly,
                            );
                            expected_px[(y * s_side + x) * 4..][..4].copy_from_slice(
                                &ref_composite(
                                    fg,
                                    bg,
                                    smask[y * s_side + x],
                                    bg_ref[y * s_side + x],
                                ),
                            );
                        }
                    }
                    let expected =
                        RgbaImage::new(s_side as u32, s_side as u32, expected_px).unwrap();
                    assert_eq!(
                        actual, expected,
                        "paint_scaled mismatch: scale={scale}, r={outline_r}, gradient={gradient}"
                    );
                }
            }
        }
    }

    #[test]
    fn ink_width_clips_the_right_edge_to_the_glyph_cell() {
        use crate::font_library::tests::minimal_ttf_with_layout;
        for (left, right, expected) in [(-250, 500, 16), (-500, -250, 0), (1250, 1500, 32)] {
            let bytes =
                minimal_ttf_with_layout("Test", 65, [left, 0, right, 500], [800, -200], None);
            let renderer = FontRenderer::from_bytes(bytes, 0).unwrap();
            let glyph = recorded_glyph(65);
            assert_eq!(
                renderer.metrics().ink_width(&glyph.face, 65, 32),
                Ok(expected)
            );
        }
    }

    #[test]
    fn fallback_uses_the_same_em_size_and_baseline() {
        use crate::font_library::tests::{minimal_ttf_with_box, minimal_ttf_with_metrics};

        let mut font =
            FontRenderer::from_bytes(minimal_ttf_with_box("Primary", 65, 500, 700), 0).unwrap();
        let fallback = minimal_ttf_with_metrics("Fallback", 66, 500, 700, [1160, -288]);
        font.add_fallback(fallback.clone(), 0).unwrap();
        let standalone = FontRenderer::from_bytes(fallback, 0).unwrap();
        let mut a = recorded_glyph(65);
        a.size = 32;
        let b = RecordedGlyph {
            code: 66,
            ..a.clone()
        };
        for (renderer, glyph) in [(&font, &a), (&font, &b), (&standalone, &b)] {
            let metrics = renderer.metrics();
            assert_eq!(
                metrics.advance_width(&glyph.face, glyph.code, 32, false),
                Ok(19)
            );
            assert_eq!(metrics.ink_width(&glyph.face, glyph.code, 32), Ok(16));
        }
        assert_eq!(
            font.rasterize_glyph(&a).unwrap(),
            font.rasterize_glyph(&b).unwrap()
        );

        // Selected non-default face falling back to the default font keeps the selected baseline.
        let root = std::env::temp_dir().join(format!(
            "cmvs-font-selected-baseline-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let selected_bytes = minimal_ttf_with_metrics("Selected", 66, 500, 700, [600, -400]);
        let selected_path = root.join("selected.ttf");
        std::fs::write(&selected_path, &selected_bytes).unwrap();
        let mut renderer =
            FontRenderer::from_bytes(minimal_ttf_with_box("Default", 65, 500, 700), 0).unwrap();
        renderer.set_user_directory(&root).unwrap();
        let selected_face = renderer.import_font(&selected_path, 0).unwrap();
        let mut selected_a = a.clone();
        selected_a.face = Arc::from(selected_face.as_slice());
        let selected_b = RecordedGlyph {
            code: 66,
            ..selected_a.clone()
        };
        let fallback_default = renderer.rasterize_glyph(&selected_a).unwrap();
        let direct_selected = renderer.rasterize_glyph(&selected_b).unwrap();
        let direct_default = renderer.rasterize_glyph(&a).unwrap();
        assert_eq!(fallback_default, direct_selected);
        assert_ne!(fallback_default, direct_default);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn asymmetric_hhea_and_os2_baselines_keep_descenders_unclipped() {
        use crate::font_library::tests::{collection, minimal_ttf_with_layout};

        let row_ink = |image: &RgbaImage, y: usize| -> u64 {
            let side = image.width() as usize;
            image.pixels()[y * side * 4..(y + 1) * side * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u64::from(p[3]))
                .sum()
        };

        // Noto Sans CJK style: hhea=[1160, -288], OS/2 typo=[880, -120], CJK box [-120..880].
        let typo_cjk = minimal_ttf_with_layout("Typo", 65, [0, -120, 500, 880], [880, -120], None);
        let noto_cjk = minimal_ttf_with_layout(
            "NotoStyle",
            65,
            [0, -120, 500, 880],
            [1160, -288],
            Some([880, -120]),
        );
        let ttc = collection(&[
            minimal_ttf_with_layout(
                "Other",
                66,
                [0, -120, 500, 880],
                [700, -300],
                Some([700, -300]),
            ),
            noto_cjk.clone(),
        ]);
        let mut ref_renderer = FontRenderer::from_bytes(typo_cjk, 0).unwrap();
        let mut noto_renderer = FontRenderer::from_bytes(noto_cjk, 0).unwrap();
        let mut ttc_renderer = FontRenderer::from_bytes(ttc, 1).unwrap();
        let mut glyph = recorded_glyph(65);
        glyph.size = 48;
        let expected = ref_renderer.rasterize_glyph(&glyph).unwrap();
        let actual = noto_renderer.rasterize_glyph(&glyph).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(ttc_renderer.rasterize_glyph(&glyph).unwrap(), expected);
        // Both top and bottom 2px padding bands remain empty so 2px outlines do not clip.
        let side = actual.height() as usize;
        assert_eq!(row_ink(&actual, 0), 0);
        assert_eq!(row_ink(&actual, 1), 0);
        assert_eq!(row_ink(&actual, side - 2), 0);
        assert_eq!(row_ink(&actual, side - 1), 0);

        // Without OS/2, inflated asymmetric hhea still keeps baseline proportional and descenders inside.
        let no_os2 = minimal_ttf_with_layout("NoOs2", 65, [0, -200, 500, 700], [1160, -288], None);
        let mut no_os2_renderer = FontRenderer::from_bytes(no_os2, 0).unwrap();
        glyph.size = 32;
        let descender = no_os2_renderer.rasterize_glyph(&glyph).unwrap();
        let side = descender.height() as usize;
        assert_eq!(row_ink(&descender, side - 1), 0);
        let ink_rows = (0..side).filter(|&y| row_ink(&descender, y) > 0).count();
        assert!(ink_rows >= 28, "expected ~29px tall glyph, got {ink_rows}");

        // Extreme hhea (ascent + descent > em) never pushes baseline outside [0, size].
        let extreme = FontVec::try_from_vec(minimal_ttf_with_layout(
            "Extreme",
            65,
            [0, 0, 500, 700],
            [1300, -200],
            None,
        ))
        .unwrap();
        let baseline = em_baseline(&extreme, 32).unwrap();
        assert!((0.0..=32.0).contains(&baseline), "baseline={baseline}");
    }

    #[test]
    fn invalid_font_height_errors_and_broken_primary_falls_back_consistently() {
        use crate::font_library::tests::{minimal_ttf_with_box, minimal_ttf_with_metrics};

        let broken = minimal_ttf_with_metrics("Broken", 65, 500, 700, [0, 0]);
        let fallback = minimal_ttf_with_box("Fallback", 66, 500, 700);
        let mut font = FontRenderer::from_bytes(broken, 0).unwrap();
        font.add_fallback(fallback.clone(), 0).unwrap();
        let mut standalone = FontRenderer::from_bytes(fallback, 0).unwrap();

        let mut a = recorded_glyph(65);
        a.size = 32;
        let b = RecordedGlyph {
            code: 66,
            ..a.clone()
        };
        let metrics = font.metrics();
        assert_eq!(
            metrics.advance_width(&a.face, a.code, 32, false),
            Err("invalid font height")
        );
        assert_eq!(
            metrics.ink_width(&a.face, a.code, 32),
            Err("invalid font height")
        );
        assert_eq!(
            font.rasterize_glyph(&a),
            Err(FormatError("invalid font height"))
        );

        // Missing glyph falls back to the valid fallback for both metrics and rasterization.
        assert_eq!(metrics.advance_width(&b.face, b.code, 32, false), Ok(19));
        assert_eq!(metrics.ink_width(&b.face, b.code, 32), Ok(16));
        assert_eq!(
            font.rasterize_glyph(&b).unwrap(),
            standalone.rasterize_glyph(&b).unwrap()
        );
    }

    #[test]
    fn library_mutations_invalidate_glyph_cache_and_scene_cache() {
        use crate::font_library::tests::minimal_ttf_with_box;
        use cmvs_core::{
            host::input::ActionInput,
            profile::Semantics,
            vm::dispatch::{self, Hosts},
            vm::machine::{Machine, Step},
        };

        let root =
            std::env::temp_dir().join(format!("cmvs-font-invalidate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Default font renders a small 120x120 box for 'A' and lacks 'B'.
        let default_bytes = minimal_ttf_with_box("Default", 0x0041, 120, 120);
        let mut font = FontRenderer::from_bytes(default_bytes, 0).unwrap();
        let custom_ttf = minimal_ttf_with_box("CustomFace", 0x0041, 500, 700);
        let custom_path = root.join("custom.ttf");
        std::fs::write(&custom_path, &custom_ttf).unwrap();
        let mut expected_custom_font = FontRenderer::from_bytes(custom_ttf, 0).unwrap();

        let fallback_ttf = minimal_ttf_with_box("FallbackFace", 0x0042, 500, 700);
        let mut expected_fallback_font = FontRenderer::from_bytes(fallback_ttf.clone(), 0).unwrap();

        let ink = |image: &RgbaImage| -> u64 {
            image
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u64::from(p[3]))
                .sum()
        };

        // Warm both `font` and a clone sharing its `FontLibrary` before `CustomFace` is imported:
        // missing face falls back to Default and caches the 120x120 glyph under `"CustomFace"`.
        let mut custom_glyph = recorded_glyph(u16::from(b'A'));
        custom_glyph.face = Arc::from(&b"CustomFace"[..]);
        let before = font.rasterize_glyph(&custom_glyph).unwrap();
        let mut clone = font.clone();
        assert_eq!(clone.rasterize_glyph(&custom_glyph).unwrap(), before);

        // Also warm `scene_cache` for a visible message using `CustomFace` via `0x2157`.
        let mut messages = MessageHost::default();
        messages.set_glyph_metrics(font.metrics());
        messages.set_record_output(true);
        let mut code = Vec::new();
        push_call(&mut code, 0x215d, &[720, 1280, 120, 400, 0, 0, 7, 0]);
        push_call(&mut code, 0x214e, &[1, 0]);
        push_call(&mut code, 0x2106, &[0, 7]);
        push_call(&mut code, 0x2152, &[11, u32::MAX, 0]);
        let script = ps2_script(&code, b"CustomFace\0A\0");
        let mut vm = Machine::new(&script).unwrap();
        for _ in 0..3 {
            while !matches!(vm.step().unwrap(), Step::System { .. }) {}
            let mut hosts = Hosts {
                messages: Some(&mut messages),
                ..Hosts::default()
            };
            dispatch::run(Semantics::Root, &mut vm, &mut hosts).unwrap();
        }
        while !matches!(vm.step().unwrap(), Step::System { .. }) {}
        let mut input = ActionInput::default();
        messages
            .try_record_output(&mut vm, &mut input, Default::default())
            .unwrap()
            .unwrap();
        messages.advance_frame(1000);
        let scene_before = font.prepare_objects(&messages).unwrap();
        assert_eq!(clone.prepare_objects(&messages).unwrap(), scene_before);

        // Set user directory + import `CustomFace`: both `font` and `clone` must invalidate
        // both `scene_cache` and `GlyphCache`.
        font.set_user_directory(&root).unwrap();
        let imported_name = font.import_font(&custom_path, 0).unwrap();
        assert_eq!(imported_name, b"CustomFace");

        let expected_a = expected_custom_font
            .rasterize_glyph(&recorded_glyph(u16::from(b'A')))
            .unwrap();
        assert!(ink(&expected_a) > ink(&before));
        assert_eq!(font.rasterize_glyph(&custom_glyph).unwrap(), expected_a);
        assert_eq!(clone.rasterize_glyph(&custom_glyph).unwrap(), expected_a);

        let expected_scene = expected_custom_font.prepare_objects(&messages).unwrap();
        let scene_after = font.prepare_objects(&messages).unwrap();
        assert_ne!(scene_after, scene_before);
        assert_eq!(scene_after, expected_scene);
        let clone_scene_after = clone.prepare_objects(&messages).unwrap();
        assert_eq!(clone_scene_after, scene_after);

        // Now check `add_fallback` and `set_user_directory` invalidation too.
        let b_glyph = recorded_glyph(u16::from(b'B'));
        assert!(font.rasterize_glyph(&b_glyph).is_err());
        assert!(clone.rasterize_glyph(&b_glyph).is_err());

        font.add_fallback(fallback_ttf, 0).unwrap();
        let expected_b = expected_fallback_font.rasterize_glyph(&b_glyph).unwrap();
        assert!(ink(&expected_b) > 0);
        assert_eq!(font.rasterize_glyph(&b_glyph).unwrap(), expected_b);
        assert_eq!(clone.rasterize_glyph(&b_glyph).unwrap(), expected_b);

        // Pre-warm a fresh renderer with the unavailable `CustomFace` (cached as Default),
        // then call `set_user_directory(&root)` where `CustomFace` was already imported above.
        let mut late_user_dir =
            FontRenderer::from_bytes(minimal_ttf_with_box("Default", 0x0041, 120, 120), 0).unwrap();
        assert_eq!(
            late_user_dir.rasterize_glyph(&custom_glyph).unwrap(),
            before
        );
        late_user_dir.set_user_directory(&root).unwrap();
        // Fail an actual read of the imported face while leaving its alias intact.
        let stored = std::fs::read_dir(root.join("font-faces"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("CMVS-F-")
            })
            .unwrap();
        let backup = stored.with_extension("saved");
        std::fs::rename(&stored, &backup).unwrap();
        std::fs::create_dir(&stored).unwrap();
        assert_eq!(
            late_user_dir.prepare_objects(&messages).unwrap(),
            scene_before
        );
        std::fs::remove_dir(&stored).unwrap();
        std::fs::rename(backup, stored).unwrap();
        assert_eq!(
            late_user_dir.prepare_objects(&messages).unwrap(),
            expected_scene
        );
        assert_eq!(
            late_user_dir.rasterize_glyph(&custom_glyph).unwrap(),
            expected_a
        );

        // Both directories resolve the same family name to distinct stored font files.
        let other = root.join("other");
        font.set_user_directory(&other).unwrap();
        std::fs::write(
            &custom_path,
            minimal_ttf_with_box("CustomFace", 0x41, 320, 480),
        )
        .unwrap();
        assert_eq!(font.import_font(&custom_path, 0).unwrap(), b"CustomFace");
        let expected_other = font.rasterize_glyph(&custom_glyph).unwrap();
        assert_ne!(expected_other, expected_a);
        late_user_dir.set_user_directory(&other).unwrap();
        assert_eq!(
            late_user_dir.rasterize_glyph(&custom_glyph).unwrap(),
            expected_other
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    fn ps2_script(code: &[u8], text: &[u8]) -> cmvs_core::format::ps3::Script {
        let mut payload = 0u32.to_le_bytes().to_vec();
        payload.extend_from_slice(code);
        payload.extend_from_slice(text);
        let mut raw = b"PS2A".to_vec();
        for n in [
            48,
            0,
            0,
            1,
            code.len() as u32,
            0,
            text.len() as u32,
            0,
            0,
            payload.len() as u32,
            0,
        ] {
            raw.extend(n.to_le_bytes());
        }
        raw.extend(payload.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
        cmvs_core::format::ps3::Script::decode(&raw).unwrap()
    }

    fn push_call(code: &mut Vec<u8>, command: u16, words: &[u32]) {
        for &word in words {
            code.extend(0x440u16.to_le_bytes());
            code.extend(4u16.to_le_bytes());
            code.extend(word.to_le_bytes());
        }
        code.extend(command.to_le_bytes());
    }

    #[test]
    fn cvns_bitmap_glyph_replaces_only_the_registered_size() {
        use cmvs_core::{
            host::image::{DecodeThreads, ImageSource},
            profile::Semantics,
            vm::dispatch::{self, Flow, Hosts},
            vm::machine::{Machine, Step},
        };

        struct Sheet;
        impl ImageSource for Sheet {
            fn read(
                &mut self,
                name: &[u8],
            ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
                assert_eq!(name, b"font.msk");
                let mut bytes = b"MSK0".to_vec();
                bytes.extend([16u32, 2, 2].into_iter().flat_map(u32::to_le_bytes));
                bytes.extend([0, 70, 170, 255]);
                Ok(Some(bytes))
            }

            fn decode_threads(&self) -> DecodeThreads {
                DecodeThreads::default()
            }
        }

        let mut font =
            FontRenderer::from_bytes(crate::font_library::tests::minimal_ttf("BitmapTest"), 0)
                .unwrap();
        let render = |font: &mut FontRenderer, register: bool| {
            let mut code = Vec::new();
            if register {
                push_call(&mut code, 0x2600, &[2, 0]);
                push_call(&mut code, 0x2601, &[u32::from(b'A'), 0]);
            }
            for (slot, size) in [(0, 2), (1, 3)] {
                push_call(&mut code, 0x24d0, &[slot]);
                push_call(&mut code, 0x24d6, &[0, 0, size, slot]);
                push_call(&mut code, 0x24df, &[9, slot]);
            }
            push_call(&mut code, 0x2000, &[]);
            let script = ps2_script(&code, b"font.msk\0A\0");
            let mut vm = Machine::new(&script).unwrap();
            let mut messages = MessageHost::default();
            messages.enable_cvns();
            loop {
                match vm.step().unwrap() {
                    Step::System { .. } => {
                        let mut hosts = Hosts {
                            messages: Some(&mut messages),
                            window_images: Some(&mut Sheet),
                            ..Hosts::default()
                        };
                        assert_eq!(
                            dispatch::run(Semantics::Root, &mut vm, &mut hosts).unwrap(),
                            Some(Flow::Done)
                        );
                    }
                    Step::Yield => break,
                    Step::Continue => {}
                }
            }
            font.prepare_objects(&messages).unwrap()
        };

        let ordinary = render(&mut font, false);
        let replaced = render(&mut font, true);
        let pixels = &replaced[0].children[&0].image.as_ref().unwrap().pixels;
        let (pixels_rgba, _) = pixels.pixels().as_chunks::<4>();
        let alpha: Vec<_> = pixels_rgba.iter().map(|p| p[3]).collect();
        assert_eq!([pixels.width(), pixels.height()], [6, 6]);
        assert_eq!(&alpha[14..16], &[0, 70]);
        assert_eq!(&alpha[20..22], &[170, 255]);
        assert_ne!(ordinary[0], replaced[0]);
        assert_eq!(ordinary[1], replaced[1]);
        assert_eq!(ordinary, render(&mut font, false));
    }

    #[test]
    fn idle_glyph_scene_cache_hits_and_invalidates_on_reveal_opacity_and_visibility_changes() {
        use cmvs_core::{
            host::input::ActionInput,
            host::settings::TextOutputSettings,
            profile::Semantics,
            vm::dispatch::{self, Hosts},
            vm::machine::{Machine, Step},
        };

        let mut font =
            FontRenderer::from_bytes(crate::font_library::tests::minimal_ttf("BenchFont"), 0)
                .unwrap();
        let mut messages = MessageHost::default();
        messages.set_glyph_metrics(font.metrics());
        messages.set_record_output(true);

        // Script:
        // 1) 0x215d create window 0 bound to text 7
        // 2) 0x214e show window 0 (shown = 1)
        // 3) 0x2152 output text string 0 ("AA\0") under reveal_mode 2 (width wipe)
        // 4) 0x214a clear window 0
        // 5) 0x2152 output text string 0 ("AA\0") under reveal_mode 1 (opacity fade)
        // 6) 0x214e hide window 0 (shown = 0)
        // 7) 0x214e show window 0 (shown = 1)
        let mut code = Vec::new();
        push_call(&mut code, 0x215d, &[720, 1280, 120, 400, 0, 0, 7, 0]);
        push_call(&mut code, 0x214e, &[1, 0]);
        push_call(&mut code, 0x2152, &[0, u32::MAX, 0]);
        push_call(&mut code, 0x214a, &[0]);
        push_call(&mut code, 0x2152, &[0, u32::MAX, 0]);
        push_call(&mut code, 0x214e, &[0, 0]);
        push_call(&mut code, 0x214e, &[1, 0]);
        let script = ps2_script(&code, b"AA\0");
        let mut vm = Machine::new(&script).unwrap();

        let step_window_cmd = |vm: &mut Machine, messages: &mut MessageHost| {
            while !matches!(vm.step().unwrap(), Step::System { .. }) {}
            let mut hosts = Hosts {
                messages: Some(messages),
                ..Hosts::default()
            };
            let flow = dispatch::run(Semantics::Root, vm, &mut hosts).unwrap();
            assert!(flow.is_some());
        };
        let step_record_text = |vm: &mut Machine, messages: &mut MessageHost| {
            if vm.pending_system().is_none() {
                while !matches!(vm.step().unwrap(), Step::System { .. }) {}
            }
            let mut input = ActionInput::default();
            messages
                .try_record_output(vm, &mut input, Default::default())
                .unwrap()
                .unwrap();
        };

        // 1) Create window 0 -> text 7 and show window 0.
        step_window_cmd(&mut vm, &mut messages);
        step_window_cmd(&mut vm, &mut messages);

        // Configure width-wipe reveal (mode 2, duration index 1 = 200ms) and emit "AA".
        messages.set_text_settings(TextOutputSettings {
            bold: false,
            revision_alpha: false,
            speed: 3,
            outline: 1,
            reveal_mode: 2,
            reveal_duration: 1,
        });
        step_record_text(&mut vm, &mut messages);

        // Advance 50ms: first glyph is partially revealed by width.
        messages.advance_frame(50);
        let frame_w1 = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 1);
        assert_eq!(font.scene_cache_hits, 0);
        let width_1 = frame_w1[0].children[&0]
            .draw
            .as_ref()
            .unwrap()
            .source_rect()[2];
        assert!(width_1 > 0 && width_1 < 31);

        // Stationary repeat frame reuses the cached SceneObject tree without rebuilding!
        let frame_w1_hit = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 1);
        assert_eq!(font.scene_cache_hits, 1);
        assert_eq!(frame_w1_hit, frame_w1);
        assert!(std::ptr::eq(
            frame_w1_hit[0].children[&0]
                .image
                .as_ref()
                .unwrap()
                .pixels
                .pixels(),
            frame_w1[0].children[&0]
                .image
                .as_ref()
                .unwrap()
                .pixels
                .pixels()
        ));

        // Advance 100ms: `reveal_width` increases and second glyph becomes shown -> invalidates!
        messages.advance_frame(100);
        let frame_w2 = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 2);
        let width_2 = frame_w2[0].children[&0]
            .draw
            .as_ref()
            .unwrap()
            .source_rect()[2];
        assert!(width_2 > width_1);

        // Finish reveal, complete 0x2152, and simulate 5 stationary wait frames at 60 fps -> 5 hits!
        messages.advance_frame(1000);
        step_record_text(&mut vm, &mut messages);
        let settled = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 3);
        let hits_before = font.scene_cache_hits;
        for _ in 0..5 {
            assert_eq!(font.prepare_objects(&messages).unwrap(), settled);
        }
        assert_eq!(font.glyph_build_calls, 3);
        assert_eq!(font.scene_cache_hits, hits_before + 5);

        // Clear window and emit "AA" under opacity-fade reveal (mode 1, duration index 1 = 200ms).
        step_window_cmd(&mut vm, &mut messages);
        messages.set_text_settings(TextOutputSettings {
            bold: false,
            revision_alpha: false,
            speed: 3,
            outline: 1,
            reveal_mode: 1,
            reveal_duration: 1,
        });
        step_record_text(&mut vm, &mut messages);

        messages.advance_frame(50);
        let fade_1 = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 4);
        let opacity_1 = fade_1[0].children[&0].draw.as_ref().unwrap().opacity();
        assert!(opacity_1 > 0 && opacity_1 < 255);

        // Advancing opacity invalidates the cache and updates the glyph SceneObject opacity.
        messages.advance_frame(80);
        let fade_2 = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 5);
        let opacity_2 = fade_2[0].children[&0].draw.as_ref().unwrap().opacity();
        assert!(opacity_2 > opacity_1);

        // Visibility toggle (0x214e hide -> empty glyphs, 0x214e show -> restored glyphs) invalidates!
        messages.advance_frame(1000);
        step_record_text(&mut vm, &mut messages);
        let visible_objs = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 6);
        assert!(!visible_objs.is_empty());

        step_window_cmd(&mut vm, &mut messages); // 0x214e hide
        let hidden_objs = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 7);
        assert!(hidden_objs.is_empty());

        // Repeated hidden frame also hits the cache.
        assert!(font.prepare_objects(&messages).unwrap().is_empty());
        assert_eq!(font.glyph_build_calls, 7);

        step_window_cmd(&mut vm, &mut messages); // 0x214e show
        let reshown_objs = font.prepare_objects(&messages).unwrap();
        assert_eq!(font.glyph_build_calls, 8);
        assert_eq!(reshown_objs, visible_objs);
    }

    #[test]
    fn cvns_vector_glyphs_stay_at_logical_resolution_under_high_raster_scale() {
        use cmvs_core::{
            host::input::ActionInput,
            profile::Semantics,
            vm::dispatch::{self, Hosts},
            vm::machine::{Machine, Step},
        };

        let mut font =
            FontRenderer::from_bytes(crate::font_library::tests::minimal_ttf("CvnsFont"), 0)
                .unwrap();
        let mut messages = MessageHost::default();
        messages.set_glyph_metrics(font.metrics());
        messages.set_record_output(true);

        let mut code = Vec::new();
        push_call(&mut code, 0x215d, &[720, 1280, 120, 400, 0, 0, 7, 0]);
        push_call(&mut code, 0x214e, &[1, 0]);
        push_call(&mut code, 0x2152, &[0, u32::MAX, 0]);
        let script = ps2_script(&code, b"AA\0");
        let mut vm = Machine::new(&script).unwrap();

        for _ in 0..2 {
            while !matches!(vm.step().unwrap(), Step::System { .. }) {}
            let mut hosts = Hosts {
                messages: Some(&mut messages),
                ..Hosts::default()
            };
            assert!(
                dispatch::run(Semantics::Root, &mut vm, &mut hosts)
                    .unwrap()
                    .is_some()
            );
        }
        while !matches!(vm.step().unwrap(), Step::System { .. }) {}
        let mut input = ActionInput::default();
        messages
            .try_record_output(&mut vm, &mut input, Default::default())
            .unwrap()
            .unwrap();
        messages.advance_frame(1000);

        font.set_raster_scale(2.0);
        let cmvs_objs = font.prepare_objects(&messages).unwrap();
        let cmvs_child = &cmvs_objs[0].children[&0];
        let cmvs_pixels = &cmvs_child.image.as_ref().unwrap().pixels;
        let cmvs_draw = cmvs_child.draw.as_ref().unwrap();
        let glyph_size = messages.text(7).unwrap().glyphs[0].size;
        let logical_side = glyph_size + 4;
        assert_eq!(cmvs_pixels.height(), logical_side * 2);
        assert_eq!(cmvs_draw.source_rect()[3], logical_side * 2);
        assert_eq!(cmvs_draw.scale(), [0.5, 0.5]);

        // CVNS copies glyph children as 1:1 tiles onto a 1x target, ignoring words 18..20.
        messages.enable_cvns();
        let cvns_objs = font.prepare_objects(&messages).unwrap();
        for child in cvns_objs[0].children.values() {
            let pixels = &child.image.as_ref().unwrap().pixels;
            let draw = child.draw.as_ref().unwrap();
            assert_eq!(
                [pixels.width(), pixels.height()],
                [logical_side, logical_side]
            );
            assert_eq!(draw.source_rect()[2..4], [logical_side, logical_side]);
            assert_eq!(draw.scale(), [1.0, 1.0]);
        }
    }

    #[test]
    fn deep_descenders_expand_height_downward_without_clipping_or_rescaling() {
        use crate::font_library::tests::minimal_ttf_with_layout;
        use cmvs_core::{
            host::input::ActionInput,
            host::settings::TextOutputSettings,
            profile::Semantics,
            vm::dispatch::{self, Hosts},
            vm::machine::{Machine, Step},
        };

        let row_ink = |image: &RgbaImage, y: usize| -> u64 {
            let w = image.width() as usize;
            image.pixels()[y * w * 4..(y + 1) * w * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u64::from(p[3]))
                .sum()
        };

        // Noto Sans CJK style metrics: OS/2 typo=[880, -120], hhea=[1160, -288], with a
        // fullwidth 'g'-like descender reaching -240 units below the baseline.
        let descender_ttf = minimal_ttf_with_layout(
            "DescenderFont",
            u16::from(b'g'),
            [100, -240, 850, 560],
            [1160, -288],
            Some([880, -120]),
        );
        // Same metrics, normal CJK/Latin box [-120..560] for baseline alignment comparison.
        let normal_ttf = minimal_ttf_with_layout(
            "NormalFont",
            u16::from(b'o'),
            [100, -120, 850, 560],
            [1160, -288],
            Some([880, -120]),
        );
        let mut font = FontRenderer::from_bytes(descender_ttf, 0).unwrap();
        let mut normal_font = FontRenderer::from_bytes(normal_ttf, 0).unwrap();

        let size = 30u32;
        let logical_side = size + 4;
        for raster_scale in [1.0f32, 2.0] {
            font.set_raster_scale(raster_scale);
            normal_font.set_raster_scale(raster_scale);
            let expected_width = ((logical_side as f32) * raster_scale).round() as u32;
            for outline_mode in [0u32, 1, 2] {
                let mut g = recorded_glyph(u16::from(b'g'));
                g.size = size;
                g.outline = [outline_mode, 0x0010_2030];
                let mut o = recorded_glyph(u16::from(b'o'));
                o.size = size;
                o.outline = [outline_mode, 0x0010_2030];

                let img_g = font.rasterize_glyph(&g).unwrap();
                let img_o = normal_font.rasterize_glyph(&o).unwrap();
                assert_eq!(img_g.width(), expected_width);
                assert_eq!(
                    [img_o.width(), img_o.height()],
                    [expected_width, expected_width]
                );
                assert!(
                    img_g.height() > expected_width,
                    "scale={raster_scale} outline={outline_mode} expected expanded height > {expected_width}, got {}",
                    img_g.height()
                );

                // Bottom row stays completely transparent (outline/ink is not clipped),
                // and the row right above it holds non-empty descender/outline ink.
                let h = img_g.height() as usize;
                assert_eq!(
                    row_ink(&img_g, h - 1),
                    0,
                    "scale={raster_scale} outline={outline_mode} bottom row clipped"
                );
                assert!(
                    row_ink(&img_g, h - 2) > 0,
                    "scale={raster_scale} outline={outline_mode} expected ink/outline on row {}",
                    h - 2
                );

                // Top ink row matches the normal glyph sharing the same cap height (560),
                // proving baseline alignment did not shift.
                let top_g = (0..h).find(|&y| row_ink(&img_g, y) > 0).unwrap();
                let top_o = (0..img_o.height() as usize)
                    .find(|&y| row_ink(&img_o, y) > 0)
                    .unwrap();
                assert_eq!(top_g, top_o, "baseline shifted for scale={raster_scale}");
            }
        }

        // Verify `MessageHost::build_glyph_objects` derives exact_scale from `pixels.width()`
        // so a tall 1x descender stays at 1.0x scale and a 2x descender stays at 0.5x scale.
        let mut messages = MessageHost::default();
        messages.set_glyph_metrics(font.metrics());
        messages.set_record_output(true);
        messages.set_text_settings(TextOutputSettings {
            outline: 2,
            reveal_mode: 2,
            reveal_duration: 1,
            ..Default::default()
        });
        let mut code = Vec::new();
        push_call(&mut code, 0x215d, &[720, 1280, 120, 400, 0, 0, 7, 0]);
        push_call(&mut code, 0x2143, &[size, 0]);
        push_call(&mut code, 0x214e, &[1, 0]);
        push_call(&mut code, 0x2152, &[0, u32::MAX, 0]);
        let script = ps2_script(&code, b"g\0");
        let mut vm = Machine::new(&script).unwrap();
        for _ in 0..3 {
            while !matches!(vm.step().unwrap(), Step::System { .. }) {}
            let mut hosts = Hosts {
                messages: Some(&mut messages),
                ..Hosts::default()
            };
            assert!(
                dispatch::run(Semantics::Root, &mut vm, &mut hosts)
                    .unwrap()
                    .is_some()
            );
        }
        while !matches!(vm.step().unwrap(), Step::System { .. }) {}
        messages
            .try_record_output(&mut vm, &mut ActionInput::default(), Default::default())
            .unwrap()
            .unwrap();
        // Partially reveal to test width-wipe scaling too.
        messages.advance_frame(100);
        let partial_reveal = messages.text(7).unwrap().glyphs[0].reveal_width;
        assert!(partial_reveal > 0 && partial_reveal < logical_side);

        font.set_raster_scale(1.0);
        let objs_1x = font.prepare_objects(&messages).unwrap();
        let child_1x = &objs_1x[0].children[&0];
        let px_1x = &child_1x.image.as_ref().unwrap().pixels;
        let draw_1x = child_1x.draw.as_ref().unwrap();
        assert_eq!(px_1x.width(), logical_side);
        assert!(px_1x.height() > logical_side);
        assert_eq!(draw_1x.scale(), [1.0, 1.0]);
        assert_eq!(
            draw_1x.source_rect()[2..4],
            [partial_reveal, px_1x.height()]
        );

        font.set_raster_scale(2.0);
        let objs_2x = font.prepare_objects(&messages).unwrap();
        let child_2x = &objs_2x[0].children[&0];
        let px_2x = &child_2x.image.as_ref().unwrap().pixels;
        let draw_2x = child_2x.draw.as_ref().unwrap();
        assert_eq!(px_2x.width(), logical_side * 2);
        assert!(px_2x.height() > logical_side * 2);
        assert_eq!(draw_2x.scale(), [0.5, 0.5]);
        assert_eq!(
            draw_2x.source_rect()[2..4],
            [partial_reveal * 2, px_2x.height()]
        );
    }

    #[test]
    fn non_square_paint_and_paint_scaled_match_reference() {
        let width = 20usize;
        let height = 26usize;
        let logical_size = width - 4;
        let mut mask = vec![0u8; width * height];
        // Place ink near the expanded bottom rows to exercise bottom dilation and gradient clamp.
        mask[22 * width + 10] = 255;
        mask[23 * width + 11] = 180;
        mask[4 * width + 4] = 200;

        for outline_r in [0u32, 1, 2] {
            for gradient in [0u32, 1, 2, 3] {
                let img = paint(
                    &mask,
                    width,
                    height,
                    [0xff_00_00, 0x00_00_ff],
                    gradient,
                    [outline_r, 0x10_20_30],
                    false,
                )
                .unwrap();
                assert_eq!([img.width(), img.height()], [width as u32, height as u32]);
                // Pixel at (10, 22) has full foreground coverage with bottom-clamped gy.
                let px = &img.pixels()[(22 * width + 10) * 4..][..4];
                let expected_fg = gradient_color(
                    [0xff_00_00, 0x00_00_ff],
                    gradient,
                    logical_size,
                    8,
                    logical_size - 1,
                );
                assert_eq!(px, &[expected_fg[0], expected_fg[1], expected_fg[2], 255]);
                // Dilation extends downward into row `22 + outline_r`.
                if outline_r > 0 {
                    let outline_px =
                        &img.pixels()[((22 + outline_r as usize) * width + 10) * 4..][..4];
                    assert_eq!(outline_px[3], 255);
                }
            }
        }

        let s_w = 32usize;
        let s_h = 42usize;
        let mut smask = vec![0u8; s_w * s_h];
        smask[36 * s_w + 16] = 255;
        let simg = paint_scaled(
            &smask,
            s_w,
            s_h,
            12,
            2.0,
            [0xaa_33_11, 0x11_88_ee],
            1,
            [2, 0x05_10_20],
        )
        .unwrap();
        assert_eq!([simg.width(), simg.height()], [s_w as u32, s_h as u32]);
        // 2px * 2.0 scale circular outline reaches row 36 + 4 = 40 without clipping, row 41 stays clear.
        assert_eq!(simg.pixels()[(40 * s_w + 16) * 4 + 3], 255);
        assert_eq!(simg.pixels()[(41 * s_w + 16) * 4 + 3], 0);
    }

    #[test]
    fn gbk_and_utf8_extended_kinsoku_tables_match_under_gbk_codec() {
        for (gbk_codes, utf8_codes, label) in [
            (
                TextEncoding::Gbk.line_start_forbidden_codes(),
                TextEncoding::Utf8.line_start_forbidden_codes(),
                "line_start_forbidden",
            ),
            (
                TextEncoding::Gbk.line_end_forbidden_codes(),
                TextEncoding::Utf8.line_end_forbidden_codes(),
                "line_end_forbidden",
            ),
        ] {
            for &gbk_code in gbk_codes {
                let ch = character(TextEncoding::Gbk, gbk_code).unwrap();
                let scalar = u16::try_from(u32::from(ch)).unwrap();
                assert!(
                    utf8_codes.contains(&scalar),
                    "{label}: GBK 0x{gbk_code:04x} ({ch:?}, U+{scalar:04X}) missing from UTF-8 table"
                );
            }
            for &scalar in utf8_codes {
                let ch = char::from_u32(u32::from(scalar)).unwrap();
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                let (encoded, _, unmappable) = encoding_rs::GBK.encode(s);
                if !unmappable && encoded.len() == 2 {
                    let gbk_code = u16::from_be_bytes([encoded[0], encoded[1]]);
                    assert!(
                        gbk_codes.contains(&gbk_code),
                        "{label}: UTF-8 {ch:?} (U+{scalar:04X}) encodes to GBK 0x{gbk_code:04x} but is missing from GBK table"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "requires CMVS_FONT_PATH; external font"]
    fn external_cjk_font_keeps_fullwidth_and_ascii_g_descenders_unclipped() {
        let path = std::env::var_os("CMVS_FONT_PATH").expect("CMVS_FONT_PATH");
        let mut font = FontRenderer::read(Path::new(&path), 0)
            .unwrap()
            .with_text_encoding(TextEncoding::Utf8);
        let row_ink = |image: &RgbaImage, y: usize| -> u64 {
            let w = image.width() as usize;
            image.pixels()[y * w * 4..(y + 1) * w * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u64::from(p[3]))
                .sum()
        };
        for scale in [1.0f32, 2.0] {
            font.set_raster_scale(scale);
            for ch in ['ｇ', 'g', 'y', 'p', 'q'] {
                for outline_mode in [0u32, 1, 2] {
                    let mut glyph = recorded_glyph(ch as u16);
                    glyph.size = 30;
                    glyph.outline = [outline_mode, 0];
                    let img = font.rasterize_glyph(&glyph).unwrap();
                    let h = img.height() as usize;
                    assert_eq!(
                        row_ink(&img, h - 1),
                        0,
                        "char={ch} scale={scale} outline={outline_mode} bottom row clipped (dim={}x{})",
                        img.width(),
                        img.height()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod gradient_tests {
    use super::*;

    #[test]
    fn gradients_follow_fixed_point_axis_steps_and_do_not_reach_the_endpoint() {
        let colors = [0xffffff, 0];
        assert_eq!(gradient_color(colors, 0, 4, 3, 3), [255; 3]);
        assert_eq!(gradient_color(colors, 1, 4, 3, 0), [255; 3]);
        assert_eq!(gradient_color(colors, 1, 4, 0, 3), [63; 3]);
        assert_eq!(gradient_color(colors, 2, 4, 0, 3), [255; 3]);
        assert_eq!(gradient_color(colors, 2, 4, 3, 0), [63; 3]);
        assert_eq!(gradient_color(colors, 3, 4, 1, 0), [223; 3]);
        assert_eq!(gradient_color(colors, 3, 4, 0, 1), [223; 3]);
        // Signed division truncates toward zero before the diagonal step is halved.
        assert_eq!(gradient_color([0, 0x010101], 3, 3, 2, 2), [0; 3]);
    }

    #[test]
    fn gradient_foreground_keeps_constant_outline_color_and_transparent_padding() {
        let mut mask = vec![0; 64];
        mask[2 * 8 + 2] = 255;
        mask[5 * 8 + 2] = 255;
        let image = paint(&mask, 8, 8, [0xff0000, 0x0000ff], 1, [1, 0x123456], false).unwrap();
        let pixel = |x: usize, y: usize| &image.pixels()[(y * 8 + x) * 4..(y * 8 + x + 1) * 4];
        assert_eq!(pixel(2, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(2, 5), [63, 0, 191, 255]);
        assert_eq!(pixel(1, 2), [0x12, 0x34, 0x56, 255]);
        assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
    }
}
