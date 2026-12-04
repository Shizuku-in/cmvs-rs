//! Font-cell text semantics, independently selected by the dispatch table.
//! Executable-bound profile declarations select the inspected command subset;
//! each binding points to its game evidence under docs/games/.
use super::{
    MessageHost, TextObject,
    auxiliary::{AuxiliaryGlyph, AuxiliaryText},
    auxiliary_layout::TextLayout,
    kinsoku::{BreakPlan, ScanOptions, plan_text_breaks},
    measure::Layout,
    output::{
        apply_planned_wrap, escape_w, line_end, new_line, parse_group, push, retime, ruby_layout,
        wraps,
    },
};
use crate::TextEncoding;
use crate::vm::bytecode::DecodeError;
#[derive(Debug, Default)]
pub(super) struct State {
    proportional: bool,
}

const ESCAPES: &str = "text escape that does not advance in the original";
fn append(
    encoding: TextEncoding,
    text: &mut TextObject,
    bytes: &[u8],
    skip: bool,
    settings: crate::host::settings::TextOutputSettings,
    proportional: bool,
    metrics: Option<&dyn super::GlyphMetrics>,
) -> Result<(), &'static str> {
    let mut x = text.cursor[0] as u32;
    let mut y = text.cursor[1] as u32;
    let mut line = 0u32;
    let size = text.glyph_size as u32;
    let spacing = text.spacing[0] as u32;
    let limit = line_end(text);
    let mut plan = if encoding.uses_extended_kinsoku() {
        Some(plan_text_breaks(
            bytes,
            ScanOptions {
                encoding,
                rules: text.line_break.as_ref(),
                atomic_ruby: true,
                literal_escapes: false,
                clear_resets_x: true,
                stop_on_unknown_escape: false,
                unchecked_pairs: false,
                reject_ruby_with_rules: false,
                auxiliary_escape_bounds: false,
                unknown_escape_err: ESCAPES,
            },
            x,
            text.area[0] as u32,
            limit,
            |code, is_wide, in_ruby| {
                let adv = if in_ruby {
                    output_width(text, code, size, proportional, metrics)?
                } else if code == encoding.voiced_mark() {
                    (size >> 1).wrapping_sub(size / 5)
                } else if proportional {
                    output_width(text, code, size, true, metrics)?
                } else if is_wide {
                    size
                } else {
                    size >> 1
                };
                Ok(adv.wrapping_add(spacing))
            },
        )?)
    } else {
        None
    };
    text.ruby_lines = if text.ruby {
        ruby_layout(encoding, text, bytes)?.0
    } else {
        [0; 32]
    };
    if text.ruby && (text.ruby_lines[0] != 0 || text.ruby_every_line) {
        y = y.wrapping_add(text.ruby_size as u32);
    }
    text.layout_scratch = [0; 2];
    let interval = if skip {
        0
    } else {
        settings.speed.wrapping_mul(text.char_delay as u32) / 10
    };
    let mut delay = 0u32;
    // `\wc` / `\ws` (v83): reveal glyphs at once until switched back; starts off per call.
    let mut instant = false;
    // 0x14005bc90's last-glyph pointer is uninitialized at the start of every call.
    let mut last = None;
    let mut i = 0;
    while i < bytes.len() && bytes[i] != 0 {
        let token_offset = i;
        let byte = bytes[i];
        if byte == b'\\' {
            match bytes.get(i + 1) {
                // 0x14005c46a..0x14005c4b8: no glyph or reveal interval for the newline.
                Some(b'n') => {
                    new_line(text, &mut line, &mut x, &mut y)?;
                    text.layout_scratch = [0; 2];
                    i += 2;
                }
                // `\c` (as 0x14005ad50): drop the glyphs and return the pen to the area
                // origin; the line count and ruby marks stay. The original's last-glyph
                // pointer then refers to a freed glyph, so it is forgotten here.
                Some(b'c') => {
                    text.glyphs.clear();
                    last = None;
                    x = text.area[0] as u32;
                    y = text.area[1] as u32;
                    i += 2;
                }
                // `\t` restarts the reveal delay (v104).
                Some(b't') => {
                    delay = 0;
                    i += 2;
                }
                Some(b'w') => {
                    let (length, selector) = escape_w(bytes, i)?;
                    if let Some(value) = selector {
                        instant = value;
                        if value {
                            delay = 0;
                        }
                    }
                    i += length;
                }
                _ => return Err(ESCAPES),
            }
            continue;
        }
        if byte == b'{' {
            let group = parse_group(encoding, bytes, i + 1)?;
            if proportional && group.base.iter().flatten().count() > 32 {
                return Err("ruby base exceeds the original's 32 glyph positions");
            }
            i = group.end;
            let should_wrap = match &mut plan {
                Some(plan) => apply_planned_wrap(text, plan, token_offset, 0, x, limit),
                None => wraps(encoding, text, 0, x, limit)?,
            };
            if should_wrap {
                new_line(text, &mut line, &mut x, &mut y)?;
                if text.line_break.is_some() {
                    text.layout_scratch = [0; 2];
                }
            }
            let (start, ruby_y, group_delay) = (x, y.wrapping_sub(text.ruby_size as u32), delay);
            let mut base_cells = Vec::new();
            for item in &group.base {
                if let Some(code) = *item {
                    last = Some(push(text, code, [x, y], size, settings.outline)?);
                    let width = output_width(text, code, size, proportional, metrics)?;
                    if proportional {
                        base_cells.push((x, width));
                    }
                    x = x.wrapping_add(width).wrapping_add(text.spacing[0] as u32);
                }
                delay = retime(text, last, delay, interval, instant, settings)?;
            }
            if !text.ruby {
                continue;
            }
            let ruby_size = text.ruby_size as u32;
            let count = group.ruby.iter().flatten().count() as u32;
            let width = x.wrapping_sub(start) << 10;
            let total = count.wrapping_mul(ruby_size) << 10;
            let ruby_widths = if proportional {
                group
                    .ruby
                    .iter()
                    .flatten()
                    .map(|&code| output_width(text, code, ruby_size, true, metrics))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };
            // 0x1400611f0: proportional ruby ignores extra ruby spacing. A run of
            // middle dots matching the base count is centred on each base cell. The dot
            // is the fixed code of the encoding (see TextEncoding::middle_dot).
            let dots = proportional
                && base_cells.len() == ruby_widths.len()
                && group
                    .ruby
                    .iter()
                    .flatten()
                    .all(|&code| code == encoding.middle_dot());
            let (mut ruby_x, step) = if proportional {
                let total = ruby_widths.iter().fold(0u32, |sum, &w| sum.wrapping_add(w));
                (
                    (start << 10)
                        .wrapping_add(width >> 1)
                        .wrapping_sub((total << 10) >> 1),
                    0,
                )
            } else if total <= width {
                let gap = (width - total).checked_div(count.wrapping_mul(2)).ok_or(
                    "ruby annotation without double-byte characters divides by zero in the original",
                )?;
                let step = (ruby_size << 9).wrapping_add(gap).wrapping_mul(2);
                (
                    (start << 10).wrapping_add(gap),
                    step.wrapping_add(text.ruby_spacing as u32),
                )
            } else {
                (
                    (start << 10).wrapping_sub((total - width) >> 1),
                    ruby_size << 10,
                )
            };
            let mut ruby_delay = group_delay;
            let mut ruby_index = 0;
            for item in &group.ruby {
                if let Some(code) = *item {
                    let glyph_x = if dots {
                        let (base_x, base_width) = base_cells[ruby_index];
                        base_x
                            .wrapping_add(base_width >> 1)
                            .wrapping_sub(ruby_widths[ruby_index] >> 1)
                    } else {
                        ruby_x >> 10
                    };
                    last = Some(push(
                        text,
                        code,
                        [glyph_x, ruby_y],
                        ruby_size,
                        settings.outline,
                    )?);
                    ruby_x = ruby_x.wrapping_add(if proportional {
                        ruby_widths[ruby_index] << 10
                    } else {
                        step
                    });
                    ruby_index += 1;
                }
                ruby_delay = retime(text, last, ruby_delay, interval, instant, settings)?;
            }
            continue;
        }
        let wide = encoding.wide_at(bytes, i, "truncated double-byte message character")?;
        let (code, wrap) = if let Some((code, len)) = wide {
            i += len;
            let should_wrap = match &mut plan {
                Some(plan) => apply_planned_wrap(text, plan, token_offset, code, x, limit),
                None => wraps(encoding, text, code, x, limit)?,
            };
            (code, should_wrap)
        } else {
            i += 1;
            // Sign-extended to the 16-bit character word.
            let code = byte as i8 as i16 as u16;
            let should_wrap = match &mut plan {
                Some(plan) => apply_planned_wrap(text, plan, token_offset, code, x, limit),
                None => {
                    if text.line_break.is_some() && x < limit {
                        text.layout_scratch[1] = u32::from(code);
                    }
                    x >= limit
                }
            };
            (code, should_wrap)
        };
        if wrap {
            new_line(text, &mut line, &mut x, &mut y)?;
            if text.line_break.is_some() {
                text.layout_scratch = [0; 2];
            }
        }
        let voiced = code == encoding.voiced_mark();
        let gx = if voiced { x.wrapping_sub(size / 5) } else { x };
        last = Some(push(text, code, [gx, y], size, settings.outline)?);
        delay = retime(text, last, delay, interval, instant, settings)?;
        let advance = if voiced {
            (size >> 1).wrapping_sub(size / 5)
        } else if proportional {
            output_width(text, code, size, true, metrics)?
        } else if wide.is_some() {
            size
        } else {
            size >> 1
        };
        x = x.wrapping_add(advance).wrapping_add(text.spacing[0] as u32);
    }
    text.cursor = [x as i32, y as i32];
    Ok(())
}

fn output_width(
    text: &TextObject,
    code: u16,
    size: u32,
    proportional: bool,
    metrics: Option<&dyn super::GlyphMetrics>,
) -> Result<u32, &'static str> {
    if proportional {
        metrics
            .ok_or("proportional text requires a font metrics backend")?
            .advance_width(&text.face, code, size, text.bold)
    } else {
        Ok(size)
    }
}

fn place(
    encoding: TextEncoding,
    text: &mut TextObject,
    bytes: &[u8],
    metrics: Option<&dyn super::GlyphMetrics>,
    outline: Option<u32>,
    proportional: bool,
) -> Result<(), &'static str> {
    text.ruby_lines = [0; 32];
    text.layout_scratch = [0; 2];
    let size = text.glyph_size as u32;
    let spacing = text.spacing[0] as u32;
    let limit = line_end(text);
    let mode = outline.unwrap_or(text.outline_mode);
    let (mut x, mut y) = (text.cursor[0] as u32, text.cursor[1] as u32);
    let mut plan = if encoding.uses_extended_kinsoku() {
        Some(plan_text_breaks(
            bytes,
            ScanOptions {
                encoding,
                rules: text.line_break.as_ref(),
                atomic_ruby: proportional,
                literal_escapes: false,
                clear_resets_x: false,
                stop_on_unknown_escape: false,
                unchecked_pairs: false,
                reject_ruby_with_rules: true,
                auxiliary_escape_bounds: false,
                unknown_escape_err: "direct text output escape would not advance in the original",
            },
            x,
            text.area[0] as u32,
            limit,
            |code, is_wide, in_ruby| {
                let adv = if in_ruby {
                    output_width(text, code, size, proportional, metrics)?
                } else if is_wide {
                    if code == encoding.voiced_mark() {
                        (size >> 1).wrapping_sub(size / 5)
                    } else {
                        output_width(text, code, size, proportional, metrics)?
                    }
                } else {
                    let metrics =
                        metrics.ok_or("direct single-byte text requires a font metrics backend")?;
                    if proportional {
                        metrics.advance_width(&text.face, code, size, text.bold)?
                    } else {
                        metrics
                            .styled_ink_width(&text.face, code, size, text.bold)?
                            .max(size >> 1)
                    }
                };
                Ok(adv.wrapping_add(spacing))
            },
        )?)
    } else {
        None
    };
    let mut line = 0u32;
    let mut i = 0;
    while let Some(&byte) = bytes.get(i).filter(|&&b| b != 0) {
        let token_offset = i;
        if byte == b'\\' {
            match bytes.get(i + 1) {
                Some(b'c' | b't') => i += 2,
                Some(b'n') => {
                    x = text.area[0] as u32;
                    y = y.wrapping_add(size).wrapping_add(text.spacing[1] as u32);
                    i += 2;
                }
                Some(b'w') if bytes.get(i + 2).is_some_and(|&b| b != 0) => i += 3,
                _ => return Err("direct text output escape would not advance in the original"),
            }
            continue;
        }
        if byte == b'{' {
            if text.line_break.is_some() {
                return Err("direct ruby groups under line-break rules are not modeled");
            }
            let group = parse_group(encoding, bytes, i + 1)?;
            if proportional {
                let should_wrap = match &mut plan {
                    Some(plan) => plan.take(token_offset),
                    None => x >= limit,
                };
                if should_wrap {
                    new_line(text, &mut line, &mut x, &mut y)?;
                }
            }
            for (&code, &char_offset) in group.base.iter().flatten().zip(&group.base_offsets) {
                if !proportional {
                    let should_wrap = match &mut plan {
                        Some(plan) => plan.take(char_offset),
                        None => wraps(encoding, text, code, x, limit)?,
                    };
                    if should_wrap {
                        new_line(text, &mut line, &mut x, &mut y)?;
                    }
                }
                push(text, code, [x, y], size, mode)?;
                let width = output_width(text, code, size, proportional, metrics)?;
                x = x.wrapping_add(width).wrapping_add(text.spacing[0] as u32);
            }
            i = group.end;
            continue;
        }
        let Some((code, len)) =
            encoding.wide_at(bytes, i, "truncated double-byte message character")?
        else {
            let metrics =
                metrics.ok_or("direct single-byte text requires a font metrics backend")?;
            let code = (byte as i8 as i16) as u16;
            let width = if proportional {
                metrics.advance_width(&text.face, code, size, text.bold)?
            } else {
                metrics
                    .styled_ink_width(&text.face, code, size, text.bold)?
                    .max(size >> 1)
            };
            let should_wrap = match &mut plan {
                Some(plan) => apply_planned_wrap(text, plan, token_offset, code, x, limit),
                None => {
                    if x < limit && text.line_break.is_some() {
                        text.layout_scratch[1] = u32::from(code);
                    }
                    x >= limit
                }
            };
            if should_wrap {
                new_line(text, &mut line, &mut x, &mut y)?;
                text.layout_scratch = [0; 2];
            }
            push(text, code, [x, y], size, mode)?;
            x = x.wrapping_add(width).wrapping_add(text.spacing[0] as u32);
            i += 1;
            continue;
        };
        i += len;
        let should_wrap = match &mut plan {
            Some(plan) => apply_planned_wrap(text, plan, token_offset, code, x, limit),
            None => wraps(encoding, text, code, x, limit)?,
        };
        if should_wrap {
            new_line(text, &mut line, &mut x, &mut y)?;
            if text.line_break.is_some() {
                text.layout_scratch = [0; 2];
            }
        }
        let (gx, advance) = if code == encoding.voiced_mark() {
            (x.wrapping_sub(size / 5), (size >> 1).wrapping_sub(size / 5))
        } else {
            (x, output_width(text, code, size, proportional, metrics)?)
        };
        push(text, code, [gx, y], size, mode)?;
        x = x.wrapping_add(advance).wrapping_add(text.spacing[0] as u32);
    }
    text.cursor = [x as i32, y as i32];
    Ok(())
}

/// Aoitori 0x140062aa0: pixel-width query, retaining the original wrap counters
/// and scratch effects while restoring the caller's pen. Ruby annotations are skipped.
pub(super) fn measure_pixels(
    encoding: TextEncoding,
    text: &TextObject,
    bytes: &[u8],
    proportional: bool,
    metrics: Option<&dyn super::GlyphMetrics>,
) -> Result<([u32; 3], [u32; 2]), &'static str> {
    let mut state = Layout {
        encoding,
        text,
        x: text.cursor[0] as u32,
        y: text.cursor[1] as u32,
        line: 0,
        count: 0,
        max: 0,
        overflow: 0,
        previous: 0,
    };
    let glyph_advance = |code: u16| -> Result<u32, &'static str> {
        let size = text.glyph_size as u32;
        let width = if proportional {
            metrics
                .ok_or("proportional text requires a font metrics backend")?
                .advance_width(&text.face, code, size, text.bold)?
        } else if encoding.is_wide_code(code) {
            size
        } else {
            metrics
                .ok_or("pixel text measurement requires a font metrics backend")?
                .styled_ink_width(&text.face, code, size, text.bold)?
        };
        Ok(width.wrapping_add(text.spacing[0] as u32))
    };
    let mut plan = if encoding.uses_extended_kinsoku() {
        Some(plan_text_breaks(
            bytes,
            ScanOptions {
                encoding,
                rules: text.line_break.as_ref(),
                atomic_ruby: true,
                literal_escapes: true,
                clear_resets_x: false,
                stop_on_unknown_escape: false,
                unchecked_pairs: false,
                reject_ruby_with_rules: false,
                auxiliary_escape_bounds: false,
                unknown_escape_err: "pixel text measurement escape would not advance in the original",
            },
            state.x,
            text.area[0] as u32,
            state.limit(),
            |code, _, _| glyph_advance(code),
        )?)
    } else {
        None
    };
    let add = |state: &mut Layout<'_>, code: u16| -> Result<(), &'static str> {
        let advance = glyph_advance(code)?;
        state.x = state.x.wrapping_add(advance);
        state.count = state.count.wrapping_add(advance);
        state.max = state.max.max(state.count);
        Ok(())
    };
    let mut i = 0;
    while let Some(&byte) = bytes.get(i).filter(|&&b| b != 0) {
        let token_offset = i;
        if byte == b'\\' {
            match bytes.get(i + 1) {
                Some(b'n') => state.newline(true, false)?,
                Some(b'c' | b't') => {}
                Some(b'w') if bytes.get(i + 2).is_some_and(|&b| b != 0) => {
                    i += 3;
                    continue;
                }
                Some(&code @ (b'"' | b'%' | b'@' | b'{' | b'}')) => {
                    let ch = u16::from(if code == b'@' { b'\\' } else { code });
                    if let Some(plan) = &mut plan {
                        state.planned_wrap(plan, token_offset, ch)?;
                    } else if state.x >= state.limit() {
                        state.newline(text.line_break.is_some(), true)?;
                    } else if text.line_break.is_some() {
                        state.previous = ch;
                    }
                    add(&mut state, ch)?;
                }
                _ => return Err("pixel text measurement escape would not advance in the original"),
            }
            i += 2;
        } else if byte == b'{' {
            if let Some(plan) = &mut plan {
                state.planned_wrap(plan, token_offset, 0)?;
            } else {
                state.ruby_wrap()?;
            }
            i += 1;
            for close in *b"/}" {
                loop {
                    let first = *bytes
                        .get(i)
                        .filter(|&&b| b != 0)
                        .ok_or("unterminated measured ruby group")?;
                    if let Some((code, len)) =
                        encoding.wide_at(bytes, i, "truncated measured ruby character")?
                    {
                        i += len;
                        if close == b'/' {
                            add(&mut state, code)?;
                        }
                        continue;
                    }
                    i += 1;
                    if first == close {
                        break;
                    }
                }
            }
        } else if let Some((code, len)) =
            encoding.wide_at(bytes, i, "truncated measured text character")?
        {
            if let Some(plan) = &mut plan {
                state.planned_wrap(plan, token_offset, code)?;
            } else {
                state.wide_wrap(code)?;
            }
            add(&mut state, code)?;
            i += len;
        } else {
            let code = byte as i8 as i16 as u16;
            if let Some(plan) = &mut plan {
                state.planned_wrap(plan, token_offset, code)?;
            } else if state.x >= state.limit() {
                state.newline(text.line_break.is_some(), true)?;
            } else if text.line_break.is_some() {
                state.previous = code;
            }
            add(&mut state, code)?;
            i += 1;
        }
    }
    Ok((
        [state.max, state.line + 1, state.count],
        [state.overflow, u32::from(state.previous)],
    ))
}
impl AuxiliaryText {
    pub(super) fn float_font_cells(&self, at: u16) -> f32 {
        f32::from_bits(self.word(at).expect("modeled field"))
    }
    pub(super) fn limit_font_cells(&self) -> f32 {
        (self.float_font_cells(16) + self.float_font_cells(24))
            - (self.word(48).unwrap() as i32 as f32 + self.float_font_cells(52))
    }
    fn at_edge_font_cells(&self, x: f32) -> bool {
        x >= self.limit_font_cells()
    }
    pub(super) fn apply_planned_wrap_font_cells(
        &self,
        plan: &mut BreakPlan,
        offset: usize,
        x: f32,
        code: u16,
        scratch: &mut [u32; 2],
    ) -> bool {
        let wrapped = plan.take(offset);
        if !wrapped && self.line_break.is_some() {
            if !self.at_edge_font_cells(x) {
                scratch[1] = u32::from(code);
            } else {
                scratch[0] = scratch[0].wrapping_add(1);
            }
        }
        wrapped
    }
    // 0x1400321a0, a2=0. JB/JNB at +0x98/+0xb1 compare the counters unsigned.
    pub(super) fn wraps_font_cells(
        &self,
        encoding: TextEncoding,
        x: f32,
        code: u16,
        simple: bool,
        scratch: &mut [u32; 2],
    ) -> Result<bool, &'static str> {
        let no_break = self.word(128).expect("modeled field") != 0;
        let Some(rules) = &self.line_break else {
            return Ok(self.at_edge_font_cells(x)
                && (simple || !(no_break && encoding.no_break_codes().contains(&code))));
        };
        if !self.at_edge_font_cells(x) {
            scratch[1] = u32::from(code);
            return Ok(false);
        }
        if !simple && no_break {
            let kind = super::measure::line_break_kind(encoding, rules, code)?;
            if kind == 1 || (kind == 2 && scratch[1] == u32::from(code)) {
                scratch[0] = scratch[0].wrapping_add(1);
                return Ok((rules.max_overflow as u32) < scratch[0]);
            }
        }
        Ok(true)
    }
    pub(super) fn layout_font_cells(
        &self,
        encoding: TextEncoding,
        text: &[u8],
        proportional: bool,
        metrics: Option<&dyn super::GlyphMetrics>,
    ) -> Result<TextLayout, &'static str> {
        let byte = |i: usize| text.get(i).copied().unwrap_or(0);
        let size = self.word(48).expect("modeled field");
        let size_f = size as i32 as f32;
        let width = |code| -> Result<f32, &'static str> {
            if proportional {
                Ok(metrics
                    .ok_or("proportional text requires a font metrics backend")?
                    .advance_width(&self.face, code, size, false)? as f32)
            } else {
                Ok(if encoding.is_wide_code(code) {
                    size_f
                } else {
                    size_f * 0.5
                })
            }
        };
        let gradient = match self.word(148).expect("modeled field") {
            value @ 1..=3 => value,
            _ => 0,
        };
        let template = AuxiliaryGlyph {
            face: self.face.clone(),
            revision_alpha: self.revision_alpha,
            code: 0,
            position: [0, 0],
            size,
            colors: [
                self.word(132).expect("modeled field"),
                self.word(136).expect("modeled field"),
            ],
            gradient,
            outline: [
                self.word(140).expect("modeled field"),
                self.word(144).expect("modeled field"),
            ],
            cell: 0,
            layer: 0,
        };
        let (mut x, mut y) = (self.float_font_cells(176), self.float_font_cells(180));
        let mut plan =
            if encoding.uses_extended_kinsoku() && self.word(128).expect("modeled field") != 0 {
                let spacing = self.float_font_cells(52);
                Some(plan_text_breaks(
                    text,
                    ScanOptions {
                        encoding,
                        rules: self.line_break.as_ref(),
                        atomic_ruby: proportional,
                        literal_escapes: true,
                        clear_resets_x: false,
                        stop_on_unknown_escape: false,
                        unchecked_pairs: true,
                        reject_ruby_with_rules: false,
                        auxiliary_escape_bounds: true,
                        unknown_escape_err: "unknown auxiliary text escape loops forever",
                    },
                    x,
                    self.float_font_cells(16),
                    self.limit_font_cells(),
                    |code, is_wide, in_ruby| {
                        let adv = if !in_ruby && is_wide && code == encoding.voiced_mark() {
                            size_f * 0.5 - size_f / 5.0
                        } else {
                            width(code)?
                        };
                        Ok(adv + spacing)
                    },
                )?)
            } else {
                None
            };
        let mut scratch = [0; 2];
        let mut line = 0u32;
        let mut glyphs = Vec::new();
        // 0x14002f581 / 0x14002f6c9 / 0x14002f877: a line feed after the wrap test.
        let wrap = |x: &mut f32,
                    y: &mut f32,
                    line: &mut u32,
                    scratch: &mut [u32; 2]|
         -> Result<(), &'static str> {
            *line += 1;
            if *line >= 32 {
                return Err("auxiliary text exceeds the 32 cleared ruby-line flags");
            }
            if self.word(200).expect("modeled field") != 0 {
                *y += self.word(204).expect("modeled field") as i32 as f32;
            }
            *x = self.float_font_cells(16);
            *y += size_f + self.float_font_cells(56);
            *scratch = [0; 2];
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
                if matches!(byte(i + 1), b'"' | b'%' | b'@' | b'{' | b'}') {
                    let code = u16::from(if byte(i + 1) == b'@' {
                        b'\\'
                    } else {
                        byte(i + 1)
                    });
                    let should_wrap = match &mut plan {
                        Some(plan) => self.apply_planned_wrap_font_cells(
                            plan,
                            token_offset,
                            x,
                            code,
                            &mut scratch,
                        ),
                        None => self.wraps_font_cells(encoding, x, code, true, &mut scratch)?,
                    };
                    if should_wrap {
                        wrap(&mut x, &mut y, &mut line, &mut scratch)?;
                    }
                    glyphs.push(AuxiliaryGlyph {
                        code,
                        position: [truncate(x), truncate(y)],
                        ..template.clone()
                    });
                    x += width(code)? + self.float_font_cells(52);
                    i += 2;
                    continue;
                }
                match byte(i + 1) {
                    b'c' | b't' => i += 2,
                    b'n' => {
                        // Raw +16 copy; neither the line counter nor the ruby height moves.
                        x = self.float_font_cells(16);
                        y += size_f + self.float_font_cells(56);
                        scratch = [0; 2];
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
                // The FontCells proportional path wraps the group as a whole, unlike
                // the root build's per-character auxiliary ruby-base layout.
                if proportional {
                    let should_wrap = match &mut plan {
                        Some(plan) => self.apply_planned_wrap_font_cells(
                            plan,
                            token_offset,
                            x,
                            0,
                            &mut scratch,
                        ),
                        None => self.wraps_font_cells(encoding, x, 0, true, &mut scratch)?,
                    };
                    if should_wrap {
                        wrap(&mut x, &mut y, &mut line, &mut scratch)?;
                    }
                }
                i += 1;
                loop {
                    let char_offset = i;
                    let b = byte(i);
                    if b == 0 {
                        return Err("unterminated auxiliary ruby group");
                    }
                    if let Some((code, len)) = encoding.wide_at_unchecked(text, i)? {
                        i += len;
                        if !proportional {
                            let should_wrap = match &mut plan {
                                Some(plan) => self.apply_planned_wrap_font_cells(
                                    plan,
                                    char_offset,
                                    x,
                                    code,
                                    &mut scratch,
                                ),
                                None => {
                                    self.wraps_font_cells(encoding, x, code, false, &mut scratch)?
                                }
                            };
                            if should_wrap {
                                wrap(&mut x, &mut y, &mut line, &mut scratch)?;
                            }
                        }
                        glyphs.push(AuxiliaryGlyph {
                            code,
                            position: [truncate(x), truncate(y)],
                            ..template.clone()
                        });
                        x += width(code)? + self.float_font_cells(52);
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
            let Some((code, len)) = encoding.wide_at_unchecked(text, i)? else {
                let code = first as i8 as i16 as u16;
                let should_wrap = match &mut plan {
                    Some(plan) => self.apply_planned_wrap_font_cells(
                        plan,
                        token_offset,
                        x,
                        code,
                        &mut scratch,
                    ),
                    None => self.wraps_font_cells(encoding, x, code, true, &mut scratch)?,
                };
                if should_wrap {
                    wrap(&mut x, &mut y, &mut line, &mut scratch)?;
                }
                glyphs.push(AuxiliaryGlyph {
                    code,
                    position: [truncate(x), truncate(y)],
                    ..template.clone()
                });
                x += width(code)? + self.float_font_cells(52);
                i += 1;
                continue;
            };
            i += len;
            let should_wrap = match &mut plan {
                Some(plan) => {
                    self.apply_planned_wrap_font_cells(plan, token_offset, x, code, &mut scratch)
                }
                None => self.wraps_font_cells(encoding, x, code, false, &mut scratch)?,
            };
            if should_wrap {
                wrap(&mut x, &mut y, &mut line, &mut scratch)?;
            }
            let mut position = [truncate(x), truncate(y)];
            if code == encoding.voiced_mark() {
                position[0] = (position[0] as u32).wrapping_sub(size / 5) as i32;
                x += (size_f * 0.5 - size_f / 5.0) + self.float_font_cells(52);
            } else {
                x += width(code)? + self.float_font_cells(52);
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
            line_break_scratch: self.line_break.as_ref().map(|_| scratch),
        })
    }
}

fn append_layout(
    encoding: TextEncoding,
    host: &MessageHost,
    text: &mut TextObject,
    bytes: &[u8],
    skip: bool,
) -> Result<(), &'static str> {
    append(
        encoding,
        text,
        bytes,
        skip,
        host.output_settings,
        host.font_cells.proportional,
        host.glyph_metrics.as_deref(),
    )
}
fn place_layout(
    encoding: TextEncoding,
    host: &MessageHost,
    text: &mut TextObject,
    bytes: &[u8],
    outline: Option<u32>,
) -> Result<(), &'static str> {
    place(
        encoding,
        text,
        bytes,
        host.glyph_metrics.as_deref(),
        outline,
        host.font_cells.proportional,
    )
}
use crate::vm::dispatch::{Call, Flow, TextHosts};
pub(crate) fn set_mode(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    let raw = call.argument(4, "enabled")?;
    call.complete(0x4004)?;
    hosts.messages.font_cells.proportional = raw != 0;
    Ok(Flow::Done)
}
pub(crate) fn auxiliary_face(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    let slot = call.argument(4, "auxiliary slot")? as usize;
    let raw = call.argument(8, "font face")?;
    let bytes = call.vm.resolve_string(raw)?;
    let host = &mut hosts.messages;
    if host.auxiliary_text(slot).is_none() {
        return Err(call.error("font selection needs an existing auxiliary text group"));
    }
    // The native group's inline face occupies +60..+123; reject overflow.
    if bytes.len() >= 64 {
        return Err(call.error("auxiliary font face exceeds 63 bytes"));
    }
    let face = if bytes.is_empty() {
        host.default_face()
    } else {
        bytes.into()
    };
    call.complete(0x4008)?;
    host.auxiliary_font_faces[slot] = Some(face.clone());
    host.auxiliary_texts[slot]
        .as_mut()
        .expect("validated group")
        .face = face;
    // Glyph records and atlas cells retain the font used when they were generated.
    Ok(Flow::Done)
}
pub(crate) fn measure_text(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    let index = call.argument(4, "text slot")? as usize;
    let raw = call.argument(8, "text")?;
    let bytes = call.vm.resolve_string(raw)?;
    let host = &mut hosts.messages;
    let mut text = host
        .text(index)
        .ok_or_else(|| {
            call.error("pixel measurement needs an existing text object in slots 0..11")
        })?
        .clone();
    text.ruby_lines = [0; 32];
    let (counts, scratch) = measure_pixels(
        call.vm.text_encoding(),
        &text,
        &bytes,
        host.font_cells.proportional,
        host.glyph_metrics.as_deref(),
    )
    .map_err(|why| call.error(why))?;
    call.complete(0x4008)?;
    let target = host.texts[index].as_mut().expect("validated text");
    target.ruby_lines = [0; 32];
    target.layout_scratch = scratch;
    for (slot, value) in [(0, 1), (1, counts[0]), (2, counts[1]), (4, counts[2])] {
        call.vm
            .state_mut()
            .set_system_integer(slot, value)
            .expect("known result slot");
    }
    Ok(Flow::Done)
}
pub(crate) fn direct_text(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    if !hosts.messages.record_output {
        return Ok(Flow::Unhandled);
    }
    hosts
        .messages
        .place_text_with_layout(call.vm, call.pc, place_layout)?;
    Ok(Flow::Done)
}
pub(crate) fn direct_window(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    if !hosts.messages.record_output {
        return Ok(Flow::Unhandled);
    }
    hosts
        .messages
        .place_window_text_with_layout(call.vm, call.pc, place_layout)?;
    Ok(Flow::Done)
}
pub(crate) fn append_window(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    Ok(
        match hosts.messages.try_record_output_with_layout(
            call.vm,
            hosts.input,
            hosts.flags,
            append_layout,
        )? {
            Some(step) => Flow::from_step(step, call.vm.pending_system().is_some()),
            None => Flow::Unhandled,
        },
    )
}
pub(crate) fn poll_window(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    Ok(
        if hosts
            .messages
            .try_record_poll_with_layout(call.vm, hosts.flags, append_layout)?
        {
            Flow::Done
        } else {
            Flow::Unhandled
        },
    )
}
pub(crate) fn auxiliary_text(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    if !hosts.messages.record_output {
        return Ok(Flow::Unhandled);
    }
    let slot = call.argument(4, "auxiliary slot")? as usize;
    let raw = call.argument(8, "text")?;
    let text = call.vm.resolve_string(raw)?;
    let host = &mut hosts.messages;
    let group = host
        .auxiliary_texts
        .get(slot)
        .and_then(Option::as_ref)
        .ok_or_else(|| call.error("auxiliary text group does not exist or outside 0..7"))?;
    let layout = group
        .layout_font_cells(
            call.vm.text_encoding(),
            &text,
            host.font_cells.proportional,
            host.glyph_metrics.as_deref(),
        )
        .map_err(|why| call.error(why))?;
    call.complete(0x4008)?;
    host.auxiliary_texts[slot]
        .as_mut()
        .expect("validated group")
        .append(layout);
    Ok(Flow::Done)
}

/// 0x23b8 / 0x14007aa10 -> 0x140032050. These two native fields hold 64 bytes each.
pub(crate) fn auxiliary_line_break(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    let slot = call.argument(4, "auxiliary slot")? as usize;
    let hanging = call.argument(8, "hanging characters")?;
    let inseparable = call.argument(12, "inseparable characters")?;
    let max_overflow = call.argument(16, "maximum overflow")? as i32;
    let resolve = |raw| -> Result<Vec<u8>, DecodeError> {
        let mut bytes = call.vm.resolve_string(raw)?;
        if let Some(end) = bytes.iter().position(|&byte| byte == 0) {
            bytes.truncate(end);
        }
        if bytes.len() >= 64 {
            return Err(call.error("auxiliary line-break set exceeds 63 bytes"));
        }
        if call.vm.text_encoding() == TextEncoding::Utf8 {
            core::str::from_utf8(&bytes)
                .map_err(|_| call.error("auxiliary line-break set is not valid UTF-8"))?;
        } else if bytes.len() % 2 != 0 {
            return Err(call.error("auxiliary line-break set has an odd length"));
        }
        Ok(bytes)
    };
    let rules = super::LineBreakRules {
        max_overflow,
        hanging: resolve(hanging)?,
        inseparable: resolve(inseparable)?,
    };
    let host = &mut hosts.messages;
    if host
        .auxiliary_texts
        .get(slot)
        .and_then(Option::as_ref)
        .is_none()
    {
        return Err(call.error("auxiliary text group does not exist or outside 0..7"));
    }
    call.complete(0x4010)?;
    let group = host.auxiliary_texts[slot].as_mut().expect("validated");
    group.line_break = Some(rules);
    group.line_break_scratch = [0; 2];
    Ok(Flow::Done)
}

pub(crate) fn auxiliary_measure(
    hosts: &mut TextHosts<'_>,
    call: &mut Call<'_>,
) -> Result<Flow, DecodeError> {
    let slot = call.argument(4, "auxiliary slot")? as usize;
    let raw = call.argument(8, "text")?;
    let bytes = call.vm.resolve_string(raw)?;
    let host = &mut hosts.messages;
    let group = host
        .auxiliary_texts
        .get(slot)
        .and_then(Option::as_ref)
        .ok_or_else(|| call.error("auxiliary text group does not exist or outside 0..7"))?;
    let (counts, scratch) = group
        .measure_font_cells(
            call.vm.text_encoding(),
            &bytes,
            call.command == 0x3bb,
            host.font_cells.proportional,
            host.glyph_metrics.as_deref(),
        )
        .map_err(|why| call.error(why))?;
    call.complete(0x4008)?;
    let group = host.auxiliary_texts[slot].as_mut().expect("validated");
    group.line_break_scratch = scratch;
    for at in (212..340).step_by(4) {
        group.words.insert(at, 0);
    }
    for (slot, value) in [(0, 1), (1, counts[0]), (2, counts[1]), (4, counts[2])] {
        call.vm
            .state_mut()
            .set_system_integer(slot, value)
            .expect("known result slot");
    }
    Ok(Flow::Done)
}
