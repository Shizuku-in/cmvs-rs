//! Shared glyph rasterization for desktop and mobile hosts.

/// Maximum font file size accepted by [`font::FontRenderer`] and [`font_library::FontLibrary`]
/// (256 MiB, large enough for full-weight CJK `.ttc` collections while still bounding imports).
pub const MAX_FONT_BYTES: usize = 256 * 1024 * 1024;

pub mod composition;
pub mod font;
pub mod font_library;
mod glyph_cache;
pub mod text_codec;
