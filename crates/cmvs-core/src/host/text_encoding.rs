//! Game text encoding, independent of archive names and resource keys.
/// Runtime choice, separate from the executable profile and resource formats.
///
/// Shift-JIS and GBK follow the original single/double-byte engine contract: a lead
/// byte and the following byte form one character whose glyph code is the big-endian
/// pair. UTF-8 is an extension without an original engine: ASCII stays single-byte and
/// every multi-byte sequence is one full-width character whose glyph code is its
/// Unicode scalar value, which must lie in the Basic Multilingual Plane.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TextEncoding {
    #[default]
    ShiftJis,
    Gbk,
    Utf8,
}

/// Unicode `、。」』`, the UTF-8 counterparts of the fixed Shift-JIS no-break codes.
const UTF8_NO_BREAK: [u16; 4] = [0x3001, 0x3002, 0x300d, 0x300f];
/// GBK `、。」』`, the GBK counterparts of the fixed Shift-JIS no-break codes.
const GBK_NO_BREAK: [u16; 4] = [0xa1a2, 0xa1a3, 0xa1b9, 0xa1bb];
/// The fixed Shift-JIS no-break codes `、。」』`.
const LEGACY_NO_BREAK: [u16; 4] = [0x8141, 0x8142, 0x8176, 0x8178];

/// Extended UTF-8 (BMP scalar) line-start-forbidden punctuation:
/// `·—―’”…、。〉》」』】〕〗〜・ー！），．：；？］｝～`.
const UTF8_LINE_START_FORBIDDEN: &[u16] = &[
    0x00b7, // ·
    0x2014, // —
    0x2015, // ―
    0x2019, // ’
    0x201d, // ”
    0x2026, // …
    0x3001, // 、
    0x3002, // 。
    0x3009, // 〉
    0x300b, // 》
    0x300d, // 」
    0x300f, // 』
    0x3011, // 】
    0x3015, // 〕
    0x3017, // 〗
    0x301c, // 〜
    0x30fb, // ・
    0x30fc, // ー
    0xff01, // ！
    0xff09, // ）
    0xff0c, // ，
    0xff0e, // ．
    0xff1a, // ：
    0xff1b, // ；
    0xff1f, // ？
    0xff3d, // ］
    0xff5d, // ｝
    0xff5e, // ～
];

/// Extended GBK (big-endian 2-byte code) line-start-forbidden punctuation:
/// `、。·—～…’”〕〉》」』〗】！），．：；？］｝―ー`.
const GBK_LINE_START_FORBIDDEN: &[u16] = &[
    0xa1a2, // 、
    0xa1a3, // 。
    0xa1a4, // ·
    0xa1aa, // —
    0xa1ab, // ～
    0xa1ad, // …
    0xa1af, // ’
    0xa1b1, // ”
    0xa1b3, // 〕
    0xa1b5, // 〉
    0xa1b7, // 》
    0xa1b9, // 」
    0xa1bb, // 』
    0xa1bd, // 〗
    0xa1bf, // 】
    0xa3a1, // ！
    0xa3a9, // ）
    0xa3ac, // ，
    0xa3ae, // ．
    0xa3ba, // ：
    0xa3bb, // ；
    0xa3bf, // ？
    0xa3dd, // ］
    0xa3fd, // ｝
    0xa844, // ―
    0xa960, // ー
];

/// Extended UTF-8 (BMP scalar) line-end-forbidden punctuation:
/// `‘“〈《「『【〔〖（［｛`.
const UTF8_LINE_END_FORBIDDEN: &[u16] = &[
    0x2018, // ‘
    0x201c, // “
    0x3008, // 〈
    0x300a, // 《
    0x300c, // 「
    0x300e, // 『
    0x3010, // 【
    0x3014, // 〔
    0x3016, // 〖
    0xff08, // （
    0xff3b, // ［
    0xff5b, // ｛
];

/// Extended GBK (big-endian 2-byte code) line-end-forbidden punctuation:
/// `‘“〔〈《「『〖【（［｛`.
const GBK_LINE_END_FORBIDDEN: &[u16] = &[
    0xa1ae, // ‘
    0xa1b0, // “
    0xa1b2, // 〔
    0xa1b4, // 〈
    0xa1b6, // 《
    0xa1b8, // 「
    0xa1ba, // 『
    0xa1bc, // 〖
    0xa1be, // 【
    0xa3a8, // （
    0xa3db, // ［
    0xa3fb, // ｛
];

const fn contains_sorted_u16(slice: &[u16], target: u16) -> bool {
    let mut lo = 0;
    let mut hi = slice.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if slice[mid] == target {
            return true;
        }
        if slice[mid] < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    false
}

impl TextEncoding {
    /// Lead-byte test: whether `byte` starts a wide (full-width) character. Shift-JIS
    /// and GBK deliberately do not validate the trail byte, as in the engine scanners.
    pub const fn is_lead_byte(self, byte: u8) -> bool {
        self.wide_len(byte).is_some()
    }

    /// Encoded length of the wide character starting with `byte`, or `None` for a
    /// single-byte character. A UTF-8 byte that cannot start a sequence counts as a
    /// one-byte wide character, which [`Self::wide_code`] then rejects.
    pub const fn wide_len(self, byte: u8) -> Option<usize> {
        match self {
            Self::ShiftJis if matches!(byte, 0x81..=0x9f | 0xe0..=0xfc) => Some(2),
            Self::Gbk if byte >= 0x80 => Some(2),
            Self::ShiftJis | Self::Gbk => None,
            Self::Utf8 => match byte {
                0x00..=0x7f => None,
                0xc0..=0xdf => Some(2),
                0xe0..=0xef => Some(3),
                0xf0..=0xf7 => Some(4),
                _ => Some(1),
            },
        }
    }

    /// The `u16` glyph code of one complete wide character of [`Self::wide_len`] bytes.
    /// Shift-JIS and GBK combine the pair unvalidated; UTF-8 must be a valid scalar in the
    /// Basic Multilingual Plane.
    pub fn wide_code(self, bytes: &[u8]) -> Result<u16, &'static str> {
        match self {
            Self::ShiftJis | Self::Gbk => match *bytes {
                [lead, trail] => Ok(u16::from_be_bytes([lead, trail])),
                _ => Err("double-byte character must be two bytes"),
            },
            Self::Utf8 => {
                let text = core::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 character")?;
                let mut chars = text.chars();
                let (Some(ch), None) = (chars.next(), chars.next()) else {
                    return Err("invalid UTF-8 character");
                };
                u16::try_from(u32::from(ch))
                    .map_err(|_| "UTF-8 character outside the Basic Multilingual Plane")
            }
        }
    }

    /// The wide character at `bytes[i]` as its glyph code and encoded length, or `None`
    /// for a single byte (or the end of `bytes`). Every trail byte must be present and
    /// non-NUL; `truncated` names that failure.
    pub(crate) fn wide_at(
        self,
        bytes: &[u8],
        i: usize,
        truncated: &'static str,
    ) -> Result<Option<(u16, usize)>, &'static str> {
        let Some(len) = bytes.get(i).and_then(|&lead| self.wide_len(lead)) else {
            return Ok(None);
        };
        let pair = bytes
            .get(i..i + len)
            .filter(|pair| !pair[1..].contains(&0))
            .ok_or(truncated)?;
        Ok(Some((self.wide_code(pair)?, len)))
    }

    /// Like [`Self::wide_at`] for scanners that read past the terminator as NUL: a
    /// Shift-JIS or GBK pair takes the next byte (0 beyond `bytes`) unchecked, as in the
    /// original; a UTF-8 sequence must be complete.
    pub(crate) fn wide_at_unchecked(
        self,
        bytes: &[u8],
        i: usize,
    ) -> Result<Option<(u16, usize)>, &'static str> {
        let byte = |i: usize| bytes.get(i).copied().unwrap_or(0);
        match self.wide_len(byte(i)) {
            None => Ok(None),
            Some(2) if self != Self::Utf8 => {
                Ok(Some((u16::from_be_bytes([byte(i), byte(i + 1)]), 2)))
            }
            Some(len) => {
                let sequence = bytes.get(i..i + len).ok_or("truncated UTF-8 character")?;
                Ok(Some((self.wide_code(sequence)?, len)))
            }
        }
    }

    /// Whether a glyph code is a full-width cell. Legacy single bytes stay below 0x100 or
    /// are sign-extended to 0xff80 and above; UTF-8 single bytes are ASCII.
    pub const fn is_wide_code(self, code: u16) -> bool {
        match self {
            Self::ShiftJis | Self::Gbk => code > 0xff && code < 0xff80,
            Self::Utf8 => code >= 0x80,
        }
    }

    /// `、。」』` that never start a line without `0x211e` rules. Shift-JIS keeps the
    /// original executable's immediates; GBK and UTF-8 map to their own code tables
    /// (and also enable extended CJK kinsoku via [`Self::uses_extended_kinsoku`]).
    pub const fn no_break_codes(self) -> [u16; 4] {
        match self {
            Self::ShiftJis => LEGACY_NO_BREAK,
            Self::Gbk => GBK_NO_BREAK,
            Self::Utf8 => UTF8_NO_BREAK,
        }
    }

    /// Whether this encoding uses engine-level extended CJK kinsoku (line-start and
    /// line-end punctuation rules with push-out wrapping for consecutive closing marks).
    /// Shift-JIS keeps original CMVS engine semantics unchanged.
    pub const fn uses_extended_kinsoku(self) -> bool {
        matches!(self, Self::Gbk | Self::Utf8)
    }

    /// Whether `code` is forbidden at the start of a wrapped line.
    pub const fn is_line_start_forbidden(self, code: u16) -> bool {
        match self {
            Self::ShiftJis => matches!(code, 0x8141 | 0x8142 | 0x8176 | 0x8178),
            Self::Gbk => contains_sorted_u16(GBK_LINE_START_FORBIDDEN, code),
            Self::Utf8 => contains_sorted_u16(UTF8_LINE_START_FORBIDDEN, code),
        }
    }

    /// Whether `code` is forbidden at the end of a wrapped line.
    pub const fn is_line_end_forbidden(self, code: u16) -> bool {
        match self {
            Self::ShiftJis => false,
            Self::Gbk => contains_sorted_u16(GBK_LINE_END_FORBIDDEN, code),
            Self::Utf8 => contains_sorted_u16(UTF8_LINE_END_FORBIDDEN, code),
        }
    }

    /// Sorted glyph codes forbidden at the start of a wrapped line in this encoding.
    pub const fn line_start_forbidden_codes(self) -> &'static [u16] {
        match self {
            Self::ShiftJis => &LEGACY_NO_BREAK,
            Self::Gbk => GBK_LINE_START_FORBIDDEN,
            Self::Utf8 => UTF8_LINE_START_FORBIDDEN,
        }
    }

    /// Sorted glyph codes forbidden at the end of a wrapped line in this encoding.
    pub const fn line_end_forbidden_codes(self) -> &'static [u16] {
        match self {
            Self::ShiftJis => &[],
            Self::Gbk => GBK_LINE_END_FORBIDDEN,
            Self::Utf8 => UTF8_LINE_END_FORBIDDEN,
        }
    }

    /// ゛, drawn a fifth of the size to the left with a reduced advance.
    pub const fn voiced_mark(self) -> u16 {
        match self {
            Self::ShiftJis | Self::Gbk => 0x814a,
            Self::Utf8 => 0x309b,
        }
    }

    /// ・, the proportional ruby centring point.
    pub const fn middle_dot(self) -> u16 {
        match self {
            Self::ShiftJis | Self::Gbk => 0x8145,
            Self::Utf8 => 0x30fb,
        }
    }

    /// Full-width ideographic space inserted between the base and scene window titles.
    // 0x1400de070 in Shift-JIS.
    pub const fn title_separator(self) -> &'static [u8] {
        match self {
            Self::ShiftJis => &[0x81, 0x40],
            Self::Gbk => &[0xa1, 0xa1],
            Self::Utf8 => "\u{3000}".as_bytes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TextEncoding;

    #[test]
    fn utf8_wide_characters_map_to_bmp_scalars() {
        let utf8 = TextEncoding::Utf8;
        for ch in ['é', 'あ', '中', '\u{ffef}'] {
            let mut buffer = [0; 4];
            let bytes = ch.encode_utf8(&mut buffer).as_bytes();
            assert_eq!(utf8.wide_len(bytes[0]), Some(bytes.len()));
            assert_eq!(utf8.wide_code(bytes), Ok(ch as u16));
            assert!(utf8.is_wide_code(ch as u16));
        }
        assert_eq!(utf8.wide_len(b'A'), None);
        assert!(!utf8.is_wide_code(u16::from(b'A')));
        for invalid in [
            &b"\x80"[..],
            b"\xc0\x80",
            b"\xe3\x81",
            b"\xe3\x00\x82",
            b"\xff",
        ] {
            assert!(utf8.wide_code(invalid).is_err(), "{invalid:?}");
        }
        assert!(utf8.wide_code("😀".as_bytes()).is_err());
        for (encoding, code) in [
            (TextEncoding::ShiftJis, 0x82a0),
            (TextEncoding::Gbk, 0xd6d0),
        ] {
            assert_eq!(encoding.wide_code(&u16::to_be_bytes(code)), Ok(code));
            assert!(encoding.is_wide_code(code));
            assert!(!encoding.is_wide_code(0xffb1));
        }
    }

    #[test]
    fn extended_kinsoku_tables_are_sorted_disjoint_and_shift_jis_stays_legacy() {
        assert!(!TextEncoding::ShiftJis.uses_extended_kinsoku());
        assert!(TextEncoding::Gbk.uses_extended_kinsoku());
        assert!(TextEncoding::Utf8.uses_extended_kinsoku());

        for encoding in [TextEncoding::Gbk, TextEncoding::Utf8] {
            let start = encoding.line_start_forbidden_codes();
            let end = encoding.line_end_forbidden_codes();
            assert!(!start.is_empty());
            assert!(!end.is_empty());
            assert!(start.windows(2).all(|w| w[0] < w[1]));
            assert!(end.windows(2).all(|w| w[0] < w[1]));
            for &code in start {
                assert!(encoding.is_line_start_forbidden(code));
                assert!(!encoding.is_line_end_forbidden(code));
            }
            for &code in end {
                assert!(encoding.is_line_end_forbidden(code));
                assert!(!encoding.is_line_start_forbidden(code));
            }
            for code in encoding.no_break_codes() {
                assert!(encoding.is_line_start_forbidden(code));
            }
        }

        // Shift-JIS preserves exact original 4-code kinsoku and has no line-end forbidden set.
        assert_eq!(
            TextEncoding::ShiftJis.no_break_codes(),
            [0x8141, 0x8142, 0x8176, 0x8178]
        );
        assert!(TextEncoding::ShiftJis.line_end_forbidden_codes().is_empty());
        assert!(!TextEncoding::ShiftJis.is_line_end_forbidden(0x8175)); // 「
        assert!(!TextEncoding::ShiftJis.is_line_start_forbidden(0x8143)); // ，
    }
}
