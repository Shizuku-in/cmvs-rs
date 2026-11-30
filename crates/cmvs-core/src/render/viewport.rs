//! Shared display rectangle for software presentation and pointer conversion.
use crate::{FormatError, MAX_PAYLOAD};
use std::ops::Range;

/// Validated logical device size, independent of the physical window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenSize([u32; 2]);
impl Default for ScreenSize {
    fn default() -> Self {
        Self([1280, 720])
    }
}
impl ScreenSize {
    pub fn new(size: [u32; 2]) -> Result<Self, FormatError> {
        Viewport::new(size, size, 1)?;
        Ok(Self(size))
    }
    pub fn pixels(self) -> [u32; 2] {
        self.0
    }
}

/// Software desktop policy for the independent fullscreen scaling enable switch.
/// A disabled switch keeps script pixels unscaled when they fit the desktop;
/// smaller borderless desktops retain mode zero's existing contain fallback.
pub fn presentation_mode(fullscreen: bool, scaling: bool, aspect_mode: u32) -> u32 {
    if !fullscreen {
        1
    } else if scaling {
        aspect_mode
    } else {
        0
    }
}

/// Host-only presentation mode placing an unscaled fullscreen canvas at `(0, 0)` instead of centering it.
///
/// Script-visible aspect modes remain restricted to `0..=3`; this mode is selected by hosts
/// when the legacy `WINDOW_FULL_MOVE_USE` option is active.
// cmvs-20070119 0x409b50.
pub const UNSCALED_ORIGIN: u32 = 4;

pub fn presentation_mode_with_full_move(
    fullscreen: bool,
    scaling: bool,
    aspect_mode: u32,
    full_move: bool,
) -> u32 {
    if fullscreen && !scaling && full_move {
        UNSCALED_ORIGIN
    } else {
        presentation_mode(fullscreen, scaling, aspect_mode)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub left: i64,
    pub top: i64,
    pub width: u32,
    pub height: u32,
    source: [u32; 2],
    target: [u32; 2],
}
impl Viewport {
    /// Computes the destination presentation rectangle mapping `source` into `target` for presentation `mode`.
    ///
    /// Uses 13-bit fixed-point scaling with unsigned contain centering and signed cover centering.
    /// Mode `0` preserves native size when it fits; invalid modes must be normalized beforehand.
    // Original fullscreen branch: 0x14001a360.
    pub fn new(source: [u32; 2], target: [u32; 2], mode: u32) -> Result<Self, FormatError> {
        if source.contains(&0)
            || target.contains(&0)
            || mode > UNSCALED_ORIGIN
            || u64::from(source[0]) * u64::from(source[1]) > MAX_PAYLOAD as u64 / 4
            || u64::from(target[0]) * u64::from(target[1]) > MAX_PAYLOAD as u64 / 4
        {
            return Err(FormatError("invalid display viewport"));
        }
        let [sw, sh] = source.map(u64::from);
        let [tw, th] = target.map(u64::from);
        let origin = mode == UNSCALED_ORIGIN;
        let mode = if origin { 0 } else { mode };
        let mode = if mode == 0 && (tw < sw || th < sh) {
            1
        } else {
            mode
        };
        let (w, h) = match mode {
            0 => (sw, sh),
            3 => (tw, th),
            _ => {
                let rx = (tw << 13) / sw;
                let ry = (th << 13) / sh;
                if rx == ry {
                    (tw, th)
                } else if (mode == 1 && rx < ry) || (mode == 2 && rx > ry) {
                    (tw, (rx * sh) >> 13)
                } else {
                    ((ry * sw) >> 13, th)
                }
            }
        };
        if w == 0 || h == 0 || w > i32::MAX as u64 || h > i32::MAX as u64 {
            return Err(FormatError("display viewport exceeds supported dimensions"));
        }
        Ok(Self {
            left: if origin && mode == 0 {
                0
            } else {
                (tw as i64 - w as i64) / 2
            },
            top: if origin && mode == 0 {
                0
            } else {
                (th as i64 - h as i64) / 2
            },
            width: w as u32,
            height: h as u32,
            source,
            target,
        })
    }
    /// Columns and rows of the viewport that intersect the target surface.
    pub fn visible_ranges(self) -> [Range<i64>; 2] {
        [
            self.left.max(0)..(self.left + i64::from(self.width)).min(i64::from(self.target[0])),
            self.top.max(0)..(self.top + i64::from(self.height)).min(i64::from(self.target[1])),
        ]
    }
    pub fn to_source(self, [x, y]: [f64; 2]) -> Option<[i32; 2]> {
        if !x.is_finite()
            || !y.is_finite()
            || x < 0.0
            || y < 0.0
            || x >= f64::from(self.target[0])
            || y >= f64::from(self.target[1])
        {
            return None;
        }
        let x = x - self.left as f64;
        let y = y - self.top as f64;
        if x < 0.0 || y < 0.0 || x >= f64::from(self.width) || y >= f64::from(self.height) {
            return None;
        }
        Some([
            (x * f64::from(self.source[0]) / f64::from(self.width)).floor() as i32,
            (y * f64::from(self.source[1]) / f64::from(self.height)).floor() as i32,
        ])
    }
    pub fn to_target(self, [x, y]: [i32; 2]) -> [f64; 2] {
        [
            self.left as f64
                + (f64::from(x) + 0.5) * f64::from(self.width) / f64::from(self.source[0]),
            self.top as f64
                + (f64::from(y) + 0.5) * f64::from(self.height) / f64::from(self.source[1]),
        ]
    }
}
