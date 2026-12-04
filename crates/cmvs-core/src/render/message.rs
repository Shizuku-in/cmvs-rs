//! Message windows, text layout, glyph records, and text-output waits.
//!
//! [`MessageHost`] owns window and text-object state. Hosts provide [`GlyphMetrics`]
//! for layout, then rasterize the resulting [`RecordedGlyph`] records through their
//! font backend. The core does not create font-device handles or draw glyph pixels.
//!
//! [`MessageWindow`] binds a text object to its window image and buttons;
//! [`TextObject`] stores the text appearance, pen position, and recorded glyphs.

// Engine tables: +4064 has eight 0x9f0-byte windows (constructor 0x14005cf70),
// +4128 has twelve 0x250-byte texts (0x14005c550), and +4224 has twelve 0x70-byte
// fonts (0x140059990). Engine constructor 0x140014e60 zeroes all three tables.
// Window +0 indexes the text table; +2528 caches its pointer.
// 0x215d/0x2140 create windows; 0x2141 destroys them. 0x2140 (0x140075a50)
// uses the configured device size. 0x215b and 0x2142..0x2149 set window/text fields.
// 0x2170/0x2171, 0x2178..0x217b, 0x217f, and 0x2180..0x2185 control window images;
// 0x2190..0x2192 set button records; 0x2150 moves windows; 0x21cf/0x21d0 set animations.
// 0x2100 creates standalone text; 0x2101..0x2113, 0x2114..0x2117, and 0x211e modify it.
use crate::{
    host::image::ImageSource,
    host::input::ActionInput,
    render::scene::{self, ANIMATION_FRAMES, AnimationFrame, DrawSetter, DrawState, SceneObject},
    vm::bytecode::DecodeError,
    vm::dispatch::Call,
    vm::evaluate::error,
    vm::machine::Machine,
};
use std::{error::Error, sync::Arc};
mod auxiliary;
mod auxiliary_layout;
mod auxiliary_measure;
mod auxiliary_motion;
pub mod cvns;
pub(crate) mod font_cells;
mod kinsoku;
mod measure;
mod output;
mod wait;
pub use auxiliary::{AuxiliaryGlyph, AuxiliaryGlyphAtlas, AuxiliaryText};
pub use output::RecordedGlyph;
pub use wait::AutoAdvanceContext;

/// Number of message-window slots.
pub const MESSAGE_WINDOWS: usize = 8;
// Independent +4328/+4392 tables.
/// Number of auxiliary-text slots, separate from message-window indices.
pub const AUXILIARY_TEXTS: usize = 8;
// Screen info +8/+12 (configuration words 0/1 of every window) is not modeled.
/// Default fallback logical screen dimensions (`1280 x 720`).
pub const RESEARCH_SCREEN: [u32; 2] = [1280, 720];
/// Number of independently addressable text-object slots.
pub const TEXT_OBJECTS: usize = 12;
/// Maximum number of button records in one message window.
pub const WINDOW_BUTTONS: usize = 32;
/// Number of visual-state records stored per window button.
pub const BUTTON_STATES: usize = 5;

// One 76-byte record at window +40 + 76 * index; the constructor's memset zeroes it.
/// A window-local button with hit bounds and visual-state records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowButton {
    // Record +0; 0x2192 / 0x14005df70. Clear records are skipped by 0x14005dff0.
    /// Whether hit testing includes this button.
    pub enabled: bool,
    // Record +4 + 12 * state; six u16 words from 0x2190 / 0x14005dee0; full meaning unverified.
    /// Raw per-state source-rectangle and layout words (preserved verbatim across snapshots).
    pub states: [[u16; 6]; BUTTON_STATES],
    // Record +64..+70; unsigned reads in 0x14005dff0, set by 0x2191 / 0x14005df40.
    /// Hit rectangle `[x, y, width, height]` relative to the window position.
    pub hit: [u16; 4],
    // Record +72; constructor 0. 0x2196 / 0x140078990 compares its low u16; 0x2197 queries it.
    /// Last applied visual state, retained as a raw word.
    pub state_word: u32,
}

// Fields 0x14005d3b0 sets from the creating command, plus later setters.
/// A message window bound to a text object and its scene image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageWindow {
    // +0.
    /// Index of the associated text object.
    pub text: usize,
    // +4; constructor 0, toggled by 0x214e.
    /// Whether the window is enabled for display.
    pub visible: bool,
    // +8; 0x214c / 0x14005dbc0 sets it, 0x214d queries it, 0x214e clears it.
    /// Temporarily suppress the text and window object while retaining `visible`.
    pub hidden: bool,
    // +12/+16.
    /// Current window position `[x, y]`.
    pub position: [i32; 2],
    // 0x14005de50: index 0 is +2480/+2484 (also set by 0x2150); index 1 is +2472/+2476.
    /// Two target positions for position switching, initially equal to `position`.
    pub switch_positions: [[i32; 2]; 2],
    // +20/+24.
    /// Window dimensions `[width, height]` in logical pixels.
    pub size: [i32; 2],
    // +28; 0x2151, constructor 0. Mode 3 updates children 2/3 via 0x14005e220 / 0x14005d4e0.
    /// Wait-cursor mode; mode 3 places cursor children at the text pen plus `cursor_offset`.
    pub cursor_mode: u16,
    // +30/+32.
    /// Wait-cursor offset `[x, y]`, retained for modes 1/3 and cleared for modes 0/2.
    pub cursor_offset: [i16; 2],
    // +2488; 0x215b, constructor 0. Read by 0x14005de50.
    /// Whether script-controlled switching between the two target positions is enabled.
    pub position_switch: bool,
    // +2520; object constructor 0x14003a3c0, separate from engine +1976.
    /// Window image and children, separate from the ordinary scene-object slots.
    pub object: SceneObject,
    /// Window-local button records; button `i` uses scene child `i + 16`.
    pub buttons: [WindowButton; WINDOW_BUTTONS],
    // +2536; constructor -1.
    /// Button pressed on the primary action down edge, or -1 when none is recorded.
    pub pressed_button: i32,
    // +2492; constructor 0, updated by the original 0x14005de50. Preserved on save/load.
    /// Saved position-switch state. Automatic switching is not implemented.
    pub switch_state: u32,
}

// 0x211e line-break rules (+328 set, +332, +336, +400), used by 0x14005b120 when the pen
// reaches the end of a line and +112 is set.
/// Encoded character sets used when text reaches the line boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineBreakRules {
    // +332.
    /// Maximum number of consecutive characters allowed past the line end.
    pub max_overflow: i32,
    // +336; 0x14005b050 returns 1.
    /// Encoded characters that may hang past the line end.
    pub hanging: Vec<u8>,
    // +400; 0x14005b050 returns 2.
    /// Encoded characters kept on the current line while repeating the previous character.
    pub inseparable: Vec<u8>,
}

// Text object fields that scripts set; the layout readers are 0x14005b6b0 and
// 0x14005bc90. Unlisted constructor/0x14005d3b0 defaults are documented in vm-semantics.md.
/// Text appearance, layout state, and glyphs recorded for host rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextObject {
    // +44.
    /// Requested face in the game encoding; empty selects the configured default.
    pub font_face: Vec<u8>,
    // Persistent font +576 -> engine +4224; changed by 0x2106 / 0x213d.
    /// Current font face captured by new glyphs. Existing glyphs retain their own face.
    pub face: Arc<[u8]>,
    // +108.
    /// Whether new glyphs use bold text.
    pub bold: bool,
    /// Whether the font backend applies alpha correction to glyph coverage.
    pub revision_alpha: bool,
    // 0x20ec.
    /// Uniform scene-object scale stored as raw `f32` bits.
    pub scale_bits: u32,
    // Configuration words 4/5 at +552/+556; 0x14005aac0 scales to device words 2/3.
    /// Script-space dimensions used to scale text positions to the device size.
    pub logical_size: [i32; 2],
    // +8/+12; set by 0x14005aac0.
    /// Text-object position `[x, y]`.
    pub position: [i32; 2],
    // +16..+28; 0x14005ab00.
    /// Text area `[x, y, width, height]`.
    pub area: [i32; 4],
    // +156/+160; reset by 0x14005ab00.
    /// Current pen position, reset to the area origin when the area is set.
    pub cursor: [i32; 2],
    // +196..+323.
    /// Per-line ruby flags, set as text is output.
    pub ruby_lines: [u32; 32],
    // +528/+532; reset by measurement.
    /// Overflow count and previous character code used during measurement.
    pub layout_scratch: [u32; 2],
    /// Recorded glyph layout and appearance; glyph pixels belong to the font backend.
    pub glyphs: Vec<RecordedGlyph>,
    // +32.
    /// Base glyph size; advances also include the corresponding `spacing` value.
    pub glyph_size: i32,
    // +36/+40.
    /// Extra character and line spacing, respectively.
    pub spacing: [i32; 2],
    // +116.
    /// Text color as `0xRRGGBB`.
    pub color: u32,
    // +120.
    /// Text-decoration color.
    pub decoration_color: u32,
    // +124; constructor 2, set by 0x2113. Direct output copies it to glyph word 8
    // through 0x14005bc90; window output supplies its own value through 0x14005d870.
    /// Outline mode (`0..=2`) for direct output. Window output uses its own setting.
    pub outline_mode: u32,
    // +128; 0x2155, copied to glyph word 9 by 0x14005bc90.
    /// Raw glyph parameter whose rendering interpretation is not yet modeled.
    pub glyph_parameter: u32,
    // +132.
    /// Decoration style (`0..=3`) passed to glyph rendering.
    pub decoration: i32,
    // +136/+140.
    /// Per-character reveal `[mode, duration]`: mode 1 fades alpha; mode 2 offsets position.
    pub reveal: [i32; 2],
    // +144; read by 0x14005bc90.
    /// Per-character delay factor used during text output.
    pub char_delay: i32,
    // +152; 0x14003b0d0, also used by 0x2047.
    /// Scene layer for the text and its glyph objects.
    pub layer: i32,
    // +148; constructor 1, copied to scene object by 0x14005ac80.
    /// Whether the text and its scene object are shown.
    pub visible: bool,
    // +176; 0x14005b360 marks ruby lines.
    /// Enable ruby layout for `{base/ruby}` groups.
    pub ruby: bool,
    // +184.
    /// Reserve ruby height above every line, including lines without ruby text.
    pub ruby_every_line: bool,
    // +188; constructor 12.
    /// Ruby glyph size and the height reserved above a ruby line.
    pub ruby_size: i32,
    // +192.
    /// Extra spacing between ruby glyphs.
    pub ruby_spacing: i32,
    // +328; constructor 0, enabled by 0x211e.
    /// Optional rules for characters near the line boundary.
    pub line_break: Option<LineBreakRules>,
    // +324; 0x2100 SP-12, or 196 for 0x215d. Saved/restored by 0x14005c790.
    /// Glyph texture capacity recorded at creation and preserved in snapshots.
    pub glyph_capacity: u32,
}

/// Host-supplied font measurements for text layout.
///
/// Face names use the game's encoding, sizes and widths use pixels, and glyph codes
/// follow [`crate::TextEncoding`]. The core applies minimum advances and spacing
/// separately. This service measures glyphs; the host also needs a rasterizer to draw them.
pub trait GlyphMetrics: std::fmt::Debug + Send {
    /// A display-only face name in the game encoding; internal handles stay in saves.
    fn display_face_name(&self, _face: &[u8]) -> Option<Vec<u8>> {
        None
    }

    /// Cell advance (GDI gmCellIncX), distinct from the visible ink extent.
    fn advance_width(
        &self,
        _face: &[u8],
        _code: u16,
        _size: u32,
        _bold: bool,
    ) -> Result<u32, &'static str> {
        Err("font backend does not implement proportional glyph advances")
    }
    fn ink_width(&self, face: &[u8], code: u16, size: u32) -> Result<u32, &'static str>;
    fn styled_ink_width(
        &self,
        face: &[u8],
        code: u16,
        size: u32,
        bold: bool,
    ) -> Result<u32, &'static str> {
        if bold {
            return Err("bold glyph metrics are not implemented by this backend");
        }
        self.ink_width(face, code, size)
    }
}

/// Rasterizes recorded message and auxiliary-text glyphs into padded RGBA cells.
///
/// Implementations return a straight-alpha RGBA cell whose logical width is `glyph.size + 4`
/// (two padding pixels per side) and whose height is at least its width—expanding downward
/// without shifting the baseline when deep descenders or their outline dilation extend past
/// the nominal bottom edge.
pub trait GlyphRasterizer {
    /// Rasterize `glyph` into an [`RgbaImage`](crate::render::raster::RgbaImage).
    /// High-DPI backends may return a proportionally scaled bitmap whose width exceeds
    /// `glyph.size + 4`; callers derive the scale factor from `pixels.width() / (glyph.size + 4)`
    /// and scale the resulting quad back to logical pixels.
    fn rasterize_glyph(
        &mut self,
        glyph: &RecordedGlyph,
    ) -> Result<crate::render::raster::RgbaImage, crate::FormatError>;

    /// Rasterize `glyph` strictly at 1x logical density (width `glyph.size + 4`, height at least
    /// width). Used for CVNS tiles and glyphs bound to screen-space second-texture masks, which
    /// require unscaled `Layer::Image` draws.
    fn rasterize_glyph_unscaled(
        &mut self,
        glyph: &RecordedGlyph,
    ) -> Result<crate::render::raster::RgbaImage, crate::FormatError> {
        self.rasterize_glyph(glyph)
    }

    /// Draw a glyph whose coverage comes from a game-supplied bitmap.
    fn rasterize_bitmap_glyph(
        &mut self,
        _glyph: &RecordedGlyph,
        _mask: &GlyphMask,
    ) -> Result<crate::render::raster::RgbaImage, crate::FormatError> {
        Err(crate::FormatError(
            "font backend does not implement bitmap glyphs",
        ))
    }
}

/// Immutable, unpadded alpha coverage for a square CVNS glyph.
#[derive(Debug, Clone)]
pub struct GlyphMask {
    coverage: Vec<u8>,
    digest: u128,
}

impl GlyphMask {
    fn new(coverage: Vec<u8>) -> Self {
        let digest = crate::render::raster::content_hash(&coverage);
        Self { coverage, digest }
    }

    pub fn coverage(&self) -> &[u8] {
        &self.coverage
    }

    pub fn content_digest(&self) -> u128 {
        self.digest
    }
}

/// Window, text, and font-slot state updated by message commands.
///
/// Provides layout records for rendering; install [`GlyphMetrics`] before output
/// that needs font measurements. Hosts rasterize the resulting glyphs separately.
#[derive(Debug, Default)]
pub struct MessageHost {
    child_slots: crate::render::scene::ChildSlots,
    /// Inspected 2007 text creation uses eight slots and accepts explicit faces.
    legacy_text_creation: bool,
    named_text_faces: bool,
    /// NATSUUTA 0x211c texts drawn in their own logical space; other builds refuse to
    /// render a text whose logical size differs from the screen.
    logical_text_scale: bool,
    screen_size: crate::render::viewport::ScreenSize,
    /// State owned by the separately dispatched font-cell text implementation.
    font_cells: font_cells::State,
    output_settings: crate::host::settings::TextOutputSettings,
    /// Global dword_1401015c4, shared by all message windows and retained while paused.
    auto_elapsed: u32,
    /// Global dword_1401015c0, independently accumulated by 0x2158.
    timed_elapsed: u32,
    glyph_metrics: Option<Box<dyn GlyphMetrics>>,
    record_output: bool,
    windows: [Option<MessageWindow>; MESSAGE_WINDOWS],
    texts: [Option<TextObject>; TEXT_OBJECTS],
    /// +4224: created on first use of a text index and never freed by these commands.
    fonts: [bool; TEXT_OBJECTS],
    font_bold: [bool; TEXT_OBJECTS],
    font_faces: [Option<Arc<[u8]>>; TEXT_OBJECTS],
    /// Global face 0x1400fc150; None is the built-in default.
    default_face: Option<Arc<[u8]>>,
    /// Independent engine +4328 text lists and +4392 persistent font objects.
    auxiliary_texts: [Option<AuxiliaryText>; AUXILIARY_TEXTS],
    auxiliary_fonts: [bool; AUXILIARY_TEXTS],
    auxiliary_font_faces: [Option<Arc<[u8]>>; AUXILIARY_TEXTS],
    auxiliary_clock: u32,
    external_glyphs: cvns::ExternalGlyphBank,
    cvns: Option<Box<cvns::CvnsMessageHost>>,
}

impl MessageHost {
    /// Construct window-object hosts using the selected runtime child-table layout.
    pub fn for_profile(profile: &crate::profile::EngineProfile) -> Self {
        use crate::profile::InspectedBuild;

        let build = profile.inspected_build();
        let legacy_text_creation = matches!(
            build,
            Some(
                InspectedBuild::Cmvs20070119
                    | InspectedBuild::Cmvs20071117
                    | InspectedBuild::Cmvs20080719
                    | InspectedBuild::Cmvs20080903
                    | InspectedBuild::Cmvs20090815
                    | InspectedBuild::Cmvs20100314
            )
        );
        Self {
            child_slots: crate::render::scene::ChildSlots::for_profile(profile),
            legacy_text_creation,
            named_text_faces: legacy_text_creation || build == Some(InspectedBuild::Cmvs20101211),
            logical_text_scale: build == Some(InspectedBuild::Cmvs20100314),
            cvns: (profile.family == crate::profile::Family::Cvns)
                .then(|| Box::new(cvns::CvnsMessageHost::default())),
            ..Self::default()
        }
    }

    pub fn enable_cvns(&mut self) {
        self.cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsMessageHost::default()));
    }

    pub fn cvns(&self) -> Option<&cvns::CvnsMessageHost> {
        self.cvns.as_deref()
    }

    pub(crate) fn set_cvns_settings(&mut self, shadow: bool, read_skip: bool, auto_skip: bool) {
        if let Some(cvns) = self.cvns.as_deref_mut() {
            cvns.text_shadow = shadow;
            cvns.read_skip = read_skip;
            cvns.auto_skip = auto_skip;
        }
    }

    pub fn screen_size(&self) -> [u32; 2] {
        self.screen_size.pixels()
    }
    /// Whether texts with a logical size other than the screen may be scaled to it.
    pub fn allows_logical_text_scale(&self) -> bool {
        self.logical_text_scale
    }
    pub(crate) fn set_screen_size(&mut self, size: crate::render::viewport::ScreenSize) {
        self.screen_size = size;
    }
    /// 0x140080700 frees windows, text and auxiliary text lists, retaining font devices.
    pub(crate) fn reset_objects(&mut self) {
        self.windows = Default::default();
        self.texts = Default::default();
        self.auxiliary_texts = Default::default();
        if let Some(cvns) = self.cvns.as_deref_mut() {
            cvns.reset();
        }
    }
    pub fn set_text_settings(&mut self, settings: crate::host::settings::TextOutputSettings) {
        // Synchronized on startup, configuration load, settings commands, and CVNS restore.
        if self.output_settings == settings {
            return;
        }
        // 0x140068960 changes only existing texts that request the default face.
        // Already uploaded glyph images retain the weight used at their creation.
        if self.output_settings.bold != settings.bold {
            for (index, text) in self.texts.iter_mut().enumerate() {
                if let Some(text) = text.as_mut().filter(|t| t.font_face.is_empty()) {
                    text.bold = settings.bold;
                    self.font_bold[index] = settings.bold;
                }
            }
        }
        // Cache invalidation affects future glyphs in every font, including named faces.
        if self.output_settings.revision_alpha != settings.revision_alpha {
            for text in self.texts.iter_mut().flatten() {
                text.revision_alpha = settings.revision_alpha;
            }
            for group in self.auxiliary_texts.iter_mut().flatten() {
                group.revision_alpha = settings.revision_alpha;
            }
        }
        self.output_settings = settings;
    }
    /// The global face that font objects created from an empty name select.
    pub fn default_face(&self) -> Arc<[u8]> {
        self.default_face
            .clone()
            .unwrap_or_else(|| Arc::from(crate::host::settings::DEFAULT_FONT_FACE))
    }
    /// Changes only font objects created later; existing ones keep their face.
    pub fn set_default_face(&mut self, face: &[u8]) {
        // Compared in place: this runs before every VM step.
        let current = self
            .default_face
            .as_deref()
            .unwrap_or(crate::host::settings::DEFAULT_FONT_FACE);
        if current != face {
            self.default_face = Some(Arc::from(face));
        }
    }
    /// Reselects the current global default font face on all text objects that do not specify an explicit face.
    ///
    /// Auxiliary text fonts are not modified.
    // 0x140081520 after OK: text objects requesting the default face (0x14005ade0 -> 0x14005ab40).
    pub fn refresh_default_fonts(&mut self) {
        let face = self.default_face();
        for (index, text) in self.texts.iter_mut().enumerate() {
            if let Some(text) = text.as_mut().filter(|t| t.font_face.is_empty()) {
                text.face = face.clone();
                self.font_faces[index] = Some(face.clone());
            }
        }
    }
    /// Marks the slot's font object present, creating it with the global face if needed.
    fn font_slot(&mut self, index: usize) -> Arc<[u8]> {
        self.fonts[index] = true;
        // Only a new font object needs the global face (which may allocate).
        if self.font_faces[index].is_none() {
            self.font_faces[index] = Some(self.default_face());
        }
        self.font_faces[index].clone().expect("set above")
    }
    pub(crate) fn display_face_name(&self, face: &[u8]) -> Option<Vec<u8>> {
        self.glyph_metrics.as_ref()?.display_face_name(face)
    }

    /// Font device service; headless recording keeps the missing-metrics barrier.
    pub fn set_glyph_metrics(&mut self, metrics: Box<dyn GlyphMetrics>) {
        self.glyph_metrics = Some(metrics);
    }
    pub(crate) fn snapshot_preview(
        texts: [Option<TextObject>; TEXT_OBJECTS],
        windows: [Option<MessageWindow>; MESSAGE_WINDOWS],
    ) -> Self {
        let fonts = std::array::from_fn(|i| texts[i].is_some());
        let font_bold = std::array::from_fn(|i| texts[i].as_ref().is_some_and(|t| t.bold));
        let font_faces = std::array::from_fn(|i| texts[i].as_ref().map(|t| t.face.clone()));
        Self {
            texts,
            windows,
            fonts,
            font_bold,
            font_faces,
            ..Self::default()
        }
    }
    pub fn auxiliary_text(&self, slot: usize) -> Option<&AuxiliaryText> {
        self.auxiliary_texts.get(slot)?.as_ref()
    }
    pub fn auxiliary_font_present(&self, slot: usize) -> Option<bool> {
        self.auxiliary_fonts.get(slot).copied()
    }
    /// Enables or disables recording text output descriptors without font rasterization.
    ///
    /// When `true`, window (`0x2152`/`0x2154`/`0x2157`/`0x2159`), direct text (`0x210b`), and
    /// auxiliary text (`0x238b`) output commands lay out glyphs (including multi-line wrapping,
    /// newlines, and ruby) into glyph records instead of stopping at the output barrier.
    /// Defaults to `false`.
    // Controls whether text output commands record glyph descriptors instead of stopping at the output barrier.
    pub fn set_record_output(&mut self, enabled: bool) {
        self.record_output = enabled;
    }
    pub fn window(&self, slot: usize) -> Option<&MessageWindow> {
        self.windows.get(slot)?.as_ref()
    }
    pub fn window_visible(&self, slot: usize) -> bool {
        if let Some(c) = self.cvns.as_ref() {
            // `sub_446660` (`0x44678c..0x4467a1`): callbacks 10..=13 follow CVNS message box slots
            // (`+112` visibility), which may be paired with a differently numbered text window slot.
            c.messages
                .get(slot)
                .and_then(Option::as_ref)
                .is_some_and(|m| m.visible)
        } else {
            self.window(slot).is_some_and(|w| w.visible)
        }
    }
    /// Window objects for rendering, in ascending window slot order.
    pub fn visible_window_objects(&self) -> impl Iterator<Item = &SceneObject> {
        self.windows
            .iter()
            .flatten()
            .filter(|window| window.visible && !window.hidden)
            .map(|window| &window.object)
            .chain(self.cvns.iter().flat_map(|cvns| cvns.visible_objects()))
    }

    /// Returns the CVNS bitmap registered for this character and exact size, if any.
    pub fn glyph_mask(&self, glyph: &RecordedGlyph) -> Option<&GlyphMask> {
        self.external_glyphs.glyph(glyph.code, glyph.size)
    }

    /// Build drawable scene objects for all visible text and auxiliary-text glyphs.
    ///
    /// Visible message windows are returned separately by [`Self::visible_window_objects`].
    pub fn build_glyph_objects(
        &self,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> Result<Vec<SceneObject>, crate::FormatError> {
        let mut objects = Vec::new();
        let mut visible_glyphs = 0;
        for text in (0..TEXT_OBJECTS)
            .filter_map(|i| self.text(i))
            .filter(|t| t.visible && !t.glyphs.is_empty())
        {
            let scale = f32::from_bits(text.scale_bits);
            if !scale.is_finite() || scale < 0.0 {
                return Err(crate::FormatError(
                    "font preview requires finite nonnegative scale",
                ));
            }
            // A text created with its own logical size (NATSUUTA 0x211c) is drawn in that
            // space; as for logically scaled scene objects, the device over logical width
            // scales both axes, including the anchor. The scene's logical sizing applies
            // it to the final vertices, so fractional device anchors are kept. Other
            // builds keep refusing it.
            let screen = self.screen_size();
            let logical_size = if text.logical_size == screen.map(|v| v as i32) {
                [0, 0]
            } else if !self.allows_logical_text_scale() {
                return Err(crate::FormatError(
                    "font preview requires text coordinates matching the logical screen",
                ));
            } else if text.logical_size[0] > 0 {
                text.logical_size.map(|v| v as u32)
            } else {
                return Err(crate::FormatError(
                    "font preview requires a positive logical text width",
                ));
            };
            let mut parent_draw = crate::render::scene::DrawState::default();
            parent_draw.words[8..10].copy_from_slice(&text.position.map(|v| v as u32));
            parent_draw.words[10] = text.layer as u32;
            parent_draw.words[18..20].fill(scale.to_bits());
            // The original text scene object owns attached glyph children. Scaling
            // acts on their relative positions and padded cells, not the text anchor.
            // Glyph children inherit the parent's logical factor (flag bit 0).
            let mut parent = SceneObject {
                draw: Some(parent_draw),
                flags: 0xffff_ffff,
                logical_size,
                ..SceneObject::default()
            };
            for glyph in text.glyphs.iter().filter(|g| g.shown && g.opacity != 0) {
                if visible_glyphs >= 512 {
                    return Err(crate::FormatError(
                        "font preview exceeds 512 visible glyphs",
                    ));
                }
                visible_glyphs += 1;
                let pixels = match self.glyph_mask(glyph) {
                    Some(mask) => rasterizer.rasterize_bitmap_glyph(glyph, mask)?,
                    None if self.cvns.is_some() => rasterizer.rasterize_glyph_unscaled(glyph)?,
                    None => rasterizer.rasterize_glyph(glyph)?,
                };
                let mut draw = crate::render::scene::DrawState::default();
                let logical_side = glyph.size + 4;
                if pixels.width() > logical_side {
                    let exact_scale = pixels.width() as f32 / logical_side as f32;
                    draw.words[4] = ((glyph.reveal_width as f32 * exact_scale).round() as u32)
                        .min(pixels.width());
                    draw.words[5] = pixels.height();
                    draw.words[18..20].fill((1.0 / exact_scale).to_bits());
                } else {
                    draw.words[4] = glyph.reveal_width.min(pixels.width());
                    draw.words[5] = pixels.height();
                }
                draw.words[8] = (glyph.position[0] as u32).wrapping_sub(2);
                draw.words[9] = (glyph.position[1] as u32).wrapping_sub(2);
                draw.words[10] = text.layer as u32;
                draw.words[17] = glyph.opacity;
                parent.children.insert(
                    parent.children.len() as u16,
                    SceneObject {
                        image: Some(crate::render::scene::ObjectImage {
                            filter: None,
                            name: Vec::new(),
                            pixels,
                            alpha: true,
                            surface: false,
                        }),
                        draw: Some(draw),
                        ..SceneObject::default()
                    },
                );
            }
            objects.push(parent);
        }
        // 0x140015da0 queues the +4328 auxiliary atlas objects after the text objects and
        // before the windows. Attached glyphs (0x14002eb10) inherit the atlas position,
        // opacity and mode-4 second texture, keep the layer they were attached with, and
        // queue independently.
        for group in (0..AUXILIARY_TEXTS)
            .filter_map(|i| self.auxiliary_text(i))
            .filter(|g| g.attached_glyphs().next().is_some())
        {
            let mut parent_draw = crate::render::scene::DrawState::default();
            parent_draw.words[8..10].copy_from_slice(&group.glyph_origin()?.map(|v| v as u32));
            parent_draw.texture_mode = group
                .object
                .draw
                .as_ref()
                .map_or(0, |draw| draw.texture_mode);
            let mut parent = SceneObject {
                draw: Some(parent_draw),
                secondary_image: group.secondary_image.clone(),
                flags: 0x8000_0000,
                ..SceneObject::default()
            };
            for glyph in group.attached_glyphs() {
                let recorded = RecordedGlyph {
                    snapshot_indices: None,
                    face: glyph.face.clone(),
                    bold: false,
                    revision_alpha: glyph.revision_alpha,
                    code: glyph.code,
                    position: glyph.position,
                    size: glyph.size,
                    colors: glyph.colors,
                    gradient: glyph.gradient,
                    outline: glyph.outline,
                    delay_ms: 0,
                    elapsed_ms: 0,
                    duration_ms: 0,
                    active: false,
                    shown: true,
                    opacity: 255,
                    reveal_mode: 0,
                    reveal_width: glyph.size + 4,
                };
                let pixels = if group.secondary_image.is_some() || self.cvns.is_some() {
                    rasterizer.rasterize_glyph_unscaled(&recorded)?
                } else {
                    rasterizer.rasterize_glyph(&recorded)?
                };
                let mut draw = crate::render::scene::DrawState::default();
                let logical_side = glyph.size + 4;
                draw.words[4] = pixels.width();
                draw.words[5] = pixels.height();
                if pixels.width() > logical_side {
                    let exact_scale = pixels.width() as f32 / logical_side as f32;
                    draw.words[18..20].fill((1.0 / exact_scale).to_bits());
                }
                draw.words[8] = (glyph.position[0] as u32).wrapping_sub(2);
                draw.words[9] = (glyph.position[1] as u32).wrapping_sub(2);
                draw.words[10] = glyph.layer;
                parent.children.insert(
                    parent.children.len() as u16,
                    SceneObject {
                        image: Some(crate::render::scene::ObjectImage {
                            filter: None,
                            name: Vec::new(),
                            pixels,
                            alpha: true,
                            surface: false,
                        }),
                        draw: Some(draw),
                        flags: 1,
                        ..SceneObject::default()
                    },
                );
            }
            objects.push(parent);
        }
        Ok(objects)
    }
    pub fn text(&self, index: usize) -> Option<&TextObject> {
        self.texts.get(index)?.as_ref()
    }
    pub fn font_present(&self, index: usize) -> bool {
        self.fonts.get(index).copied().unwrap_or(false)
    }
    /// Advances glyph reveal timers and window-owned scene object effects by `delta` milliseconds.
    ///
    /// Marked child objects of message windows are disposed when their effects finish, while
    /// the window objects themselves remain alive.
    // Window part of main frame update 0x140015900: each window's +2520 object runs 0x14003d0c0.
    // Text object updates (0x14005ae70) are not modeled.
    pub fn advance_frame(&mut self, delta: u32) {
        for text in self.texts.iter_mut().flatten() {
            for glyph in &mut text.glyphs {
                glyph.advance(delta);
            }
        }
        for window in self.windows.iter_mut().flatten() {
            window.object.advance_effects(delta);
        }
        let face = self.default_face();
        if let Some(cvns) = self.cvns.as_deref_mut() {
            cvns.advance_frame(delta, &mut self.texts, &face);
        }
    }

    pub(crate) fn handle_cvns(
        &mut self,
        call: &mut Call<'_>,
    ) -> Result<crate::vm::dispatch::Flow, DecodeError> {
        if call.command == 0x601 {
            let tile_index = call.argument(4, "glyph tile index")?;
            let sjis_code = (call.argument(8, "glyph character code")? & 0xffff) as u16;
            call.complete(0x4008)?;
            self.external_glyphs.extract_glyph(tile_index, sjis_code);
            return Ok(crate::vm::dispatch::Flow::Done);
        }
        let face = self.default_face();
        let settings = self.output_settings;
        let screen_size = self.screen_size().map(|v| v as i32);
        let cvns = self
            .cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsMessageHost::default()));
        cvns.handle(call, &mut self.texts, settings, &face, screen_size)
    }

    pub(crate) fn handle_cvns_image(
        &mut self,
        call: &mut Call<'_>,
        source: &mut dyn ImageSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if call.command == 0x600 {
            let name_ref = call.argument(4, "external glyph sheet")?;
            let glyph_size = call.argument(8, "external glyph size")?;
            let name = call.vm.resolve_string(name_ref)?;
            if let Some(bytes) = source.read(&name)?
                && bytes.get(..4) == Some(b"MSK0")
            {
                let (width, height, mask) = crate::format::msk::decode_bytes(&bytes)?;
                self.external_glyphs
                    .add_sheet(glyph_size, width, height, mask);
            }
            call.complete(0x4008)?;
            return Ok(());
        }
        let cvns = self
            .cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsMessageHost::default()));
        cvns.handle_image(call, source)
    }

    pub(crate) fn handle_cvns_input(
        &mut self,
        call: &mut Call<'_>,
        input: &mut ActionInput,
    ) -> Result<(), DecodeError> {
        let cvns = self
            .cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsMessageHost::default()));
        cvns.handle_pointer_or_buttons(call, input)
    }

    pub(crate) fn handle_cvns_wait(
        &mut self,
        call: &mut Call<'_>,
        input: &mut ActionInput,
        flags: crate::runtime::message_flags::MessageFlags,
        context: AutoAdvanceContext<'_>,
    ) -> Result<crate::vm::dispatch::Flow, DecodeError> {
        let face = self.default_face();
        let settings = self.output_settings;
        let cvns = self
            .cvns
            .get_or_insert_with(|| Box::new(cvns::CvnsMessageHost::default()));
        cvns.handle_wait(
            call,
            &mut self.texts,
            input,
            flags,
            context,
            settings,
            &face,
        )
    }

    pub(crate) fn handle_window_pointer(
        &mut self,
        call: &mut Call<'_>,
        input: &ActionInput,
    ) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let mut args = [0i32; 4];
        for (i, arg) in args.iter_mut().enumerate() {
            *arg = call.argument(8 + 4 * i, window_argument_names(call.command)[1 + i])? as i32;
        }
        let window = self.windows[slot].as_ref().ok_or_else(|| {
            error(
                pc,
                0x215f,
                "message window slot without a window sets an unmodeled flag",
            )
        })?;
        let logical = self.texts[window.text]
            .as_ref()
            .ok_or_else(|| error(pc, 0x215f, "message window without its text object"))?
            .logical_size;
        let [px, py] = input.pointer();
        let scale = |value: i32, logical: i32, screen: u32| {
            ((value as u32).wrapping_mul(logical as u32) / screen) as i32
        };
        let (px, py) = (
            scale(px, logical[0], self.screen_size()[0]),
            scale(py, logical[1], self.screen_size()[1]),
        );
        let [x, y, w, h] = args;
        let left = x.wrapping_add(window.position[0]);
        let top = y.wrapping_add(window.position[1]);
        let hit = left <= px && top <= py && left.wrapping_add(w) > px && top.wrapping_add(h) > py;
        call.complete(0x4014)?;
        call.vm
            .state_mut()
            .set_system_integer(0, u32::from(hit))
            .expect("slot 0 exists");
        Ok(())
    }

    pub(crate) fn handle_window_buttons(
        &mut self,
        call: &mut Call<'_>,
        input: &mut ActionInput,
    ) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let window = self.windows[slot]
            .as_ref()
            .ok_or_else(|| error(pc, 0x2194, "missing message window sets an unmodeled flag"))?;
        let logical = self.texts[window.text]
            .as_ref()
            .ok_or_else(|| error(pc, 0x2194, "message window without its text object"))?
            .logical_size;
        let [px, py] = input.pointer();
        let scale = |value: i32, logical: i32, screen: u32| {
            value.wrapping_mul(logical).wrapping_div(screen as i32)
        };
        let (px, py) = (
            scale(px, logical[0], self.screen_size()[0]),
            scale(py, logical[1], self.screen_size()[1]),
        );
        call.complete(0x4004)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        let (mut hovered, mut clicked, mut held) = (u32::MAX, 0u32, 0u32);
        if input.pressed(0) {
            window.pressed_button = -1;
        }
        for (index, button) in window.buttons.iter().enumerate() {
            if !button.enabled {
                continue;
            }
            let [x, y, w, h] = button.hit.map(i32::from);
            let left = window.position[0].wrapping_add(x);
            let top = window.position[1].wrapping_add(y);
            if !(left <= px && top <= py && left.wrapping_add(w) >= px && top.wrapping_add(h) >= py)
            {
                continue;
            }
            if input.pressed(0) {
                window.pressed_button = index as i32;
            }
            hovered = index as u32;
            if input.released(0) {
                input.consume(0);
                if window.pressed_button == index as i32 {
                    clicked = 1;
                }
            }
            if input.held(0) {
                held = 1;
            }
        }
        if input.released(0) && window.pressed_button >= 0 {
            input.consume(0);
            window.pressed_button = -1;
        }
        if !input.held(0) {
            window.pressed_button = -1;
        }
        let state = call.vm.state_mut();
        for (index, value) in [(4, hovered), (5, clicked), (6, held)] {
            state
                .set_system_integer(index, value)
                .expect("result exists");
        }
        Ok(())
    }
    pub(crate) fn try_handle(&mut self, vm: &mut Machine) -> Result<bool, DecodeError> {
        if !self.record_output {
            return Ok(false);
        }
        let Some((pc, command)) = vm.pending_system() else {
            return Ok(false);
        };
        match command {
            0x10b => self.place_text(vm, pc).map(|()| true),
            0x154 => self.place_window_text(vm, pc).map(|()| true),
            0x38b => self
                .auxiliary_content(&mut Call::new(vm, pc, command))
                .map(|()| true),
            _ => Ok(false),
        }
    }

    pub(crate) fn handle_text_state(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        match command {
            0x100 | 0x11c => return self.create_text(call),
            0x101..=0x107 | 0x10c..=0x110 | 0x113 | 0x11a => return self.text_setter(call),
            0x114..=0x117 | 0x11e => return self.text_command(call),
            0x112 => return self.measure_layout(call),
            0x119 => return self.encoded_length(call),
            0x11f => return self.measure(call),
            0x380 => return self.create_auxiliary_text(call),
            0x38c | 0x390 | 0x3a0 => return self.auxiliary_content(call),
            0x39c | 0x39f => return self.handle_auxiliary_motion(call),
            _ => {}
        }
        if command == 0x382 {
            let slot = call.argument(4, "auxiliary slot")?;
            if slot >= AUXILIARY_TEXTS as u32 {
                return Err(call.error("auxiliary text group slot outside 0..7"));
            }
            call.complete(0x4004)?;
            self.auxiliary_texts[slot as usize] = None;
            return Ok(());
        }
        // 0x1400736f0 / 0x140073820 / 0x1400738f0 / 0x1400739c0: independent
        // and 0x140073bc0: auxiliary text setters; none changes system results.
        let opcode = 0x2000 + command;
        let count = match command {
            0x389 | 0x39e => 3,
            0x385 | 0x396 | 0x39a => 5,
            0x386 | 0x398 | 0x39b => 1,
            0x38e | 0x38f | 0x392 | 0x393 => 2,
            _ => 4,
        };
        let mut args = [0; 5];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = call.argument(4 * (i + 1), text_argument_names(command)[i])?;
        }
        let slot = args[0] as usize;
        if slot >= AUXILIARY_TEXTS {
            return Err(error(pc, opcode, "auxiliary text group slot outside 0..7"));
        }
        if self.auxiliary_texts[slot].is_none() {
            return Err(error(pc, opcode, "auxiliary text group is not created"));
        }
        call.complete(0x4000 | (count as u16 * 4))?;
        let group = self.auxiliary_texts[slot]
            .as_mut()
            .expect("validated group");
        match command {
            0x386 => group.clear_content(),
            0x39b => {
                call.vm
                    .state_mut()
                    .set_system_integer(
                        0,
                        u32::from(group.word(368).expect("modeled activity") != 0),
                    )
                    .expect("result exists");
            }
            0x398 | 0x39e => {
                let values = if command == 0x398 {
                    group.position()
                } else {
                    group.clamp_position(args[1], args[2])
                };
                for (slot, value) in [1, 2].into_iter().zip(values) {
                    call.vm
                        .state_mut()
                        .set_system_integer(slot, value)
                        .expect("result exists");
                }
            }
            0x396 => group.set_bounds([args[1], args[2], args[3], args[4]]),
            0x39a => group.set_position_bounds([args[1], args[2], args[3], args[4]]),
            0x385 => group.set_layout([args[1], args[2], args[3], args[4]]),
            0x389 => group.set_colors(args[1], args[2]),
            0x38e => group.set_field_148(args[1]),
            0x392 => group.set_field_140(args[1]),
            0x393 => group.set_field_144(args[1]),
            0x38f => group.set_layer(args[1]),
            _ => group.set_text_parameters(args[1], args[2], args[3]),
        }
        Ok(())
    }

    pub(crate) fn handle_window(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        if call.command == 0x15e {
            // MIRANOSU 0x14006b310 -> 0x140052290: window +12/+16, not text pen.
            let slot = call_window_slot(call)?;
            let point = self.windows[slot]
                .as_ref()
                .ok_or_else(|| call.error("window position query needs an existing window"))?
                .position;
            call.complete(0x4004)?;
            for (slot, value) in [1, 2].into_iter().zip(point) {
                call.vm
                    .state_mut()
                    .set_system_integer(slot, value as u32)
                    .expect("result exists");
            }
            return Ok(());
        }
        match call.command {
            0xec => self.scale(call),
            0x141 => self.destroy(call),
            0x140 | 0x15d => self.create(call),
            0x142..=0x149 | 0x14f | 0x15b => self.set(call),
            0x178 | 0x17f => self.object(call),
            0x17b => self.object_presence(call),
            0x171 => self.release_image(call),
            0x179 => self.destroy_child(call),
            0x17a | 0x17c | 0x180 | 0x182..=0x187 | 0x18b => self.draw(call),
            0x190..=0x192 | 0x195..=0x197 => self.button(call),
            0x150 => self.move_window(call),
            0x18d => self.draw_query(call),
            0x151 => self.cursor(call),
            0x155 => self.glyph_parameter(call),
            0x14e => self.show(call),
            0x14b..=0x14d => self.presence(call),
            0x14a | 0x15a => self.window_text(call),
            0x1cf..=0x1d1 => self.animation(call),
            0x1c0..=0x1c2 => self.scale_motion(call),
            0x1d4..=0x1d6 => self.position_motion(call),
            0x1ca..=0x1cc => self.opacity_track(call),
            _ => Err(call.error("unregistered window command")),
        }
    }

    /// 0x238b text (0x140073a80, returns 0x4008), 0x238c pen (0x140073b00, 0x400c), 0x2390
    /// measurement (0x140073c80, 0x4008; system results 0, 1 and 4) and 0x23a0 motion stop
    /// (0x140074210, 0x4004). SP-4 is the group slot, SP-8 the string or pen x, SP-12 pen y.
    /// A missing group only sets +12056 bit 0x1000, which is not modeled. Text output is
    /// recorded only in the explicit text-recording mode, as for 0x2152.
    fn auxiliary_content(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let opcode = 0x2000 + command;
        let count = match command {
            0x38c => 3,
            0x3a0 => 1,
            _ => 2,
        };
        let mut args = [0; 3];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = call.argument(4 * (i + 1), text_argument_names(call.command)[i])?;
        }
        let slot = args[0] as usize;
        let group = self
            .auxiliary_texts
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                error(
                    pc,
                    opcode,
                    "auxiliary text group does not exist or outside 0..7",
                )
            })?;
        match command {
            0x38b => {
                let text = call.vm.resolve_string(args[1])?;
                let layout = group
                    .layout(call.vm.text_encoding(), &text)
                    .map_err(|why| error(pc, opcode, why))?;
                call.complete(0x4008)?;
                self.auxiliary_texts[slot]
                    .as_mut()
                    .expect("validated")
                    .append(layout);
            }
            0x390 => {
                let text = call.vm.resolve_string(args[1])?;
                let [lines, widest, last] = group
                    .measure(call.vm.text_encoding(), &text)
                    .map_err(|why| error(pc, opcode, why))?;
                call.complete(0x4008)?;
                for (index, value) in [(0, lines), (1, widest), (4, last)] {
                    call.vm
                        .state_mut()
                        .set_system_integer(index, value)
                        .expect("result exists");
                }
            }
            0x38c => {
                call.complete(0x400c)?;
                self.auxiliary_texts[slot]
                    .as_mut()
                    .expect("validated")
                    .set_cursor(args[1], args[2]);
            }
            _ => {
                call.complete(0x4004)?;
                self.auxiliary_texts[slot]
                    .as_mut()
                    .expect("validated")
                    .stop_motion();
            }
        }
        Ok(())
    }
    /// 0x140073280: slot, font name, glyph size, capacity; returns 0x4010 and
    /// system result 0 = object != null. Only the existing explicit default-font
    /// policy is supported; native font discovery and named faces remain errors.
    fn create_auxiliary_text(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let mut args = [0; 4];
        for (i, word) in args.iter_mut().enumerate() {
            *word = call.argument(4 * (i + 1), text_argument_names(call.command)[i])?;
        }
        if args[0] >= AUXILIARY_TEXTS as u32 {
            return Err(error(pc, 0x2380, "auxiliary text group slot outside 0..7"));
        }
        if !call.vm.resolve_string(args[1])?.is_empty() {
            return Err(error(
                pc,
                0x2380,
                "auxiliary font face selection is not modeled",
            ));
        }
        let candidate = AuxiliaryText::new(args[2], args[3], self.screen_size())
            .map_err(|e| error(pc, 0x2380, e.0))?;
        call.complete(0x4010)?;
        call.vm
            .state_mut()
            .set_system_integer(0, 1)
            .expect("slot 0 exists");
        let slot = args[0] as usize;
        self.auxiliary_fonts[slot] = true;
        let face = self.default_face();
        let mut candidate = candidate;
        candidate.face = self.auxiliary_font_faces[slot].get_or_insert(face).clone();
        candidate.revision_alpha = self.output_settings.revision_alpha;
        // The native overwrite leaks its old object; Rust drops owned state.
        self.auxiliary_texts[slot] = Some(candidate);
        Ok(())
    }
    /// cmvs-20070119 0x21c0 / 0x438af0, 0x21c1 / 0x438b70 and 0x21c2 / 0x438c20: the
    /// draw-state +88 scale track of a window object (SP-4 window below 4, SP-8 child
    /// through 0x429070, negative = the window object). Arguments and the 0xb8-byte track match
    /// scene 0x21e0..0x21e2: create with base X/Y floats (0x40ef10, pops 16), set key
    /// SP-12 with next/mode/duration/X/Y (0x40f010, pops 32), start at key SP-12
    /// (0x40b930, pops 12). Set/start without a track are no-ops; the frame update is
    /// 0x40f080, the shared scale interpolation. Missing windows, children or draw states
    /// only set +8108 bit 0x10000 in the original and are errors here.
    fn scale_motion(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        use crate::render::scene::{SCALE_KEYS, ScaleKey, ScaleMotion, ScalePlayback};
        let command = call.command;
        let count = match command {
            0x1c0 => 4,
            0x1c1 => 8,
            _ => 3,
        };
        let names = [
            "window slot",
            "child slot",
            "first argument",
            "second argument",
            "mode",
            "duration",
            "target x",
            "target y",
        ];
        let check = |draw: &DrawState, args: &[u32; 8]| {
            if draw.scale_motion.is_some() {
                if command != 0x1c0 && args[2] >= SCALE_KEYS as u32 {
                    return Err("scale key outside 0..7");
                }
                if command == 0x1c1 {
                    if (args[3] as i32) >= SCALE_KEYS as i32 {
                        return Err("next scale key outside 0..7");
                    }
                    if !matches!(args[4] as u8, 0 | 1) {
                        return Err("scale motion mode not implemented");
                    }
                }
            }
            Ok(())
        };
        let apply = |draw: &mut DrawState, args: &[u32; 8], _: &mut Call<'_>| match command {
            0x1c0 => {
                draw.scale_motion = Some(Box::new(ScaleMotion {
                    base: [args[2], args[3]],
                    playback: None,
                    keys: [ScaleKey::default(); SCALE_KEYS],
                }))
            }
            0x1c1 => {
                if let Some(motion) = draw.scale_motion.as_mut() {
                    motion.keys[args[2] as usize] = ScaleKey {
                        next: args[3] as i32,
                        mode: args[4],
                        duration: args[5],
                        xy: [args[6], args[7]],
                    };
                }
            }
            _ => {
                if let Some(motion) = draw.scale_motion.as_mut() {
                    motion.playback = Some(ScalePlayback {
                        start: args[2],
                        current: args[2],
                        elapsed: 0,
                    });
                }
            }
        };
        self.window_draw_track(
            call,
            names,
            count,
            [
                "window scale motion slot outside this build's 0..3",
                "window scale motion target has no draw state",
            ],
            check,
            apply,
        )
    }
    /// NATSUUTA 0x21d4..0x21d6 / 0x452fb0, 0x453010, 0x4530c0: the window form of scene
    /// 0x21f4..0x21f6 (0x44c980..0x44cad0). SP-4 window below 4, SP-8 child through 0x43d1a0
    /// (negative = the window object), then the scene commands' remaining words in the same
    /// order to the same draw +0x80 helpers (0x4128e0 create, 0x4129f0 key, start). Missing
    /// windows or children only set +0x2860 bit 0x10000 in the original and are errors here.
    fn position_motion(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        use crate::render::scene::position_motion;
        let scene_command = call.command + 0x20;
        let count = match call.command {
            0x1d5 => 8,
            0x1d6 => 3,
            _ => 2,
        };
        let names = [
            "window slot",
            "child slot",
            "key",
            "next key",
            "mode",
            "duration",
            "target x",
            "target y",
        ];
        self.window_draw_track(
            call,
            names,
            count,
            [
                "window position motion slot outside this build's 0..3",
                "window position motion target has no draw state",
            ],
            |draw, args| position_motion::check(draw, scene_command, args),
            |draw, args, call| position_motion::apply(draw, scene_command, args, call),
        )
    }
    /// NATSUUTA 0x21ca..0x21cc / 0x452c10, 0x452c70, 0x452d00: the window form of scene
    /// 0x21ea..0x21ec (0x44c3d0..0x44c510). SP-4 window below 4, SP-8 child through 0x43d1a0
    /// (negative = the window object), then the scene commands' remaining words in the same
    /// order to the same draw helpers (0x4126a0 create, 0x412780 key, 0x412770 start).
    /// Missing windows or children only set +0x2860 bit 0x10000 and are errors here.
    fn opacity_track(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        use crate::render::scene::opacity;
        let scene_command = call.command + 0x20;
        let count = if call.command == 0x1cb { 7 } else { 3 };
        let names = [
            "window slot",
            "child slot",
            "key or base",
            "next key",
            "hold",
            "duration",
            "value",
        ];
        let signed = |args: &[u32; 7]| args.map(|a| a as i32);
        self.window_draw_track(
            call,
            names,
            count,
            [
                "window opacity track slot outside this build's 0..3",
                "window opacity track target has no draw state",
            ],
            |_, args| opacity::check(scene_command, &signed(args)),
            |draw, args, call| opacity::apply(draw, scene_command, &signed(args), call),
        )
    }
    /// Shared shape of the window draw-track commands above: read the first `count`
    /// words from SP-4, check the window slot (below 4) and the child selected by
    /// 0x43d1a0/0x429070 (negative = the window object), require a draw state, run the
    /// command's own check, pop `count` words, and apply to the same target. The original
    /// only sets the window host's bit 0x10000 for missing windows or children.
    fn window_draw_track<const N: usize>(
        &mut self,
        call: &mut Call<'_>,
        names: [&'static str; N],
        count: usize,
        [slot_error, draw_error]: [&'static str; 2],
        check: impl FnOnce(&DrawState, &[u32; N]) -> Result<(), &'static str>,
        apply: impl FnOnce(&mut DrawState, &[u32; N], &mut Call<'_>),
    ) -> Result<(), DecodeError> {
        let (pc, op) = (call.pc, call.command + 0x2000);
        let fail = |why| error(pc, op, why);
        let mut args = [0u32; N];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = call.argument((i + 1) * 4, names[i])?;
        }
        if args[0] >= 4 {
            return Err(fail(slot_error));
        }
        let (slot, child) = (args[0] as usize, args[1] as i32);
        let children = self.child_slots.count();
        let draw = self.windows[slot]
            .as_ref()
            .and_then(|window| window_target(&window.object, child, children))
            .ok_or_else(|| fail("message window or window child does not exist"))?
            .draw
            .as_ref()
            .ok_or_else(|| fail(draw_error))?;
        check(draw, &args).map_err(fail)?;
        call.complete(0x4000 | (count * 4) as u16)?;
        let window = self.windows[slot].as_mut().expect("validated window");
        let draw = window_target_mut(&mut window.object, child, children)
            .and_then(|target| target.draw.as_mut())
            .expect("validated draw state");
        apply(draw, &args, call);
        Ok(())
    }
    /// 0x2178 / 0x140077180 (0x14005d2a0) and 0x217f / 0x1400773d0: SP-4 window slot, SP-8
    /// child (signed). 0x2178 with a negative child destroys and rebuilds the +2520 object;
    /// otherwise it rebuilds that child as 0x2022 does (0x14003ba60). Either target then
    /// gets +6244 = 0 (hidden). 0x217f clears +6248 bit 0x100 on the object (negative
    /// child) or an existing child. Both pop 8 bytes. Missing windows or children only set
    /// +12056 bit 0x10000; 0x2178 with a child >= 768 would dereference a null child.
    /// 0x217a / 0x140077240, 0x2180 / 0x1400774b0 and 0x2182..0x2185 / 0x140077660..0x140077820:
    /// SP-4 window slot,
    /// SP-8 child selected by 0x14005d280 (negative = the +2520 object, else an existing
    /// child below 768), then arguments from SP-12. Missing windows or children only set
    /// +12056 bit 0x10000; a setter without a draw state would dereference null.
    /// - 0x217a: +6244 shown = bool(SP-12) (0x14003a6f0); pops 12, needs no draw state.
    /// - 0x217c / 0x140077340: +6256/+6260 logical size = SP-12/SP-16 (0x14003b410); pops
    ///   16, needs no draw state.
    /// - 0x2180: rebuild the draw state (0x14003c7a0, as 0x2040) and zero its coordinate
    ///   mode word (0x14003b130); pops 8 bytes.
    /// - 0x2182: source rectangle (0x14003b070, as 0x2044); pops 24.
    /// - 0x2183: position (0x14003b0b0, as 0x2045); 0x2185: origin (0x14003b0a0, as 0x2046);
    ///   both pop 16.
    /// - 0x2184: layer (0x14003b0d0, as 0x2047); 0x2186 / 0x140077970: opacity
    ///   (0x14003b0e0, as 0x2048); both pop 12.
    fn draw(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let count = match command {
            0x180 => 0,
            0x182 => 4,
            0x17a | 0x184 | 0x186 | 0x187 => 1,
            _ => 2,
        };
        let mut args = [0u32; 4];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = call.argument(12 + 4 * i, window_argument_names(call.command)[2 + i])?;
        }
        let child = call.argument(8, window_argument_names(call.command)[1])? as i32;
        let target = self.windows[slot]
            .as_ref()
            .and_then(|window| window_target(&window.object, child, self.child_slots.count()))
            .ok_or_else(|| error(pc, op, "message window or window child does not exist"))?;
        if !matches!(command, 0x17a | 0x17c | 0x180) && target.draw.is_none() {
            return Err(error(pc, op, "window object has no draw state"));
        }
        call.complete(0x4008 + 4 * count as u16)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        let target = window_target_mut(&mut window.object, child, self.child_slots.count())
            .expect("checked above");
        let [a, b, c, d] = args;
        let setter = match command {
            0x17a => {
                target.shown = a != 0;
                return Ok(());
            }
            0x17c => {
                target.logical_size = [a, b];
                return Ok(());
            }
            0x180 => {
                let mut draw = DrawState::default();
                draw.words[0] = 0;
                target.draw = Some(draw);
                return Ok(());
            }
            0x182 => DrawSetter::Source([a, b, c, d]),
            // HASSAKU x64 0x14006b700 -> 0x140033b00 -> 0x14001ad60:
            // preserve both floating-point words without scaling or normalization.
            0x18b => {
                target.draw.as_mut().expect("checked above").words[18..20].copy_from_slice(&[a, b]);
                return Ok(());
            }
            0x183 => DrawSetter::Position([a, b]),
            0x184 => DrawSetter::Layer(a),
            0x186 => DrawSetter::Opacity(a),
            // ASUKIMI x86 0x446ea0 -> 0x420c60; docs/games/asukimi.
            // Values outside 0..=3 leave the current blend mode intact.
            0x187 => {
                if a <= 3 {
                    target.draw.as_mut().expect("checked above").words[1] = a;
                }
                return Ok(());
            }
            _ => DrawSetter::Origin([a, b]),
        };
        target.draw.as_mut().expect("checked above").set(setter);
        Ok(())
    }
    /// 0x2190 / 0x1400786c0, 0x2191 / 0x140078750 and 0x2192 / 0x1400787d0: SP-4 window
    /// slot, SP-8 record index (signed < 32; otherwise, or without a window, only +12056
    /// bit 0x20000 is set). 0x2190 stores six 16-bit words SP-16..SP-36 in state group
    /// SP-12, which the original does not bound (Rust accepts 0..5); pops 36. 0x2191 stores
    /// the hit rectangle SP-12..SP-24; pops 24. 0x2192 enables the record and shows window
    /// child index + 16 if it exists; pops 8.
    fn button(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let mut word =
            |distance| call.argument(distance, window_argument_names(command)[distance / 4 - 1]);
        let index = word(8)? as i32;
        if index < 0 {
            return Err(error(
                pc,
                op,
                "negative window button indexes before the records",
            ));
        }
        let index = index as usize;
        if index >= WINDOW_BUTTONS || self.windows[slot].is_none() {
            return Err(error(
                pc,
                op,
                "window button outside 0..31 or without a window sets an unmodeled flag",
            ));
        }
        if matches!(command, 0x195..=0x197) {
            return self.button_state(call, slot, index);
        }
        let count = match command {
            0x190 => 7,
            0x191 => 4,
            _ => 0,
        };
        let mut args = [0u32; 7];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = word(12 + 4 * i)?;
        }
        if command == 0x190 && args[0] as usize >= BUTTON_STATES {
            return Err(error(
                pc,
                op,
                "window button state outside 0..4 overlaps other record fields",
            ));
        }
        call.complete(0x4008 + 4 * count as u16)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        let button = &mut window.buttons[index];
        // The records keep 16-bit words; higher bits of each argument are dropped.
        match command {
            0x190 => {
                for (field, value) in button.states[args[0] as usize].iter_mut().zip(&args[1..]) {
                    *field = *value as u16;
                }
            }
            0x191 => {
                for (field, value) in button.hit.iter_mut().zip(&args) {
                    *field = *value as u16;
                }
            }
            _ => {
                button.enabled = true;
                if let Some(child) = window.object.children.get_mut(&(index as u16 + 16)) {
                    child.shown = true;
                }
            }
        }
        Ok(())
    }
    /// 0x2150 / 0x140076640 -> 0x14005dc90: SP-4 window slot, SP-8 mode, SP-12/SP-16 x/y.
    /// Mode 0 takes the point as is and mode 1 adds the current +12/+16; other modes read an
    /// uninitialized stack slot. The result becomes +12/+16 and +2480/+2484 (not +2472), the
    /// +2520 object position (0x14003b0b0, which dereferences its draw state) and the text
    /// object position (0x14005aac0). Pops 16 bytes; a missing window only sets +12056 bit
    /// 0x10000.
    /// 0x2114..0x2117 / 0x140072d50..0x140072e70 and 0x211e / 0x140073130 address a text
    /// object directly: SP-4 index (signed < 12 with an object, otherwise only +12056 bit
    /// 0x1000 is set).
    /// - 0x2114: +176 ruby = bool(SP-8); 0x2115: +188 ruby size; 0x2116: +192 ruby spacing;
    ///   0x2117: +184 = bool(SP-8). Each pops 8 bytes.
    /// - 0x211e (0x14005afd0): copies the strings SP-8 and SP-12 into the 64-byte +336 and
    ///   +400 buffers with lstrcpyA, sets +332 = SP-16, clears +464 and the +528/+532 layout
    ///   counters and sets +328 = 1; pops 16.
    fn text_command(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let index = call.argument(4, text_argument_names(call.command)[0])? as i32;
        if index < 0 {
            return Err(error(
                pc,
                op,
                "negative text object index indexes before the table",
            ));
        }
        let index = index as usize;
        let rules = if command == 0x11e {
            let hanging = {
                let reference = call.argument(8, text_argument_names(call.command)[1])?;
                call.vm.resolve_string(reference)?
            };
            let inseparable = {
                let reference = call.argument(12, text_argument_names(call.command)[2])?;
                call.vm.resolve_string(reference)?
            };
            if hanging.len() >= 64 || inseparable.len() >= 64 {
                return Err(error(
                    pc,
                    op,
                    "line-break string overflows its 64-byte buffer",
                ));
            }
            Some(LineBreakRules {
                max_overflow: call.argument(16, text_argument_names(call.command)[3])? as i32,
                hanging,
                inseparable,
            })
        } else {
            None
        };
        let value = call.argument(8, text_argument_names(call.command)[1])?;
        if self.text(index).is_none() {
            return Err(error(
                pc,
                op,
                "text object index outside 0..11 or without an object sets an unmodeled flag",
            ));
        }
        call.complete(if rules.is_some() { 0x4010 } else { 0x4008 })?;
        let text = self.texts[index].as_mut().expect("checked above");
        match command {
            0x114 => text.ruby = value != 0,
            0x115 => text.ruby_size = value as i32,
            0x116 => text.ruby_spacing = value as i32,
            0x117 => text.ruby_every_line = value != 0,
            _ => text.line_break = rules,
        }
        Ok(())
    }
    /// 0x2100 / 0x140072320: SP-4 text index (signed >= 12 only sets +12056 bit 0x1000),
    /// SP-8 font face string, SP-12 glyph capacity. It creates the font object if absent,
    /// then overwrites the +4128 entry with a new text object without freeing the old one
    /// (0x215d frees it), and writes system integer 0 = created. Returns 0x400c.
    ///
    /// Constructor 0x14005c550 without 0x14005d3b0: the memset leaves position, area, pen,
    /// glyph size and spacing 0; colours 0xffffff, +144 delay 30, +148 shown, +152 layer 1,
    /// ruby size 12. The logical size (+552/+556) repeats the configured screen info +8/+12.
    /// The face is copied into +44 and selected on the
    /// font object (0x140059b90); explicit faces are enabled only for the inspected
    /// 2007 constructors (PURIRING 0x4361b0 -> 0x428c20 -> 0x426ee0,
    /// ASUKIMI 0x444410 -> 0x4356a0 -> 0x4338a0) and the 2008
    /// constructor (0x448560 -> 0x437a70 -> 0x435c50), plus HASSAKU x64
    /// 0x140050b40 -> 0x14004e4f0 (twelve text slots). The capacity
    /// (+324) sizes the glyph texture in 0x14005a6a0: 0 and 196 (0x215d's value) both give
    /// a 1024x2048 texture; other capacities are rejected because textures are not modeled.
    /// Replacing a text object a window caches (+2528) would leave that window stale.
    fn create_text(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let op = call.command + 0x2000;
        let index = call.argument(4, text_argument_names(call.command)[0])? as i32;
        if index < 0 {
            return Err(error(
                pc,
                op,
                "negative text object index indexes before the table",
            ));
        }
        let index = index as usize;
        if index
            >= if self.legacy_text_creation {
                8
            } else {
                TEXT_OBJECTS
            }
        {
            return Err(error(
                pc,
                op,
                "text object index outside the selected table sets an unmodeled flag",
            ));
        }
        let reference = call.argument(8, text_argument_names(call.command)[1])?;
        let requested_face = call.vm.resolve_string(reference)?;
        if !requested_face.is_empty() && !self.named_text_faces {
            return Err(error(pc, op, "font face selection is not modeled"));
        }
        let glyph_capacity = call.argument(12, text_argument_names(call.command)[2])?;
        if !matches!(glyph_capacity, 0 | 196) {
            return Err(error(
                pc,
                op,
                "glyph texture capacity other than 0 or 196 is not modeled",
            ));
        }
        if (0..MESSAGE_WINDOWS).any(|slot| self.window(slot).is_some_and(|w| w.text == index)) {
            return Err(error(
                pc,
                op,
                "replacing a text object a window uses leaves a dangling pointer",
            ));
        }
        // NATSUUTA 0x211c / 0x44f7a0 is 0x2100 (0x44f610) with SP-16/SP-20 as the logical
        // size the constructor receives in place of the configured screen size; 0x4014.
        let logical_size = if call.command == 0x11c {
            let size = [
                call.argument(16, text_argument_names(call.command)[3])? as i32,
                call.argument(20, text_argument_names(call.command)[4])? as i32,
            ];
            if size.iter().any(|&v| v <= 0) {
                return Err(error(pc, op, "text logical size must be positive"));
            }
            size
        } else {
            self.screen_size().map(|v| v as i32)
        };
        call.complete(if call.command == 0x11c {
            0x4014
        } else {
            0x400c
        })?;
        call.vm
            .state_mut()
            .set_system_integer(0, 1)
            .expect("slot 0 exists");
        let mut face = self.font_slot(index);
        if self.named_text_faces {
            face = if requested_face.is_empty() {
                self.default_face()
            } else {
                Arc::from(requested_face.as_slice())
            };
            self.font_faces[index] = Some(face.clone());
        }
        self.texts[index] = Some(TextObject {
            font_face: requested_face,
            face,
            bold: self.font_bold[index],
            revision_alpha: self.output_settings.revision_alpha,
            scale_bits: 1.0f32.to_bits(),
            logical_size,
            position: [0, 0],
            area: [0; 4],
            cursor: [0, 0],
            ruby_lines: [0; 32],
            layout_scratch: [0; 2],
            glyphs: Vec::new(),
            glyph_size: 0,
            spacing: [0, 0],
            color: 0xff_ffff,
            decoration_color: 0xff_ffff,
            outline_mode: 2,
            glyph_parameter: 0,
            decoration: 0,
            reveal: [0, 0],
            char_delay: 30,
            layer: 1,
            visible: true,
            ruby: false,
            ruby_every_line: false,
            ruby_size: 12,
            ruby_spacing: 0,
            line_break: None,
            glyph_capacity,
        });
        Ok(())
    }
    /// 0x2101..0x2113 / 0x140072680..0x140073010 and 0x211a address a text object: SP-4 index
    /// (signed >= 12, or a missing object for the setters, only sets +12056 bit 0x1000).
    /// They reach the same callees as the window setters and return 0x4000 + 4 x words:
    /// - 0x2101: free the object (0x14005c710) and clear the entry; an empty entry is a
    ///   no-op and the font object stays. A window's +2528 cache would dangle.
    /// - 0x2102 (0x14005aac0): +8/+12 position; the scene object gets it scaled by screen
    ///   info over the logical size. 0x2103 (0x14005ab00): area SP-8..SP-20, pen = its
    ///   origin. 0x2104 (0x14005ad50): clear the glyphs and return the pen to the area
    ///   origin. 0x2105 (0x14005ab20): +32 if SP-8 > 0, +36/+40 for SP-12/SP-16 >= 0.
    /// - 0x2107 (0x14005ac00): colours whose top byte is zero. 0x210c (0x14005ac20): pen.
    ///   0x210d (0x14005ac40): reveal mode/duration. 0x210e (0x14002e850): +144 delay.
    ///   0x210f (0x14005ac30): +132 decoration. 0x2110 (0x14005ac70): +152 layer, also on
    ///   the scene object. 0x2113 (0x14005ac50): +124 outline mode, raw. 0x211a /
    ///   0x140073070 (0x14002e860, as 0x2155): +128 glyph parameter, raw.
    fn text_setter(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let count = match command {
            0x101 | 0x104 => 1,
            0x106 | 0x10e | 0x10f | 0x110 | 0x113 | 0x11a => 2,
            0x102 | 0x107 | 0x10c | 0x10d => 3,
            0x105 => 4,
            _ => 5,
        };
        let mut words = [0i32; 5];
        for (i, word) in words.iter_mut().take(count).enumerate() {
            *word = call.argument(4 + 4 * i, text_argument_names(call.command)[i])? as i32;
        }
        let [index, a, b, c, d] = words;
        if index < 0 {
            return Err(error(
                pc,
                op,
                "negative text object index indexes before the table",
            ));
        }
        let index = index as usize;
        if index >= TEXT_OBJECTS {
            return Err(error(
                pc,
                op,
                "text object index outside 0..11 sets an unmodeled flag",
            ));
        }
        if command == 0x101 {
            if self.texts[index].is_some()
                && (0..MESSAGE_WINDOWS)
                    .any(|slot| self.window(slot).is_some_and(|w| w.text == index))
            {
                return Err(error(
                    pc,
                    op,
                    "freeing a text object a window uses leaves a dangling pointer",
                ));
            }
            call.complete(0x4004)?;
            self.texts[index] = None;
            return Ok(());
        }
        if self.texts[index].is_none() {
            return Err(error(
                pc,
                op,
                "text object index without an object sets an unmodeled flag",
            ));
        }
        let face = if command == 0x106 {
            let face = call.vm.resolve_string(a as u32)?;
            if face.len() >= 32 || face.contains(&0) {
                return Err(error(pc, op, "font face exceeds a LOGFONT name"));
            }
            Some(face)
        } else {
            None
        };
        // 0x14005ab40 reselects the slot's font object: an empty name takes the global face.
        let selected = face.as_ref().map(|face| {
            if face.is_empty() {
                self.default_face()
            } else {
                Arc::from(face.as_slice())
            }
        });
        call.complete(0x4000 + 4 * count as u16)?;
        let text = self.texts[index].as_mut().expect("checked above");
        match command {
            0x102 => text.position = [a, b],
            0x103 => {
                text.area = [a, b, c, d];
                text.cursor = [a, b];
            }
            0x104 => {
                text.cursor = [text.area[0], text.area[1]];
                text.glyphs.clear();
            }
            0x105 => {
                if a > 0 {
                    text.glyph_size = a;
                }
                for (spacing, value) in text.spacing.iter_mut().zip([b, c]) {
                    if value >= 0 {
                        *spacing = value;
                    }
                }
            }
            0x106 => {
                text.font_face = face.expect("resolved above");
                text.face = selected.expect("resolved above");
                self.font_faces[index] = Some(text.face.clone());
            }
            0x107 => {
                for (color, value) in [&mut text.color, &mut text.decoration_color]
                    .into_iter()
                    .zip([a, b])
                {
                    if value as u32 & 0xff00_0000 == 0 {
                        *color = value as u32;
                    }
                }
            }
            0x10c => text.cursor = [a, b],
            0x10d => text.reveal = [a, b],
            0x10e => text.char_delay = a,
            0x10f => text.decoration = a,
            0x110 => text.layer = a,
            0x113 => text.outline_mode = a as u32,
            _ => text.glyph_parameter = a as u32,
        }
        Ok(())
    }
    /// 0x21cf / 0x140078210 and 0x21d0 / 0x140078280: SP-4 window slot, SP-8 child selected
    /// by 0x14005d280, then the draw state's +136 frame animation (0x14003b060 returns the
    /// draw state, which both dereference). Missing windows or children only set +12056 bit
    /// 0x10000.
    /// - 0x21cf (0x14001fc10): replace the animation with an empty, stopped one; pops 8.
    /// - 0x21d0 (0x14001fd60 -> 0x1400261b0): entry SP-12 gets next = SP-16, duration =
    ///   SP-20 and the 16-bit words SP-24..SP-44; no animation is a no-op. The original does
    ///   not bound the entry index (Rust accepts 0..63) and only reads past the table when
    ///   playback reaches a `next` >= 64, which Rust rejects here. Pops 44.
    /// - 0x21d1 / 0x140078380 (0x14001fd10 -> 0x140026200): play from frame SP-12 (Rust
    ///   accepts 0..63; the original does not bound it); no animation is a no-op. Pops 12.
    ///
    /// Stopping (0x21d2 / 0x140026110) is not on the real path yet and stays unhandled;
    /// `advance_frame` runs the per-frame update.
    fn animation(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let mut word =
            |distance| call.argument(distance, window_argument_names(command)[distance / 4 - 1]);
        let child = word(8)? as i32;
        let mut args = [0u32; 9];
        let count = match command {
            0x1d0 => 9,
            0x1d1 => 1,
            _ => 0,
        };
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = word(12 + 4 * i)?;
        }
        if count > 0 && args[0] as usize >= ANIMATION_FRAMES {
            return Err(error(
                pc,
                op,
                "animation frame outside 0..63 overflows the original buffer",
            ));
        }
        if command == 0x1d0 && args[1] as i32 >= ANIMATION_FRAMES as i32 {
            return Err(error(
                pc,
                op,
                "next animation frame >= 64 would be read past the original buffer",
            ));
        }
        let target = self.windows[slot]
            .as_ref()
            .and_then(|window| window_target(&window.object, child, self.child_slots.count()))
            .ok_or_else(|| error(pc, op, "message window or window child does not exist"))?;
        if target.draw.is_none() {
            return Err(error(pc, op, "window object has no draw state"));
        }
        call.complete(0x4008 + 4 * count as u16)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        let draw = window_target_mut(&mut window.object, child, self.child_slots.count())
            .and_then(|target| target.draw.as_mut())
            .expect("checked above");
        if command == 0x1cf {
            draw.animation = Some(Box::default());
        } else if command == 0x1d1 {
            if let Some(animation) = draw.animation.as_deref_mut() {
                animation.start(args[0] as usize, &mut draw.words);
            }
        } else if let Some(animation) = draw.animation.as_deref_mut() {
            let mut words = [0i16; 6];
            for (field, value) in words.iter_mut().zip(&args[3..]) {
                *field = *value as u16 as i16;
            }
            animation.frames[args[0] as usize] = AnimationFrame {
                next: args[1] as i32,
                words,
                duration: args[2],
            };
        }
        Ok(())
    }
    /// 0x2151 / 0x1400766a0 -> 0x14005db90: SP-4 window slot, then the low 16 bits of SP-8
    /// become +28; modes 1 and 3 store SP-12/SP-16 as 16-bit +30/+32, modes 0 and 2 clear
    /// them and other modes leave them. Pops 16; a missing window only sets +12056 bit
    /// 0x10000.
    /// SP-4 window slot for both; a missing window only sets +12056 bit 0x10000.
    /// - 0x214a / 0x1400763d0 -> 0x14005db70 -> 0x14005ad50: clear the window's text. The
    ///   original destroys the glyph objects (0x14003a880 on the +6152 list) and frees the
    ///   +168 glyph records, then resets the pen to the area origin. Rust holds no glyphs
    ///   yet, so only the pen moves. Pops 4.
    /// - 0x215a / 0x140076b20 -> 0x14005de30: +2472/+2476 = SP-8/SP-12, the switch state 1
    ///   position (the current position is not moved). Pops 12.
    fn window_text(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let point = if command == 0x15a {
            let mut word = |distance| {
                call.argument(distance, window_argument_names(command)[distance / 4 - 1])
                    .map(|value| value as i32)
            };
            Some([word(8)?, word(12)?])
        } else {
            None
        };
        let Some(text) = self.windows[slot].as_ref().map(|window| window.text) else {
            return Err(error(
                pc,
                op,
                "message window slot without a window sets an unmodeled flag",
            ));
        };
        if self.texts[text].is_none() {
            return Err(error(pc, op, "message window without its text object"));
        }
        call.complete(if point.is_some() { 0x400c } else { 0x4004 })?;
        if let Some(point) = point {
            self.windows[slot]
                .as_mut()
                .expect("checked above")
                .switch_positions[1] = point;
        } else {
            let text = self.texts[text].as_mut().expect("checked above");
            text.cursor = [text.area[0], text.area[1]];
            text.glyphs.clear();
        }
        Ok(())
    }
    /// 0x2119: encoded display-byte count, without layout or text state changes.
    /// Build-specific evidence: docs/games/chronoclock/vm-semantics.md.
    fn encoded_length(&self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2119, why);
        let index = call.argument(4, text_argument_names(call.command)[0])?;
        let reference = call.argument(8, text_argument_names(call.command)[1])?;
        let bytes = call.vm.resolve_string(reference)?;
        if self.text(index as usize).is_none() {
            return Err(fail(
                "text count needs an existing text object in slots 0..11",
            ));
        }
        let count = output::encoded_length(call.vm.text_encoding(), &bytes).map_err(fail)?;
        call.complete(0x4008)?;
        call.vm
            .state_mut()
            .set_system_integer(0, count)
            .expect("result exists");
        Ok(())
    }

    /// 0x140072ed0 -> 0x14005b360: SP-4 text index, SP-8 string reference.
    /// Read-only layout query: results 0/1/4 = lines/max bytes/final bytes; pops 8.
    fn measure_layout(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x2112, why);
        let index = call.argument(4, text_argument_names(call.command)[0])? as usize;
        let reference = call.argument(8, text_argument_names(call.command)[1])?;
        let bytes = call.vm.resolve_string(reference)?;
        let text = self
            .text(index)
            .ok_or_else(|| fail("text layout needs an existing text object in slots 0..11"))?;
        let (flags, counts) =
            output::ruby_layout(call.vm.text_encoding(), text, &bytes).map_err(fail)?;
        // This wrapper passes a 64-byte stack buffer at rsp+0x40, followed by the
        // /GS cookie at rsp+0x80. Output's separate call uses the object's 32 flags.
        if flags[16..].iter().any(|&marked| marked != 0) {
            return Err(fail(
                "text layout ruby group overwrites the caller's stack cookie",
            ));
        }
        call.complete(0x4008)?;
        for (slot, value) in [(0, counts[0]), (1, counts[1]), (4, counts[2])] {
            call.vm
                .state_mut()
                .set_system_integer(slot, value)
                .expect("known result slot");
        }
        Ok(())
    }

    /// 0x1400731d0 -> 0x14005ca80: SP-4 text index, SP-8 string reference.
    /// System results 0/1/2/4 = success/max count/lines/last count; pops 8.
    fn measure(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let index = call.argument(4, text_argument_names(call.command)[0])? as usize;
        let bytes = {
            let reference = call.argument(8, text_argument_names(call.command)[1])?;
            call.vm.resolve_string(reference)?
        };
        let text = self.text(index).ok_or_else(|| {
            error(
                pc,
                0x211f,
                "text object index outside 0..11 or without an object sets an unmodeled flag",
            )
        })?;
        let (counts, scratch) = measure::measure(call.vm.text_encoding(), text, &bytes)
            .map_err(|e| error(pc, 0x211f, e))?;
        call.complete(0x4008)?;
        self.texts[index]
            .as_mut()
            .expect("checked above")
            .layout_scratch = scratch;
        for (slot, value) in [(0, 1), (1, counts[0]), (2, counts[1]), (4, counts[2])] {
            call.vm
                .state_mut()
                .set_system_integer(slot, value)
                .expect("known result slot");
        }
        Ok(())
    }
    /// 0x140076250 -> 0x14005db60 -> 0x14002e860: SP-4 window slot, SP-8
    /// raw u32 stored at text +128. The wrapper preserves edx despite the decompiler
    /// omitting that parameter. Missing windows set an unmodeled engine error flag.
    fn glyph_parameter(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let value = call.argument(8, window_argument_names(call.command)[1])?;
        let text = self.windows[slot]
            .as_ref()
            .ok_or_else(|| {
                error(
                    pc,
                    0x2155,
                    "message window slot without a window sets an unmodeled flag",
                )
            })?
            .text;
        if self.texts[text].is_none() {
            return Err(error(pc, 0x2155, "message window without its text object"));
        }
        call.complete(0x4008)?;
        self.texts[text]
            .as_mut()
            .expect("checked above")
            .glyph_parameter = value;
        Ok(())
    }
    /// 0x140076ea0 -> 0x14005ddc0: SP-4 slot, SP-8 f32 scale. Both axes of
    /// the window and text draw state receive it; [0.95, 1.05] snaps to 1.0.
    fn scale(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let raw = call.argument(8, window_argument_names(call.command)[1])?;
        let window = self.windows[slot].as_ref().ok_or_else(|| {
            error(
                pc,
                0x20ec,
                "message window slot without a window sets an unmodeled flag",
            )
        })?;
        if window.object.draw.is_none() {
            return Err(error(
                pc,
                0x20ec,
                "window scale without draw state dereferences null",
            ));
        }
        let text = window.text;
        if self.texts[text].is_none() {
            return Err(error(pc, 0x20ec, "message window without its text object"));
        }
        let scale = f32::from_bits(raw);
        let bits = if (0.95..=1.05).contains(&scale) {
            1.0f32.to_bits()
        } else {
            raw
        };
        call.complete(0x4008)?;
        self.windows[slot]
            .as_mut()
            .expect("checked above")
            .object
            .draw
            .as_mut()
            .expect("checked above")
            .words[18..20]
            .fill(bits);
        self.texts[text].as_mut().expect("checked above").scale_bits = bits;
        Ok(())
    }
    /// 0x214e / 0x140076540: SP-4 window slot, SP-8 shown (as bool). Only when it differs
    /// from +4, 0x14005da80 clears +8, sets +4, shows or hides the text object (+148 and its
    /// scene object, 0x14005ac80) and the +2520 object, and on showing moves the text object
    /// to the window position (0x14005aac0); +8 is cleared again. Pops 8. The original does
    /// not check the window pointer, and for slots >= 8 it sets +12056 bit 0x10000 and still
    /// writes past the table, so both are errors here.
    fn show(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let shown = call.argument(8, window_argument_names(call.command)[1])? != 0;
        let Some(text) = self.windows[slot].as_ref().map(|window| window.text) else {
            return Err(error(
                pc,
                0x214e,
                "showing a missing message window dereferences null",
            ));
        };
        if self.texts[text].is_none() {
            return Err(error(pc, 0x214e, "message window without its text object"));
        }
        call.complete(0x4008)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        if window.visible != shown {
            window.visible = shown;
            window.hidden = false;
            window.object.shown = shown;
            let position = window.position;
            let text = self.texts[text].as_mut().expect("checked above");
            text.visible = shown;
            if shown {
                text.position = position;
            }
        }
        Ok(())
    }
    /// SP-4 window slot, compared signed against 8 (larger ones only set +12056 bit 0x10000).
    /// - 0x214b / 0x140076430: system result 0 = whether the slot holds a window. Pops 4.
    /// - 0x214c / 0x1400764e0 -> 0x14005dbc0: for a shown window (+4), +8 = bool(SP-8) and
    ///   the text object and +2520 object are shown exactly when it is clear; a window that
    ///   is not shown is left alone. A missing window only sets the flag. Pops 8.
    fn presence(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        if command == 0x14b {
            call.complete(0x4004)?;
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(self.windows[slot].is_some()))
                .expect("slot 0 exists");
            return Ok(());
        }
        // 0x214d / 0x140076470: system result 0 = window +8 (hidden), 0x4004; a missing
        // window sets +12056 bit 0x10000 instead.
        if command == 0x14d {
            let hidden = self.windows[slot]
                .as_ref()
                .ok_or_else(|| error(pc, op, "missing message window sets an unmodeled flag"))?
                .hidden;
            call.complete(0x4004)?;
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(hidden))
                .expect("slot 0 exists");
            return Ok(());
        }
        let hidden = call.argument(8, window_argument_names(call.command)[1])? != 0;
        let Some(text) = self.windows[slot].as_ref().map(|window| window.text) else {
            return Err(error(
                pc,
                op,
                "message window slot without a window sets an unmodeled flag",
            ));
        };
        if self.texts[text].is_none() {
            return Err(error(pc, op, "message window without its text object"));
        }
        call.complete(0x4008)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        if window.visible {
            window.hidden = hidden;
            window.object.shown = !hidden;
            self.texts[text].as_mut().expect("checked above").visible = !hidden;
        }
        Ok(())
    }
    /// 0x218d / 0x1400778b0: SP-4 window slot, SP-8 child (negative = the window's own +2520
    /// object, else child lookup 0x14003a760). From that object's draw state: results 0 =
    /// word 17 (opacity), 1..3 = words 8..10 (position and layer), float results 8/9 =
    /// words 18/19 (scale). Returns 0x4008. A missing window or child only sets a +12056
    /// flag in the original and a missing draw state is dereferenced; both are errors here.
    fn draw_query(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let child = call.argument(8, window_argument_names(call.command)[1])? as i32;
        let window = self.windows[slot]
            .as_ref()
            .ok_or_else(|| error(pc, 0x218d, "missing message window sets an unmodeled flag"))?;
        let object = if child < 0 {
            Some(&window.object)
        } else {
            u16::try_from(child)
                .ok()
                .and_then(|id| window.object.children.get(&id))
        };
        let words = object
            .ok_or_else(|| error(pc, 0x218d, "missing window child sets an unmodeled flag"))?
            .draw
            .as_ref()
            .ok_or_else(|| error(pc, 0x218d, "window object without a draw state"))?
            .words;
        call.complete(0x4008)?;
        let state = call.vm.state_mut();
        for (index, word) in [(0, 17), (1, 8), (2, 9), (3, 10)] {
            state
                .set_system_integer(index, words[word])
                .expect("result exists");
        }
        for (index, word) in [(8, 18), (9, 19)] {
            state
                .set_system_float_bits(index, words[word])
                .expect("result exists");
        }
        Ok(())
    }
    /// 0x2195 / 0x140078910: system result 0 = record enabled; 0x4008. 0x2196 /
    /// 0x140078990: SP-12 state; when it differs from the +72 word, the button child (16 +
    /// index, 0x14005d280) gets that state's first four signed words as its source
    /// rectangle (0x14003b070 -> draw words 2..5) and the word is stored; 0x400c. 0x2197 /
    /// 0x140078a90: system result 0 = the +72 word; 0x4008.
    fn button_state(
        &mut self,
        call: &mut Call<'_>,
        slot: usize,
        index: usize,
    ) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let window = self.windows[slot].as_mut().expect("checked by the caller");
        let button = &window.buttons[index];
        let result = match command {
            0x195 => u32::from(button.enabled),
            0x197 => button.state_word & 0xffff,
            _ => {
                let state = call.argument(12, window_argument_names(call.command)[2])? as u16;
                if u32::from(state) != button.state_word & 0xffff {
                    let rect = *button.states.get(usize::from(state)).ok_or_else(|| {
                        error(
                            pc,
                            op,
                            "window button state outside 0..4 reads other fields",
                        )
                    })?;
                    if let Some(child) = window.object.children.get_mut(&(index as u16 + 16)) {
                        let draw = child.draw.as_mut().ok_or_else(|| {
                            error(pc, op, "window button child without a draw state")
                        })?;
                        for (word, value) in draw.words[2..6].iter_mut().zip(rect) {
                            *word = i32::from(value as i16) as u32;
                        }
                    }
                    let button = &mut window.buttons[index];
                    button.state_word = (button.state_word & 0xffff_0000) | u32::from(state);
                }
                call.complete(0x400c)?;
                return Ok(());
            }
        };
        call.complete(0x4008)?;
        call.vm
            .state_mut()
            .set_system_integer(0, result)
            .expect("slot 0 exists");
        Ok(())
    }
    fn cursor(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let slot = call_window_slot(call)?;
        let mut word =
            |distance| call.argument(distance, window_argument_names(command)[distance / 4 - 1]);
        let (mode, x, y) = (
            word(8)? as u16,
            word(12)? as u16 as i16,
            word(16)? as u16 as i16,
        );
        if self.windows[slot].is_none() {
            return Err(error(
                pc,
                0x2151,
                "message window slot without a window sets an unmodeled flag",
            ));
        }
        call.complete(0x4010)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        window.cursor_mode = mode;
        match mode {
            1 | 3 => window.cursor_offset = [x, y],
            0 | 2 => window.cursor_offset = [0, 0],
            _ => {}
        }
        Ok(())
    }
    fn move_window(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let slot = call_window_slot(call)?;
        let mut word =
            |distance| call.argument(distance, window_argument_names(command)[distance / 4 - 1]);
        let (mode, x, y) = (word(8)?, word(12)? as i32, word(16)? as i32);
        let window = self.windows[slot].as_ref().ok_or_else(|| {
            error(
                pc,
                0x2150,
                "message window slot without a window sets an unmodeled flag",
            )
        })?;
        let point = match mode {
            0 => [x, y],
            1 => [
                window.position[0].wrapping_add(x),
                window.position[1].wrapping_add(y),
            ],
            _ => {
                return Err(error(
                    pc,
                    0x2150,
                    "window move mode other than 0/1 reads an uninitialized stack slot",
                ));
            }
        };
        if window.object.draw.is_none() {
            return Err(error(pc, 0x2150, "window object has no draw state"));
        }
        if self.texts[window.text].is_none() {
            return Err(error(pc, 0x2150, "message window without its text object"));
        }
        call.complete(0x4010)?;
        let window = self.windows[slot].as_mut().expect("checked above");
        window.position = point;
        window.switch_positions[0] = point;
        let [x, y] = point.map(|v| v as u32);
        window
            .object
            .draw
            .as_mut()
            .expect("checked above")
            .set(DrawSetter::Position([x, y]));
        self.texts[window.text]
            .as_mut()
            .expect("checked above")
            .position = point;
        Ok(())
    }
    fn object(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let child = call.argument(8, window_argument_names(call.command)[1])? as i32;
        let window = self.windows[slot].as_ref().ok_or_else(|| {
            error(
                pc,
                op,
                "message window slot without a window sets an unmodeled flag",
            )
        })?;
        let child = match u16::try_from(child) {
            Err(_) if child < 0 => None,
            Ok(id)
                if id < self.child_slots.count()
                    && (command == 0x178 || window.object.children.contains_key(&id)) =>
            {
                Some(id)
            }
            _ => {
                return Err(error(
                    pc,
                    op,
                    "window child outside this build's table or missing",
                ));
            }
        };
        call.complete(0x4008)?;
        let object = &mut self.windows[slot].as_mut().expect("checked above").object;
        match (command, child) {
            (0x178, None) => {
                *object = SceneObject {
                    shown: false,
                    ..SceneObject::default()
                };
            }
            (0x178, Some(id)) => {
                let flags = if object.draw.is_some() {
                    0x7fff_ffff
                } else {
                    0
                };
                object.children.insert(
                    id,
                    SceneObject {
                        flags,
                        shown: false,
                        ..SceneObject::default()
                    },
                );
                object.flags |= 0x8000_0000;
            }
            (_, None) => object.flags &= !0x100,
            (_, Some(id)) => {
                object.children.get_mut(&id).expect("checked above").flags &= !0x100;
            }
        }
        Ok(())
    }
    /// 0x2179 / 0x1400771e0 (0x14005d350): SP-4 window slot, SP-8 child (signed); pops 8
    /// bytes. A child below 768 is destroyed by 0x14003a7d0 (0x14003c590 also releases its own
    /// children, images and draw state); a missing or larger child is a no-op without a flag.
    /// A negative child frees the +2520 object and leaves its pointer null, which
    /// `MessageWindow` cannot represent, so it stays an error. Missing windows only set
    /// +12056 bit 0x10000.
    fn destroy_child(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let child = call.argument(8, window_argument_names(call.command)[1])? as i32;
        if self.windows[slot].is_none() {
            return Err(error(
                pc,
                0x2179,
                "message window slot without a window sets an unmodeled flag",
            ));
        }
        if child < 0 {
            return Err(error(
                pc,
                0x2179,
                "freeing the window's own object leaves an unmodeled null object",
            ));
        }
        call.complete(0x4008)?;
        let object = &mut self.windows[slot].as_mut().expect("checked above").object;
        if let Ok(id) = u16::try_from(child)
            && id < self.child_slots.count()
        {
            object.children.remove(&id);
        }
        Ok(())
    }
    /// HASSAKU 0x140011010 / 0x140010e70 targets a child of window 0.
    pub(crate) fn sequence_image_change(
        &mut self,
        child: u32,
        name: &[u8],
        duration: u32,
        images: &mut dyn ImageSource,
        pc: usize,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let count = self.child_slots.count();
        let Some(window) = self.windows[0].as_mut() else {
            return Ok(());
        };
        let Some(target) = window_target_mut(&mut window.object, child as i32, count) else {
            return Ok(());
        };
        let prepared = target.prepare_image_change(name, duration, images, pc, 0x228b)?;
        target.commit_image_change(prepared);
        Ok(())
    }

    /// 0x217b / 0x1400772d0 -> 0x14005d280: tests the window's own object
    /// (negative child) or a child pointer, regardless of image, visibility or draw state.
    /// Existing window with missing/out-of-range child returns 0, not an error.
    fn object_presence(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        let child = call.argument(8, window_argument_names(call.command)[1])? as i32;
        let window = self.windows[slot].as_ref().ok_or_else(|| {
            error(
                pc,
                0x217b,
                "message window slot without a window sets an unmodeled flag",
            )
        })?;
        let exists = window_target(&window.object, child, self.child_slots.count()).is_some();
        call.complete(0x4008)?;
        call.vm
            .state_mut()
            .set_system_integer(0, u32::from(exists))
            .expect("slot 0 exists");
        Ok(())
    }

    /// 0x2171 / 0x140076fd0 -> 0x14003aa30: releases only +6176 on the
    /// window's +2520 object. Children, draw state, text and visibility are retained.
    fn release_image(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let slot = call_window_slot(call)?;
        if self.windows[slot].is_none() {
            return Err(error(
                pc,
                0x2171,
                "message window slot without a window sets an unmodeled flag",
            ));
        }
        call.complete(0x4004)?;
        self.windows[slot].as_mut().expect("validated").object.image = None;
        Ok(())
    }

    pub(crate) fn handle_window_image(
        &mut self,
        call: &mut Call<'_>,
        images: &mut dyn ImageSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let pc = call.pc;
        let op = call.opcode();
        if call.command == 0x397 {
            let slot = call.argument(4, window_argument_names(call.command)[0])? as usize;
            let raw = call.argument(8, window_argument_names(call.command)[1])?;
            if slot >= AUXILIARY_TEXTS || self.auxiliary_texts[slot].is_none() {
                return Err(error(
                    pc,
                    op,
                    "auxiliary text group is not created or outside 0..7",
                )
                .into());
            }
            let name = call.vm.resolve_string(raw)?;
            let image = scene::load_image(images, name, pc, op)?
                .ok_or_else(|| error(pc, op, "auxiliary second texture is missing"))?;
            call.complete(0x4008)?;
            // 0x14002e4e0: 0x14003b170 sets the atlas draw state's +88 to 4 before the load.
            let group = self.auxiliary_texts[slot]
                .as_mut()
                .expect("validated group");
            group
                .object
                .draw
                .as_mut()
                .expect("owned atlas draw state")
                .texture_mode = 4;
            group.secondary_image = Some(image);
            return Ok(());
        }
        if call.command == 0x176 {
            return self.window_child_image(call, images);
        }
        let slot = call_window_slot(call)?;
        let raw = call.argument(8, window_argument_names(call.command)[1])?;
        let name = call.vm.resolve_string(raw)?;
        if self.windows[slot].is_none() {
            return Err(error(
                pc,
                op,
                "message window slot without a window sets an unmodeled flag",
            )
            .into());
        }
        let image = scene::load_image(images, name, pc, op)?
            .ok_or_else(|| error(pc, op, "window image decode failure sets an unmodeled flag"))?;
        call.complete(0x4008)?;
        self.windows[slot]
            .as_mut()
            .expect("checked above")
            .object
            .image = Some(image);
        Ok(())
    }
    /// cmvs-20070119 0x2176 / 0x438670: SP-4 window (below 4), SP-8 child through 0x429070
    /// (negative = the window object), SP-12 image. The target's image is released
    /// (0x4163e0) and reloaded from the 0x2011 entries (0x416590); a decode failure only sets
    /// +8108 bit 0x80 and leaves no image. Returns 0x400c without a result write.
    fn window_child_image(
        &mut self,
        call: &mut Call<'_>,
        images: &mut dyn ImageSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let pc = call.pc;
        let op = call.opcode();
        let slot = call.argument(4, "window slot")?;
        let child = call.argument(8, "child slot")? as i32;
        let raw = call.argument(12, "image name")?;
        let children = self.child_slots.count();
        if slot >= 4
            || self.windows[slot as usize]
                .as_ref()
                .and_then(|window| window_target(&window.object, child, children))
                .is_none()
        {
            return Err(error(pc, op, "message window or window child does not exist").into());
        }
        let name = call.vm.resolve_string(raw)?;
        let image = scene::load_image(images, name, pc, op)?;
        call.complete(0x400c)?;
        let window = self.windows[slot as usize].as_mut().expect("checked above");
        window_target_mut(&mut window.object, child, children)
            .expect("checked above")
            .image = image;
        Ok(())
    }
    /// 0x215b / 0x140076b80 and 0x2142..0x2149 / 0x140076060..0x140076370: SP-4 window
    /// slot (signed < 8, window present, otherwise only +12056 bit 0x10000 is set), then
    /// one, two or four argument words for a window or text object setter. Each pops all
    /// of its words. The text setters go through the window's +2528 pointer:
    /// - 0x215b: window +2488 = bool(SP-8) (0x14005de40).
    /// - 0x2142: +152 layer, also on the scene object (0x14005ac70).
    /// - 0x2143: +32 if SP-8 > 0; 0x2144: +36/+40 for each of SP-8/SP-12 >= 0 (0x14005ab20).
    /// - 0x2145: area = SP-8..SP-20 and cursor = SP-8/SP-12 (0x14005ab00).
    /// - 0x2146: +116/+120 for each of SP-8/SP-12 whose top byte is zero (0x14005ac00).
    /// - 0x2147: +144 (0x14002e850); 0x2148: +136/+140 (0x14005ac40); 0x2149: +132.
    /// - 0x214f / 0x1400765e0 -> 0x14005db80 -> 0x14005ac20: cursor +156/+160 =
    ///   SP-8/SP-12, unconditionally; area and window position stay unchanged. Pops 12.
    fn set(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let Some(text_index) = self.windows[slot].as_ref().map(|window| window.text) else {
            return Err(error(
                pc,
                op,
                "message window slot without a window sets an unmodeled flag",
            ));
        };
        let count = match command {
            0x145 => 4,
            0x144 | 0x146 | 0x148 | 0x14f => 2,
            _ => 1,
        };
        let mut args = [0i32; 4];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = call.argument(8 + 4 * i, window_argument_names(call.command)[1 + i])? as i32;
        }
        let Some(text) = self.texts[text_index].as_mut() else {
            return Err(error(pc, op, "message window without its text object"));
        };
        call.complete(0x4004 + 4 * count as u16)?;
        let [a, b, c, d] = args;
        match command {
            0x15b => {
                if let Some(window) = self.windows[slot].as_mut() {
                    window.position_switch = a != 0;
                }
            }
            0x142 => text.layer = a,
            0x143 if a > 0 => text.glyph_size = a,
            0x144 => {
                for (spacing, value) in text.spacing.iter_mut().zip([a, b]) {
                    if value >= 0 {
                        *spacing = value;
                    }
                }
            }
            0x145 => {
                text.area = [a, b, c, d];
                text.cursor = [a, b];
            }
            0x146 => {
                for (color, value) in [&mut text.color, &mut text.decoration_color]
                    .into_iter()
                    .zip([a, b])
                {
                    if value as u32 & 0xff00_0000 == 0 {
                        *color = value as u32;
                    }
                }
            }
            0x147 => text.char_delay = a,
            0x148 => text.reveal = [a, b],
            0x149 => text.decoration = a,
            0x14f => text.cursor = [a, b],
            _ => {}
        }
        Ok(())
    }
    /// 0x2141 / 0x140075f70: SP-4 slot compared signed against 8. A present window first
    /// frees the text object its +0 word names (destructor 0x14005c710) and clears that
    /// entry, then frees itself (0x14005e1e0 releases its +2520 scene object, which is not
    /// in the +1976 table) and clears the slot; empty slots change nothing. Returns 0x4004.
    /// Slots >= 8 only set +12056 bit 0x10000 (unmodeled); negative slots would index
    /// before the table.
    fn destroy(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let slot = call_window_slot(call)?;
        call.complete(0x4004)?;
        if let Some(window) = self.windows[slot].take() {
            self.texts[window.text] = None;
        }
        Ok(())
    }
    /// 0x215d / 0x140075ce0: SP-4 window slot (signed < 8), SP-8 text index (signed < 12),
    /// SP-12/SP-16 position, SP-20/SP-24 size, SP-28/SP-32 logical size. It frees the
    /// slot's old window but not that window's text object, frees the text object at the
    /// new index, creates the font object there if absent, then builds the text object and
    /// the window. Returns 0x4020. Out-of-range indices only set +12056 bits 0x10000 and
    /// 0x1000 (unmodeled).
    fn create(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call_window_slot(call)?;
        let mut word = |distance| {
            call.argument(distance, window_argument_names(command)[distance / 4 - 1])
                .map(|value| value as i32)
        };
        let text = word(8)?;
        if text < 0 {
            return Err(error(
                pc,
                op,
                "negative text object index indexes before the table",
            ));
        }
        let text = text as usize;
        if text >= TEXT_OBJECTS {
            return Err(error(
                pc,
                op,
                "text object index outside 0..11 sets an unmodeled flag",
            ));
        }
        let [x, y, width, height] = [12, 16, 20, 24].map(&mut word);
        let (position, size) = ([x?, y?], [width?, height?]);
        let logical_size = if command == 0x140 {
            self.screen_size().map(|v| v as i32)
        } else {
            [word(28)?, word(32)?]
        };
        // The original frees the text object without clearing other windows' +2528 cache.
        if (0..MESSAGE_WINDOWS)
            .any(|other| other != slot && self.window(other).is_some_and(|w| w.text == text))
        {
            return Err(error(
                pc,
                op,
                "replacing a text object another window uses leaves a dangling pointer",
            ));
        }
        call.complete(if command == 0x140 { 0x4018 } else { 0x4020 })?;
        let face = self.font_slot(text);
        self.font_bold[text] = self.output_settings.bold;
        // 0x14005d3b0's setter calls override the constructor values (e.g. +144 30 -> 100).
        self.texts[text] = Some(TextObject {
            font_face: Vec::new(),
            face,
            bold: self.font_bold[text],
            revision_alpha: self.output_settings.revision_alpha,
            scale_bits: 1.0f32.to_bits(),
            logical_size,
            position,
            area: [0, 0, size[0], size[1]],
            cursor: [0, 0],
            ruby_lines: [0; 32],
            layout_scratch: [0; 2],
            glyphs: Vec::new(),
            glyph_size: 27,
            spacing: [0, 0],
            color: 0xff_ffff,
            decoration_color: 0xff_ffff,
            outline_mode: 2,
            glyph_parameter: 0,
            decoration: 0,
            reveal: [0, 0],
            char_delay: 100,
            layer: 1,
            visible: true,
            ruby: false,
            ruby_every_line: false,
            ruby_size: 12,
            ruby_spacing: 0,
            line_break: None,
            glyph_capacity: 196,
        });
        self.windows[slot] = Some(MessageWindow {
            text,
            visible: false,
            hidden: false,
            position,
            size,
            switch_positions: [position; 2],
            cursor_mode: 0,
            cursor_offset: [0, 0],
            position_switch: false,
            object: SceneObject::default(),
            buttons: [WindowButton::default(); WINDOW_BUTTONS],
            pressed_button: -1,
            switch_state: 0,
        });
        Ok(())
    }
}

/// 0x14005d280: a negative child selects the object itself, others an existing child.
fn window_target(object: &SceneObject, child: i32, child_slots: u16) -> Option<&SceneObject> {
    match u16::try_from(child) {
        Err(_) if child < 0 => Some(object),
        Ok(id) if id < child_slots => object.children.get(&id),
        _ => None,
    }
}
fn window_target_mut(
    object: &mut SceneObject,
    child: i32,
    child_slots: u16,
) -> Option<&mut SceneObject> {
    match u16::try_from(child) {
        Err(_) if child < 0 => Some(object),
        Ok(id) if id < child_slots => object.children.get_mut(&id),
        _ => None,
    }
}

/// SP-4 compared signed against 8, as all window handlers do.
fn window_slot(vm: &Machine, pc: usize, op: u16) -> Result<usize, DecodeError> {
    let slot = vm.stack().peek_u32(4).map_err(|e| error(pc, op, e.0))? as i32;
    checked_window_slot(slot as u32, pc, op)
}
fn call_window_slot(call: &mut Call<'_>) -> Result<usize, DecodeError> {
    let slot = call.argument(4, "window slot")?;
    checked_window_slot(slot, call.pc, call.command + 0x2000)
}
fn checked_window_slot(raw: u32, pc: usize, op: u16) -> Result<usize, DecodeError> {
    let slot = raw as i32;
    if slot < 0 {
        return Err(error(
            pc,
            op,
            "negative message window slot indexes before the table",
        ));
    }
    if slot as usize >= MESSAGE_WINDOWS {
        return Err(error(
            pc,
            op,
            "message window slot outside 0..7 sets an unmodeled flag",
        ));
    }
    Ok(slot as usize)
}

impl MessageHost {
    /// Records 0x380 and 0x400 come from these tables; the window's logical size is that of
    /// its text (0x14005d050 copies the text's +552/+556).
    pub(crate) fn saved_texts(&self) -> &[Option<TextObject>; TEXT_OBJECTS] {
        &self.texts
    }
    pub(crate) fn saved_windows(&self) -> &[Option<MessageWindow>; MESSAGE_WINDOWS] {
        &self.windows
    }
    /// Loader: 0x140081960 destroys the windows, texts and +4328 auxiliary texts; the
    /// readers then rebuild texts (creating a missing +4224 font object) with the pen at
    /// the area origin, and windows. +4392 fonts and the output mode stay.
    pub(crate) fn restore(
        &mut self,
        mut texts: [Option<TextObject>; TEXT_OBJECTS],
        windows: [Option<MessageWindow>; MESSAGE_WINDOWS],
    ) {
        for (index, text) in texts.iter_mut().enumerate() {
            if let Some(text) = text {
                text.cursor = [text.area[0], text.area[1]];
                // A surviving font object keeps its face; a missing one is created now.
                self.fonts[index] = true;
                let face = if text.font_face.is_empty() {
                    self.default_face()
                } else {
                    Arc::from(text.font_face.as_slice())
                };
                text.face = self.font_faces[index].get_or_insert(face).clone();
                self.font_bold[index] = text.bold;
                text.revision_alpha = self.output_settings.revision_alpha;
                // 0x14005c8f0 redraws every descriptor with the restored text font;
                // reveal state and the old rasterized face are not serialized.
                for glyph in &mut text.glyphs {
                    glyph.face = text.face.clone();
                    glyph.bold = text.bold;
                    glyph.revision_alpha = text.revision_alpha;
                }
            }
        }
        self.texts = texts;
        self.windows = windows;
        self.auxiliary_texts = Default::default();
    }
    pub(crate) fn restore_cvns(
        &mut self,
        mut texts: [Option<TextObject>; TEXT_OBJECTS],
        cvns: cvns::CvnsMessageHost,
    ) {
        self.fonts = [false; TEXT_OBJECTS];
        self.font_faces = std::array::from_fn(|_| None);
        self.font_bold = [false; TEXT_OBJECTS];
        let default_face = self.default_face();
        for (index, text) in texts.iter_mut().enumerate() {
            if let Some(text) = text {
                self.fonts[index] = true;
                let face = if text.font_face.is_empty() {
                    default_face.clone()
                } else {
                    Arc::from(text.font_face.as_slice())
                };
                text.face = face.clone();
                self.font_faces[index] = Some(face);
                for glyph in &mut text.glyphs {
                    glyph.face = text.face.clone();
                    glyph.shown = true;
                    glyph.active = false;
                    glyph.opacity = 255;
                }
            }
        }
        self.texts = texts;
        self.windows = Default::default();
        self.auxiliary_texts = Default::default();
        self.cvns = Some(Box::new(cvns));
    }
}

fn window_argument_names(command: u16) -> &'static [&'static str] {
    match command {
        0x15e => &["window slot"],
        0x140 => &["window slot", "text slot", "x", "y", "width", "height"],
        0x15d => &[
            "window slot",
            "text slot",
            "x",
            "y",
            "width",
            "height",
            "logical width",
            "logical height",
        ],
        0x141 | 0x14a | 0x14b | 0x171 | 0x194 => &["window slot"],
        0xec => &["window slot", "scale"],
        0x142 => &["window slot", "layer"],
        0x143 => &["window slot", "glyph size"],
        0x144 => &["window slot", "character spacing", "line spacing"],
        0x145 => &["window slot", "left", "top", "right", "bottom"],
        0x146 => &["window slot", "text color", "decoration color"],
        0x147 => &["window slot", "character delay"],
        0x148 => &["window slot", "reveal mode", "reveal interval"],
        0x149 => &["window slot", "decoration"],
        0x14c => &["window slot", "hidden"],
        0x14d => &["window slot"],
        0x14e => &["window slot", "shown"],
        0x14f | 0x15a => &["window slot", "x", "y"],
        0x150 => &["window slot", "mode", "x", "y"],
        0x151 => &["window slot", "mode", "x", "y"],
        0x155 => &["window slot", "glyph parameter"],
        0x15b => &["window slot", "position switch"],
        0x15f => &["window slot", "left", "top", "width", "height"],
        0x170 => &["window slot", "image name"],
        0x397 => &["auxiliary slot", "image name"],
        0x178 | 0x179 | 0x17b | 0x17f | 0x180 | 0x18d | 0x1cf => &["window slot", "child slot"],
        0x17a => &["window slot", "child slot", "shown"],
        0x17c => &["window slot", "child slot", "width", "height"],
        0x182 => &[
            "window slot",
            "child slot",
            "source x",
            "source y",
            "width",
            "height",
        ],
        0x183 | 0x185 => &["window slot", "child slot", "x", "y"],
        0x18b => &["window slot", "child slot", "scale x", "scale y"],
        0x184 => &["window slot", "child slot", "layer"],
        0x186 => &["window slot", "child slot", "opacity"],
        0x187 => &["window slot", "child slot", "blend mode"],
        0x190 => &[
            "window slot",
            "button index",
            "state",
            "source x",
            "source y",
            "width",
            "height",
            "origin x",
            "origin y",
        ],
        0x191 => &[
            "window slot",
            "button index",
            "left",
            "top",
            "width",
            "height",
        ],
        0x192 | 0x195 | 0x197 => &["window slot", "button index"],
        0x196 => &["window slot", "button index", "state"],
        0x1d0 => &[
            "window slot",
            "child slot",
            "frame",
            "next frame",
            "duration",
            "source x",
            "source y",
            "width",
            "height",
            "origin x",
            "origin y",
        ],
        0x1d1 => &["window slot", "child slot", "start frame"],
        _ => unreachable!("registered window argument schema"),
    }
}

pub(super) fn text_argument_names(command: u16) -> &'static [&'static str] {
    match command {
        0x100 => &["text slot", "font face", "glyph capacity"],
        0x11c => &[
            "text slot",
            "font face",
            "glyph capacity",
            "logical width",
            "logical height",
        ],
        0x101 | 0x104 => &["text slot"],
        0x102 | 0x10c => &["text slot", "x", "y"],
        0x103 => &["text slot", "left", "top", "right", "bottom"],
        0x105 => &[
            "text slot",
            "glyph size",
            "character spacing",
            "line spacing",
        ],
        0x106 => &["text slot", "font face"],
        0x107 => &["text slot", "text color", "decoration color"],
        0x10d => &["text slot", "reveal mode", "reveal interval"],
        0x10e => &["text slot", "character delay"],
        0x10f => &["text slot", "decoration"],
        0x110 => &["text slot", "layer"],
        0x113 => &["text slot", "outline mode"],
        0x114 | 0x117 => &["text slot", "ruby enabled"],
        0x115 => &["text slot", "ruby size"],
        0x116 => &["text slot", "ruby spacing"],
        0x11a => &["text slot", "glyph parameter"],
        0x112 | 0x119 | 0x11f => &["text slot", "text"],
        0x11e => &[
            "text slot",
            "hanging characters",
            "inseparable characters",
            "max overflow",
        ],
        0x380 => &[
            "auxiliary slot",
            "font face",
            "glyph size",
            "glyph capacity",
        ],
        0x382 | 0x386 | 0x398 | 0x39b | 0x3a0 => &["auxiliary slot"],
        0x383 | 0x38c | 0x39e => &["auxiliary slot", "x", "y"],
        0x385 => &["auxiliary slot", "x", "y", "width", "height"],
        0x387 => &[
            "auxiliary slot",
            "glyph size",
            "character spacing",
            "line spacing",
        ],
        0x389 => &["auxiliary slot", "text color", "decoration color"],
        0x38b | 0x390 => &["auxiliary slot", "text"],
        0x38e => &["auxiliary slot", "gradient"],
        0x38f => &["auxiliary slot", "layer"],
        0x392 => &["auxiliary slot", "outline mode"],
        0x393 => &["auxiliary slot", "outline color"],
        0x396 | 0x39a => &["auxiliary slot", "left", "right", "top", "bottom"],
        0x39c => &["auxiliary slot", "delta x", "delta y", "duration"],
        0x39f => &[
            "auxiliary slot",
            "mode",
            "delta x",
            "delta y",
            "extra",
            "duration",
        ],
        _ => unreachable!("registered text argument schema"),
    }
}
