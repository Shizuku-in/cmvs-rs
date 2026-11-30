//! Deterministic synthetic fixtures for `cmvs-bench` (no external game assets required).

use cmvs_core::{
    format::{
        cpz::{ArchiveDirectory, ArchiveFile, Cpz5Index, Cpz5Mode},
        ps3::Script,
    },
    render::{
        raster::RgbaImage,
        scene::cvns::{
            CVNS_IMAGES, CVNS_LAYERS, CVNS_SPRITES, CvnsImageBuffer, CvnsImageLayer, CvnsMaskLayer,
            CvnsMaskTransition, CvnsScene, CvnsSprite, CvnsSpriteKind,
        },
    },
};
use std::io::Cursor;

pub fn synthetic_lzss_input(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let motif = b"CMVS_SCRIPT_DIALOGUE_RUN_0123456789_BACKGROUND_CG_LAYER_";
    let mut state = 0x1234_5678u32;
    while out.len() < len {
        if (state & 3) != 0 {
            let take = motif.len().min(len - out.len());
            out.extend_from_slice(&motif[..take]);
        } else {
            for _ in 0..16.min(len - out.len()) {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                out.push((state >> 24) as u8);
            }
        }
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    }
    out
}

pub fn synthetic_rgba_sprite(width: u32, height: u32) -> RgbaImage {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let r = ((x * 7 + y * 3) & 0xff) as u8;
            let g = (((x * 5) ^ (y * 11)) & 0xff) as u8;
            let b = ((x + y * 13) & 0xff) as u8;
            let a = if (x + y) % 5 == 0 { 192 } else { 255 };
            pixels.extend_from_slice(&[r, g, b, a]);
        }
    }
    RgbaImage::new(width, height, pixels).expect("valid synthetic RGBA sprite")
}

/// Alpha distribution for premultiplication benchmarks.
#[derive(Clone, Copy)]
pub enum AlphaProfile {
    /// Every pixel has `alpha == 255` (exercises all-opaque fast path).
    Opaque,
    /// Visual-novel character portrait distribution: ~70% fully transparent margins,
    /// ~20% fully opaque body interior, and ~10% soft anti-aliased silhouette edges.
    VnPortrait,
    /// Every pixel is semi-transparent (`alpha` in `1..=254`, worst case for SIMD math).
    Translucent,
}

pub fn synthetic_rgba_bytes(width: u32, height: u32, profile: AlphaProfile) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    let cx = width as i64 / 2;
    let cy = height as i64 / 2;
    let rx = (width as i64 / 4).max(1);
    let ry = (height as i64 * 2 / 5).max(1);
    for y in 0..height {
        for x in 0..width {
            let r = ((x * 13 + y * 5 + 31) & 0xff) as u8;
            let g = (((x * 7) ^ (y * 17)) & 0xff) as u8;
            let b = ((x * 3 + y * 11 + 97) & 0xff) as u8;
            let a = match profile {
                AlphaProfile::Opaque => 255,
                AlphaProfile::Translucent => (1 + ((x * 29 + y * 19) % 254)) as u8,
                AlphaProfile::VnPortrait => {
                    // Scaled ellipse in the center (~70% alpha=0, ~20% alpha=255, ~10% soft edge).
                    let dx = (x as i64 - cx) * 100 / rx;
                    let dy = (y as i64 - cy) * 100 / ry;
                    let dist2 = dx * dx + dy * dy;
                    if dist2 <= 6_400 {
                        255
                    } else if dist2 <= 9_600 {
                        let t = (9_600 - dist2) * 254 / (9_600 - 6_400);
                        t.clamp(1, 254) as u8
                    } else {
                        0
                    }
                }
            };
            pixels.extend_from_slice(&[r, g, b, a]);
        }
    }
    pixels
}

pub fn build_cpz5_archive(entry_count: usize) -> Vec<u8> {
    let mut files = Vec::with_capacity(entry_count);
    for i in 0..entry_count {
        files.push(ArchiveFile {
            name: format!("res_{i:04}_scene.pb3").into_bytes(),
            data: vec![(i & 0xff) as u8; 8],
        });
    }
    let dirs = [ArchiveDirectory {
        name: b"pack".to_vec(),
        files,
    }];
    let mut cursor = Cursor::new(Vec::new());
    Cpz5Index::write(&mut cursor, Cpz5Mode::Mode9, &dirs).expect("valid CPZ5 archive");
    cursor.into_inner()
}

pub fn minimal_bench_ttf() -> Vec<u8> {
    let mut cmap = Vec::new();
    for v in [0u16, 1, 3, 1] {
        cmap.extend(v.to_be_bytes());
    }
    cmap.extend(12u32.to_be_bytes());
    for v in [
        4u16,
        32,
        0,
        4,
        4,
        1,
        0,
        0x0041,
        0xffff,
        0,
        0x0041,
        0xffff,
        (-64i16) as u16,
        1,
        0,
        0,
    ] {
        cmap.extend(v.to_be_bytes());
    }

    let mut glyf = Vec::new();
    for v in [1i16, 0, 0, 800, 800] {
        glyf.extend(v.to_be_bytes());
    }
    glyf.extend(3u16.to_be_bytes());
    glyf.extend(0u16.to_be_bytes());
    glyf.extend([0x01u8; 4]);
    for v in [0i16, 800, 0, -800] {
        glyf.extend(v.to_be_bytes());
    }
    for v in [0i16, 0, 800, 0] {
        glyf.extend(v.to_be_bytes());
    }
    while !glyf.len().is_multiple_of(4) {
        glyf.push(0);
    }

    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5f0f_3cf5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[40..42].copy_from_slice(&800i16.to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&2u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for v in [500u16, 0, 900, 0] {
        hmtx.extend(v.to_be_bytes());
    }

    let mut loca = Vec::new();
    for off in [0u32, 0, glyf.len() as u32] {
        loca.extend(off.to_be_bytes());
    }

    let mut maxp = Vec::new();
    maxp.extend(0x0001_0000u32.to_be_bytes());
    maxp.extend(2u16.to_be_bytes());
    maxp.extend([0u8; 26]);

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let count = tables.len() as u16;
    let mut sfnt = Vec::new();
    sfnt.extend(0x0001_0000u32.to_be_bytes());
    sfnt.extend(count.to_be_bytes());
    sfnt.extend(64u16.to_be_bytes());
    sfnt.extend(2u16.to_be_bytes());
    sfnt.extend(48u16.to_be_bytes());

    let mut offset = 12 + tables.len() * 16;
    let mut payload = Vec::new();
    for (tag, data) in tables {
        let pad = (4 - (data.len() % 4)) % 4;
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sfnt.extend(tag);
        sfnt.extend(sum.to_be_bytes());
        sfnt.extend((offset as u32).to_be_bytes());
        sfnt.extend((data.len() as u32).to_be_bytes());
        payload.extend(&data);
        payload.extend(std::iter::repeat_n(0u8, pad));
        offset += data.len() + pad;
    }
    sfnt.extend(payload);
    sfnt
}

pub fn ps2_script(code: &[u8], text: &[u8]) -> Script {
    let mut payload = 0u32.to_le_bytes().to_vec();
    payload.extend_from_slice(code);
    payload.extend_from_slice(text);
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
        payload.len() as u32,
        0,
    ] {
        raw.extend(word.to_le_bytes());
    }
    raw.extend(payload.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
    Script::decode(&raw).expect("valid synthetic PS2A script")
}

pub fn push_call(code: &mut Vec<u8>, command: u16, words: &[u32]) {
    for &word in words {
        code.extend(0x0440u16.to_le_bytes());
        code.extend(4u16.to_le_bytes());
        code.extend(word.to_le_bytes());
    }
    code.extend(command.to_le_bytes());
}

pub fn build_vm_loop_script() -> Script {
    // Loop at pc = 0:
    //   var[8] = var[8] + 3
    //   var[12] = var[8]
    //   jump 0
    let int_lit = |val: i32| -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(0x0200u16.to_le_bytes());
        out.extend(0x0100u16.to_le_bytes());
        out.extend((val as u32).to_le_bytes());
        out.extend(0x020fu16.to_le_bytes());
        out
    };
    let var_ref = |offset: i32| -> Vec<u8> {
        let mut out = 0x0101u16.to_le_bytes().to_vec();
        out.extend(int_lit(offset));
        out
    };

    let mut code = Vec::new();
    code.extend(0x0200u16.to_le_bytes());
    code.extend(var_ref(8));
    code.extend(var_ref(8));
    code.extend(0x0100u16.to_le_bytes());
    code.extend(3u32.to_le_bytes());
    code.extend(0x0163u16.to_le_bytes()); // +
    code.extend(0x0170u16.to_le_bytes()); // =
    code.extend(0x020fu16.to_le_bytes());

    code.extend(0x0200u16.to_le_bytes());
    code.extend(var_ref(12));
    code.extend(var_ref(8));
    code.extend(0x0170u16.to_le_bytes()); // =
    code.extend(0x020fu16.to_le_bytes());

    code.extend(0x0400u16.to_le_bytes());
    code.extend(0u32.to_le_bytes());

    ps2_script(&code, b"\0")
}

// ---------------------------------------------------------------------------
// Synthetic JBP1 / JBPD / JBPE bitstream builders with active AC coefficients
// ---------------------------------------------------------------------------

const JBP_FLAGS: u32 = 0x58c0_0002;
const JBP_DC_FREQ: [u32; 16] = [18, 12, 10, 8, 6, 5, 4, 3, 2, 2, 1, 1, 1, 1, 1, 1];
const JBP_AC_FREQ: [u32; 16] = [20, 14, 10, 7, 5, 4, 3, 2, 1, 1, 1, 1, 1, 1, 1, 24];
/// Zero-run table (`advance = runs[selector] + 1`). `runs[0] == 0` guarantees any run
/// length can be decomposed cleanly.
const JBP_RUNS: [u8; 16] = [0, 1, 2, 3, 5, 7, 11, 15, 0, 0, 0, 0, 0, 0, 0, 0];

fn jbp_huffman_codes(freq: &[u32; 16]) -> Vec<Vec<u8>> {
    let mut weights: Vec<u64> = freq.iter().map(|&w| u64::from(w)).collect();
    let mut active = vec![true; 16];
    let mut children = vec![[0usize; 2]; 16];
    for _ in 0..15 {
        let mut ids: Vec<usize> = (0..weights.len()).filter(|&i| active[i]).collect();
        ids.sort_by_key(|&i| (weights[i], i));
        let (a, b) = (ids[0], ids[1]);
        active[a] = false;
        active[b] = false;
        weights.push(weights[a] + weights[b]);
        active.push(true);
        children.push([a, b]);
    }
    let mut out = vec![Vec::new(); 16];
    let mut stack = vec![(30usize, Vec::new())];
    while let Some((node, path)) = stack.pop() {
        if node < 16 {
            out[node] = path;
            continue;
        }
        for (bit, &child) in children[node].iter().enumerate() {
            let mut next = path.clone();
            next.push(bit as u8);
            stack.push((child, next));
        }
    }
    out
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    #[inline]
    fn bit(&mut self, bit: u8) {
        if self.bits.is_multiple_of(8) {
            self.bytes.push(0);
        }
        *self.bytes.last_mut().expect("non-empty") |= bit << (self.bits & 7);
        self.bits += 1;
    }

    #[inline]
    fn code(&mut self, code: &[u8]) {
        for &b in code {
            self.bit(b);
        }
    }

    #[inline]
    fn value(&mut self, codes: &[Vec<u8>], value: i32) {
        let n = if value == 0 {
            0
        } else {
            32 - value.unsigned_abs().leading_zeros()
        };
        self.code(&codes[n as usize]);
        let raw = if value < 0 {
            value + (1 << n) - 1
        } else {
            value
        };
        for i in (0..n).rev() {
            self.bit(((raw >> i) & 1) as u8);
        }
    }

    fn zero_run(&mut self, ac_codes: &[Vec<u8>], mut gap: usize) {
        while gap > 0 {
            let mut best = 0usize;
            for (idx, &run) in JBP_RUNS[..8].iter().enumerate() {
                let adv = usize::from(run) + 1;
                if adv <= gap {
                    best = idx;
                }
            }
            self.code(&ac_codes[0]);
            for _ in 0..best {
                self.bit(1);
            }
            self.bit(0);
            gap -= usize::from(JBP_RUNS[best]) + 1;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
        self.bytes
    }
}

// Scan positions hitting all rows 1..=7 (with DC covering row 0) and all columns 0..=7
// in zigzag `ORDER`:
//   2->(1,0), 3->(2,0), 4->(1,1), 7->(1,2), 13->(1,3), 16->(1,4), 18->(3,2),
//   19->(4,1), 20->(5,0), 21->(6,0), 26->(1,5), 29->(1,6), 35->(7,0), 42->(1,7).
const JBP_FULL_AC_POSITIONS: [usize; 14] = [2, 3, 4, 7, 13, 16, 18, 19, 20, 21, 26, 29, 35, 42];
const JBP_SPARSE_AC_POSITIONS: [usize; 3] = [1, 2, 4];

/// Emits a realistic non-DC-only AC pattern for block `block_idx`.
///
/// 75% of blocks populate scan positions spanning all 8 columns and all 8 rows
/// (`ac_cols == 0xff` in JBP1 and `row_mask == 0xff` in JBPD) so the full SIMD
/// 8x8 iDCT path is exercised on every frame; 25% use a compact low-frequency
/// pattern matching flat anime regions.
fn emit_jbp_ac_block(ac: &mut BitWriter, ac_codes: &[Vec<u8>], block_idx: usize, is_alpha: bool) {
    let positions: &[usize] = if block_idx.is_multiple_of(4) {
        &JBP_SPARSE_AC_POSITIONS
    } else {
        &JBP_FULL_AC_POSITIONS
    };
    let mut cursor = 1usize;
    let mut hash = (block_idx as u32)
        .wrapping_mul(2_654_435_761)
        .wrapping_add(0x9e37_79b9);
    for (k, &target) in positions.iter().enumerate() {
        if target > cursor {
            ac.zero_run(ac_codes, target - cursor);
            cursor = target;
        }
        hash = hash.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let mag = if is_alpha {
            4 + ((hash >> 24) as i32 % 18)
        } else {
            6 + ((hash >> 24) as i32 % 28)
        };
        let coeff = if ((hash >> 20) ^ (k as u32)) & 1 == 0 {
            mag
        } else {
            -mag
        };
        ac.value(ac_codes, coeff);
        cursor += 1;
    }
    ac.code(&ac_codes[15]);
}

/// Generates a valid synthetic `JBP1` bitstream of dimensions `width x height`.
pub fn build_jbp1_stream(width: u16, height: u16) -> Vec<u8> {
    let dc_codes = jbp_huffman_codes(&JBP_DC_FREQ);
    let ac_codes = jbp_huffman_codes(&JBP_AC_FREQ);
    let mcu_cols = usize::from(width).div_ceil(16);
    let mcu_rows = usize::from(height).div_ceil(16);
    let total_blocks = mcu_cols * mcu_rows * 6;

    let mut dc = BitWriter::default();
    let mut ac = BitWriter::default();
    let mut prev_dc = 0i32;
    for block_idx in 0..total_blocks {
        let channel = block_idx % 6;
        let mcu = block_idx / 6;
        let dc_val = if channel < 4 {
            // Luma DC in [-360, 360] -> pixel luma around [83, 173].
            (((mcu * 37 + channel * 53) % 721) as i32) - 360
        } else {
            // Chroma DC in [-144, 144] -> Cb/Cr around [-18, 18].
            (((mcu * 29 + channel * 41) % 289) as i32) - 144
        };
        dc.value(&dc_codes, dc_val - prev_dc);
        prev_dc = dc_val;
        emit_jbp_ac_block(&mut ac, &ac_codes, block_idx, false);
    }

    let (dc_bytes, ac_bytes) = (dc.finish(), ac.finish());
    let mut out = Vec::with_capacity(44 + 272 + dc_bytes.len() + ac_bytes.len());
    out.extend_from_slice(b"JBP1");
    for word in [
        44u32,
        JBP_FLAGS,
        100,
        u32::from(width) | (u32::from(height) << 16),
        24,
        0,
        dc_bytes.len() as u32,
        ac_bytes.len() as u32,
    ] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&[0u8; 8]);
    for f in JBP_DC_FREQ.iter().chain(&JBP_AC_FREQ) {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out.extend_from_slice(&JBP_RUNS);
    out.extend_from_slice(&[1u8; 128]);
    out.extend_from_slice(&dc_bytes);
    out.extend_from_slice(&ac_bytes);
    out
}

/// Generates a valid synthetic CMV6 `JBPD` (`alpha = false`) or CMV8 `JBPE` (`alpha = true`)
/// multi-tile frame of dimensions `width x height` with active AC coefficients.
pub fn build_jbpd_or_jbpe_stream(width: u16, height: u16, alpha: bool) -> Vec<u8> {
    let dc_codes = jbp_huffman_codes(&JBP_DC_FREQ);
    let ac_codes = jbp_huffman_codes(&JBP_AC_FREQ);
    let w = usize::from(width);
    let h = usize::from(height);
    let tile_rows = h.div_ceil(256);
    let tile_cols = w.div_ceil(256);
    let tile_count = tile_rows * tile_cols;
    let per_mcu = if alpha { 10 } else { 6 };

    let mut tiles = Vec::with_capacity(tile_count * 2);
    let mut total_mcus = 0usize;
    for tr in 0..tile_rows {
        let ty = tr * 256;
        let nr = (h - ty).min(256).div_ceil(16);
        for tc in 0..tile_cols {
            let tx = tc * 256;
            let nc = (w - tx).min(256).div_ceil(16);
            tiles.push(nr as u8);
            tiles.push(nc as u8);
            total_mcus += nr * nc;
        }
    }
    let total_blocks = total_mcus * per_mcu;

    let mut dc = BitWriter::default();
    let mut ac = BitWriter::default();
    let mut prev_dc = 0i32;
    for block_idx in 0..total_blocks {
        let channel = block_idx % per_mcu;
        let mcu = block_idx / per_mcu;
        let dc_val = match channel {
            0..4 => (((mcu * 43 + channel * 61) % 721) as i32) - 360,
            4 | 5 => (((mcu * 31 + channel * 47) % 289) as i32) - 144,
            // JBPE alpha has no +128 level shift; DC in [-64, 2112] spans 0..=255 plus safe
            // clamp-margin samples within [-128, 383].
            _ => (((mcu * 79 + channel * 113) % 2177) as i32) - 64,
        };
        dc.value(&dc_codes, dc_val - prev_dc);
        prev_dc = dc_val;
        emit_jbp_ac_block(&mut ac, &ac_codes, block_idx, channel >= 6);
    }

    let (dc_bytes, ac_bytes) = (dc.finish(), ac.finish());
    let mut out = vec![0u8; 48];
    out[..4].copy_from_slice(if alpha { b"JBPE" } else { b"JBPD" });
    for (at, v) in [
        (4usize, 44u32),
        (8, JBP_FLAGS),
        (16, u32::from(width) | (u32::from(height) << 16)),
        (20, if alpha { 32 } else { 24 }),
        (28, dc_bytes.len() as u32),
        (32, ac_bytes.len() as u32),
    ] {
        out[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    for f in JBP_DC_FREQ.iter().chain(&JBP_AC_FREQ) {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out.extend_from_slice(&JBP_RUNS);
    out.extend_from_slice(&[1u8; 128]);
    if alpha {
        out.extend_from_slice(&[1u8; 64]);
        out.extend_from_slice(&(total_blocks as u32).to_le_bytes());
    }
    let layout_word = (tile_rows as u32) | ((tile_cols as u32) << 8) | ((tile_count as u32) << 16);
    out.extend_from_slice(&layout_word.to_le_bytes());
    out.extend_from_slice(&tiles);
    let pad = (4 + tiles.len()).next_multiple_of(4) - (4 + tiles.len());
    out.extend(std::iter::repeat_n(0u8, pad));
    out.extend_from_slice(&dc_bytes);
    out.extend_from_slice(&ac_bytes);
    out
}

// ---------------------------------------------------------------------------
// Synthetic CVNS scene with opaque BG, translucent sprite, image mask, and wipe
// ---------------------------------------------------------------------------

fn make_cvns_layer(name: &[u8], pixels: RgbaImage, use_alpha: bool) -> CvnsImageLayer {
    CvnsImageLayer {
        name: name.to_vec(),
        part: Vec::new(),
        frame: None,
        fill_color: None,
        captured: false,
        pixels,
        filtered: None,
        use_alpha,
        dx: 0,
        dy: 0,
        filter_mode: 0,
        filter_arg: 0,
        monochrome: 0x00ff_ffff,
        hsl_from: -1,
        hsl_to: -1,
        rgb_mul: -1,
    }
}

fn make_cvns_buffer(layer: CvnsImageLayer, mask: Option<CvnsMaskLayer>) -> CvnsImageBuffer {
    let mut layers = vec![None; CVNS_LAYERS];
    layers[0] = Some(layer);
    CvnsImageBuffer {
        layers,
        composited: None,
        mask,
    }
}

pub fn build_cvns_scene(width: u32, height: u32) -> CvnsScene {
    let bg_pixels = RgbaImage::new(
        width,
        height,
        synthetic_rgba_bytes(width, height, AlphaProfile::Opaque),
    )
    .expect("valid CVNS background");

    let char_w = (width / 2).max(32);
    let char_h = (height * 4 / 5).max(32);
    let char_pixels = RgbaImage::new(
        char_w,
        char_h,
        synthetic_rgba_bytes(char_w, char_h, AlphaProfile::VnPortrait),
    )
    .expect("valid CVNS character");

    let overlay_pixels = RgbaImage::new(
        width,
        height,
        synthetic_rgba_bytes(width, height, AlphaProfile::Translucent),
    )
    .expect("valid CVNS overlay");

    let mask_data: Vec<u8> = (0..(width * height) as usize)
        .map(|i| (((i % width as usize) * 255) / (width as usize).max(1)) as u8)
        .collect();
    let img_mask = CvnsMaskLayer {
        name: b"vignette.mask".to_vec(),
        width,
        height,
        data: mask_data.clone(),
    };

    let mut scene = CvnsScene {
        images: vec![None; CVNS_IMAGES],
        sprites: vec![None; CVNS_SPRITES],
        fade: None,
        mask_transition: None,
        quake: None,
        cg_seen: Default::default(),
    };
    scene.images[0] = Some(make_cvns_buffer(
        make_cvns_layer(b"bg01", bg_pixels, false),
        None,
    ));
    scene.images[1] = Some(make_cvns_buffer(
        make_cvns_layer(b"ch01", char_pixels, true),
        Some(img_mask),
    ));
    scene.images[2] = Some(make_cvns_buffer(
        make_cvns_layer(b"fx01", overlay_pixels, true),
        None,
    ));

    // CVNS sorts sprites by `Reverse(z)`: higher `z` draws first (background), lower `z` last.
    // Sprite 0: full-screen opaque background.
    scene.sprites[0] = Some(CvnsSprite {
        kind: CvnsSpriteKind::Image,
        image_slot: 0,
        src_rect: [0, 0, width as i32, height as i32],
        w: width as i32,
        h: height as i32,
        z: 30,
        alpha: 256,
        ..CvnsSprite::default()
    });
    // Sprite 1: translucent masked character portrait with slight warm tint.
    scene.sprites[1] = Some(CvnsSprite {
        kind: CvnsSpriteKind::Image,
        image_slot: 1,
        src_rect: [0, 0, char_w as i32, char_h as i32],
        x: (width / 4) as i32,
        y: (height / 5) as i32,
        w: char_w as i32,
        h: char_h as i32,
        z: 20,
        alpha: 224,
        color: 0x00ff_e0c0,
        color_strength: 220,
        ..CvnsSprite::default()
    });
    // Sprite 2: foreground additive glow driven by `scene.mask_transition` (`mask_mode == -200`).
    scene.sprites[2] = Some(CvnsSprite {
        kind: CvnsSpriteKind::Image,
        image_slot: 2,
        src_rect: [0, 0, width as i32, height as i32],
        w: width as i32,
        h: height as i32,
        z: 10,
        blend_mode: 1,
        alpha: 160,
        mask_mode: -200,
        ..CvnsSprite::default()
    });

    let mut thresholds = [0u32; 256];
    for (i, slot) in thresholds.iter_mut().enumerate() {
        *slot = (i as u32 * 500) / 255;
    }
    scene.mask_transition = Some(CvnsMaskTransition {
        sprite_slot: 2,
        reveal: true,
        duration_ms: 500,
        ramp_ms: 120,
        elapsed_ms: 310,
        width,
        height,
        mask: mask_data,
        thresholds,
    });

    scene
}

/// Generates deterministic 44.1 kHz mono speech-like PCM samples (fundamental + harmonics).
pub fn synthetic_voice_pcm(samples: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(samples);
    for n in 0..samples {
        let t = n as f64 / 44_100.0;
        let f0 = 180.0 + 35.0 * (std::f64::consts::TAU * 2.5 * t).sin();
        let wave = 0.60 * (std::f64::consts::TAU * f0 * t).sin()
            + 0.25 * (std::f64::consts::TAU * 2.0 * f0 * t).sin()
            + 0.15 * (std::f64::consts::TAU * 3.0 * f0 * t).sin();
        out.push((wave * 18_000.0) as i16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jbp_full_positions_cover_all_rows_and_columns() {
        const ORDER: [usize; 64] = [
            0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34,
            27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37,
            44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
        ];
        let mut row_mask = 1u8; // DC sets row 0.
        let mut ac_cols = 0u8;
        for win in JBP_FULL_AC_POSITIONS.windows(2) {
            assert!(win[0] < win[1], "scan positions must be strictly ascending");
        }
        for &pos in &JBP_FULL_AC_POSITIONS {
            let at = ORDER[pos];
            row_mask |= 1 << (at >> 3);
            if at >= 8 {
                ac_cols |= 1 << (at & 7);
            }
        }
        assert_eq!(row_mask, 0xff);
        assert_eq!(ac_cols, 0xff);
    }

    #[test]
    fn vn_portrait_alpha_distribution_matches_target_ratios() {
        let bytes = synthetic_rgba_bytes(320, 180, AlphaProfile::VnPortrait);
        let total = (320 * 180) as f64;
        let (mut zero, mut full, mut partial) = (0usize, 0usize, 0usize);
        for px in bytes.as_chunks::<4>().0 {
            match px[3] {
                0 => zero += 1,
                255 => full += 1,
                _ => partial += 1,
            }
        }
        let z_pct = zero as f64 / total;
        let f_pct = full as f64 / total;
        let p_pct = partial as f64 / total;
        assert!((0.66..=0.74).contains(&z_pct), "transparent={z_pct:.3}");
        assert!((0.17..=0.23).contains(&f_pct), "opaque={f_pct:.3}");
        assert!((0.08..=0.13).contains(&p_pct), "translucent={p_pct:.3}");
    }
}
