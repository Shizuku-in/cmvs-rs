//! Explicit recording of 0x2152 output for plain characters, ruby groups and newlines,
//! including automatic wrapping. These records are not glyph textures and must not imply successful
//! font rendering.
use super::{
    MessageHost, TextObject,
    kinsoku::{BreakPlan, ScanOptions, plan_text_breaks},
    measure::line_break_kind,
    window_slot,
};
use crate::TextEncoding;
use crate::{
    host::input::ActionInput,
    runtime::message_flags::MessageFlags,
    vm::SystemResult,
    vm::bytecode::DecodeError,
    vm::evaluate::error,
    vm::machine::{Machine, Step},
};

/// Logical glyph descriptor and reveal state; no device objects or font pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedGlyph {
    /// Saved child/atlas indices, retained only for lossless record re-encoding.
    /// Rendering uses logical glyph fields, never these native resource indices.
    pub snapshot_indices: Option<[u32; 2]>,
    /// The text object's font face when the glyph was rasterized (game encoding).
    pub face: std::sync::Arc<[u8]>,
    pub bold: bool,
    /// Alpha curve selected when the glyph was rasterized.
    pub revision_alpha: bool,
    pub code: u16,
    pub position: [i32; 2],
    pub size: u32,
    pub colors: [u32; 2],
    /// Glyph color gradient mode: `0` solid (`colors[0]`), `1` vertical (Y), `2` horizontal (X),
    /// `3` diagonal (X + Y); out-of-range values map to `0`.
    // Descriptor word 2, mapped from text +132.
    pub gradient: u32,
    /// Outline style and color `[mode, color]` (uses global outline mode for window output and text-object mode for direct output).
    // Descriptor words 8/9: settings +1528 (window) or text +124 (direct), and text +128.
    pub outline: [u32; 2],
    pub delay_ms: u32,
    pub elapsed_ms: u32,
    pub duration_ms: u32,
    pub active: bool,
    pub shown: bool,
    pub opacity: u32,
    pub reveal_mode: u32,
    pub reveal_width: u32,
}
impl RecordedGlyph {
    pub(super) fn advance(&mut self, delta: u32) {
        if !self.active {
            return;
        }
        let available = delta.saturating_sub(self.delay_ms);
        self.delay_ms = self.delay_ms.saturating_sub(delta);
        if available == 0 && (self.delay_ms != 0 || self.reveal_mode != 0) {
            return;
        }
        self.shown = true;
        self.elapsed_ms = self.elapsed_ms.wrapping_add(available);
        if self.reveal_mode == 0 || self.elapsed_ms >= self.duration_ms {
            self.finish();
        } else {
            match self.reveal_mode {
                1 => self.opacity = 255u32.wrapping_mul(self.elapsed_ms) / self.duration_ms,
                2 => {
                    self.reveal_width =
                        self.elapsed_ms.wrapping_mul(self.size + 4) / self.duration_ms
                }
                _ => self.finish(),
            }
        }
    }
    fn finish(&mut self) {
        self.active = false;
        self.delay_ms = 0;
        self.shown = true;
        self.opacity = 255;
        self.reveal_width = self.size + 4;
    }
}

/// Line feed of 0x14005bc90 and 0x14005b120: the new line reserves the ruby height when it is
/// marked or every line reserves it, then the pen returns to the area's left edge. The
/// original reads past the 32 ruby-line flags from line 32 on.
pub(super) fn new_line(
    text: &TextObject,
    line: &mut u32,
    x: &mut u32,
    y: &mut u32,
) -> Result<(), &'static str> {
    *line += 1;
    let marked = *text
        .ruby_lines
        .get(*line as usize)
        .ok_or("message output exceeds the 32 ruby-line flags")?;
    if marked != 0 || text.ruby_every_line {
        *y = y.wrapping_add(text.ruby_size as u32);
    }
    *x = text.area[0] as u32;
    *y = y
        .wrapping_add(text.glyph_size as u32)
        .wrapping_add(text.spacing[1] as u32);
    Ok(())
}

const ESCAPES: &str = "text escape that does not advance in the original";

/// `\w` and its selector skip three bytes in 0x14005b360/0x14005bc90; a missing selector
/// would step past the terminator. Returns the length and Some(instant) for `\wc` (true)
/// and `\ws` (false); other selectors change nothing.
pub(super) fn escape_w(bytes: &[u8], i: usize) -> Result<(usize, Option<bool>), &'static str> {
    match bytes.get(i + 2) {
        Some(b'c') => Ok((3, Some(true))),
        Some(b's') => Ok((3, Some(false))),
        Some(&b) if b != 0 => Ok((3, None)),
        _ => Err("text escape \\w without a selector runs past the terminator"),
    }
}

/// Line end shared by the layout functions: area x + width − spacing x − glyph size.
pub(super) fn line_end(text: &TextObject) -> u32 {
    (text.area[0] as u32)
        .wrapping_add(text.area[2] as u32)
        .wrapping_sub(text.spacing[0] as u32)
        .wrapping_sub(text.glyph_size as u32)
}

/// One `{base/ruby}` group as 0x14005bc90 walks it: each loop iteration is a double-byte
/// character (Some) or a single byte (None), the closing `/` or `}` included.
pub(super) struct Group {
    pub(super) base: Vec<Option<u16>>,
    /// Byte offsets in the input slice for each `Some` entry in `base`.
    pub(super) base_offsets: Vec<usize>,
    pub(super) ruby: Vec<Option<u16>>,
    /// Index just after the closing brace.
    pub(super) end: usize,
}

/// Parses the group whose `{` precedes `start`. The original reads past a terminator
/// instead of stopping, so a missing `/` or `}` is an error.
pub(super) fn parse_group(
    encoding: TextEncoding,
    bytes: &[u8],
    start: usize,
) -> Result<Group, &'static str> {
    fn part(
        encoding: TextEncoding,
        bytes: &[u8],
        i: &mut usize,
        close: u8,
        missing: &'static str,
    ) -> Result<(Vec<Option<u16>>, Vec<usize>), &'static str> {
        let mut items = Vec::new();
        let mut offsets = Vec::new();
        loop {
            let byte = *bytes.get(*i).filter(|&&b| b != 0).ok_or(missing)?;
            if let Some((code, len)) =
                encoding.wide_at(bytes, *i, "truncated double-byte message character")?
            {
                offsets.push(*i);
                *i += len;
                items.push(Some(code));
            } else {
                *i += 1;
                items.push(None);
                if byte == close {
                    return Ok((items, offsets));
                }
            }
        }
    }
    let mut i = start;
    let (base, base_offsets) = part(
        encoding,
        bytes,
        &mut i,
        b'/',
        "ruby base is missing its slash",
    )?;
    let (ruby, _) = part(
        encoding,
        bytes,
        &mut i,
        b'}',
        "ruby annotation is missing its closing brace",
    )?;
    Ok(Group {
        base,
        base_offsets,
        ruby,
        end: i,
    })
}

/// 0x2119 counts encoded bytes, skipping escapes and ruby annotations. Within a
/// ruby base the original counts double-byte pairs only, even when ASCII is present.
pub(super) fn encoded_length(encoding: TextEncoding, bytes: &[u8]) -> Result<u32, &'static str> {
    let (mut i, mut count) = (0, 0u32);
    while i < bytes.len() && bytes[i] != 0 {
        match bytes[i] {
            b'\\' => {
                i += match bytes.get(i + 1) {
                    Some(b'c' | b'n' | b't') => 2,
                    Some(b'w') => escape_w(bytes, i)?.0,
                    _ => return Err(ESCAPES),
                }
            }
            b'{' => {
                let group = parse_group(encoding, bytes, i + 1)?;
                count = count
                    .wrapping_add(2 * group.base.iter().filter(|v| v.is_some()).count() as u32);
                i = group.end;
            }
            _ => {
                // A wide character counts two cells, whatever its encoded length.
                match encoding.wide_at(bytes, i, "truncated double-byte message character")? {
                    Some((_, len)) => {
                        count = count.wrapping_add(2);
                        i += len;
                    }
                    None => {
                        count = count.wrapping_add(1);
                        i += 1;
                    }
                }
            }
        }
    }
    Ok(count)
}

/// 0x14005b360 / CHRONOCLOCK 0x140058840: from the pen, marks ruby group lines
/// and returns [line count, maximum encoded bytes on a line, final line bytes].
/// Under Shift-JIS its own wrapping ignores 0x211e rules and keeps the +112 punctuation
/// exception, as in the original. Under GBK and UTF-8, it shares the extended CJK kinsoku
/// break plan with `append` so bubble/box sizing matches rendered lines.
pub(super) fn ruby_layout(
    encoding: TextEncoding,
    text: &TextObject,
    bytes: &[u8],
) -> Result<([u32; 32], [u32; 3]), &'static str> {
    let limit = line_end(text);
    let size = text.glyph_size as u32;
    let spacing = text.spacing[0] as u32;
    let mut plan = if encoding.uses_extended_kinsoku() {
        Some(plan_text_breaks(
            bytes,
            ScanOptions {
                encoding,
                rules: text.line_break.as_ref(),
                atomic_ruby: true,
                literal_escapes: false,
                clear_resets_x: false,
                stop_on_unknown_escape: false,
                unchecked_pairs: false,
                reject_ruby_with_rules: false,
                auxiliary_escape_bounds: false,
                unknown_escape_err: ESCAPES,
            },
            text.cursor[0] as u32,
            text.area[0] as u32,
            limit,
            |_, is_wide, in_ruby| {
                let adv = if is_wide || in_ruby { size } else { size >> 1 };
                Ok(adv.wrapping_add(spacing))
            },
        )?)
    } else {
        None
    };
    let mut lines = [0; 32];
    let (mut x, mut line) = (text.cursor[0] as u32, 0usize);
    let (mut count, mut max) = (0u32, 0u32);
    let mut i = 0;
    while i < bytes.len() && bytes[i] != 0 {
        let token_offset = i;
        let byte = bytes[i];
        if byte == b'\\' {
            match bytes.get(i + 1) {
                // 0x14005b547..0x14005b552: explicit newline, without a glyph advance.
                Some(b'n') => {
                    x = text.area[0] as u32;
                    line += 1;
                    count = 0;
                    i += 2;
                }
                // `\c` and `\t` are skipped here without moving the pen.
                Some(b'c' | b't') => i += 2,
                Some(b'w') => i += escape_w(bytes, i)?.0,
                _ => return Err(ESCAPES),
            }
            continue;
        }
        let (advance, wrap) = if byte == b'{' {
            let should_wrap = match &mut plan {
                Some(plan) => plan.take(token_offset),
                None => x >= limit,
            };
            if should_wrap {
                (x, line) = (text.area[0] as u32, line + 1);
                count = 0;
            }
            // The original writes past the 32 flags from line 32 on.
            *lines
                .get_mut(line)
                .ok_or("ruby group beyond the 32 ruby-line flags")? = 1;
            let group = parse_group(encoding, bytes, i + 1)?;
            for _ in group.base.iter().flatten() {
                x = x.wrapping_add(size).wrapping_add(spacing);
                count = count.wrapping_add(2);
                max = max.max(count);
            }
            i = group.end;
            continue;
        } else if let Some((code, len)) =
            encoding.wide_at(bytes, i, "truncated double-byte message character")?
        {
            i += len;
            // Fixed punctuation codes of the encoding (see TextEncoding::no_break_codes).
            (size, !encoding.no_break_codes().contains(&code))
        } else {
            i += 1;
            (size >> 1, true)
        };
        let should_wrap = match &mut plan {
            Some(plan) => plan.take(token_offset),
            None => wrap && x >= limit,
        };
        if should_wrap {
            (x, line) = (text.area[0] as u32, line + 1);
            count = 0;
        }
        x = x.wrapping_add(advance).wrapping_add(spacing);
        count = count.wrapping_add(if encoding.is_lead_byte(byte) { 2 } else { 1 });
        max = max.max(count);
    }
    Ok((lines, [line as u32 + 1, max, count]))
}

/// Applies a precomputed extended-kinsoku wrap decision and maintains `layout_scratch`
/// when explicit `0x211e` rules are also active.
pub(super) fn apply_planned_wrap(
    text: &mut TextObject,
    plan: &mut BreakPlan,
    offset: usize,
    code: u16,
    x: u32,
    limit: u32,
) -> bool {
    let wrapped = plan.take(offset);
    if !wrapped && text.line_break.is_some() {
        if x < limit {
            text.layout_scratch[1] = u32::from(code);
        } else {
            text.layout_scratch[0] = text.layout_scratch[0].wrapping_add(1);
        }
    }
    wrapped
}

/// Wrap decision for a double-byte character, or for a ruby group as code 0: inline in
/// 0x14005bc90 without rules (the +112 punctuation exception), 0x14005b120 (a2 = 0) with
/// them. Past the line end, +528 counts hanging characters and repeats of an inseparable
/// one; past the unsigned limit they wrap as well.
pub(super) fn wraps(
    encoding: TextEncoding,
    text: &mut TextObject,
    code: u16,
    x: u32,
    limit: u32,
) -> Result<bool, &'static str> {
    Ok(match &text.line_break {
        // Fixed punctuation codes of the encoding (see TextEncoding::no_break_codes).
        None => x >= limit && !encoding.no_break_codes().contains(&code),
        Some(_) if x < limit => {
            text.layout_scratch[1] = u32::from(code);
            false
        }
        Some(rules) => {
            let overflow = match line_break_kind(encoding, rules, code)? {
                1 => true,
                2 => text.layout_scratch[1] == u32::from(code),
                _ => false,
            };
            if overflow {
                text.layout_scratch[0] = text.layout_scratch[0].wrapping_add(1);
            }
            !overflow || (rules.max_overflow as u32) < text.layout_scratch[0]
        }
    })
}

/// 0x14005a830: a glyph shown at once; 0x14005b5a0 may then delay its reveal. Window
/// output passes settings +1528 (1) as the outline mode, direct output text +124.
pub(super) fn push(
    text: &mut TextObject,
    code: u16,
    [x, y]: [u32; 2],
    size: u32,
    outline_mode: u32,
) -> Result<usize, &'static str> {
    if text.glyphs.len() >= 4096 {
        return Err("recorded message glyph limit exceeded");
    }
    text.glyphs.push(RecordedGlyph {
        snapshot_indices: None,
        face: text.face.clone(),
        bold: text.bold,
        revision_alpha: text.revision_alpha,
        code,
        position: [x as i32, y as i32],
        size,
        colors: [text.color, text.decoration_color],
        gradient: match text.decoration {
            1..=3 => text.decoration as u32,
            _ => 0,
        },
        outline: [outline_mode, text.glyph_parameter],
        delay_ms: 0,
        elapsed_ms: 0,
        duration_ms: 350,
        active: false,
        shown: true,
        opacity: 255,
        reveal_mode: 0,
        reveal_width: size + 4,
    });
    Ok(text.glyphs.len() - 1)
}

/// 0x14005b5a0 using the current output settings. After `\wc` (a5 != 0)
/// it returns 0 at once, leaving the glyph shown and restarting the delay. Otherwise a
/// nonzero interval hides the glyph until `delay` has passed and returns delay + interval.
pub(super) fn retime(
    text: &mut TextObject,
    glyph: Option<usize>,
    delay: u32,
    interval: u32,
    instant: bool,
    settings: crate::host::settings::TextOutputSettings,
) -> Result<u32, &'static str> {
    if instant {
        return Ok(0);
    }
    if interval == 0 {
        return Ok(delay);
    }
    let glyph = glyph.and_then(|index| text.glyphs.get_mut(index)).ok_or(
        "ruby markup before any glyph re-times the original's uninitialized glyph pointer",
    )?;
    glyph.delay_ms = delay;
    glyph.elapsed_ms = 0;
    glyph.active = true;
    glyph.shown = false;
    glyph.reveal_mode = settings.reveal_mode;
    glyph.duration_ms = *[50, 200, 350, 500, 650]
        .get(settings.reveal_duration as usize)
        .ok_or("unknown configured text reveal duration")?;
    glyph.opacity = if settings.reveal_mode == 1 { 0 } else { 255 };
    glyph.reveal_width = if settings.reveal_mode == 2 {
        0
    } else {
        glyph.size + 4
    };
    Ok(delay.wrapping_add(interval))
}

/// Uses current settings +1544 (speed), +1536/+1540 (effect) and +1528 (outline).
/// Their constructor defaults are 4/1/2/1; startup INI and VM setters can change them.
/// Wrapping follows 0x14005bc90 with +112 = 1 (constructor and 0x14005d3b0; only the
/// unimplemented 0x2108 clears it): under Shift-JIS, without line-break rules a double-byte
/// `、。」』` never starts a line and with rules double-byte characters go through
/// 0x14005b120; under GBK and UTF-8, automatic wraps come from the shared extended CJK
/// kinsoku planner (`kinsoku.rs`), aligned with `ruby_layout`.
///
/// A `{base/ruby}` group wraps as a whole (as code 0). Its double-byte base characters
/// advance the pen; with ruby enabled, its double-byte annotations use the ruby size on the
/// pen line minus the ruby size, spread in unsigned 22.10 fixed point: with the annotation
/// no wider than the base, from base start + gap/(2n) by ruby size + 2·gap/(2n) + ruby
/// spacing (added unscaled), otherwise centred at the ruby size. Single bytes draw nothing.
/// Every group loop iteration re-times the last glyph through 0x14005b5a0, so `/`, `}` and
/// single bytes delay the previous glyph again and add an interval; annotations start at
/// the group's delay and leave the following text's delay unchanged.
fn append(
    encoding: TextEncoding,
    text: &mut TextObject,
    bytes: &[u8],
    skip: bool,
    settings: crate::host::settings::TextOutputSettings,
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
                let adv = if !in_ruby && code == encoding.voiced_mark() {
                    (size >> 1).wrapping_sub(size / 5)
                } else if is_wide || in_ruby {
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
            for item in &group.base {
                if let Some(code) = *item {
                    last = Some(push(text, code, [x, y], size, settings.outline)?);
                    x = x.wrapping_add(size).wrapping_add(text.spacing[0] as u32);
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
            let (mut ruby_x, step) = if total <= width {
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
            for item in &group.ruby {
                if let Some(code) = *item {
                    last = Some(push(
                        text,
                        code,
                        [ruby_x >> 10, ruby_y],
                        ruby_size,
                        settings.outline,
                    )?);
                    ruby_x = ruby_x.wrapping_add(step);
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

/// 0x14005b6b0 with a3 = 0 (0x210b): glyphs shown at once from the pen, without reveal
/// timing, using text +124 as the outline mode. It clears the ruby-line flags and +528/+532
/// first and never marks lines, so only `ruby_every_line` reserves ruby height on wraps.
/// Escapes are read only before a character: `\c` and `\t` are skipped, `\w` skips three
/// bytes and `\n` returns the pen to the area's left edge one line down without counting a
/// line or reserving ruby height; any other escape would loop forever in the original.
/// Double-byte characters wrap as in 0x14005bc90 (and use extended CJK kinsoku under GBK
/// and UTF-8); the voiced mark ゛ (Shift-JIS 0x814a, a fixed value under GBK too; U+309B
/// under UTF-8) sits size/5 left and advances size/2 − size/5. A `{base/ruby}` group
/// draws only its double-byte base characters, each wrapping on its own; the annotation is
/// skipped. Single bytes advance by the measured GDI glyph width (at least half the size),
/// supplied by an explicit font metrics backend. Without one they are rejected, as are
/// groups under 0x211e rules (its inline rule copy is not modeled).
fn place(
    encoding: TextEncoding,
    text: &mut TextObject,
    bytes: &[u8],
    metrics: Option<&dyn super::GlyphMetrics>,
    outline: Option<u32>,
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
                atomic_ruby: false,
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
                    size
                } else if is_wide {
                    if code == encoding.voiced_mark() {
                        (size >> 1).wrapping_sub(size / 5)
                    } else {
                        size
                    }
                } else {
                    let metrics =
                        metrics.ok_or("direct single-byte text requires a font metrics backend")?;
                    metrics
                        .styled_ink_width(&text.face, code, size, text.bold)?
                        .max(size >> 1)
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
            for (&code, &char_offset) in group.base.iter().flatten().zip(&group.base_offsets) {
                let should_wrap = match &mut plan {
                    Some(plan) => plan.take(char_offset),
                    None => wraps(encoding, text, code, x, limit)?,
                };
                if should_wrap {
                    new_line(text, &mut line, &mut x, &mut y)?;
                }
                push(text, code, [x, y], size, mode)?;
                x = x.wrapping_add(size).wrapping_add(text.spacing[0] as u32);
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
            let width = metrics
                .styled_ink_width(&text.face, code, size, text.bold)?
                .max(size >> 1);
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
            (x, size)
        };
        push(text, code, [gx, y], size, mode)?;
        x = x.wrapping_add(advance).wrapping_add(text.spacing[0] as u32);
    }
    text.cursor = [x as i32, y as i32];
    Ok(())
}

pub(super) type AppendLayout =
    fn(TextEncoding, &MessageHost, &mut TextObject, &[u8], bool) -> Result<(), &'static str>;
pub(super) type PlaceLayout =
    fn(TextEncoding, &MessageHost, &mut TextObject, &[u8], Option<u32>) -> Result<(), &'static str>;
fn root_append(
    encoding: TextEncoding,
    host: &MessageHost,
    text: &mut TextObject,
    bytes: &[u8],
    skip: bool,
) -> Result<(), &'static str> {
    append(encoding, text, bytes, skip, host.output_settings)
}
fn root_place(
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
    )
}
impl MessageHost {
    /// Handles a non-yielding message output poll command (`0x2159`) when output recording is enabled.
    // 0x2159 / 0x140076cf0 -> 0x14005d870: SP-8 unused, SP-16 == 0 appends once.
    pub fn try_record_poll(
        &mut self,
        vm: &mut Machine,
        flags: MessageFlags,
    ) -> Result<bool, DecodeError> {
        self.try_record_poll_with_layout(vm, flags, root_append)
    }
    pub(super) fn try_record_poll_with_layout(
        &mut self,
        vm: &mut Machine,
        flags: MessageFlags,
        append_layout: AppendLayout,
    ) -> Result<bool, DecodeError> {
        let Some((pc, 0x159)) = vm.pending_system() else {
            return Ok(false);
        };
        if !self.record_output {
            return Ok(false);
        }
        let slot = window_slot(vm, pc, 0x2159)?;
        let arg = |distance| {
            vm.stack()
                .peek_u32(distance)
                .map_err(|e| error(pc, 0x2159, e.0))
        };
        let bytes = vm.resolve_string(arg(12)?)?;
        let initialize = arg(16)? == 0;
        let window = self
            .window(slot)
            .ok_or_else(|| error(pc, 0x2159, "missing window sets an unmodeled flag"))?;
        let index = window.text;
        let mut candidate = self
            .text(index)
            .ok_or_else(|| error(pc, 0x2159, "window without text object"))?
            .clone();
        if initialize {
            append_layout(
                vm.text_encoding(),
                self,
                &mut candidate,
                &bytes,
                flags.skip(),
            )
            .map_err(|why| error(pc, 0x2159, why))?;
        }
        let done = !window.hidden && !candidate.glyphs.iter().any(|g| g.active);
        vm.complete_system(SystemResult(0x4010))?;
        vm.state_mut()
            .set_system_integer(0, u32::from(done))
            .expect("slot 0 exists");
        self.texts[index] = Some(candidate);
        Ok(true)
    }
    /// 0x210b / 0x140072aa0: SP-4 text index (signed >= 12 or a missing object only sets
    /// +12056 bit 0x1000), SP-8 string; lays it out with 0x14005b6b0 (`place`) and returns
    /// 0x4008 without a system result. Research mode only, like 0x2152's recording.
    pub(super) fn place_text(&mut self, vm: &mut Machine, pc: usize) -> Result<(), DecodeError> {
        self.place_text_with_layout(vm, pc, root_place)
    }
    pub(super) fn place_text_with_layout(
        &mut self,
        vm: &mut Machine,
        pc: usize,
        place_layout: PlaceLayout,
    ) -> Result<(), DecodeError> {
        let word = |distance| {
            vm.stack()
                .peek_u32(distance)
                .map_err(|e| error(pc, 0x210b, e.0))
        };
        let index = word(4)? as i32;
        let raw = word(8)?;
        let bytes = vm.resolve_string(raw)?;
        let mut candidate = usize::try_from(index)
            .ok()
            .and_then(|index| self.text(index))
            .ok_or_else(|| {
                error(
                    pc,
                    0x210b,
                    "text object index outside 0..11 or without an object is not modeled",
                )
            })?
            .clone();
        place_layout(vm.text_encoding(), self, &mut candidate, &bytes, None)
            .map_err(|why| error(pc, 0x210b, why))?;
        vm.complete_system(SystemResult(0x4008))?;
        self.texts[index as usize] = Some(candidate);
        Ok(())
    }
    /// 0x2154 / 0x140076800 -> 0x14005da10: immediate window output uses the
    /// global outline setting instead of the text object's own +124 field.
    pub(super) fn place_window_text(
        &mut self,
        vm: &mut Machine,
        pc: usize,
    ) -> Result<(), DecodeError> {
        self.place_window_text_with_layout(vm, pc, root_place)
    }
    pub(super) fn place_window_text_with_layout(
        &mut self,
        vm: &mut Machine,
        pc: usize,
        place_layout: PlaceLayout,
    ) -> Result<(), DecodeError> {
        let slot = window_slot(vm, pc, 0x2154)?;
        let raw = vm.stack().peek_u32(8).map_err(|e| error(pc, 0x2154, e.0))?;
        let bytes = vm.resolve_string(raw)?;
        let index = self
            .window(slot)
            .ok_or_else(|| error(pc, 0x2154, "missing window sets an unmodeled flag"))?
            .text;
        let mut candidate = self
            .text(index)
            .ok_or_else(|| error(pc, 0x2154, "window without text object"))?
            .clone();
        place_layout(
            vm.text_encoding(),
            self,
            &mut candidate,
            &bytes,
            Some(self.output_settings.outline),
        )
        .map_err(|why| error(pc, 0x2154, why))?;
        vm.complete_system(SystemResult(0x4008))?;
        self.texts[index] = Some(candidate);
        Ok(())
    }
    /// Handles yielding message output commands (`0x2152` / `0x2157`) when output recording is enabled.
    ///
    /// Appends glyphs on the first call (`repeat == 0`, using `flags.skip()` for zero reveal
    /// interval on both commands) and yields until the target window is not `hidden` (regardless
    /// of `visible`) and all glyphs have finished revealing; a `hidden` window keeps yielding
    /// even after glyphs finish or skip is active. Only `0x2152` accepts `flags.skip()`, held
    /// skip input, `flags.bypass()`, or confirm release (`0`/`20`) to reveal active glyphs early
    /// while the window is not `hidden`.
    // 0x2152 / 0x14005d900 and 0x2157 / 0x14005d870: wait returns 0xa000, completion 0xc00c.
    pub fn try_record_output(
        &mut self,
        vm: &mut Machine,
        input: &mut ActionInput,
        flags: MessageFlags,
    ) -> Result<Option<Step>, DecodeError> {
        self.try_record_output_with_layout(vm, input, flags, root_append)
    }
    pub(super) fn try_record_output_with_layout(
        &mut self,
        vm: &mut Machine,
        input: &mut ActionInput,
        flags: MessageFlags,
        append_layout: AppendLayout,
    ) -> Result<Option<Step>, DecodeError> {
        let Some((pc, command @ (0x152 | 0x157))) = vm.pending_system() else {
            return Ok(None);
        };
        if !self.record_output {
            return Ok(None);
        }
        let op = command + 0x2000;
        let slot = window_slot(vm, pc, op)?;
        // The read ID is resolved even with READ_SKIP=0, to validate all 12 argument bytes.
        if command == 0x152 {
            let _read_id = vm.stack().peek_u32(8).map_err(|e| error(pc, op, e.0))?;
        }
        let raw = vm.stack().peek_u32(12).map_err(|e| error(pc, op, e.0))?;
        let bytes = vm.resolve_string(raw)?;
        let window = self
            .window(slot)
            .ok_or_else(|| error(pc, op, "missing message window sets an unmodeled flag"))?;
        let index = window.text;
        let mut candidate = self
            .text(index)
            .ok_or_else(|| error(pc, op, "message window without text"))?
            .clone();
        if vm.repeat_count() == 0 {
            append_layout(
                vm.text_encoding(),
                self,
                &mut candidate,
                &bytes,
                flags.skip(),
            )
            .map_err(|why| error(pc, op, why))?;
        }
        let active = candidate.glyphs.iter().any(|g| g.active);
        let skip = command == 0x152 && (flags.skip() || input.skip_held() || flags.bypass());
        let release = command == 0x152 && (input.released(0) || input.released(20));
        let done = !window.hidden && (!active || skip || release);
        let consume = done && active && !skip && release;
        let step = if done {
            vm.complete_system(SystemResult(0xc00c))?
        } else {
            vm.yield_pending_system()?
        };
        if done && active {
            for glyph in &mut candidate.glyphs {
                glyph.finish();
            }
        }
        self.texts[index] = Some(candidate);
        if consume {
            input.consume(0);
            input.consume(20);
        }
        Ok(Some(step))
    }
}
