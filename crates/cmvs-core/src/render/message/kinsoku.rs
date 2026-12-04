//! Extended CJK kinsoku line-break planner for `TextEncoding::Utf8` and `TextEncoding::Gbk`.
//!
//! Shift-JIS callers bypass this module to preserve exact original CMVS semantics.
//! For GBK and UTF-8 text, this planner computes the exact byte offsets where automatic
//! line breaks occur before emitting or measuring glyphs, keeping measurement commands
//! (`0x2112`, `0x211f`, `0x2390`, `0x23b9`, `0x23bb`) strictly aligned with output
//! commands (`0x2152`, `0x2157`, `0x2159`, `0x210b`, `0x2154`, `0x238b`):
//!
//! - **Line-end kinsoku**: opening quotes and brackets do not dangle at the end of a
//!   line that already contains non-opening content when the following unit would wrap;
//!   the entire contiguous opening run wraps together onto the next line.
//! - **Hanging closing punctuation**: up to `max_hang` (1 by default, or
//!   `rules.max_overflow` when `0x211e`/`0x23b8` is active) line-start-forbidden marks at
//!   the line limit stay on the current line.
//! - **Push-out line break**: when a contiguous run of line-start-forbidden marks at the
//!   line limit exceeds `max_hang` (e.g. `。」`, `”。`, `……`, `！？`), the break moves
//!   before the preceding anchor unit (along with any trailing closing marks after it or
//!   opening marks immediately before it), pushing the anchor and punctuation together
//!   onto the next line without creating an empty line.
use super::{
    LineBreakRules,
    measure::line_break_kind,
    output::{escape_w, parse_group},
};
use crate::TextEncoding;

/// Sorted byte offsets where an automatic wrap must occur immediately before the unit at
/// that offset.
#[derive(Debug, Default)]
pub(super) struct BreakPlan {
    offsets: Vec<usize>,
    cursor: usize,
}

impl BreakPlan {
    /// Returns `true` if a planned automatic line break occurs at `offset`, consuming it.
    pub(super) fn take(&mut self, offset: usize) -> bool {
        if self.offsets.get(self.cursor) == Some(&offset) {
            self.cursor += 1;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnitKind {
    Normal,
    StartForbidden,
    EndForbidden,
    HardReset,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LayoutUnit<P> {
    pub(super) offset: usize,
    pub(super) advance: P,
    pub(super) kind: UnitKind,
}

pub(super) trait CursorPos: Copy {
    fn zero() -> Self;
    fn add(self, step: Self) -> Self;
    fn gt(self, other: Self) -> bool;
    fn at_limit(self, limit: Self) -> bool;
    /// Whether placing `step` starting from `self` (where `!self.at_limit(limit)`) reaches
    /// or passes `limit`.
    fn reaches_limit(self, step: Self, limit: Self) -> bool;
}

impl CursorPos for u32 {
    fn zero() -> Self {
        0
    }

    fn add(self, step: Self) -> Self {
        self.wrapping_add(step)
    }

    fn gt(self, other: Self) -> bool {
        self > other
    }

    fn at_limit(self, limit: Self) -> bool {
        self >= limit
    }

    fn reaches_limit(self, step: Self, limit: Self) -> bool {
        u64::from(self) + u64::from(step) >= u64::from(limit)
    }
}

impl CursorPos for f32 {
    fn zero() -> Self {
        0.0
    }

    fn add(self, step: Self) -> Self {
        self + step
    }

    fn gt(self, other: Self) -> bool {
        self > other
    }

    fn at_limit(self, limit: Self) -> bool {
        self >= limit
    }

    fn reaches_limit(self, step: Self, limit: Self) -> bool {
        self + step >= limit
    }
}

/// Core kinsoku break-offset planner shared by integer (`TextObject`) and float
/// (`AuxiliaryText`) layout engines.
pub(super) fn plan_breaks<P: CursorPos>(
    units: &[LayoutUnit<P>],
    start_x: P,
    area_x: P,
    limit: P,
    max_hang: u32,
) -> BreakPlan {
    let mut offsets = Vec::new();
    let mut x = start_x;
    let mut line: Vec<LayoutUnit<P>> = Vec::new();
    let mut line_has_prior = start_x.gt(area_x);
    let mut hung = 0u32;
    let mut i = 0;

    while i < units.len() {
        let unit = units[i];
        if matches!(unit.kind, UnitKind::HardReset) {
            x = area_x;
            line.clear();
            line_has_prior = false;
            hung = 0;
            i += 1;
            continue;
        }

        // 1. Line-end kinsoku: when the current line already has non-opening content and
        // we are still before `limit`, check if placing a contiguous run of opening
        // punctuation would leave the next unit at or past `limit`.
        if matches!(unit.kind, UnitKind::EndForbidden)
            && (line_has_prior
                || line
                    .iter()
                    .any(|u| !matches!(u.kind, UnitKind::EndForbidden)))
            && !x.at_limit(limit)
        {
            let mut j = i;
            let mut end_x = x;
            let mut reaches = false;
            while j < units.len() && matches!(units[j].kind, UnitKind::EndForbidden) {
                if end_x.reaches_limit(units[j].advance, limit) {
                    reaches = true;
                }
                end_x = end_x.add(units[j].advance);
                j += 1;
            }
            if reaches && j < units.len() && !matches!(units[j].kind, UnitKind::HardReset) {
                offsets.push(unit.offset);
                x = area_x;
                line.clear();
                line_has_prior = false;
                hung = 0;
            }
        }

        // 2. Wrap / hang / push-out at or past `limit`.
        if x.at_limit(limit) {
            if matches!(unit.kind, UnitKind::StartForbidden) {
                let mut run_len = 0u32;
                while i + (run_len as usize) < units.len()
                    && matches!(units[i + run_len as usize].kind, UnitKind::StartForbidden)
                {
                    run_len = run_len.saturating_add(1);
                }
                if hung.saturating_add(run_len) <= max_hang {
                    hung = hung.saturating_add(1);
                    line.push(unit);
                    x = x.add(unit.advance);
                    i += 1;
                    continue;
                }
                // Consecutive closing punctuation exceeds hang limit -> push-out wrap.
                let mut cut = line.len();
                while cut > 0 && matches!(line[cut - 1].kind, UnitKind::StartForbidden) {
                    cut -= 1;
                }
                let has_anchor = cut > 0;
                if has_anchor {
                    cut -= 1;
                    while cut > 0 && matches!(line[cut - 1].kind, UnitKind::EndForbidden) {
                        cut -= 1;
                    }
                }
                if has_anchor && (cut > 0 || line_has_prior) {
                    let pushed = line.split_off(cut);
                    offsets.push(pushed[0].offset);
                    line = pushed;
                    line_has_prior = false;
                    x = area_x;
                    for item in &line {
                        x = x.add(item.advance);
                    }
                    hung = 0;
                    // Re-evaluate `unit` on the new line. Because `line_has_prior` is now
                    // false and `line` has shape `EndForbidden* Anchor StartForbidden*`,
                    // any further push-out check yields `cut == 0` and cannot loop.
                    continue;
                }
            }
            offsets.push(unit.offset);
            x = area_x;
            line.clear();
            line_has_prior = false;
            hung = 0;
        }

        line.push(unit);
        x = x.add(unit.advance);
        i += 1;
    }

    BreakPlan { offsets, cursor: 0 }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ScanOptions<'a> {
    pub(super) encoding: TextEncoding,
    pub(super) rules: Option<&'a LineBreakRules>,
    /// Whole `{base/ruby}` groups wrap atomically (`true`), vs per-wide-base-char (`false`).
    pub(super) atomic_ruby: bool,
    /// `\"`, `\%`, `\@`, `\{`, `\}` emit literal single-byte glyphs (FontCells / Aoitori).
    pub(super) literal_escapes: bool,
    /// `\c` resets `x` to `area_x` (`append` only).
    pub(super) clear_resets_x: bool,
    /// Unknown escapes stop scanning early without error (`AuxiliaryText::measure`).
    pub(super) stop_on_unknown_escape: bool,
    /// Legacy 2-byte pairs read past NUL as 0 (`AuxiliaryText::layout` / `measure`).
    pub(super) unchecked_pairs: bool,
    /// Reject `{...}` when `rules.is_some()` (`place`).
    pub(super) reject_ruby_with_rules: bool,
    /// Auxiliary escape terminator-overrun error message (`i > text.len()`).
    pub(super) auxiliary_escape_bounds: bool,
    /// Error message for unknown escape sequences.
    pub(super) unknown_escape_err: &'static str,
}

fn classify_wide(
    encoding: TextEncoding,
    rules: Option<&LineBreakRules>,
    code: u16,
    prev_code: Option<u16>,
) -> Result<UnitKind, &'static str> {
    let rule_kind = match rules {
        Some(rules) => line_break_kind(encoding, rules, code)?,
        None => 0,
    };
    if encoding.is_line_start_forbidden(code)
        || rule_kind == 1
        || (rule_kind == 2 && prev_code == Some(code))
    {
        Ok(UnitKind::StartForbidden)
    } else if encoding.is_line_end_forbidden(code) {
        Ok(UnitKind::EndForbidden)
    } else {
        Ok(UnitKind::Normal)
    }
}

/// Scans `bytes` according to `options` and computes the extended-kinsoku [`BreakPlan`].
///
/// `advance(code, is_wide, in_ruby_base)` returns the horizontal cursor step for one glyph.
pub(super) fn plan_text_breaks<P, F>(
    bytes: &[u8],
    options: ScanOptions<'_>,
    start_x: P,
    area_x: P,
    limit: P,
    mut advance: F,
) -> Result<BreakPlan, &'static str>
where
    P: CursorPos,
    F: FnMut(u16, bool, bool) -> Result<P, &'static str>,
{
    let encoding = options.encoding;
    let mut units = Vec::new();
    let mut prev_code: Option<u16> = None;
    let mut i = 0;

    while let Some(&first) = bytes.get(i).filter(|&&b| b != 0) {
        if first == b'\\' {
            let next = bytes.get(i + 1).copied().unwrap_or(0);
            if options.literal_escapes && matches!(next, b'"' | b'%' | b'@' | b'{' | b'}') {
                let code = u16::from(if next == b'@' { b'\\' } else { next });
                let step = advance(code, false, false)?;
                units.push(LayoutUnit {
                    offset: i,
                    advance: step,
                    kind: UnitKind::Normal,
                });
                prev_code = Some(code);
                i += 2;
                continue;
            }
            match next {
                b'n' => {
                    if options.auxiliary_escape_bounds && i + 2 > bytes.len() {
                        return Err("auxiliary text escape reads past the terminator");
                    }
                    units.push(LayoutUnit {
                        offset: i,
                        advance: P::zero(),
                        kind: UnitKind::HardReset,
                    });
                    prev_code = None;
                    i += 2;
                }
                b'c' => {
                    if options.auxiliary_escape_bounds && i + 2 > bytes.len() {
                        return Err("auxiliary text escape reads past the terminator");
                    }
                    if options.clear_resets_x {
                        units.push(LayoutUnit {
                            offset: i,
                            advance: P::zero(),
                            kind: UnitKind::HardReset,
                        });
                        prev_code = None;
                    }
                    i += 2;
                }
                b't' => {
                    if options.auxiliary_escape_bounds && i + 2 > bytes.len() {
                        return Err("auxiliary text escape reads past the terminator");
                    }
                    i += 2;
                }
                b'w' => {
                    if options.auxiliary_escape_bounds {
                        if i + 3 > bytes.len() {
                            return Err("auxiliary text escape reads past the terminator");
                        }
                        i += 3;
                    } else {
                        i += escape_w(bytes, i)?.0;
                    }
                }
                _ => {
                    if options.stop_on_unknown_escape {
                        break;
                    }
                    return Err(options.unknown_escape_err);
                }
            }
            continue;
        }

        if first == b'{' {
            if options.reject_ruby_with_rules && options.rules.is_some() {
                return Err("direct ruby groups under line-break rules are not modeled");
            }
            let group_offset = i;
            if options.atomic_ruby {
                let group = parse_group(encoding, bytes, i + 1)?;
                let mut total = P::zero();
                for &code in group.base.iter().flatten() {
                    total = total.add(advance(code, true, true)?);
                }
                units.push(LayoutUnit {
                    offset: group_offset,
                    advance: total,
                    kind: UnitKind::Normal,
                });
                prev_code = Some(0);
                i = group.end;
            } else {
                // Per-wide-base-character wrapping (`place` / `AuxiliaryText::layout`).
                i += 1;
                loop {
                    let b = bytes.get(i).copied().unwrap_or(0);
                    if b == 0 {
                        return Err("ruby base is missing its slash");
                    }
                    let wide = if options.unchecked_pairs {
                        encoding.wide_at_unchecked(bytes, i)?
                    } else {
                        encoding.wide_at(bytes, i, "truncated double-byte message character")?
                    };
                    if let Some((code, len)) = wide {
                        let kind = classify_wide(encoding, options.rules, code, prev_code)?;
                        let step = advance(code, true, true)?;
                        units.push(LayoutUnit {
                            offset: i,
                            advance: step,
                            kind,
                        });
                        prev_code = Some(code);
                        i += len;
                    } else {
                        i += 1;
                        if b == b'/' {
                            break;
                        }
                    }
                }
                loop {
                    let b = bytes.get(i).copied().unwrap_or(0);
                    if b == 0 {
                        return Err("ruby annotation is missing its closing brace");
                    }
                    let wide = if options.unchecked_pairs {
                        encoding.wide_at_unchecked(bytes, i)?
                    } else {
                        encoding.wide_at(bytes, i, "truncated double-byte message character")?
                    };
                    if let Some((_, len)) = wide {
                        i += len;
                    } else {
                        i += 1;
                        if b == b'}' {
                            break;
                        }
                    }
                }
            }
            continue;
        }

        let wide = if options.unchecked_pairs {
            encoding.wide_at_unchecked(bytes, i)?
        } else {
            encoding.wide_at(bytes, i, "truncated double-byte message character")?
        };
        if let Some((code, len)) = wide {
            let kind = classify_wide(encoding, options.rules, code, prev_code)?;
            let step = advance(code, true, false)?;
            units.push(LayoutUnit {
                offset: i,
                advance: step,
                kind,
            });
            prev_code = Some(code);
            i += len;
        } else {
            let code = first as i8 as i16 as u16;
            let step = advance(code, false, false)?;
            units.push(LayoutUnit {
                offset: i,
                advance: step,
                kind: UnitKind::Normal,
            });
            prev_code = Some(code);
            i += 1;
        }
    }

    let max_hang = match options.rules {
        Some(rules) => rules.max_overflow as u32,
        None => 1,
    };
    Ok(plan_breaks(&units, start_x, area_x, limit, max_hang))
}
