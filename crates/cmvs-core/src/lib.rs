//! CMVS resource formats, script execution, rendering model, and host interfaces.
//!
//! # Start here
//!
//! Choose the level of integration first:
//!
//! | Integration | Entry point | Caller supplies |
//! |---|---|---|
//! | Embed a complete player | `cmvs-host::Player` (separate crate) | Presentation, input, save directory, font |
//! | Build a custom host | [`runtime::Runtime`], [`runtime::RuntimeOptions`], [`runtime::FrameDriver`] | Device services and frame composition |
//! | Step scripts or build analysis tools | [`vm::machine::Machine`] | Resources, command handling, scheduling |
//!
//! For a custom host, start with [`profile::Registry`] to identify the game, then
//! follow the initialization and frame-loop guide in [`runtime`].
//!
//! # Domain modules
//!
//! The public API is organized into six domain modules:
//!
//! - [`mod@format`]: Archive, script, image, video, cursor, executable, and save formats.
//! - [`vm`]: Bytecode decoding, VM value/stack model, bounded [`vm::machine::Machine`] execution, and [`vm::dispatch`].
//! - [`profile`]: Engine build registry, game identification, and [`profile::CommandGate`] authorization.
//! - [`render`]: Scene graph, camera, message layout, glyph rasterization, software compositing, and viewport mapping.
//! - [`host`]: Host capability traits and adapters for filesystem, resources, audio, video, input, gestures, and settings.
//! - [`runtime`]: Full session orchestration ([`runtime::Runtime`]), bootstrap, script control, and save-menu state.
//!
//! # Resource APIs
//!
//! These readers and decoders can be used independently of a running game.
//!
//! | Task | Start here |
//! |---|---|
//! | Inspect or extract an archive | [`format::cpz::ArchiveIndex`] |
//! | Read a script or disassemble instructions | [`format::ps3::Script`], [`vm::bytecode`] |
//! | Decode an image | [`format::pb3::decode`], [`host::image::load`] |
//! | Inspect save data | [`format::save`], [`format::system_save`], [`format::snapshot`] |
//!
//! ## Inspect a script
//!
//! ```no_run
//! use cmvs_core::format::ps3::Script;
//!
//! let bytes = std::fs::read("data/pack/start.ps3")?;
//! let script = Script::decode(&bytes)?;
//! println!("entry: {}, code bytes: {}", script.header().entry_pc, script.code().len());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Script text remains encoded bytes. Select [`TextEncoding`] when executing or
//! displaying text; resource names keep their own lookup rules.
//!
//! # Host services and engine state
//!
//! [`runtime::Runtime`] owns the engine state. Custom hosts supply
//! [`host::platform::PlatformBackend`] and [`host::audio::AudioBackend`], update [`host::input`], and
//! compose [`render::scene`], [`render::camera`], and [`render::message`] state through [`render::scene_render`].
//! [`render::raster::RgbaImage`] represents software output; [`render::scene_render::RenderFrame`]
//! supplies the shared draw queue for GPU backends.
//!
//! The host supplies windows, graphics devices, and audio output. The core has no
//! third-party dependencies; hosts supply storage via [`host::filesystem::HostFs`] or use
//! the optional `std-fs` feature (`StdFs`, enabled by default).
//!
//! # Errors and support
//!
//! Format readers validate bounds and return [`FormatError`] or format-specific errors.
//! Execution support depends on the selected engine profile: parsing a resource does
//! not imply that every command or effect used by its game is implemented.

pub mod format;
pub mod host;
pub mod profile;
pub mod render;
pub mod runtime;
pub mod vm;

pub use host::TextEncoding;

use std::fmt;

/// A format validation failure, with a short description of the failed check.
///
/// Includes malformed, unsupported, and oversized data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError(pub &'static str);

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for FormatError {}

/// Walk an error's `source` chain to locate the first inner error of type `T`.
pub(crate) fn find_error_source<'a, T: std::error::Error + 'static>(
    mut current: Option<&'a (dyn std::error::Error + 'static)>,
) -> Option<&'a T> {
    while let Some(error) = current {
        if let Some(found) = error.downcast_ref::<T>() {
            return Some(found);
        }
        current = error.source();
    }
    None
}

/// Maximum payload accepted by bounded readers, in bytes (64 MiB).
///
/// This is an allocation policy, not an on-disk format limit or a process memory budget.
pub const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

/// Internal kernel entry points used by `cmvs-bench`. Not part of the public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench_kernels {
    use crate::{FormatError, render::raster::RgbaImage};

    pub fn filter_color_pixels(src: &[u8], mode: u32, rgb: [u8; 3]) -> Vec<u8> {
        crate::render::scene::filter_color_pixels(src, mode, rgb)
    }

    pub fn filter_rows(
        image: &RgbaImage,
        triangular: bool,
        extra: u32,
    ) -> Result<Vec<u8>, FormatError> {
        crate::render::scene::filter_rows(image, triangular, extra)
    }

    pub fn common_image_pixels(old: &RgbaImage, new: &RgbaImage) -> (u32, u32, Vec<u8>, bool) {
        crate::render::scene::change::common_image_pixels(old, new)
    }
}
