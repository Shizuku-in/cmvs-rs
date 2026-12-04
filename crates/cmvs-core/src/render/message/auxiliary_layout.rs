//! Auxiliary text content: 0x238b layout (0x14002f3e0), 0x2390 measurement (0x14002f120)
//! and the glyph half of the 0x14002edb0 frame update, which attaches glyphs inside the
//! bounds to atlas cells and detaches the others. Addresses refer to the documented binary.
use super::{
    auxiliary::{AuxiliaryGlyph, AuxiliaryText},
    kinsoku::{ScanOptions, plan_text_breaks},
};
use crate::FormatError;
use crate::TextEncoding;

// Shift-JIS keeps the original four no-break codes from `TextEncoding::no_break_codes`
// while +128 is set; GBK and UTF-8 use the extended CJK kinsoku planner (`kinsoku.rs`)
// while +128 is set. The voiced mark comes from `TextEncoding::voiced_mark` (remaining
// the fixed Shift-JIS immediate under GBK and U+309B under UTF-8).
/// 0x14002eb10 searches cells 1..1023 of the 1024-byte table at +416.
const CELLS: u16 = 1024;
/// 0x140073c80 passes a stack local as the measured ruby-line flag array; the frame holds
/// 22 entries below its saved registers.
const MEASURE_FLAGS: u32 = 22;

/// Glyph records and the final pen of one 0x238b call, applied by `append`.
pub(super) struct TextLayout {
    pub(super) glyphs: Vec<AuxiliaryGlyph>,
    pub(super) pen: [f32; 2],
    pub(super) line_break_scratch: Option<[u32; 2]>,
}

impl AuxiliaryText {
    fn float(&self, at: u16) -> f32 {
        f32::from_bits(self.words[&at])
    }

    fn limit(&self) -> f32 {
        let size = self.words[&48] as i32 as f32;
        (self.float(16) + self.float(24)) - (size + self.float(52))
    }

    /// Wrap test shared by layout and measurement: the pen is at or past the area's right
    /// edge less one glyph cell.
    fn at_edge(&self, x: f32) -> bool {
        x >= self.limit()
    }

    /// 0x14002f3e0 with a3 = -1 (the only call, from 0x140073a80). The line counter starts
    /// at zero for each call and indexes the ruby-line flags +212..+340 that the call clears
    /// first, so only the every-line flag +200 reserves the ruby height +204. Ruby text is
    /// skipped; its base characters are laid out without the voiced-mark rule.
    pub(super) fn layout(
        &self,
        encoding: TextEncoding,
        text: &[u8],
    ) -> Result<TextLayout, &'static str> {
        let byte = |i: usize| text.get(i).copied().unwrap_or(0);
        let size = self.words[&48];
        let size_f = size as i32 as f32;
        let gradient = match self.words[&148] {
            value @ 1..=3 => value,
            _ => 0,
        };
        let template = AuxiliaryGlyph {
            face: self.face.clone(),
            revision_alpha: self.revision_alpha,
            code: 0,
            position: [0, 0],
            size,
            colors: [self.words[&132], self.words[&136]],
            gradient,
            outline: [self.words[&140], self.words[&144]],
            cell: 0,
            layer: 0,
        };
        let no_break = self.words[&128] != 0;
        let no_break_codes = encoding.no_break_codes();
        let (mut x, mut y) = (self.float(176), self.float(180));
        let mut plan = if encoding.uses_extended_kinsoku() && no_break {
            let spacing = self.float(52);
            Some(plan_text_breaks(
                text,
                ScanOptions {
                    encoding,
                    rules: None,
                    atomic_ruby: false,
                    literal_escapes: false,
                    clear_resets_x: false,
                    stop_on_unknown_escape: false,
                    unchecked_pairs: true,
                    reject_ruby_with_rules: false,
                    auxiliary_escape_bounds: true,
                    unknown_escape_err: "unknown auxiliary text escape loops forever",
                },
                x,
                self.float(16),
                self.limit(),
                |code, is_wide, in_ruby| {
                    let adv = if in_ruby {
                        size_f
                    } else if !is_wide {
                        size_f * 0.5
                    } else if code == encoding.voiced_mark() {
                        size_f * 0.5 - size_f / 5.0
                    } else {
                        size_f
                    };
                    Ok(adv + spacing)
                },
            )?)
        } else {
            None
        };
        let mut line = 0u32;
        let mut glyphs = Vec::new();
        // 0x14002f581 / 0x14002f6c9 / 0x14002f877: a line feed after the wrap test.
        let wrap = |x: &mut f32, y: &mut f32, line: &mut u32| -> Result<(), &'static str> {
            *line += 1;
            if *line >= 32 {
                return Err("auxiliary text exceeds the 32 cleared ruby-line flags");
            }
            if self.words[&200] != 0 {
                *y += self.words[&204] as i32 as f32;
            }
            *x = self.float(16);
            *y += size_f + self.float(56);
            Ok(())
        };
        let truncate = |v: f32| {
            if (-2147483648.0..2147483648.0).contains(&v) {
                v as i32
            } else {
                i32::MIN
            }
        };
        let mut i = 0;
        while byte(i) != 0 {
            let token_offset = i;
            let first = byte(i);
            if first == b'\\' {
                match byte(i + 1) {
                    b'c' | b't' => i += 2,
                    b'n' => {
                        // Raw +16 copy; neither the line counter nor the ruby height moves.
                        x = self.float(16);
                        y += size_f + self.float(56);
                        i += 2;
                    }
                    b'w' => i += 3,
                    _ => return Err("unknown auxiliary text escape loops forever"),
                }
                if i > text.len() {
                    return Err("auxiliary text escape reads past the terminator");
                }
                continue;
            }
            if first == b'{' {
                i += 1;
                loop {
                    let char_offset = i;
                    let b = byte(i);
                    if b == 0 {
                        return Err("unterminated auxiliary ruby group");
                    }
                    if let Some((code, len)) = encoding.wide_at_unchecked(text, i)? {
                        i += len;
                        let should_wrap = match &mut plan {
                            Some(plan) => plan.take(char_offset),
                            None => {
                                self.at_edge(x) && !(no_break && no_break_codes.contains(&code))
                            }
                        };
                        if should_wrap {
                            wrap(&mut x, &mut y, &mut line)?;
                        }
                        glyphs.push(AuxiliaryGlyph {
                            code,
                            position: [truncate(x), truncate(y)],
                            ..template.clone()
                        });
                        x += size_f + self.float(52);
                    } else {
                        i += 1;
                        if b == b'/' {
                            break;
                        }
                    }
                }
                loop {
                    let b = byte(i);
                    if b == 0 {
                        return Err("unterminated auxiliary ruby group");
                    }
                    if let Some((_, len)) = encoding.wide_at_unchecked(text, i)? {
                        i += len;
                    } else {
                        i += 1;
                        if b == b'}' {
                            break;
                        }
                    }
                }
                continue;
            }
            let wide = encoding.wide_at_unchecked(text, i)?;
            let (code, len) = wide.unwrap_or((first as i8 as i16 as u16, 1));
            i += len;
            let should_wrap = match &mut plan {
                Some(plan) => plan.take(token_offset),
                None => self.at_edge(x) && !(no_break && no_break_codes.contains(&code)),
            };
            if should_wrap {
                wrap(&mut x, &mut y, &mut line)?;
            }
            let mut position = [truncate(x), truncate(y)];
            if wide.is_none() {
                // The legacy output routine's width operand is undefined. Use the
                // fixed half-cell advance from its companion measurement routine.
                x += size_f * 0.5 + self.float(52);
            } else if code == encoding.voiced_mark() {
                position[0] = (position[0] as u32).wrapping_sub(size / 5) as i32;
                x += (size_f * 0.5 - size_f / 5.0) + self.float(52);
            } else {
                x += size_f + self.float(52);
            }
            glyphs.push(AuxiliaryGlyph {
                code,
                position,
                ..template.clone()
            });
        }
        Ok(TextLayout {
            glyphs,
            pen: [x, y],
            line_break_scratch: None,
        })
    }

    /// Commits a layout of this group's current state.
    pub(super) fn append(&mut self, layout: TextLayout) {
        if let Some(scratch) = layout.line_break_scratch {
            self.line_break_scratch = scratch;
        }
        for at in (212..340).step_by(4) {
            self.words.insert(at, 0);
        }
        self.words.insert(176, layout.pen[0].to_bits());
        self.words.insert(180, layout.pen[1].to_bits());
        self.glyphs.extend(layout.glyphs);
    }

    /// 0x14002f120 from the current pen: (lines, widest line, last line), widths counted in
    /// encoded bytes (two per double-byte character). An unknown escape ends the
    /// measurement early.
    pub(super) fn measure(
        &self,
        encoding: TextEncoding,
        text: &[u8],
    ) -> Result<[u32; 3], &'static str> {
        let byte = |i: usize| text.get(i).copied().unwrap_or(0);
        let size_f = self.words[&48] as i32 as f32;
        let no_break = self.words[&128] != 0;
        let mut x = self.float(176);
        let mut plan = if encoding.uses_extended_kinsoku() && no_break {
            let spacing = self.float(52);
            Some(plan_text_breaks(
                text,
                ScanOptions {
                    encoding,
                    rules: None,
                    atomic_ruby: true,
                    literal_escapes: false,
                    clear_resets_x: false,
                    stop_on_unknown_escape: true,
                    unchecked_pairs: true,
                    reject_ruby_with_rules: false,
                    auxiliary_escape_bounds: true,
                    unknown_escape_err: "unknown auxiliary text escape",
                },
                x,
                self.float(16),
                self.limit(),
                |_, is_wide, in_ruby| {
                    Ok((if is_wide || in_ruby {
                        size_f
                    } else {
                        size_f * 0.5
                    }) + spacing)
                },
            )?)
        } else {
            None
        };
        let (mut columns, mut lines, mut widest) = (0u32, 0u32, 0u32);
        let mut i = 0;
        while byte(i) != 0 {
            let token_offset = i;
            let first = byte(i);
            if first == b'\\' {
                match byte(i + 1) {
                    b'c' | b't' => i += 2,
                    b'n' => {
                        x = self.float(16);
                        i += 2;
                        columns = 0;
                        lines += 1;
                    }
                    b'w' => i += 3,
                    _ => break,
                }
                if i > text.len() {
                    return Err("auxiliary text escape reads past the terminator");
                }
                continue;
            }
            if first == b'{' {
                let should_wrap = match &mut plan {
                    Some(plan) => plan.take(token_offset),
                    None => self.at_edge(x),
                };
                if should_wrap {
                    x = self.float(16);
                    lines += 1;
                    columns = 0;
                }
                if lines >= MEASURE_FLAGS {
                    return Err("measured ruby line overwrites the caller's stack frame");
                }
                i += 1;
                loop {
                    let b = byte(i);
                    if b == 0 {
                        return Err("unterminated auxiliary ruby group");
                    }
                    if let Some((_, len)) = encoding.wide_at_unchecked(text, i)? {
                        columns += 2;
                        i += len;
                        x += size_f + self.float(52);
                        widest = widest.max(columns);
                    } else {
                        i += 1;
                        if b == b'/' {
                            break;
                        }
                    }
                }
                loop {
                    let b = byte(i);
                    if b == 0 {
                        return Err("unterminated auxiliary ruby group");
                    }
                    if let Some((_, len)) = encoding.wide_at_unchecked(text, i)? {
                        i += len;
                    } else {
                        i += 1;
                        if b == b'}' {
                            break;
                        }
                    }
                }
                continue;
            }
            if let Some((code, len)) = encoding.wide_at_unchecked(text, i)? {
                i += len;
                let advance = size_f + self.float(52);
                let should_wrap = match &mut plan {
                    Some(plan) => plan.take(token_offset),
                    None => {
                        x >= (self.float(16) + self.float(24)) - advance
                            && !(no_break && encoding.no_break_codes().contains(&code))
                    }
                };
                if should_wrap {
                    columns = 0;
                    lines += 1;
                    x = self.float(16);
                }
                columns += 2;
                x += advance;
            } else {
                i += 1;
                let should_wrap = match &mut plan {
                    Some(plan) => plan.take(token_offset),
                    None => x >= (self.float(16) + self.float(24)) - (self.float(52) + size_f),
                };
                if should_wrap {
                    x = self.float(16);
                    lines += 1;
                    columns = 0;
                }
                columns += 1;
                x += size_f * 0.5 + self.float(52);
            }
            widest = widest.max(columns);
        }
        Ok([lines.wrapping_add(1), widest, columns])
    }

    /// Glyph half of 0x14002edb0, after the motion: in record order, a glyph whose padded
    /// cell lies outside the bounds +32..+44 loses its attached object and cell; one inside
    /// without an object gets the lowest free cell (0x14002eb10) and is appended to the
    /// atlas object's list. With no free cell it stays detached and is retried next frame.
    pub(super) fn attach_glyphs(&mut self) -> Result<(), FormatError> {
        if self.glyphs.is_empty() {
            return Ok(());
        }
        let [left, top, width, height] = [32, 36, 40, 44].map(|at| self.float(at));
        let (right, bottom) = (left + width, top + height);
        let origin = [self.float(8), self.float(12)];
        for index in 0..self.glyphs.len() {
            let glyph = &self.glyphs[index];
            let x = glyph.position[0] as f32 + origin[0];
            let y = glyph.position[1] as f32 + origin[1];
            let size = glyph.size as i32 as f32;
            let outside = x - 2.0 > right
                || left > x + size + 2.0
                || y - 2.0 > bottom
                || top > y + size + 2.0;
            // Attached glyphs always hold a cell, since the search starts at 1.
            if outside {
                if glyph.cell != 0 {
                    self.attached.retain(|&i| i != index);
                    self.cells.remove(&glyph.cell);
                    self.atlas_regions.remove(&glyph.cell);
                    self.glyphs[index].cell = 0;
                }
            } else if glyph.cell == 0 {
                let Some(cell) = (1..CELLS).find(|c| !self.cells.contains(c)) else {
                    continue;
                };
                let region = self.check_cell(cell, glyph.size)?;
                self.cells.insert(cell);
                self.atlas_regions.insert(cell, region);
                self.glyphs[index].cell = cell;
                self.glyphs[index].layer = self.words[&172];
                self.attached.push(index);
            }
        }
        Ok(())
    }

    /// 0x14002eb10 scales the descriptor by +352 / +360 and places the cell with the atlas
    /// grid from creation, but sizes it from the current +48 (Aoitori: 0x1400313c0).
    /// Direct glyph rendering is equivalent only when the whole uploaded quad fits and
    /// no live glyph's pixels are overwritten. Mixed cached raster sizes stay rejected.
    fn check_cell(&self, cell: u16, glyph_size: u32) -> Result<[u32; 4], FormatError> {
        if [352, 356, 360].map(|at| self.words[&at])
            != [
                self.object.logical_size[0],
                self.object.logical_size[1],
                self.object.logical_size[0],
            ]
        {
            return Err(FormatError("scaled auxiliary glyphs are not verified"));
        }
        let side =
            (self.words[&352].wrapping_mul(self.words[&48]) / self.words[&360]).wrapping_add(6);
        if glyph_size != self.words[&48] {
            return Err(FormatError(
                "auxiliary cached glyph size differs from the current raster size",
            ));
        }
        let overflow = "auxiliary glyph cell lies outside the atlas texture";
        let cell = u32::from(cell);
        let x = side
            .checked_mul(cell % self.atlas.grid_side)
            .ok_or(FormatError(overflow))?;
        let y = (cell / self.atlas.cells_per_page)
            .checked_mul(self.atlas.texture_size[0])
            .and_then(|page| {
                side.checked_mul((cell % self.atlas.cells_per_page) / self.atlas.grid_side)
                    .and_then(|row| page.checked_add(row))
            })
            .ok_or(FormatError(overflow))?;
        // Native upload copies min(glyph size + 5, raster side); the child samples +4.
        // With matching raster sizes the entire sampled quad is freshly written.
        let extent = glyph_size.checked_add(5).ok_or(FormatError(overflow))?;
        if x.checked_add(extent)
            .is_none_or(|v| v > self.atlas.texture_size[0])
            || y.checked_add(extent)
                .is_none_or(|v| v > self.atlas.texture_size[1])
        {
            return Err(FormatError(overflow));
        }
        if self.atlas_regions.values().any(|&[old_x, old_y, w, h]| {
            x < old_x + w && old_x < x + extent && y < old_y + h && old_y < y + extent
        }) {
            return Err(FormatError("auxiliary atlas write overlaps a live glyph"));
        }
        Ok([x, y, extent, extent])
    }

    /// Returns the integer screen-space origin `[x, y]` of the auxiliary glyph atlas at unit scale.
    ///
    /// Returns `Err` if the atlas has a non-integral or out-of-`i32`-range position, non-unit
    /// scale, nonzero rotation, or opacity other than `255`.
    // Mode-5 draw state position (0x140020d3d) inherited by attached glyphs (with +88 == 4, 0x14003b420).
    pub fn glyph_origin(&self) -> Result<[i32; 2], FormatError> {
        let draw = self.object.draw.as_ref().expect("owned atlas draw state");
        if draw.words[18..21] != [1.0f32.to_bits(), 1.0f32.to_bits(), 0] || draw.words[17] != 255 {
            return Err(FormatError(
                "auxiliary atlas transform or opacity is not verified",
            ));
        }
        let position = [draw.words[11], draw.words[12]].map(f32::from_bits);
        if position
            .iter()
            .any(|v| v.fract() != 0.0 || !(-2147483648.0..2147483648.0).contains(v))
        {
            return Err(FormatError(
                "auxiliary atlas position is not an integral pixel",
            ));
        }
        Ok(position.map(|v| v as i32))
    }
}
