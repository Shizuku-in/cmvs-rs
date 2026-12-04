//! Aoitori 0x23b9/0x23bb: byte/pixel counts, with a temporary pen and committed scratch.
//! Executable-bound evidence: docs/games/aoitori/README.md.
use super::{
    GlyphMetrics,
    auxiliary::AuxiliaryText,
    kinsoku::{BreakPlan, ScanOptions, plan_text_breaks},
    output::parse_group,
};
use crate::TextEncoding;

struct Cursor<'a> {
    encoding: TextEncoding,
    group: &'a AuxiliaryText,
    x: f32,
    lines: u32,
    count: f32,
    widest: f32,
    scratch: [u32; 2],
}

impl Cursor<'_> {
    fn wrap(&mut self, code: u16, simple: bool) -> Result<(), &'static str> {
        if self
            .group
            .wraps_font_cells(self.encoding, self.x, code, simple, &mut self.scratch)?
        {
            self.lines += 1;
            if self.lines >= 32 {
                return Err("auxiliary measurement exceeds the 32 cleared ruby-line flags");
            }
            self.x = self.group.float_font_cells(16);
            // Without the extended rules, automatic wrapping retains the old count.
            if self.group.line_break.is_some() {
                self.count = 0.0;
                self.scratch = [0; 2];
            }
        }
        Ok(())
    }

    fn wrap_planned(
        &mut self,
        plan: &mut BreakPlan,
        offset: usize,
        code: u16,
    ) -> Result<(), &'static str> {
        if self
            .group
            .apply_planned_wrap_font_cells(plan, offset, self.x, code, &mut self.scratch)
        {
            self.lines += 1;
            if self.lines >= 32 {
                return Err("auxiliary measurement exceeds the 32 cleared ruby-line flags");
            }
            self.x = self.group.float_font_cells(16);
            if self.group.line_break.is_some() {
                self.count = 0.0;
                self.scratch = [0; 2];
            }
        }
        Ok(())
    }

    fn add(&mut self, advance: f32, count: f32) {
        self.x += advance;
        self.count += count;
        self.widest = self.widest.max(self.count);
    }
}

impl AuxiliaryText {
    pub(super) fn measure_font_cells(
        &self,
        encoding: TextEncoding,
        bytes: &[u8],
        pixels: bool,
        proportional: bool,
        metrics: Option<&dyn GlyphMetrics>,
    ) -> Result<([u32; 3], [u32; 2]), &'static str> {
        let size = self.word(48).expect("modeled field");
        let spacing = self.float_font_cells(52);
        let width = |code: u16| -> Result<f32, &'static str> {
            let display = self.word(352).expect("modeled field");
            let logical = self.word(360).expect("modeled field");
            if display == 0 || logical == 0 || display > i32::MAX as u32 {
                return Err("invalid auxiliary measurement scale");
            }
            let raster_size = display.wrapping_mul(size) / logical;
            let measured = if proportional {
                metrics
                    .ok_or("proportional text requires a font metrics backend")?
                    .advance_width(&self.face, code, raster_size, false)?
            } else if encoding.is_wide_code(code) {
                raster_size
            } else {
                metrics
                    .ok_or("pixel text measurement requires a font metrics backend")?
                    .ink_width(&self.face, code, raster_size)?
            };
            if measured > i16::MAX as u32 {
                return Err("auxiliary font width exceeds the native signed word");
            }
            let width = if display == logical {
                measured as i32
            } else {
                let product = (logical as i32).wrapping_mul(measured as i32);
                let divisor = display as i32;
                product / divisor + i32::from(product % divisor != 0)
            };
            Ok(width as f32)
        };
        let mut state = Cursor {
            encoding,
            group: self,
            x: self.float_font_cells(176),
            lines: 0,
            count: 0.0,
            widest: 0.0,
            scratch: [0; 2],
        };
        let mut plan =
            if encoding.uses_extended_kinsoku() && self.word(128).expect("modeled field") != 0 {
                Some(plan_text_breaks(
                    bytes,
                    ScanOptions {
                        encoding,
                        rules: self.line_break.as_ref(),
                        atomic_ruby: true,
                        literal_escapes: true,
                        clear_resets_x: false,
                        stop_on_unknown_escape: false,
                        unchecked_pairs: false,
                        reject_ruby_with_rules: false,
                        auxiliary_escape_bounds: false,
                        unknown_escape_err: "unknown or truncated auxiliary measurement escape",
                    },
                    state.x,
                    self.float_font_cells(16),
                    self.limit_font_cells(),
                    |code, is_wide, in_ruby| {
                        if pixels {
                            Ok(width(code)? + spacing)
                        } else {
                            let advance = if is_wide || in_ruby {
                                size as i32 as f32
                            } else {
                                (size >> 1) as f32
                            };
                            Ok(advance + spacing)
                        }
                    },
                )?)
            } else {
                None
            };
        let add = |state: &mut Cursor<'_>, code: u16, wide: bool| -> Result<(), &'static str> {
            if pixels {
                let advance = width(code)? + spacing;
                state.add(advance, advance);
            } else {
                let advance = if wide {
                    size as i32 as f32
                } else {
                    (size >> 1) as f32
                };
                state.add(advance + spacing, if wide { 2.0 } else { 1.0 });
            }
            Ok(())
        };
        let mut i = 0;
        while let Some(&first) = bytes.get(i).filter(|&&b| b != 0) {
            let token_offset = i;
            if first == b'\\' {
                match bytes.get(i + 1) {
                    Some(b'"' | b'%' | b'@' | b'{' | b'}') => {
                        let code = if bytes[i + 1] == b'@' {
                            b'\\'
                        } else {
                            bytes[i + 1]
                        };
                        if let Some(plan) = &mut plan {
                            state.wrap_planned(plan, token_offset, u16::from(code))?;
                        } else {
                            state.wrap(u16::from(code), true)?;
                        }
                        add(&mut state, u16::from(code), false)?;
                        i += 2;
                    }
                    Some(b'n') => {
                        state.x = self.float_font_cells(16);
                        state.lines += 1;
                        state.count = 0.0;
                        state.scratch = [0; 2];
                        i += 2;
                    }
                    Some(b'c' | b't') => i += 2,
                    Some(b'w') if bytes.get(i + 2).is_some_and(|&b| b != 0) => i += 3,
                    _ => return Err("unknown or truncated auxiliary measurement escape"),
                }
            } else if first == b'{' {
                let group = parse_group(encoding, bytes, i + 1)?;
                if let Some(plan) = &mut plan {
                    state.wrap_planned(plan, token_offset, 0)?;
                } else {
                    state.wrap(0, true)?;
                }
                for code in group.base.into_iter().flatten() {
                    add(&mut state, code, true)?;
                }
                i = group.end;
            } else {
                let character =
                    encoding.wide_at(bytes, i, "truncated double-byte auxiliary character")?;
                let wide = character.is_some();
                let code = if let Some((code, len)) = character {
                    i += len;
                    code
                } else {
                    i += 1;
                    first as i8 as i16 as u16
                };
                if let Some(plan) = &mut plan {
                    state.wrap_planned(plan, token_offset, code)?;
                } else {
                    state.wrap(code, !wide)?;
                }
                add(&mut state, code, wide)?;
            }
        }
        let truncate = |value: f32| {
            if (-2147483648.0..2147483648.0).contains(&value) {
                value as i32 as u32
            } else {
                i32::MIN as u32
            }
        };
        Ok((
            [
                truncate(state.widest),
                state.lines + 1,
                truncate(state.count),
            ],
            state.scratch,
        ))
    }
}
