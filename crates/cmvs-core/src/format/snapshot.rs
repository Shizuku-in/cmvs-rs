//! Engine-state snapshot records for gameplay saves.
//!
//! Snapshot capture and restoration cover the implemented record layouts. A decoded
//! [`crate::format::save`] container alone is not a restored runtime; [`crate::runtime::Runtime`]
//! coordinates live-state changes and snapshot policy.

// Capture follows 0x140069270 record framing and its verified live-state effect.
// Skipped captures are marked unavailable.
use crate::{
    FormatError, vm::bytecode::DecodeError, vm::dispatch::Call, vm::evaluate::error,
    vm::machine::Machine,
};
use std::ops::Range;

pub(crate) mod cvns;
mod effect;
mod engine;
mod variables;
mod visual;
mod vm_state;
pub use cvns::{CVNS_SNAPSHOT_SCHEMA_VERSION, CvnsLocalVariables, CvnsSnapshot};
pub use effect::SavedEffect;
pub use engine::EngineSnapshot;
pub use variables::LocalVariables;
pub(crate) use visual::RESTORE_PIXELS;
pub use visual::{SavedImage, SavedScene, SavedWindow, VisualPreview, VisualSnapshot};
pub use vm_state::VmSnapshot;

/// Snapshot wire layout selecting record versions and object-table bounds.
///
/// Special image and effect records remain bounded by their own decoders; selecting a
/// layout does not grant support for unknown record tags or payloads.
///
/// # CMVS Layout Matrix
///
/// | Variant | Text | Window | Scene / Image / Draw | Child slots | Table tier | Notable differences |
/// | --- | --- | --- | --- | ---: | --- | --- |
/// | [`Self::TextV1SceneLegacy`] | v1 | v1 (16 btns) | legacy / v1 / v1 | 256 | narrow | 2 camera records, single BGM (`0x300`), button v1 |
/// | [`Self::TextV1SceneV1`] | v1 | v1 (16 btns) | v1 / v2 / v3 | 256 | narrow | movie v2, single BGM (`0x300`), button v1 |
/// | [`Self::TextV1SceneV2`] | v1 | v1 (16 btns) | v2 / v3 / v4 | 256 | narrow | movie v4, paired BGM (`0x304`), button v1 |
/// | [`Self::TextV1SceneV2Collision`] | v1 | v1 (16 btns) | v2 / v3 / v4 | 256 | narrow | adds `0x749` collision chunks, paired BGM, button v1 |
/// | [`Self::TextV2WindowV2`] | v2 | v2 (16 btns) | v3 / v3 / v4 | 256 | narrow | window logical size, `0x749`, button v2 |
/// | [`Self::TextV2`] | v2 | v3 (32 btns) | v3 / v3 / v4 | 768 | wide | full v3 windows, `0x749`, button v2 |
/// | [`Self::TextV3`] | v3 | v3 (32 btns) | v3 / v3 / v4 | 768 | wide | adds 208-byte text line-break block |
/// | [`Self::TextV3SceneV4`] | v3 | v3 (32 btns) | v4 / v3 / v4 | 1024 | wide | compact 5-word scene header |
///
/// *Narrow* tables allow 8 text objects, 4 windows, 32-frame v1 draw animations, and omit
/// `0x6e0`/`0x8c8` records; *wide* tables allow 12 text objects, 8 windows, 64-frame v2 draw
/// animations, include `0x6e0`, and allow optional `0x8c8` records.
///
/// [`Self::CvnsCsp1`] uses the separate CVNS `CSP1` record schema (`0xa00..=0xa09`) decoded
/// through [`CvnsSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotLayout {
    /// Legacy CMVS layout: text v1, window v1, unversioned scene (image v1, draw v1),
    /// single BGM (`0x300`), and narrow tables (256 child slots).
    // Inspected cmvs-20070119.
    TextV1SceneLegacy,
    /// Early CMVS layout: text v1, window v1, scene v1 (image v2, draw v3, movie v2),
    /// single BGM (`0x300`), and narrow tables (256 child slots).
    // Inspected cmvs-20071117.
    TextV1SceneV1,
    /// CMVS layout: text v1, window v1, scene v2 (image v3, draw v4, movie v4),
    /// paired BGM (`0x304`), and narrow tables (256 child slots).
    // Inspected cmvs-20080719.
    TextV1SceneV2,
    /// CMVS layout: text v1, window v1, scene v2 with `0x749` collision chunks
    /// (image v3, draw v4), paired BGM (`0x304`), and narrow tables (256 child slots).
    // MEMORIA.
    TextV1SceneV2Collision,
    /// Transitional CMVS layout: text v2, window v2 (logical size, 16 buttons), scene v3
    /// with `0x749` collision chunks, button v2, and narrow tables (256 child slots).
    // NATSUUTA (within MEMORIA's object tables, no 0x6e0 or 0x8c8).
    TextV2WindowV2,
    /// Standard CMVS v2 layout: text v2, window v3 (32 buttons), scene v3 with `0x749`
    /// collision chunks, button v2, and wide tables (768 child slots).
    TextV2,
    /// Standard CMVS v3 layout: text v3 (with 208-byte line-break block), window v3 (32 buttons),
    /// scene v3, button v2, and wide tables (768 child slots).
    TextV3,
    /// Late CMVS layout: text v3, window v3 (32 buttons), scene v4 (compact 5-word header),
    /// button v2, and wide tables (1024 child slots).
    // REALIVE and verified later builds.
    TextV3SceneV4,
    /// CVNS `CSP1` layout: text v3 (allowing 4096-glyph capacity), dynamic local-variable
    /// bounds ([`PersistentStarts`](crate::format::system_save::PersistentStarts)), and CVNS 2D
    /// scene, message, and audio records (`0xa00..=0xa09`).
    // Inspected cvns-20040515 / cvns-20040730 / cvns-20050216 / cvns-20050727 / cvns-20090203.
    CvnsCsp1,
}
impl SnapshotLayout {
    pub(crate) fn text_version(self) -> u16 {
        match self {
            Self::TextV1SceneLegacy
            | Self::TextV1SceneV1
            | Self::TextV1SceneV2
            | Self::TextV1SceneV2Collision => 1,
            Self::TextV2WindowV2 | Self::TextV2 => 2,
            Self::TextV3 | Self::TextV3SceneV4 | Self::CvnsCsp1 => 3,
        }
    }
    /// Eight texts, four windows, no 0x6e0 or 0x8c8 records, v1 draw animations and
    /// legacy sine modes: every text v1 layout and NATSUUTA.
    pub(crate) fn old_tables(self) -> bool {
        self.text_version() == 1 || self == Self::TextV2WindowV2
    }
    pub(crate) fn child_slots(self) -> u16 {
        if self.old_tables() || self == Self::CvnsCsp1 {
            256
        } else if self == Self::TextV3SceneV4 {
            1024
        } else {
            768
        }
    }
}

fn unique_body<'a>(
    bytes: &'a [u8],
    records: &[SnapshotRecord],
    tag: u16,
) -> Result<&'a [u8], FormatError> {
    let mut found = records.iter().filter(|r| r.tag == tag);
    let record = found
        .next()
        .ok_or(FormatError("missing required snapshot record"))?;
    if found.next().is_some() {
        return Err(FormatError("duplicate snapshot record"));
    }
    Ok(&bytes[record.body.clone()])
}

/// Maximum decoded snapshot stream length (3 MiB), matching the engine's fixed snapshot buffer.
// Original fixed buffer at engine +11176; larger streams would overflow it on load.
pub const MAX_SNAPSHOT: usize = 0x30_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// u16 length, payload.
    Short,
    /// u32 length, payload.
    Long,
    /// u16 object index, u32 length, payload.
    Indexed,
    /// Two u16-length strings; only tag 0x304.
    StringPair,
}

/// Returns the record framing used for snapshot `tag`, or `None` for unknown tags.
// Loader 0x140069fd0 reads the same layout emitted by the writer.
pub fn framing(tag: u16) -> Option<Framing> {
    Some(match tag {
        0x100..=0x10b | 0x112..=0x115 | 0x200..=0x203 | 0x240 | 0x241 | 0x248 | 0x300 => {
            Framing::Short
        }
        0x242
        | 0x243
        | 0x280..=0x283
        | 0x310
        | 0x318
        | 0x540
        | 0x600
        | 0x610
        | 0x620
        | 0x630
        | 0x6e0
        | 0x880..=0x883
        | 0x900
        | 0xa00
        | 0xa01
        | 0xa04
        | 0xa08
        | 0xa09 => Framing::Long,
        0x380 | 0x400 | 0x6a0 | 0x700 | 0x800 | 0x8c0 | 0x8c8 | 0x8e8 | 0xa02 | 0xa03 | 0xa05
        | 0xa06 | 0xa07 => Framing::Indexed,
        0x304 => Framing::StringPair,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRecord {
    pub offset: usize,
    pub tag: u16,
    pub index: Option<u16>,
    /// Payload after the length field; for StringPair, both length-prefixed strings.
    pub body: Range<usize>,
}

fn take(bytes: &[u8], at: &mut usize, n: usize) -> Result<Range<usize>, FormatError> {
    let end = at
        .checked_add(n)
        .filter(|&end| end <= bytes.len())
        .ok_or(FormatError("snapshot record exceeds stream"))?;
    let range = *at..end;
    *at = end;
    Ok(range)
}
fn word(bytes: &[u8], at: &mut usize) -> Result<u16, FormatError> {
    let r = take(bytes, at, 2)?;
    Ok(u16::from_le_bytes(bytes[r].try_into().expect("two bytes")))
}
fn dword(bytes: &[u8], at: &mut usize) -> Result<u32, FormatError> {
    let r = take(bytes, at, 4)?;
    Ok(u32::from_le_bytes(bytes[r].try_into().expect("four bytes")))
}

/// Walks a decoded CSV2 section 0 without interpreting payloads.
/// Unknown tags fail: the original loader would silently stop restoring at them.
pub fn parse_records(bytes: &[u8]) -> Result<Vec<SnapshotRecord>, FormatError> {
    if bytes.len() > MAX_SNAPSHOT {
        return Err(FormatError("snapshot exceeds original 3 MiB buffer"));
    }
    let mut records = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let offset = at;
        let tag = word(bytes, &mut at)?;
        let mut index = None;
        let body = match framing(tag).ok_or(FormatError("unknown snapshot record tag"))? {
            Framing::Short => {
                let n = word(bytes, &mut at)?;
                take(bytes, &mut at, n.into())?
            }
            Framing::Long => {
                let n = dword(bytes, &mut at)?;
                take(bytes, &mut at, n as usize)?
            }
            Framing::Indexed => {
                index = Some(word(bytes, &mut at)?);
                let n = dword(bytes, &mut at)?;
                take(bytes, &mut at, n as usize)?
            }
            Framing::StringPair => {
                let start = at;
                for _ in 0..2 {
                    let n = word(bytes, &mut at)?;
                    take(bytes, &mut at, n.into())?;
                }
                start..at
            }
        };
        records.push(SnapshotRecord {
            offset,
            tag,
            index,
            body,
        });
    }
    Ok(records)
}

/// Captured gameplay snapshot payload ready to be written into a save slot.
///
/// Holds the prepared 600-byte save header, the encoded snapshot record stream (section 0),
/// and the main script memory image (section 2).
// Engine snapshot buffer +11176, prepared CSV2 header +11204, main script memory image +16592.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedSave {
    pub header: [u8; crate::format::save::HEADER_SIZE],
    pub snapshot: Vec<u8>,
    pub script_image: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SaveImage {
    /// No snapshot has been captured; save slot writes return without writing.
    // Original buffer pointer is null.
    #[default]
    Absent,
    /// A snapshot capture point occurred while snapshot building was disabled by policy.
    ///
    /// Save writers fail explicitly rather than emitting a fabricated snapshot.
    Unavailable { script: Vec<u8>, pc: usize },
    /// A complete snapshot captured during execution or loaded from a save slot.
    // Built at 0x2080/0x22b2 or loaded from a slot.
    Captured(Box<CapturedSave>),
}

impl SaveImage {
    pub(crate) fn handle_unavailable(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        // Validate/apply the only fallible live-state change before completing the
        // verified no-argument command. Completion advances PC and resets repeat.
        call.vm
            .state_mut()
            .set_bit(0, false)
            .map_err(|why| error(pc, 0x22b2, why))?;
        call.complete(0x4000)?;
        *self = Self::Unavailable {
            script: call.vm.current_name().to_vec(),
            pc: call.vm.pc(),
        };
        Ok(())
    }

    /// Applies the snapshot command's live VM side effect (clearing bit `0`) without building a snapshot image.
    ///
    /// Marks the capture slot as [`SaveImage::Unavailable`].
    // Applies 0x140069270's only VM-visible effect: bit 0 is set in the captured copy then cleared live.
    pub fn capture_unavailable(&mut self, vm: &mut Machine) -> Result<(), &'static str> {
        vm.state_mut().set_bit(0, false)?;
        *self = Self::Unavailable {
            script: vm.current_name().to_vec(),
            pc: vm.pc(),
        };
        Ok(())
    }
}

/// Script-defined save title appended to save labels and stored in snapshot record `0x100`.
// Engine +11840; constructor 0x140016e20 starts it empty, 0x2162 replaces it.
#[derive(Debug, Default)]
pub struct SaveTitle(Vec<u8>);

impl SaveTitle {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
    // Record 0x100.
    pub(crate) fn restore(&mut self, title: Vec<u8>) {
        self.0 = title;
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let pc = call.pc;
        let raw = call.argument(4, "title")?;
        let title = call.vm.resolve_string(raw)?;
        if title.len() >= 128 {
            // The original skips the copy and sets +12056 bit 8, which is not modeled.
            return Err(error(
                pc,
                0x2162,
                "save title of 128+ bytes sets an unmodeled flag",
            ));
        }
        call.complete(0x4004)?;
        self.0 = title;
        Ok(())
    }
}

/// Three optional metadata words stored at save header offsets `528`, `532`, and `536`.
///
/// Returned to save-menu queries and populated on save load (CMVS clears the word at offset `532`
/// to `0` on load; CVNS restores all three); values remain `None` until set by scripts or restored
/// from a save.
// Engine +11828/+11832/+11836; load 0x140081960, query 0x22bd (0x14007cf10), setters 0x22b9/0x22ba.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SaveInfo([Option<u32>; 3]);

impl SaveInfo {
    pub fn values(&self) -> [Option<u32>; 3] {
        self.0
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let command = call.command;
        let first = call.argument(4, "first word")?;
        if command == 0x2b9 {
            call.complete(0x4004)?;
            self.0[0] = Some(first);
        } else {
            let second = call.argument(8, "second word")?;
            call.complete(0x4008)?;
            self.0[1] = Some(first);
            self.0[2] = Some(second);
        }
        Ok(())
    }
    /// Loader 0x140081960: header 528/532/536, then +11832 cleared.
    pub(crate) fn restore(&mut self, words: [u32; 3]) {
        self.0 = words.map(Some);
    }
}
