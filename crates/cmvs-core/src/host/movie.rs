//! Full-screen and scene-bound movie playback.
//!
//! [`MovieHost`] combines container access, frame timing, and scene-player state.
//! [`MovieSource`] supplies files and decoded CMV frames; MGV playback requires a
//! [`DecoderFactory`](crate::format::mgv::DecoderFactory). Audio output is provided separately
//! through [`crate::host::audio::AudioBackend`].

// Full-screen players use `cmv_player`/`mgv_player`; scene segments use `playback`.
// Engine +4480 holds three scene players. 0x2308 creates a stopped CMV6/CMV9 player
// and initializes its scene image; 0x230a destroys the player but retains the image.
// 0x2309 starts default-mode segments; 0x231a queries activity; 0x230b/0x230c resume/pause.
// Reviewed legacy variants add segment/frame queries, seek, queued segments, modes 0/10,
// and a stop frame. NATSUUTA additionally supports clock-driven mode 15.
use crate::host::filesystem::{File, HostFs, resolve_under_with_fs};
use crate::{
    format::cmv::CmvIndex, host::audio::MovieAudioClock, vm::bytecode::DecodeError,
    vm::dispatch::Call, vm::evaluate::error,
};
use std::{error::Error, io, path::Path, sync::Arc};

pub const MOVIE_SLOTS: usize = 3;
mod cmv_player;
mod mgv_player;
mod playback;
mod prefetch;

pub use cmv_player::Movie;
use mgv_player::MgvMovie;
pub use playback::{MOVIE_SEGMENTS, MoviePlayback, MovieSegment};

/// The game-relative path the soundtrack request names and the parsed container.
pub type OpenedMovie = (Vec<u8>, CmvIndex);
pub type OpenedMovieStream = (OpenedMovie, Option<Box<dyn crate::format::mgv::ReadSeek>>);
pub type OpenedMgv = (
    Vec<u8>,
    crate::format::mgv::MgvIndex,
    Box<dyn crate::format::mgv::ReadSeek>,
);
type OpenedMovieFile = (Vec<u8>, File);

struct CmvReader(Box<dyn crate::format::mgv::ReadSeek>);
impl std::fmt::Debug for CmvReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CmvReader(..)")
    }
}

/// Opens movies by the name scripts pass to 0x20c0.
pub trait MovieSource {
    fn open_mgv(
        &mut self,
        _name: &[u8],
    ) -> Result<Option<OpenedMgv>, Box<dyn Error + Send + Sync>> {
        Err("MGV source unavailable".into())
    }
    /// Opens a CMV container by name, returning `Ok(None)` when the file does not exist.
    // 0x1400379f0 fails quietly when the file is absent.
    fn open(&mut self, name: &[u8]) -> Result<Option<OpenedMovie>, Box<dyn Error + Send + Sync>>;
    /// Opens a CMV container and optionally retains its reader handle across frames so
    /// filesystem-backed sources do not re-resolve and re-open the file per video tick.
    fn open_stream(
        &mut self,
        name: &[u8],
    ) -> Result<Option<OpenedMovieStream>, Box<dyn Error + Send + Sync>> {
        Ok(self.open(name)?.map(|opened| (opened, None)))
    }
    fn frame(
        &mut self,
        _path: &[u8],
        _index: &CmvIndex,
        _frame: u32,
    ) -> Result<crate::render::raster::RgbaImage, Box<dyn Error + Send + Sync>> {
        Err("movie frame source unavailable".into())
    }
}

/// [`MovieSource`] resolving movie files under the game root joined with a registered video directory.
///
/// [`Self::directory`] is `Option` so callers can construct the source before registration, but
/// [`MovieSource::open`], [`MovieSource::open_stream`], and [`MovieSource::open_mgv`] return `Err`
/// when `directory` is `None` rather than falling back to `root`.
// Engine +4832 = root + 0x2015 video directory entry.
pub struct DirectoryMovies<'a> {
    pub root: &'a Path,
    pub directory: Option<&'a [u8]>,
    fs: &'a dyn HostFs,
}

impl<'a> DirectoryMovies<'a> {
    /// Bind a movie directory using `fs`.
    pub fn with_fs(root: &'a Path, directory: Option<&'a [u8]>, fs: &'a dyn HostFs) -> Self {
        Self {
            root,
            directory,
            fs,
        }
    }

    /// Bind a movie directory using [`StdFs`](crate::host::filesystem::StdFs).
    #[cfg(feature = "std-fs")]
    pub fn new(root: &'a Path, directory: Option<&'a [u8]>) -> Self {
        Self::with_fs(root, directory, &crate::host::filesystem::StdFs)
    }
}

impl MovieSource for DirectoryMovies<'_> {
    fn open_mgv(&mut self, name: &[u8]) -> Result<Option<OpenedMgv>, Box<dyn Error + Send + Sync>> {
        let Some((path, mut file)) = self.open_file(name)? else {
            return Ok(None);
        };
        let index = crate::format::mgv::MgvIndex::read_io(&mut file)?;
        Ok(Some((path, index, Box::new(file))))
    }
    fn frame(
        &mut self,
        path: &[u8],
        index: &CmvIndex,
        frame: u32,
    ) -> Result<crate::render::raster::RgbaImage, Box<dyn Error + Send + Sync>> {
        let resolved = resolve_under_with_fs(self.fs, self.root, path)?;
        index.decode_frame(&mut self.fs.open_read(&resolved)?, frame)
    }
    fn open(&mut self, name: &[u8]) -> Result<Option<OpenedMovie>, Box<dyn Error + Send + Sync>> {
        let Some((path, mut file)) = self.open_file(name)? else {
            return Ok(None);
        };
        Ok(Some((path, CmvIndex::read_io(&mut file)?)))
    }
    fn open_stream(
        &mut self,
        name: &[u8],
    ) -> Result<Option<OpenedMovieStream>, Box<dyn Error + Send + Sync>> {
        let Some((path, mut file)) = self.open_file(name)? else {
            return Ok(None);
        };
        let index = CmvIndex::read_io(&mut file)?;
        Ok(Some(((path, index), Some(Box::new(file)))))
    }
}
impl DirectoryMovies<'_> {
    fn open_file(
        &self,
        name: &[u8],
    ) -> Result<Option<OpenedMovieFile>, Box<dyn Error + Send + Sync>> {
        let directory = self
            .directory
            .ok_or("movie directory 0x2015 was not registered")?;
        let mut relative = directory.to_vec();
        relative.extend_from_slice(name);
        let path = match resolve_under_with_fs(self.fs, self.root, &relative) {
            Ok(path) => path,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let file = match self.fs.open_read(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some((relative, file)))
    }
}

/// Scene-embedded movie player bound to a scene object slot (initially stopped).
// Original scene player: 0x1400383c0 / 0x1400390b0.
#[derive(Debug)]
pub struct SceneMovie {
    pub object_slot: u8,
    pub name: Vec<u8>,
    pub frame: u32,
    /// Shared with the prefetch worker, like `data` and `base`.
    pub index: Arc<SceneMovieIndex>,
    data: Arc<Vec<u8>>,
    base: Option<crate::render::raster::RgbaImage>,
    pub playback: MoviePlayback,
    load_mode: u32,
    /// Unique within the process: frames prefetched for another player are never used.
    id: u64,
}

/// Container-specific scene frame decoding; timing and object ownership are shared.
#[derive(Debug)]
pub enum SceneMovieIndex {
    Cmv6(CmvIndex),
    /// 32-bit JBPE frames with an alpha channel.
    // 0x1400390b0 type 4.
    Cmv8(CmvIndex),
    Cmv9(crate::format::cmv9::Cmv9Index),
}
impl SceneMovieIndex {
    pub fn max_sequence(&self) -> u32 {
        match self {
            Self::Cmv6(index) | Self::Cmv8(index) => index.header.max_sequence,
            Self::Cmv9(index) => index.max_sequence,
        }
    }
    pub fn rate(&self) -> u32 {
        match self {
            Self::Cmv6(index) | Self::Cmv8(index) => index.header.rate,
            Self::Cmv9(index) => index.rate,
        }
    }
    pub fn rate_time(&self) -> u32 {
        match self {
            Self::Cmv6(index) | Self::Cmv8(index) => index.header.rate_time,
            Self::Cmv9(index) => index.rate_time,
        }
    }
    fn decode_with_threads(
        &self,
        data: &[u8],
        frame: u32,
        base: Option<&crate::render::raster::RgbaImage>,
        threads: crate::host::image::DecodeThreads,
    ) -> Result<crate::render::raster::RgbaImage, Box<dyn Error + Send + Sync>> {
        match self {
            Self::Cmv6(index) | Self::Cmv8(index) => {
                index.decode_frame_with_threads(&mut io::Cursor::new(data), frame, threads)
            }
            Self::Cmv9(index) => Ok(index.decode_with_base_threads(
                data,
                frame,
                base.ok_or("CMV9 scene base image unavailable")?,
                threads,
            )?),
        }
        .map(crate::render::raster::RgbaImage::into_frame)
    }
    fn decode(
        &self,
        data: &[u8],
        frame: u32,
        base: Option<&crate::render::raster::RgbaImage>,
    ) -> Result<crate::render::raster::RgbaImage, Box<dyn Error + Send + Sync>> {
        self.decode_with_threads(
            data,
            frame,
            base,
            crate::host::image::DecodeThreads::default(),
        )
    }
}
impl SceneMovieIndex {
    /// The bound object's image: a surface, with alpha for type 4 (CMV8) as 0x14003c020's
    /// fifth argument gives it. `name` tags the binding in Rust only.
    fn frame_image(
        &self,
        name: &[u8],
        pixels: crate::render::raster::RgbaImage,
    ) -> crate::render::scene::ObjectImage {
        crate::render::scene::ObjectImage {
            filter: None,
            name: name.to_vec(),
            pixels,
            alpha: matches!(self, Self::Cmv8(_)),
            surface: true,
        }
    }
}
impl SceneMovie {
    pub fn encoded(&self) -> &[u8] {
        &self.data
    }
    fn new(
        object_slot: u8,
        name: Vec<u8>,
        frame: u32,
        (index, base): (SceneMovieIndex, Option<crate::render::raster::RgbaImage>),
        data: Vec<u8>,
        playback: MoviePlayback,
        load_mode: u32,
    ) -> Self {
        Self::from_shared(
            object_slot,
            name,
            frame,
            Arc::new(index),
            base,
            Arc::new(data),
            playback,
            load_mode,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn from_shared(
        object_slot: u8,
        name: Vec<u8>,
        frame: u32,
        index: Arc<SceneMovieIndex>,
        base: Option<crate::render::raster::RgbaImage>,
        data: Arc<Vec<u8>>,
        playback: MoviePlayback,
        load_mode: u32,
    ) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self {
            object_slot,
            name,
            frame,
            index,
            data,
            base,
            playback,
            load_mode,
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
    /// Frame `frame`, from the prefetch worker when it was asked for exactly that frame.
    fn decode(
        &self,
        prefetch: Option<&mut prefetch::ScenePrefetch>,
        frame: u32,
    ) -> Result<crate::render::raster::RgbaImage, Box<dyn Error + Send + Sync>> {
        if let Some(result) = prefetch.and_then(|p| p.take(self.id, frame)) {
            return result;
        }
        self.index.decode(&self.data, frame, self.base.as_ref())
    }
    /// Asks the worker for the frame playback most likely shows next.
    fn prefetch_next(&self, prefetch: Option<&mut prefetch::ScenePrefetch>) {
        let Some(prefetch) = prefetch else {
            return;
        };
        if let Some(next) = self
            .playback
            .predicted_next(self.frame, self.index.max_sequence())
        {
            prefetch.request(self.id, next, &self.index, &self.data, &self.base);
        } else {
            prefetch.cancel(self.id);
        }
    }
}

/// 0x1400390b0's container setup, shared by 0x2308 and the loader.
fn open_scene(
    data: &[u8],
) -> Result<(SceneMovieIndex, Option<crate::render::raster::RgbaImage>), Box<dyn Error + Send + Sync>>
{
    open_scene_with_threads(data, crate::host::image::DecodeThreads::default())
}

fn open_scene_with_threads(
    data: &[u8],
    threads: crate::host::image::DecodeThreads,
) -> Result<(SceneMovieIndex, Option<crate::render::raster::RgbaImage>), Box<dyn Error + Send + Sync>>
{
    if matches!(data.get(..4), Some(b"CMV6" | b"CMV8")) {
        let index = CmvIndex::read_scene(&mut io::Cursor::new(data))?;
        // 0x140039c90 loads a nonempty final audio entry when +40 != 0;
        // 0x1400390b0 hands it to device channel slot+2. Do not drop audio.
        if index.header.audio_flag != 0
            && index
                .entries
                .last()
                .is_some_and(|entry| entry.stored_size != 0)
        {
            return Err("CMV6/CMV8 scene movie soundtrack is not implemented".into());
        }
        Ok(if index.alpha {
            (SceneMovieIndex::Cmv8(index), None)
        } else {
            (SceneMovieIndex::Cmv6(index), None)
        })
    } else {
        let index = crate::format::cmv9::Cmv9Index::parse(data)?;
        let base = index.decode_base_with_threads(data, threads)?;
        Ok((SceneMovieIndex::Cmv9(index), Some(base)))
    }
}

fn open_scene_with_first_frame(
    data: &[u8],
    frame: u32,
    threads: crate::host::image::DecodeThreads,
) -> Result<
    (
        SceneMovieIndex,
        Option<crate::render::raster::RgbaImage>,
        crate::render::raster::RgbaImage,
    ),
    Box<dyn Error + Send + Sync>,
> {
    if matches!(data.get(..4), Some(b"CMV6" | b"CMV8")) {
        let (index, base) = open_scene_with_threads(data, threads)?;
        let pixels = index.decode_with_threads(data, frame, base.as_ref(), threads)?;
        Ok((index, base, pixels))
    } else {
        let index = crate::format::cmv9::Cmv9Index::parse(data)?;
        let (base, first) = index.decode_base_and_frame_threads(data, frame, threads)?;
        Ok((SceneMovieIndex::Cmv9(index), Some(base), first.into_frame()))
    }
}

#[derive(Debug, Clone)]
struct CachedScene {
    data: Arc<Vec<u8>>,
    index: Arc<SceneMovieIndex>,
    base: Option<crate::render::raster::RgbaImage>,
    initial: Option<(u32, crate::render::raster::RgbaImage)>,
    bytes: usize,
}

/// Bounded LRU of decoded scene-movie containers (data + index + CMV9 base + initial frame)
/// keyed by immutable archive entry identity so repeated `0x2308` loads skip CPZ decryption
/// and JBPD static-base decoding.
#[derive(Debug, Default)]
struct SceneCache {
    entries: std::collections::VecDeque<(crate::host::resources::ArchiveEntryKey, CachedScene)>,
    bytes: usize,
    limit: usize,
}

impl SceneCache {
    fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
        self.evict_to(limit);
    }
    fn evict_to(&mut self, target: usize) {
        while self.bytes > target {
            let (_, old) = self.entries.pop_back().expect("bytes imply entries");
            self.bytes -= old.bytes;
        }
    }
    fn get(&mut self, key: crate::host::resources::ArchiveEntryKey) -> Option<CachedScene> {
        let pos = self.entries.iter().position(|(k, _)| *k == key)?;
        let entry = self.entries.remove(pos).expect("found above");
        let cached = entry.1.clone();
        self.entries.push_front(entry);
        Some(cached)
    }
    fn insert(&mut self, key: crate::host::resources::ArchiveEntryKey, scene: CachedScene) {
        if scene.bytes > self.limit {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            let (_, old) = self.entries.remove(pos).expect("found above");
            self.bytes -= old.bytes;
        }
        self.evict_to(self.limit - scene.bytes);
        self.bytes += scene.bytes;
        self.entries.push_front((key, scene));
    }
}

/// Record 0x8e8 body (0x140038420): u16 version 4, +268 player slot, +272 object slot,
/// the 64-byte name at +300, the 208-byte playback block +60..+268 (current and pending
/// segment, active, paused, sixteen looping/start/end segments), +280 frame, then +48,
/// +52 (load mode) and +56.
const SCENE_RECORD: usize = 298;
/// 0x2308 passes load mode 2; the reader reads 3 as 2.
const SCENE_MODE: u32 = 2;

#[derive(Debug, Default)]
pub struct MovieHost {
    /// The constructor (0x140014fc2..0x140014fd0) stores null in all three pointers.
    slots: [Option<SceneMovie>; MOVIE_SLOTS],
    player: Option<Movie>,
    cmv_reader: Option<CmvReader>,
    cmv_prefetch: Option<prefetch::CmvPrefetch>,
    player_modal: bool,
    mgv_player: Option<MgvMovie>,
    mgv_factory: Option<Box<dyn crate::format::mgv::DecoderFactory>>,
    decode_frames: bool,
    scene_clock: u32,
    /// Scene playback mode 15 (HAROUSE 0x420470 / NATSUUTA 0x422fc0); other builds keep refusing it.
    clock_mode: bool,
    /// Decodes scene frames ahead on a worker thread once a host enables it.
    prefetch: Option<prefetch::ScenePrefetch>,
    /// Bounded cache of opened scene movies to avoid repeated CPZ decryption and JBPD decode.
    scene_cache: SceneCache,
    /// Extra threads for cold CMV9 static-base / initial-frame JBPD decoding.
    decode_threads: crate::host::image::DecodeThreads,
}

impl MovieHost {
    /// A host for the selected build: clock-driven mode 15 is enabled for independently
    /// inspected builds (HAROUSE 0x420470 / 0x420710, NATSUUTA 0x422fc0 / 0x423260).
    pub(crate) fn for_profile(profile: &crate::profile::EngineProfile) -> Self {
        Self {
            clock_mode: matches!(
                profile.inspected_build(),
                Some(
                    crate::profile::InspectedBuild::Cmvs20080719
                        | crate::profile::InspectedBuild::Cmvs20100314
                )
            ),
            ..Self::default()
        }
    }
    pub(crate) fn saved_scene_players_with_layout(
        &self,
        layout: crate::format::snapshot::SnapshotLayout,
    ) -> Vec<(u16, Vec<u8>)> {
        let mut records = self.saved_scene_players();
        if layout == crate::format::snapshot::SnapshotLayout::TextV1SceneV1 {
            // 0x41f1a0: v2 omits v4's three trailing control/mode words.
            for (_, body) in &mut records {
                body[..2].copy_from_slice(&2u16.to_le_bytes());
                body.truncate(286);
            }
        }
        records
    }

    pub(crate) fn load_scene_players_with_layout(
        &self,
        records: &[(u16, &[u8])],
        objects: &mut std::collections::BTreeMap<u8, crate::render::scene::SceneObject>,
        source: &mut dyn crate::host::resources::ResourceSource,
        layout: crate::format::snapshot::SnapshotLayout,
    ) -> Result<[Option<SceneMovie>; MOVIE_SLOTS], Box<dyn Error + Send + Sync>> {
        if layout != crate::format::snapshot::SnapshotLayout::TextV1SceneV1 {
            return self.load_scene_players(records, objects, source);
        }
        let mut converted = Vec::new();
        for &(slot, body) in records {
            if body.len() != 286 || body[..2] != [2, 0] {
                return Err("unsupported scene movie v2 record".into());
            }
            let mut bytes = body.to_vec();
            bytes[..2].copy_from_slice(&4u16.to_le_bytes());
            for word in [0, SCENE_MODE, 0] {
                bytes.extend(word.to_le_bytes());
            }
            converted.push((slot, bytes));
        }
        let records: Vec<_> = converted.iter().map(|(s, b)| (*s, b.as_slice())).collect();
        self.load_scene_players(&records, objects, source)
    }

    pub fn set_mgv_factory(&mut self, factory: Box<dyn crate::format::mgv::DecoderFactory>) {
        self.mgv_factory = Some(factory);
    }
    /// Decodes the next scene-movie frame on a worker thread while the current one is
    /// shown; `on_thread_start` runs first on that thread (e.g. to pick a CPU core).
    /// Frames are identical to synchronous decoding. Hosts without threads never call it.
    pub fn set_scene_prefetch(&mut self, on_thread_start: fn()) {
        self.prefetch = Some(prefetch::ScenePrefetch::new(on_thread_start));
    }
    /// Set the opened scene-movie cache budget in bytes (`0` disables it).
    pub fn set_scene_cache_limit(&mut self, bytes: usize) {
        self.scene_cache.set_limit(bytes);
    }
    /// Configure extra threads for synchronous CMV9 decoding.
    pub fn set_decode_threads(&mut self, threads: crate::host::image::DecodeThreads) {
        self.decode_threads = threads;
    }
    pub fn has_player(&self) -> bool {
        self.player.is_some() || self.mgv_player.is_some()
    }
    /// Whether CVNS modal `0x20c0` movie playback is currently holding the VM.
    pub fn has_cvns_modal_player(&self) -> bool {
        self.player.is_some() && self.player_modal
    }
    pub fn player_image(&self) -> Option<&crate::render::raster::RgbaImage> {
        self.mgv_player
            .as_ref()
            .map(|m| &m.image)
            .or_else(|| self.player.as_ref().and_then(|m| m.image.as_ref()))
    }
    /// Full-screen timing-only mode is the default; desktop enables decoding.
    /// Scene-slot creation always decodes its initial image before committing.
    pub fn set_decode_frames(&mut self, enabled: bool) {
        self.decode_frames = enabled;
    }
    /// Decode before committing the new frame/time. Errors preserve the prior player.
    pub fn advance_decoded(
        &mut self,
        delta_ms: u32,
        source: &mut dyn MovieSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.advance_with_clock(delta_ms, None, source)
    }
    /// An available soundtrack clock supplies absolute time and signals the end of playback.
    /// Silent CVNS movies use the elapsed frame time.
    pub fn advance_with_clock(
        &mut self,
        delta_ms: u32,
        clock: Option<MovieAudioClock>,
        source: &mut dyn MovieSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.advance_mgv(delta_ms, clock)?;
        self.advance_cmv_with_clock(delta_ms, clock, source)
    }
    pub fn occupied(&self, slot: usize) -> bool {
        self.slots.get(slot).is_some_and(Option::is_some)
    }
    pub fn player(&self) -> Option<&Movie> {
        self.player.as_ref()
    }
    pub fn scene_player(&self, slot: usize) -> Option<&SceneMovie> {
        self.slots.get(slot).and_then(Option::as_ref)
    }

    /// 0x2308 / 0x14007ef20: SP-4 player, SP-8 object, SP-12 name, SP-20 initial frame.
    /// SP-16 is not read; return 0x4014 without writing a system result. Decode before
    /// committing so an I/O/format error retains the pending command and old objects.
    /// 0x230e additionally consumes SP-24 as the load mode and returns 0x4018.
    /// Archive modes 2/3 are supported; loose-file modes 0/1 stay explicit barriers.
    pub(crate) fn handle_create_scene(
        &mut self,
        call: &mut Call<'_>,
        scene: &mut crate::render::scene::SceneHost,
        source: &mut dyn crate::host::resources::ResourceSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let pc = call.pc;
        let op = call.command + 0x2000;
        let fail = |why| error(pc, op, why);
        let (slot, object, name, frame) = (
            call.argument(4, "player slot")?,
            call.argument(8, "object slot")?,
            call.argument(12, "movie name")?,
            call.argument(20, "initial frame")?,
        );
        let name = call.vm.resolve_string(name)?;
        call.ignore_argument(16, "unused load parameter")?;
        let load_mode = if call.command == 0x30e {
            call.argument(24, "movie load mode")?
        } else {
            SCENE_MODE
        };
        // MIRANOSU 0x1400328a0: 2/3 read the registered archive; 0/1 open a loose
        // filename instead. Streaming mode 3 is decoded from bounded resident bytes.
        if !matches!(load_mode, 2 | 3) {
            return Err(fail("loose-file scene movie load modes are not implemented").into());
        }
        if slot as usize >= MOVIE_SLOTS {
            return Err(fail("movie slot outside 0..2 sets an unmodeled flag").into());
        }
        let object_slot =
            u8::try_from(object).map_err(|_| fail("scene movie object outside 0..255"))?;
        if name.len() >= 64 || name.contains(&0) {
            return Err(fail("scene movie name exceeds the 63-byte research limit").into());
        }
        if self.slots.iter().enumerate().any(|(i, p)| {
            i != slot as usize && p.as_ref().is_some_and(|p| p.object_slot == object_slot)
        }) {
            return Err(
                fail("replacing an object bound to another movie player is not modeled").into(),
            );
        }
        let located = if self.scene_cache.limit > 0 {
            source.locate(&name)?
        } else {
            None
        };
        let (data, index, base, pixels) = if let Some(key) = located
            && let Some(cached) = self.scene_cache.get(key)
        {
            let pixels = match &cached.initial {
                Some((cached_frame, img)) if *cached_frame == frame => img.clone(),
                _ => cached.index.decode_with_threads(
                    &cached.data,
                    frame,
                    cached.base.as_ref(),
                    self.decode_threads,
                )?,
            };
            (cached.data, cached.index, cached.base, pixels)
        } else {
            let read = source
                .read_with_key(&name)?
                .ok_or_else(|| fail("missing scene movie leaves an unmodeled failed player"))?;
            let data = read.bytes;
            if data.len() > crate::MAX_PAYLOAD {
                return Err(fail("scene movie exceeds research limit").into());
            }
            let (index, base, pixels) =
                open_scene_with_first_frame(&data, frame, self.decode_threads)?;
            let data = Arc::new(data);
            let index = Arc::new(index);
            if self.scene_cache.limit > 0
                && let Some(key) = read.key
            {
                let index_bytes = match &*index {
                    SceneMovieIndex::Cmv6(i) | SceneMovieIndex::Cmv8(i) => {
                        i.entries.capacity() * size_of::<crate::format::cmv::CmvEntry>()
                    }
                    SceneMovieIndex::Cmv9(i) => i.index_bytes(),
                };
                let bytes = data.capacity()
                    + index_bytes
                    + pixels.storage_budget()
                    + base
                        .as_ref()
                        .map_or(0, crate::render::raster::RgbaImage::storage_budget);
                self.scene_cache.insert(
                    key,
                    CachedScene {
                        data: Arc::clone(&data),
                        index: Arc::clone(&index),
                        base: base.clone(),
                        initial: Some((frame, pixels.clone())),
                        bytes,
                    },
                );
            }
            (data, index, base, pixels)
        };
        let playback = MoviePlayback::new(frame, index.max_sequence() - 1);
        let mut draw = crate::render::scene::DrawState::default();
        draw.words[4] = pixels.width();
        draw.words[5] = pixels.height();
        let object = crate::render::scene::SceneObject {
            image: Some(index.frame_image(&name, pixels)),
            draw: Some(draw),
            ..crate::render::scene::SceneObject::default()
        };
        call.complete(if call.command == 0x30e {
            0x4018
        } else {
            0x4014
        })?;
        scene.replace_movie_object(object_slot, object);
        if let Some(old) = &self.slots[slot as usize]
            && let Some(prefetch) = &mut self.prefetch
        {
            prefetch.cancel(old.id);
        }
        self.slots[slot as usize] = Some(SceneMovie::from_shared(
            object_slot,
            name,
            frame,
            index,
            base,
            data,
            playback,
            load_mode,
        ));
        Ok(())
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        let slot = call.argument(4, "player slot")? as usize;
        if slot >= MOVIE_SLOTS {
            return Err(error(
                pc,
                op,
                "movie slot outside 0..2 sets an unmodeled flag",
            ));
        }
        call.complete(0x4004)?;
        if command == 0x30a {
            if let Some(old) = self.slots[slot].take()
                && let Some(prefetch) = &mut self.prefetch
            {
                prefetch.cancel(old.id);
            }
        } else if matches!(command, 0x30b | 0x30c) {
            if let Some(movie) = &mut self.slots[slot] {
                if command == 0x30b {
                    if movie.playback.active {
                        movie.playback.last_tick = self.scene_clock;
                        movie.playback.elapsed = 0;
                    }
                    movie.playback.paused = false;
                } else {
                    movie.playback.paused = true;
                    if let Some(prefetch) = &mut self.prefetch {
                        prefetch.cancel(movie.id);
                    }
                }
            }
        } else if command == 0x31e {
            // MIRANOSU 0x140072ee0 -> 0x1400310b0: empty slots return zero.
            let frame = self.slots[slot].as_ref().map_or(0, |movie| movie.frame);
            call.vm
                .state_mut()
                .set_system_integer(0, frame)
                .expect("slot 0 exists");
        } else {
            let active = self.slots[slot].as_ref().is_some_and(|m| m.playback.active);
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(active))
                .expect("slot 0 exists");
        }
        Ok(())
    }
}

/// The parts of record 0x8e8 Rust models. Mode/stop-frame fields are encoded faithfully;
/// restore admits only NATSUUTA's mode 15 and refuses other nonzero values.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SceneRecord {
    slot: u16,
    object_slot: u8,
    name: Vec<u8>,
    frame: u32,
    playback: MoviePlayback,
    load_mode: u32,
}
impl SceneRecord {
    fn encode(&self) -> Vec<u8> {
        let p = &self.playback;
        let mut body = 4u16.to_le_bytes().to_vec();
        body.extend(u32::from(self.slot).to_le_bytes());
        body.extend(u32::from(self.object_slot).to_le_bytes());
        let mut name = [0u8; 64];
        name[..self.name.len()].copy_from_slice(&self.name);
        body.extend(name);
        let head = [
            p.current as u32,
            p.pending.map_or(u32::MAX, |n| n as u32),
            u32::from(p.active),
            u32::from(p.paused),
        ];
        let segments = p
            .segments
            .iter()
            .flat_map(|s| [u32::from(s.looping), s.start, s.end]);
        for word in head.into_iter().chain(segments).chain([
            self.frame,
            p.mode,
            self.load_mode,
            p.stop_frame,
        ]) {
            body.extend(word.to_le_bytes());
        }
        body
    }
    /// The playback clock restarts at `now` with no elapsed time, as the reader sets it.
    /// `clock_mode` admits mode 15 on independently inspected builds (HAROUSE 0x420710 /
    /// NATSUUTA 0x423260), reopening the movie at frame 0 instead of the saved frame.
    fn decode(slot: u16, body: &[u8], now: u32, clock_mode: bool) -> Result<Self, &'static str> {
        if body.len() != SCENE_RECORD || body[..2] != [4, 0] {
            return Err("unsupported scene movie record");
        }
        let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
        if slot as usize >= MOVIE_SLOTS || word(2) != u32::from(slot) {
            return Err("scene movie record names another player slot");
        }
        let mode = word(286);
        if !(mode == 0 || mode == 15 && clock_mode) || !matches!(word(290), 2 | 3) || word(294) != 0
        {
            return Err("scene movie load mode or control fields are not implemented");
        }
        let object_slot = u8::try_from(word(6)).map_err(|_| "scene movie object outside 0..255")?;
        let name = &body[10..74];
        let end = name
            .iter()
            .position(|&b| b == 0)
            .ok_or("scene movie name lacks its NUL")?;
        let flag = |at: usize| match word(at) {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("scene movie flag is not 0 or 1"),
        };
        let (current, pending) = (word(74) as usize, word(78));
        if current >= MOVIE_SEGMENTS || pending != u32::MAX && pending as usize >= MOVIE_SEGMENTS {
            return Err("scene movie segment outside 0..15");
        }
        let mut segments = [MovieSegment::default(); MOVIE_SEGMENTS];
        for (i, segment) in segments.iter_mut().enumerate() {
            let at = 90 + 12 * i;
            *segment = MovieSegment {
                looping: word(at) != 0,
                start: word(at + 4),
                end: word(at + 8),
            };
        }
        Ok(Self {
            slot,
            object_slot,
            name: name[..end].to_vec(),
            frame: if mode == 15 { 0 } else { word(282) },
            load_mode: SCENE_MODE, // The native reader reopens streaming mode 3 as mode 2.
            playback: MoviePlayback {
                mode,
                stop_frame: 0,
                segments,
                current,
                pending: (pending != u32::MAX).then_some(pending as usize),
                active: flag(82)?,
                paused: flag(86)?,
                elapsed: 0,
                last_tick: now,
            },
        })
    }
}

impl MovieHost {
    /// Records 0x8e8 for the +4480 scene players; the +4472 player is never saved.
    pub(crate) fn saved_scene_players(&self) -> Vec<(u16, Vec<u8>)> {
        let mut out = Vec::new();
        for (slot, movie) in self.slots.iter().enumerate() {
            let Some(movie) = movie else { continue };
            let record = SceneRecord {
                slot: slot as u16,
                object_slot: movie.object_slot,
                name: movie.name.clone(),
                frame: movie.frame,
                playback: movie.playback.clone(),
                load_mode: movie.load_mode,
            };
            out.push((record.slot, record.encode()));
        }
        out
    }
    /// Reader 0x140039630 over objects already rebuilt from records 0x700: reopen each
    /// movie, recreate the bound object's surface (0x14003c020) with the saved frame, then
    /// restore the playback block. Elapsed time restarts at the current tick (+284/+288).
    pub(crate) fn load_scene_players(
        &self,
        records: &[(u16, &[u8])],
        objects: &mut std::collections::BTreeMap<u8, crate::render::scene::SceneObject>,
        source: &mut dyn crate::host::resources::ResourceSource,
    ) -> Result<[Option<SceneMovie>; MOVIE_SLOTS], Box<dyn Error + Send + Sync>> {
        let mut players: [Option<SceneMovie>; MOVIE_SLOTS] = Default::default();
        for &(slot, body) in records {
            let record = SceneRecord::decode(slot, body, self.scene_clock, self.clock_mode)?;
            if players
                .iter()
                .flatten()
                .any(|p| p.object_slot == record.object_slot)
            {
                return Err("two scene movies are bound to one object".into());
            }
            let data = source
                .read(&record.name)?
                .ok_or("saved scene movie is missing")?;
            if data.len() > crate::MAX_PAYLOAD {
                return Err("scene movie exceeds research limit".into());
            }
            let (index, base) = open_scene(&data)?;
            if record.frame >= index.max_sequence() {
                return Err("saved scene movie frame exceeds the movie".into());
            }
            let pixels = index.decode(&data, record.frame, base.as_ref())?;
            let object = objects
                .get_mut(&record.object_slot)
                .filter(|o| o.image.as_ref().is_some_and(|i| i.surface))
                .ok_or("scene movie object was not saved with a surface image")?;
            if object.draw.is_none() {
                let mut draw = crate::render::scene::DrawState::default();
                draw.words[4] = pixels.width();
                draw.words[5] = pixels.height();
                object.draw = Some(draw);
            }
            object.image = Some(index.frame_image(&record.name, pixels));
            players[slot as usize] = Some(SceneMovie::new(
                record.object_slot,
                record.name,
                record.frame,
                (index, base),
                data,
                record.playback,
                record.load_mode,
            ));
        }
        Ok(players)
    }
    /// Loader 0x140081960 destroys the full-screen player (+4472) and the scene players,
    /// then installs the players its records rebuilt.
    pub(crate) fn restore(&mut self, players: [Option<SceneMovie>; MOVIE_SLOTS]) {
        self.player = None;
        self.cmv_reader = None;
        self.cmv_prefetch = None;
        self.player_modal = false;
        self.mgv_player = None;
        self.slots = players;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> SceneRecord {
        let mut playback = MoviePlayback::new(3, 40);
        playback.segments[5] = MovieSegment {
            looping: true,
            start: u32::MAX,
            end: 12,
        };
        playback.current = 5;
        playback.pending = Some(15);
        playback.active = true;
        SceneRecord {
            slot: 2,
            object_slot: 255,
            name: b"synthetic.cmv".to_vec(),
            frame: 9,
            load_mode: SCENE_MODE,
            playback,
        }
    }

    #[test]
    fn scene_records_round_trip_and_restart_the_clock() {
        let record = record();
        let body = record.encode();
        assert_eq!(body.len(), SCENE_RECORD);
        assert_eq!(&body[10..24], b"synthetic.cmv\0");
        // +52 load mode 2 between the zero +48 and +56.
        assert_eq!(body[286..298], [0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        let mut expected = record.clone();
        expected.playback.last_tick = 77;
        assert_eq!(SceneRecord::decode(2, &body, 77, false).unwrap(), expected);
        let mut streaming = record.clone();
        streaming.load_mode = 3;
        assert_eq!(streaming.encode()[290..294], 3u32.to_le_bytes());
        assert_eq!(
            SceneRecord::decode(2, &streaming.encode(), 77, false).unwrap(),
            expected
        );
        let mut idle = record;
        idle.playback.pending = None;
        let body = idle.encode();
        assert_eq!(body[78..82], [0xff; 4]);
        assert_eq!(
            SceneRecord::decode(2, &body, 0, false)
                .unwrap()
                .playback
                .pending,
            None
        );
    }

    #[test]
    fn scene_records_reject_unmodeled_fields() {
        let body = record().encode();
        assert!(SceneRecord::decode(1, &body, 0, false).is_err());
        for (at, value) in [
            (0, 3),   // version
            (6, 256), // object slot
            (74, 16), // current segment
            (78, 16), // pending segment
            (82, 2),  // active flag
            (286, 1), // +48
            (290, 1), // loose-file load mode
            (294, 1), // +56
        ] {
            let mut bad = body.clone();
            bad[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
            if at == 0 {
                bad[2..4].copy_from_slice(&body[2..4]);
            }
            assert!(
                SceneRecord::decode(2, &bad, 0, false).is_err(),
                "offset {at}"
            );
        }
        let mut unterminated = body.clone();
        unterminated[10..74].fill(b'a');
        assert!(SceneRecord::decode(2, &unterminated, 0, false).is_err());
        assert!(SceneRecord::decode(2, &body[..297], 0, false).is_err());
    }

    #[test]
    fn clock_mode_records_reopen_at_frame_zero_on_inspected_builds_only() {
        let mut record = record();
        record.playback.mode = 15;
        let body = record.encode();
        assert_eq!(body[286..290], 15u32.to_le_bytes());
        assert!(SceneRecord::decode(2, &body, 77, false).is_err());
        let mut expected = record;
        // HAROUSE 0x420710 / NATSUUTA 0x423260: mode 15 opens at frame 0 and restarts last_tick.
        expected.frame = 0;
        expected.playback.last_tick = 77;
        assert_eq!(SceneRecord::decode(2, &body, 77, true).unwrap(), expected);

        let registry = crate::profile::Registry::builtin();
        for id in ["cmvs-20080719", "cmvs-20100314"] {
            let profile = registry.profile(id).unwrap();
            assert!(MovieHost::for_profile(profile).clock_mode, "{id}");
            let mut mutated = profile.clone();
            for binary in &mut mutated.binaries {
                binary.sha256 = [0; 32];
            }
            assert!(!MovieHost::for_profile(&mutated).clock_mode, "{id}");
        }
        assert!(!MovieHost::for_profile(registry.profile("cmvs-20160201").unwrap()).clock_mode);
    }
}
