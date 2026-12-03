//! Image-specific lookup and codec dispatch; shared I/O lives in `resources`.
use crate::{
    FormatError,
    format::msk,
    format::pb2,
    format::pb3,
    host::filesystem::HostFs,
    host::resources::{
        ArchiveEntryKey, RegisteredResources, ResourceArchives, ResourceKind, ResourceSource,
        SharedArchiveCache,
    },
    render::raster::RgbaImage,
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    error::Error,
    fmt,
    path::Path,
    sync::{Arc, Mutex},
};
mod cache;
mod pool;
use cache::Cache;
pub(crate) use pool::Scope as DecodeScope;
/// Number of image archive/directory registration slots (`10`).
// 0x2011 / 0x1400717c0: image manager has ten registration slots.
pub const IMAGE_ENTRIES: u32 = ResourceKind::Image.slot_count();
/// Maximum number of files in one contextual image load, including its root.
pub const MAX_REFERENCE_DEPTH: usize = 16;
/// Total encoded and decoded bytes allowed in one reference chain.
pub const MAX_REFERENCE_BYTES: usize = crate::MAX_PAYLOAD * 2;
/// Threads an image decode may use besides the calling one, for formats with
/// independently coded parts. Native workers are reused across decodes. The default uses none.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeThreads {
    pub extra: usize,
    /// Runs first on each extra thread, with its index below `extra`: a host places
    /// the thread, e.g. on a core away from its audio.
    pub on_start: Option<fn(usize)>,
}
impl DecodeThreads {
    /// Uses up to three extra threads bounded by available CPU parallelism.
    ///
    /// Image decoders split at most four color planes across threads, so higher
    /// counts do not add parallel work.
    pub fn host() -> Self {
        let extra = std::thread::available_parallelism()
            .map_or(1, |cores| cores.get().saturating_sub(1))
            .min(3);
        Self {
            extra,
            on_start: None,
        }
    }

    pub(crate) fn bounded(self, useful_workers: usize) -> Self {
        Self {
            extra: self.extra.min(useful_workers).min(3),
            ..self
        }
    }

    /// `run` over `tasks`, results in task order, using the persistent decode worker pool
    /// without cloning borrowed inputs or spawning per-decode OS threads.
    pub(crate) fn map<T: Sync, R: Send>(self, tasks: &[T], run: impl Fn(&T) -> R + Sync) -> Vec<R> {
        if self.extra == 0 || tasks.len() <= 1 {
            return tasks.iter().map(run).collect();
        }
        let mut slots: Vec<Option<R>> = std::iter::repeat_with(|| None).take(tasks.len()).collect();
        let run = &run;
        self.bounded(tasks.len() - 1).scope(|s| {
            let (first_task, rest_tasks) = tasks.split_first().expect("non-empty");
            let (first_slot, rest_slots) = slots.split_first_mut().expect("non-empty");
            for (task, slot) in rest_tasks.iter().zip(rest_slots.iter_mut()) {
                s.spawn(move |_| {
                    *slot = Some(run(task));
                });
            }
            *first_slot = Some(run(first_task));
        });
        slots
            .into_iter()
            .map(|slot| slot.expect("every task ran"))
            .collect()
    }

    /// Runs `f` with a scoped submitter backed by the persistent decode worker pool so
    /// workers can borrow inputs and disjoint output slices directly with zero copies.
    pub(crate) fn scope<'env, F, R>(self, f: F) -> R
    where
        F: for<'scope> FnOnce(&DecodeScope<'scope, 'env>) -> R,
    {
        pool::scope(self, f)
    }
}

#[derive(Debug)]
struct UnsupportedNextReadCache;

impl fmt::Display for UnsupportedNextReadCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("image source does not implement the next-read cache")
    }
}

impl Error for UnsupportedNextReadCache {}

/// Outcome of a pre-decryption decoded-cache lookup by resource name.
pub enum EntryLookup {
    /// Entry cannot be aliased (e.g. loose directory file, `0x203f` raw cache armed, or cache disabled).
    None,
    /// Immutable archive entry located, not yet present in the decoded cache.
    Miss(ArchiveEntryKey),
    /// Pre-decryption decoded-cache hit.
    Hit {
        image: DecodedImage,
        identity: u128,
        entry: ArchiveEntryKey,
        refs: Vec<(Vec<u8>, ArchiveEntryKey)>,
    },
}

pub trait ImageSource {
    fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>>;
    /// 0x203f: arm the next image-file read's raw-byte cache lookup/insertion.
    /// The default reports an unsupported cache. Reference loads can proceed without it.
    fn cache_next_read(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        Err(UnsupportedNextReadCache.into())
    }
    /// Begin a decode read. Sources without caches can use the default implementation.
    fn read_image(
        &mut self,
        name: &[u8],
    ) -> Result<Option<ImageRead>, Box<dyn Error + Send + Sync>> {
        Ok(self.read(name)?.map(|bytes| ImageRead {
            bytes,
            cache_key: None,
            origin: None,
        }))
    }
    /// Finalize an image read started by [`Self::read_image`].
    ///
    /// Called even if decoding fails so sources that cache raw bytes can still commit the read.
    // The original inserts raw bytes after decoding.
    fn finish_image(&mut self, _read: ImageRead) {}
    /// Whether this source implements the host-side decoded-image cache keyed by [`load`] /
    /// [`load_part`] / [`load_frame`] identity.
    fn caches_decodes(&self) -> bool {
        false
    }
    fn cached_decode(&mut self, _identity: u128) -> Option<DecodedImage> {
        None
    }
    fn store_decode(&mut self, _identity: u128, _image: &DecodedImage) {}
    /// Single-pass pre-decryption lookup in the decoded-image cache by resource name.
    ///
    /// Returns [`EntryLookup::Hit`] only when raw-read caching is not armed and both the
    /// entry and any PB3 reference chain still resolve to the exact same immutable archive
    /// entries (accounting for any raw-cached reference payloads). On a miss for an
    /// immutable archive entry, returns [`EntryLookup::Miss`] so the caller does not have to
    /// locate the entry a second time.
    fn lookup_entry(&mut self, _name: &[u8]) -> Result<EntryLookup, Box<dyn Error + Send + Sync>> {
        Ok(EntryLookup::None)
    }
    /// Associate an immutable archive entry (and its reference chain) with a decoded-cache ID.
    fn store_entry_alias(
        &mut self,
        _entry: ArchiveEntryKey,
        _identity: u128,
        _refs: Vec<(Vec<u8>, ArchiveEntryKey)>,
    ) {
    }
    /// Optional worker-thread configuration for parallel decoding; output pixels are identical.
    fn decode_threads(&self) -> DecodeThreads {
        DecodeThreads::default()
    }
}

type ReferenceEntries = Vec<(Vec<u8>, ArchiveEntryKey)>;
type AliasHit = (u128, ReferenceEntries);

struct EntryAlias {
    identity: u128,
    refs: ReferenceEntries,
}

struct CacheSlot {
    image: DecodedImage,
    stamp: u64,
    bytes: usize,
}

/// Decoded images by the identity of their bytes, least recently used first out.
/// Hits share pixels (and the texture cache's content hash) with the first decode.
struct DecodedCache {
    entries: HashMap<u128, CacheSlot>,
    lru: VecDeque<(u128, u64)>,
    next_stamp: u64,
    aliases: BTreeMap<ArchiveEntryKey, EntryAlias>,
    max_aliases: usize,
    bytes: usize,
    limit: usize,
}
impl Default for DecodedCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
            next_stamp: 0,
            aliases: BTreeMap::new(),
            max_aliases: Self::MAX_ALIASES,
            bytes: 0,
            limit: 0,
        }
    }
}
impl DecodedCache {
    const MAX_ALIASES: usize = 1024;
    const SHARED_MAX_ALIASES: usize = 16_384;

    fn bump_stamp(&mut self) -> u64 {
        self.next_stamp = self.next_stamp.wrapping_add(1);
        self.next_stamp
    }

    fn compact_lru(&mut self) {
        if self.lru.len() > self.entries.len().saturating_mul(4).saturating_add(64) {
            let entries = &self.entries;
            self.lru
                .retain(|(id, stamp)| entries.get(id).is_some_and(|slot| slot.stamp == *stamp));
        }
    }

    fn get(&mut self, identity: u128) -> Option<DecodedImage> {
        let stamp = self.next_stamp.wrapping_add(1);
        let slot = self.entries.get_mut(&identity)?;
        self.next_stamp = stamp;
        slot.stamp = stamp;
        let image = slot.image.clone();
        self.lru.push_back((identity, stamp));
        self.compact_lru();
        Some(image)
    }

    fn get_or_prune_alias(
        &mut self,
        entry: &ArchiveEntryKey,
        identity: u128,
    ) -> Option<DecodedImage> {
        if let Some(image) = self.get(identity) {
            return Some(image);
        }
        if self
            .aliases
            .get(entry)
            .is_some_and(|alias| alias.identity == identity)
        {
            self.aliases.remove(entry);
        }
        None
    }

    fn evict_to(&mut self, bytes: usize) {
        while self.bytes > bytes {
            let Some((id, stamp)) = self.lru.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&id)
                .is_some_and(|slot| slot.stamp == stamp)
                && let Some(old) = self.entries.remove(&id)
            {
                self.bytes -= old.bytes;
            }
        }
        if self.limit == 0 {
            self.entries.clear();
            self.lru.clear();
            self.bytes = 0;
            self.aliases.clear();
        }
    }

    fn insert(&mut self, identity: u128, image: &DecodedImage) {
        let size = image.pixels.pixels().len();
        if size > self.limit || self.entries.contains_key(&identity) {
            return;
        }
        self.evict_to(self.limit - size);
        let stamp = self.bump_stamp();
        self.bytes += size;
        self.entries.insert(
            identity,
            CacheSlot {
                image: image.clone(),
                stamp,
                bytes: size,
            },
        );
        self.lru.push_back((identity, stamp));
        self.compact_lru();
    }

    fn insert_alias(
        &mut self,
        entry: ArchiveEntryKey,
        identity: u128,
        refs: Vec<(Vec<u8>, ArchiveEntryKey)>,
    ) {
        if self.limit == 0 || !self.entries.contains_key(&identity) {
            return;
        }
        // Discard keys from older archive registrations first.
        if self.aliases.len() >= self.max_aliases && !self.aliases.contains_key(&entry) {
            self.aliases.pop_first();
        }
        self.aliases.insert(entry, EntryAlias { identity, refs });
    }
}

/// Thread-safe decoded-image LRU cache shared across sessions opening the same read-only archives.
///
/// Pixel buffers inside [`DecodedImage`] are immutable and reference-counted, so hits across
/// concurrent sessions share memory without copying pixels or holding the lock during decoding.
/// This is an internal multi-session tooling hook and is not part of the stable public API.
#[doc(hidden)]
pub struct SharedDecodedCache {
    limit: usize,
    inner: Mutex<DecodedCache>,
}

impl SharedDecodedCache {
    /// Creates a shared decoded-image cache bounded to `limit_bytes` of decoded RGBA pixels.
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            limit: limit_bytes,
            inner: Mutex::new(DecodedCache {
                limit: limit_bytes,
                max_aliases: DecodedCache::SHARED_MAX_ALIASES,
                ..DecodedCache::default()
            }),
        }
    }

    fn is_enabled(&self) -> bool {
        self.limit > 0
    }

    fn get(&self, identity: u128) -> Option<DecodedImage> {
        self.inner
            .lock()
            .expect("shared decoded cache lock")
            .get(identity)
    }

    fn get_or_prune_alias(&self, entry: &ArchiveEntryKey, identity: u128) -> Option<DecodedImage> {
        self.inner
            .lock()
            .expect("shared decoded cache lock")
            .get_or_prune_alias(entry, identity)
    }

    fn insert(&self, identity: u128, image: &DecodedImage) {
        self.inner
            .lock()
            .expect("shared decoded cache lock")
            .insert(identity, image);
    }

    fn lookup_alias(&self, entry: &ArchiveEntryKey) -> Option<AliasHit> {
        self.inner
            .lock()
            .expect("shared decoded cache lock")
            .aliases
            .get(entry)
            .map(|alias| (alias.identity, alias.refs.clone()))
    }

    fn insert_alias(
        &self,
        entry: ArchiveEntryKey,
        identity: u128,
        refs: Vec<(Vec<u8>, ArchiveEntryKey)>,
    ) {
        self.inner
            .lock()
            .expect("shared decoded cache lock")
            .insert_alias(entry, identity, refs);
    }
}

enum DecodedCacheStore {
    Local(DecodedCache),
    Shared(Arc<SharedDecodedCache>),
}

impl Default for DecodedCacheStore {
    fn default() -> Self {
        Self::Local(DecodedCache::default())
    }
}

impl DecodedCacheStore {
    fn is_enabled(&self) -> bool {
        match self {
            Self::Local(decoded) => decoded.limit > 0,
            Self::Shared(shared) => shared.is_enabled(),
        }
    }

    fn get(&mut self, identity: u128) -> Option<DecodedImage> {
        match self {
            Self::Local(decoded) => decoded.get(identity),
            Self::Shared(shared) => shared.get(identity),
        }
    }

    fn get_or_prune_alias(
        &mut self,
        entry: &ArchiveEntryKey,
        identity: u128,
    ) -> Option<DecodedImage> {
        match self {
            Self::Local(decoded) => decoded.get_or_prune_alias(entry, identity),
            Self::Shared(shared) => shared.get_or_prune_alias(entry, identity),
        }
    }

    fn insert(&mut self, identity: u128, image: &DecodedImage) {
        match self {
            Self::Local(decoded) => decoded.insert(identity, image),
            Self::Shared(shared) => shared.insert(identity, image),
        }
    }

    fn lookup_alias(&self, entry: &ArchiveEntryKey) -> Option<AliasHit> {
        match self {
            Self::Local(decoded) => decoded
                .aliases
                .get(entry)
                .map(|alias| (alias.identity, alias.refs.clone())),
            Self::Shared(shared) => shared.lookup_alias(entry),
        }
    }

    fn insert_alias(
        &mut self,
        entry: ArchiveEntryKey,
        identity: u128,
        refs: Vec<(Vec<u8>, ArchiveEntryKey)>,
    ) {
        match self {
            Self::Local(decoded) => decoded.insert_alias(entry, identity, refs),
            Self::Shared(shared) => shared.insert_alias(entry, identity, refs),
        }
    }
}
/// Owned read with an opaque deferred-cache token. This keeps outer insertions after
/// recursive reference reads, without retaining pointers into an evictable cache.
pub struct ImageRead {
    bytes: Vec<u8>,
    cache_key: Option<Vec<u8>>,
    /// Immutable archive identity of the bytes actually returned by `read_image`, if known.
    origin: Option<ArchiveEntryKey>,
}
/// Compatibility image view over the common read-only resource store.
pub struct ImageArchives {
    archives: ResourceArchives,
    cache: Cache,
    decoded: DecodedCacheStore,
    threads: DecodeThreads,
}
impl ImageArchives {
    pub fn configure_parameters(
        &mut self,
        parameters: &BTreeMap<(u16, u32), crate::format::cpz::Cpz7Parameters>,
    ) {
        self.archives.configure_parameters(parameters);
    }
    pub fn with_fs(
        root: impl AsRef<Path>,
        fs: Arc<dyn HostFs>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Ok(Self {
            archives: ResourceArchives::with_fs(root, fs)?,
            cache: Cache::default(),
            decoded: DecodedCacheStore::default(),
            threads: DecodeThreads::default(),
        })
    }

    #[cfg(feature = "std-fs")]
    pub fn new(root: impl AsRef<Path>) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::with_fs(root, crate::host::filesystem::default_fs())
    }
    /// Share parsed archive indices and stable archive IDs across sessions.
    #[doc(hidden)]
    pub fn set_shared_archive_cache(&mut self, cache: Arc<SharedArchiveCache>) {
        self.archives.set_shared_archive_cache(cache);
    }
    /// Share a thread-safe decoded-image LRU cache across sessions.
    #[doc(hidden)]
    pub fn set_shared_decoded_cache(&mut self, cache: Arc<SharedDecodedCache>) {
        self.decoded = DecodedCacheStore::Shared(cache);
    }
    /// Keeps up to `bytes` of raw compressed image payloads cached via `0x203f`
    /// (`32 MiB` by default; `0` disables raw caching).
    pub fn set_raw_cache_limit(&mut self, bytes: usize) {
        self.cache.set_limit(bytes);
    }
    /// Keeps up to `bytes` of decoded RGBA for images loaded again (0, the default,
    /// disables it). Results are unchanged; repeated loads skip decoding.
    pub fn set_decoded_cache_limit(&mut self, bytes: usize) {
        match &mut self.decoded {
            DecodedCacheStore::Local(decoded) => {
                decoded.limit = bytes;
                decoded.evict_to(bytes);
            }
            DecodedCacheStore::Shared(_) => {
                let mut local = DecodedCache {
                    limit: bytes,
                    ..DecodedCache::default()
                };
                local.evict_to(bytes);
                self.decoded = DecodedCacheStore::Local(local);
            }
        }
    }
    /// Lets image decodes use extra threads. Results are unchanged.
    pub fn set_decode_threads(&mut self, threads: DecodeThreads) {
        self.threads = threads;
    }
    pub fn with_paths<'a>(
        &'a mut self,
        paths: &'a BTreeMap<(u16, u32), Vec<u8>>,
    ) -> Registered<'a> {
        Registered {
            inner: self.archives.with_paths(paths, ResourceKind::Image),
            cache: &mut self.cache,
            decoded: &mut self.decoded,
            threads: self.threads,
        }
    }
}
pub struct Registered<'a> {
    inner: RegisteredResources<'a>,
    cache: &'a mut Cache,
    decoded: &'a mut DecodedCacheStore,
    threads: DecodeThreads,
}
impl ImageSource for Registered<'_> {
    fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        self.cache.read(name, &mut self.inner)
    }
    fn cache_next_read(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.cache.arm();
        Ok(())
    }
    fn read_image(
        &mut self,
        name: &[u8],
    ) -> Result<Option<ImageRead>, Box<dyn Error + Send + Sync>> {
        self.cache.begin(name, &mut self.inner)
    }
    fn finish_image(&mut self, read: ImageRead) {
        self.cache.finish(read);
    }
    fn caches_decodes(&self) -> bool {
        self.decoded.is_enabled()
    }
    fn cached_decode(&mut self, identity: u128) -> Option<DecodedImage> {
        self.decoded.get(identity)
    }
    fn store_decode(&mut self, identity: u128, image: &DecodedImage) {
        self.decoded.insert(identity, image);
    }
    fn lookup_entry(&mut self, name: &[u8]) -> Result<EntryLookup, Box<dyn Error + Send + Sync>> {
        if !self.caches_decodes() || self.cache.is_armed() {
            return Ok(EntryLookup::None);
        }
        let Some(entry_key) = self.inner.locate(name)? else {
            return Ok(EntryLookup::None);
        };
        let Some((identity, refs)) = self.decoded.lookup_alias(&entry_key) else {
            return Ok(EntryLookup::Miss(entry_key));
        };
        // A missing reference must take the ordinary recursive path to refill the raw cache.
        for (name, key) in &refs {
            if self.cache.entry_origin(name)? != Some(Some(*key)) {
                return Ok(EntryLookup::Miss(entry_key));
            }
        }
        if let Some(image) = self.decoded.get_or_prune_alias(&entry_key, identity) {
            // References are recorded on decode completion, deepest first. Raw-cache hits
            // move to the front when each read begins, in the opposite order.
            for (name, _) in refs.iter().rev() {
                self.cache.touch(&crate::format::cpz::lookup_key(name)?);
            }
            Ok(EntryLookup::Hit {
                image,
                identity,
                entry: entry_key,
                refs,
            })
        } else {
            Ok(EntryLookup::Miss(entry_key))
        }
    }
    fn store_entry_alias(
        &mut self,
        entry: ArchiveEntryKey,
        identity: u128,
        refs: Vec<(Vec<u8>, ArchiveEntryKey)>,
    ) {
        self.decoded.insert_alias(entry, identity, refs);
    }
    fn decode_threads(&self) -> DecodeThreads {
        self.threads
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub pixels: RgbaImage,
    /// `true` when the source image format carries per-pixel alpha (such as 32-bpp RGBA or
    /// alpha-bearing PB2 codecs) rather than an opaque format.
    // Image info +24 (object image +1152): set for 32-bpp sources and PB2 types 5/6.
    pub alpha: bool,
}

/// Decodes a standalone image payload by container magic (`PB3B` types 1, 2, 3, 5, 7, `PB2A`, `MSK0`).
///
/// Returns `Ok(None)` for unrecognized magic headers or PB3 types outside `1..=8`,
/// matching the engine's silent load miss. Known but unimplemented or reference-dependent
/// codecs (such as PB3 types 6 and 8) return `Err`.
// 0x140036700 picks the codec by magic; PB3B types 2/3 share 0x1400a0700 (Aoitori 0x1400a76f0).
// Unknown magic or PB3 type outside 1..8 returns 0 without a MessageBox.
pub fn decode(bytes: &[u8]) -> Result<Option<DecodedImage>, FormatError> {
    decode_with(bytes, DecodeThreads::default())
}

/// [`decode`] with extra threads for formats that can use them.
pub fn decode_with(
    bytes: &[u8],
    threads: DecodeThreads,
) -> Result<Option<DecodedImage>, FormatError> {
    let unsupported = FormatError(
        "image codec not implemented; standalone PB3 types 1, 2, 3, 5 and 7 are supported",
    );
    let magic = bytes
        .get(..4)
        .ok_or(FormatError("image file shorter than its 4-byte magic"))?;
    match magic {
        b"PB3B" => {
            let header = pb3::Header::parse(bytes)?;
            match header.kind {
                1 | 2 | 3 | 5 | 7 => Ok(Some(DecodedImage {
                    pixels: pb3::decode_with(bytes, threads)?,
                    alpha: header.bpp == 32,
                })),
                6 | 8 => Err(FormatError(
                    "PB3 types 6/8 require a reference image source",
                )),
                4 => Err(unsupported),
                _ => Ok(None),
            }
        }
        b"PB2A" => {
            let header = pb2::Header::parse(bytes)?;
            Ok(Some(DecodedImage {
                pixels: pb2::decode_with(bytes, threads)?,
                alpha: matches!(header.kind, 5 | 6) || header.bpp == 32,
            }))
        }
        b"MSK0" => Ok(Some(DecodedImage {
            pixels: msk::decode(bytes)?,
            alpha: false,
        })),
        [0x89, b'P', b'N', b'G'] | [b'B', b'M', ..] => Err(unsupported),
        _ => Ok(None),
    }
}

/// Loads an image by name from `source`, resolving PB3 reference chains through the same source.
///
/// For PB2 multipart images or multi-frame animations, use [`load_part`] or [`load_frame`] to
/// select an entry within the payload. Enforces bounded allocation limits of
/// [`MAX_REFERENCE_DEPTH`] files and [`MAX_REFERENCE_BYTES`] total raw/decoded bytes, in addition
/// to the per-payload [`crate::MAX_PAYLOAD`] limit.
pub fn load(
    source: &mut dyn ImageSource,
    name: &[u8],
) -> Result<Option<DecodedImage>, Box<dyn Error + Send + Sync>> {
    Ok(load_inner(source, name, &mut Vec::new(), &mut 0, false)?.map(|(image, _, _)| image))
}

#[derive(Clone, Copy)]
enum Pb2Selector<'a> {
    Part(&'a [u8]),
    Frame(usize),
}

fn load_pb2_variant(
    source: &mut dyn ImageSource,
    name: &[u8],
    selector: Pb2Selector<'_>,
) -> Result<Option<DecodedImage>, Box<dyn Error + Send + Sync>> {
    let key = crate::format::cpz::lookup_key(name)?;
    let read = source.read_image(name)?.ok_or_else(|| {
        format!(
            "image {} not found in any 0x2011 entry",
            name.escape_ascii()
        )
    })?;
    if !read.bytes.starts_with(b"PB2A") {
        let mut chain = vec![key];
        let mut budget = 0;
        return Ok(
            load_from_read(source, name, read, None, &mut chain, &mut budget)?
                .map(|(image, _, _)| image),
        );
    }
    let header = match pb2::Header::parse(&read.bytes) {
        Ok(header) => header,
        Err(err) => {
            source.finish_image(read);
            return Err(Box::new(err));
        }
    };
    let matches_variant = match selector {
        Pb2Selector::Part(_) => header.kind == 6,
        Pb2Selector::Frame(_) => header.kind == 5,
    };
    if !matches_variant {
        let mut chain = vec![key];
        let mut budget = 0;
        return Ok(
            load_from_read(source, name, read, None, &mut chain, &mut budget)?
                .map(|(image, _, _)| image),
        );
    }
    let result = (|| -> Result<Option<Identified>, Box<dyn Error + Send + Sync>> {
        let mut budget = 0;
        charge(read.bytes.len(), &mut budget)?;
        charge(
            usize::from(header.width) * usize::from(header.height) * 4,
            &mut budget,
        )?;
        let threads = source.decode_threads();
        let identity = source.caches_decodes().then(|| {
            let base = crate::render::raster::content_hash(&read.bytes);
            let mut mixed = Vec::with_capacity(24);
            mixed.extend_from_slice(&base.to_le_bytes());
            match selector {
                Pb2Selector::Part(part) => {
                    mixed.push(6);
                    mixed.extend_from_slice(part);
                }
                Pb2Selector::Frame(frame) => {
                    mixed.push(5);
                    mixed.extend_from_slice(&(frame as u64).to_le_bytes());
                }
            }
            crate::render::raster::content_hash(&mixed)
        });
        decode_cached(source, identity, || {
            let pixels = match selector {
                Pb2Selector::Part(part) => pb2::decode_part_with(&read.bytes, Some(part), threads)?,
                Pb2Selector::Frame(frame) => {
                    pb2::decode_frame_with_threads(&read.bytes, frame, threads)?
                }
            };
            Ok(Some(DecodedImage {
                pixels,
                alpha: matches!(header.kind, 5 | 6) || header.bpp == 32,
            }))
        })
    })();
    source.finish_image(read);
    Ok(result?.map(|(image, _)| image))
}

/// Decodes `base` selecting `part` when `base` is a PB2A type-6 archive, matching CVNS `0x2064`/`0x2065`.
pub fn load_part(
    source: &mut dyn ImageSource,
    base: &[u8],
    part: &[u8],
) -> Result<Option<DecodedImage>, Box<dyn Error + Send + Sync>> {
    load_pb2_variant(source, base, Pb2Selector::Part(part))
}

/// Decodes frame `frame` when `name` is a PB2A type-5 animation, matching CVNS `0x2052`.
pub fn load_frame(
    source: &mut dyn ImageSource,
    name: &[u8],
    frame: usize,
) -> Result<Option<DecodedImage>, Box<dyn Error + Send + Sync>> {
    load_pb2_variant(source, name, Pb2Selector::Frame(frame))
}

/// A decoded image and its decoded-cache identity, when the source keeps that cache.
type Identified = (DecodedImage, Option<u128>);

/// A decode through the source's decoded-image cache. `identity` is `None` when the
/// source keeps no cache; failures and quiet `None` results are never stored.
fn decode_cached(
    source: &mut dyn ImageSource,
    identity: Option<u128>,
    decode: impl FnOnce() -> Result<Option<DecodedImage>, Box<dyn Error + Send + Sync>>,
) -> Result<Option<Identified>, Box<dyn Error + Send + Sync>> {
    if let Some(id) = identity
        && let Some(hit) = source.cached_decode(id)
    {
        return Ok(Some((hit, identity)));
    }
    let image = decode()?;
    if let (Some(id), Some(image)) = (identity, &image) {
        // The bytes and reference chain determine the pixels: no need to hash those.
        image.pixels.identify_content(id);
        source.store_decode(id, image);
    }
    Ok(image.map(|image| (image, identity)))
}

fn charge(bytes: usize, budget: &mut usize) -> Result<(), Box<dyn Error + Send + Sync>> {
    *budget = budget
        .checked_add(bytes)
        .ok_or("PB3 reference budget overflow")?;
    if *budget > MAX_REFERENCE_BYTES {
        return Err("PB3 reference chain exceeds the byte budget".into());
    }
    Ok(())
}

/// Count one PB3 file and its RGBA plane toward a reference chain's byte budget.
pub fn charge_pb3(
    raw: &[u8],
    budget: &mut usize,
) -> Result<pb3::Header, Box<dyn Error + Send + Sync>> {
    charge(raw.len(), budget)?;
    let h = pb3::Header::parse(raw)?;
    charge(usize::from(h.width) * usize::from(h.height) * 4, budget)?;
    Ok(h)
}

/// Decoded image, its content identity, and (when all archive entries in the load
/// chain were immutable) its pre-decryption alias metadata.
type Loaded = (
    DecodedImage,
    Option<u128>,
    Option<(ArchiveEntryKey, Vec<(Vec<u8>, ArchiveEntryKey)>)>,
);

fn load_inner(
    source: &mut dyn ImageSource,
    name: &[u8],
    chain: &mut Vec<Vec<u8>>,
    budget: &mut usize,
    reference_read: bool,
) -> Result<Option<Loaded>, Box<dyn Error + Send + Sync>> {
    let key = crate::format::cpz::lookup_key(name)?;
    if chain.len() >= MAX_REFERENCE_DEPTH || chain.contains(&key) {
        return Err("PB3 reference cycle or depth limit exceeded".into());
    }
    // Pre-decryption decoded-cache fast path: skip disk read, CPZ decryption, checksum,
    // and content hashing when this immutable archive entry is already decoded.
    if !reference_read
        && let EntryLookup::Hit {
            image,
            identity,
            entry,
            refs,
        } = source.lookup_entry(name)?
    {
        return Ok(Some((image, Some(identity), Some((entry, refs)))));
    }
    if reference_read
        && let Err(error) = source.cache_next_read()
        && !error.is::<UnsupportedNextReadCache>()
    {
        return Err(error);
    }
    chain.push(key);
    let read = match source.read_image(name)? {
        Some(read) => read,
        None => {
            chain.pop();
            return Err(format!(
                "image {} not found in any 0x2011 entry",
                name.escape_ascii()
            )
            .into());
        }
    };
    // Always alias under the provenance returned by the actual read (including `0x203f` hits).
    let located = read.origin;
    load_from_read(source, name, read, located, chain, budget)
}

fn load_from_read(
    source: &mut dyn ImageSource,
    name: &[u8],
    read: ImageRead,
    located: Option<ArchiveEntryKey>,
    chain: &mut Vec<Vec<u8>>,
    budget: &mut usize,
) -> Result<Option<Loaded>, Box<dyn Error + Send + Sync>> {
    let result = (|| {
        let threads = source.decode_threads();
        let identity = source
            .caches_decodes()
            .then(|| crate::render::raster::content_hash(&read.bytes));
        let (decoded, alias) = if read.bytes.starts_with(b"PB3B") {
            let h = charge_pb3(&read.bytes, budget)?;
            if let Some(reference) = pb3::reference_name(&read.bytes)? {
                let (base, base_identity, base_alias) =
                    load_inner(source, &reference, chain, budget, true)?
                        .ok_or("PB3 reference codec returned no image")?;
                // The overlay depends on its own bytes and on the whole base chain.
                let identity = identity.zip(base_identity).map(|(own, base)| {
                    let mut both = [0; 32];
                    both[..16].copy_from_slice(&own.to_le_bytes());
                    both[16..].copy_from_slice(&base.to_le_bytes());
                    crate::render::raster::content_hash(&both)
                });
                let decoded = decode_cached(source, identity, || {
                    Ok(Some(DecodedImage {
                        pixels: pb3::decode_with_base(&read.bytes, base.pixels)?,
                        alpha: h.bpp == 32,
                    }))
                })?;
                let alias = located
                    .zip(base_alias)
                    .map(|(own_key, (base_key, mut refs))| {
                        refs.push((reference, base_key));
                        (own_key, refs)
                    });
                (decoded, alias)
            } else {
                let decoded =
                    decode_cached(source, identity, || Ok(decode_with(&read.bytes, threads)?))?;
                (decoded, located.map(|k| (k, Vec::new())))
            }
        } else {
            charge(read.bytes.len(), budget)?;
            let decoded =
                decode_cached(source, identity, || Ok(decode_with(&read.bytes, threads)?))?;
            (decoded, located.map(|k| (k, Vec::new())))
        };
        if let (Some((_, Some(id))), Some((entry_key, refs))) = (&decoded, &alias) {
            source.store_entry_alias(*entry_key, *id, refs.clone());
        }
        Ok(decoded.map(|(image, id)| (image, id, alias)))
    })();
    source.finish_image(read);
    chain.pop();
    result.map_err(|e: Box<dyn Error + Send + Sync>| {
        format!("image {}: {e}", name.escape_ascii()).into()
    })
}

#[cfg(test)]
mod decoded_cache_tests {
    use super::*;

    fn image(value: u8, pixels: u32) -> DecodedImage {
        DecodedImage {
            pixels: RgbaImage::new(pixels, 1, vec![value; pixels as usize * 4]).unwrap(),
            alpha: false,
        }
    }

    #[test]
    fn least_recently_used_images_leave_first_and_hits_share_pixels() {
        let mut cache = DecodedCache {
            limit: 3 * 16,
            ..DecodedCache::default()
        };
        for id in 1..=3 {
            cache.insert(id, &image(id as u8, 4));
        }
        // Touch 1, so 2 is now the oldest.
        let hit = cache.get(1).unwrap();
        assert!(std::ptr::eq(
            hit.pixels.pixels(),
            cache.get(1).unwrap().pixels.pixels()
        ));
        cache.insert(4, &image(4, 4));
        assert!(cache.get(2).is_none());
        assert!([1, 3, 4].iter().all(|&id| cache.get(id).is_some()));
        assert_eq!(cache.bytes, 3 * 16);
        // Larger than the whole limit: not stored, nothing evicted.
        cache.insert(5, &image(5, 13));
        assert!(cache.get(5).is_none());
        assert_eq!(cache.entries.len(), 3);
        // Lowering the limit evicts at once; zero disables the cache.
        cache.limit = 0;
        cache.evict_to(0);
        assert!(cache.entries.is_empty() && cache.bytes == 0);
        cache.insert(6, &image(6, 1));
        assert!(cache.get(6).is_none());
    }

    #[test]
    fn host_decode_threads_caps_extra_workers_at_three_planes() {
        let threads = DecodeThreads::host();
        assert!(threads.extra <= 3);
        assert!(threads.on_start.is_none());
        let output = threads.map(&[10, 20, 30, 40], |&n| n * 2);
        assert_eq!(output, vec![20, 40, 60, 80]);
    }

    #[derive(Default)]
    struct BackingFiles {
        files: BTreeMap<Vec<u8>, Vec<u8>>,
        disk_reads: usize,
    }

    impl crate::host::resources::ResourceSource for BackingFiles {
        fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
            self.disk_reads += 1;
            Ok(self.files.get(name).cloned())
        }
    }

    #[derive(Default)]
    struct TrackingImageSource {
        backing: BackingFiles,
        cache: Cache,
        read_calls: usize,
        read_image_calls: usize,
        finish_image_calls: usize,
    }

    impl TrackingImageSource {
        fn reset_call_counts(&mut self) {
            self.read_calls = 0;
            self.read_image_calls = 0;
            self.finish_image_calls = 0;
        }
    }

    impl ImageSource for TrackingImageSource {
        fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
            self.read_calls += 1;
            self.cache.read(name, &mut self.backing)
        }
        fn cache_next_read(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
            self.cache.arm();
            Ok(())
        }
        fn read_image(
            &mut self,
            name: &[u8],
        ) -> Result<Option<ImageRead>, Box<dyn Error + Send + Sync>> {
            self.read_image_calls += 1;
            self.cache.begin(name, &mut self.backing)
        }
        fn finish_image(&mut self, read: ImageRead) {
            self.finish_image_calls += 1;
            self.cache.finish(read);
        }
    }

    fn lzss_literals(bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        (vec![0u8; bytes.len().div_ceil(8)], bytes.to_vec())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_pb2(
        kind: u16,
        width: u16,
        height: u16,
        bpp: u16,
        count: u32,
        diff_offset: u32,
        flags_offset: u32,
        data_offset: u32,
        body: &[u8],
    ) -> Vec<u8> {
        let mut raw = vec![0u8; 32];
        raw.extend_from_slice(body);
        if raw.len() < 33 {
            raw.resize(33, 0);
        }
        let mut tail = [0u8; 31];
        for (i, byte) in tail[4..28].iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let key = 0x5a3cu16;
        tail[28..30].copy_from_slice(&key.to_le_bytes());
        raw.extend_from_slice(&tail);

        let total = raw.len() as u32;
        raw[..4].copy_from_slice(b"PB2A");
        raw[4..8].copy_from_slice(&total.to_le_bytes());
        raw[8..12].copy_from_slice(&count.to_le_bytes());
        raw[12..16].copy_from_slice(&diff_offset.to_le_bytes());
        raw[16..18].copy_from_slice(&kind.to_le_bytes());
        raw[18..20].copy_from_slice(&width.to_le_bytes());
        raw[20..22].copy_from_slice(&height.to_le_bytes());
        raw[22..24].copy_from_slice(&bpp.to_le_bytes());
        raw[24..28].copy_from_slice(&flags_offset.to_le_bytes());
        raw[28..32].copy_from_slice(&data_offset.to_le_bytes());

        for (i, byte) in raw[8..32].iter_mut().enumerate() {
            *byte = byte.wrapping_add(tail[4 + i]);
        }
        for chunk in raw[8..32].as_chunks_mut::<2>().0 {
            let xored = u16::from_le_bytes([chunk[0], chunk[1]]) ^ key;
            chunk.copy_from_slice(&xored.to_le_bytes());
        }
        raw
    }

    fn xor_base_block(planes: [&[u8]; 4]) -> Vec<u8> {
        let mut out = vec![0u8; 32];
        let mut stream = Vec::new();
        for (p, plane) in planes.iter().enumerate() {
            let (flags, data) = lzss_literals(plane);
            let f_off = stream.len() as u32;
            stream.extend_from_slice(&flags);
            let d_off = stream.len() as u32;
            stream.extend_from_slice(&data);
            out[p * 8..p * 8 + 4].copy_from_slice(&f_off.to_le_bytes());
            out[p * 8 + 4..p * 8 + 8].copy_from_slice(&d_off.to_le_bytes());
        }
        out.extend_from_slice(&stream);
        out
    }

    fn synthetic_msk() -> Vec<u8> {
        let mut raw = b"MSK0".to_vec();
        raw.extend(16u32.to_le_bytes());
        raw.extend(2u32.to_le_bytes());
        raw.extend(2u32.to_le_bytes());
        raw.extend_from_slice(&[10, 20, 30, 40]);
        raw
    }

    fn synthetic_pb2_type1() -> Vec<u8> {
        let unpacked = [10u8, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let (flags, data) = lzss_literals(&unpacked);
        let mut body = flags.clone();
        body.extend_from_slice(&data);
        build_pb2(1, 2, 2, 24, 1, 0, 32, 32 + flags.len() as u32, &body)
    }

    fn synthetic_pb2_type5() -> Vec<u8> {
        let mut body = xor_base_block([&[0x10; 64], &[0x03; 64], &[0x05; 64], &[0x0f; 64]]);
        let diff_off = 32 + body.len() as u32;
        let mut patch = Vec::new();
        patch.extend(1u32.to_le_bytes());
        patch.extend(0u32.to_le_bytes());
        patch.push(0x00);
        patch.extend_from_slice(&[1u8, 2, 3].repeat(64));
        let (pflags, pdata) = lzss_literals(&patch);
        let chunk_size = 16 + pflags.len() + pdata.len();
        body.extend((chunk_size as u32).to_le_bytes());
        body.extend((pflags.len() as u32).to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend((patch.len() as u32).to_le_bytes());
        body.extend_from_slice(&pflags);
        body.extend_from_slice(&pdata);
        build_pb2(5, 8, 8, 32, 2, diff_off, 0, 0, &body)
    }

    fn synthetic_pb2_type6() -> Vec<u8> {
        let xor = xor_base_block([&[0x10; 18], &[0x03; 18], &[0x05; 18], &[0x0f; 18]]);
        let chunk0_size = 4 + 8 + xor.len();
        let mut body = Vec::new();
        body.extend((chunk0_size as u32).to_le_bytes());
        body.extend_from_slice(b"Base\0\0\0\0");
        body.extend_from_slice(&xor);

        let mut patch = Vec::new();
        patch.extend(1u32.to_le_bytes());
        patch.extend(0u32.to_le_bytes());
        patch.push(0x80);
        patch.extend_from_slice(&[100, 110, 120, 200, 101, 111, 121, 201]);
        let (pflags, pdata) = lzss_literals(&patch);
        let chunk1_size = 4 + 8 + 16 + pflags.len() + pdata.len();
        body.extend((chunk1_size as u32).to_le_bytes());
        body.extend_from_slice(b"Face_A\0\0");
        body.extend((pflags.len() as u32).to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend((patch.len() as u32).to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend_from_slice(&pflags);
        body.extend_from_slice(&pdata);
        build_pb2(6, 9, 2, 32, 2, 0, 0, 0, &body)
    }

    #[test]
    fn load_pb2_variant_reads_once_and_finishes_cache_on_fallback_and_pb2() {
        let mut source = TrackingImageSource::default();

        // 1. Non-PB2 image (MSK0) via load_part and cached reload via load_frame.
        source
            .backing
            .files
            .insert(b"mask.msk".to_vec(), synthetic_msk());
        source.cache_next_read().unwrap();
        let msk = load_part(&mut source, b"mask.msk", b"face")
            .unwrap()
            .unwrap();
        assert_eq!(&msk.pixels.pixels()[..4], &[10, 10, 10, 255]);
        assert_eq!(source.read_calls, 0);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 1);

        source.backing.files.clear();
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let msk_cached = load_frame(&mut source, b"mask.msk", 0).unwrap().unwrap();
        assert_eq!(msk_cached, msk);
        assert_eq!(source.read_calls, 0);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 1);

        // 2. PB2 non-matching variant fallback (type-1 via load_part / load_frame).
        source
            .backing
            .files
            .insert(b"still.pb2".to_vec(), synthetic_pb2_type1());
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let still = load_part(&mut source, b"still.pb2", b"part")
            .unwrap()
            .unwrap();
        assert_eq!(&still.pixels.pixels()[..4], &[90, 50, 10, 255]);
        assert_eq!(source.read_calls, 0);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 2);

        source.backing.files.clear();
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let still_cached = load_frame(&mut source, b"still.pb2", 1).unwrap().unwrap();
        assert_eq!(still_cached, still);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 2);

        // 3. PB2 type-6 matching variant via load_part + raw cache preservation.
        source
            .backing
            .files
            .insert(b"char.pb2".to_vec(), synthetic_pb2_type6());
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let part = load_part(&mut source, b"char.pb2", b"face_a")
            .unwrap()
            .unwrap();
        assert!(part.alpha);
        assert_eq!(
            &part.pixels.pixels()[8 * 4..8 * 4 + 4],
            &[120, 110, 100, 200]
        );
        assert_eq!(source.read_calls, 0);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 3);

        source.backing.files.clear();
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let part_cached = load_part(&mut source, b"char.pb2", b"face_a")
            .unwrap()
            .unwrap();
        assert_eq!(part_cached, part);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 3);

        // 4. PB2 type-5 matching variant via load_frame + raw cache preservation.
        source
            .backing
            .files
            .insert(b"anim.pb2".to_vec(), synthetic_pb2_type5());
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let frame1 = load_frame(&mut source, b"anim.pb2", 1).unwrap().unwrap();
        assert!(frame1.alpha);
        assert_eq!(&frame1.pixels.pixels()[..4], &[3, 2, 1, 255]);
        assert_eq!(source.read_calls, 0);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 4);

        source.backing.files.clear();
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        let frame1_cached = load_frame(&mut source, b"anim.pb2", 1).unwrap().unwrap();
        assert_eq!(frame1_cached, frame1);
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
        assert_eq!(source.backing.disk_reads, 4);

        // 5. Truncated PB2A header still finishes the read and caches the raw bytes.
        source
            .backing
            .files
            .insert(b"bad.pb2".to_vec(), b"PB2Ashort".to_vec());
        source.reset_call_counts();
        source.cache_next_read().unwrap();
        assert!(load_part(&mut source, b"bad.pb2", b"base").is_err());
        assert_eq!(source.read_image_calls, 1);
        assert_eq!(source.finish_image_calls, 1);
    }

    #[test]
    fn decoded_cache_alias_skips_oversized_entries_and_respects_raw_cache_origin() {
        let key_a = ArchiveEntryKey {
            archive_id: 1,
            entry_index: 0,
        };
        let mut decoded = DecodedCache {
            limit: 8,
            ..DecodedCache::default()
        };
        // 2x2 RGBA = 16 bytes > limit (8): insert skips storing pixels, so alias must not stick.
        let oversized = DecodedImage {
            pixels: RgbaImage::new(2, 2, vec![255; 16]).unwrap(),
            alpha: true,
        };
        decoded.insert(0x1111, &oversized);
        decoded.insert_alias(key_a, 0x1111, Vec::new());
        assert!(decoded.entries.is_empty());
        assert!(decoded.aliases.is_empty());

        // 1x1 RGBA = 4 bytes <= limit (8): both entry and alias are stored.
        let small = DecodedImage {
            pixels: RgbaImage::new(1, 1, vec![10, 20, 30, 255]).unwrap(),
            alpha: true,
        };
        decoded.insert(0x2222, &small);
        decoded.insert_alias(key_a, 0x2222, Vec::new());
        for archive_id in 2..=DecodedCache::MAX_ALIASES as u64 + 1 {
            decoded.insert_alias(
                ArchiveEntryKey {
                    archive_id,
                    ..key_a
                },
                0x2222,
                Vec::new(),
            );
        }
        assert_eq!(decoded.aliases.len(), DecodedCache::MAX_ALIASES);
        assert!(!decoded.aliases.contains_key(&key_a));

        // Verify Cache provenance distinguishes archive-backed vs loose-file raw cache entries.
        struct LocatedSource {
            bytes: Vec<u8>,
            origin: Option<ArchiveEntryKey>,
        }
        impl ResourceSource for LocatedSource {
            fn read(
                &mut self,
                _name: &[u8],
            ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
                Ok(Some(self.bytes.clone()))
            }
            fn read_with_key(
                &mut self,
                _name: &[u8],
            ) -> Result<Option<crate::host::resources::ResourceRead>, Box<dyn Error + Send + Sync>>
            {
                Ok(Some(crate::host::resources::ResourceRead {
                    bytes: self.bytes.clone(),
                    key: self.origin,
                }))
            }
            fn locate(
                &mut self,
                _name: &[u8],
            ) -> Result<Option<ArchiveEntryKey>, Box<dyn Error + Send + Sync>> {
                Ok(self.origin)
            }
        }
        let mut raw_cache = Cache::default();
        let mut src = LocatedSource {
            bytes: vec![1, 2, 3],
            origin: Some(key_a),
        };
        assert_eq!(raw_cache.entry_origin(b"base.pb3").unwrap(), None);
        raw_cache.arm();
        let read = raw_cache.begin(b"base.pb3", &mut src).unwrap().unwrap();
        assert_eq!(read.origin, Some(key_a));
        raw_cache.finish(read);
        assert_eq!(
            raw_cache.entry_origin(b"base.pb3").unwrap(),
            Some(Some(key_a))
        );

        // Re-reading while armed hits the raw cache and preserves the original provenance even
        // if the underlying source now resolves to a different archive entry or loose file.
        src.origin = None;
        raw_cache.arm();
        let cached = raw_cache.begin(b"base.pb3", &mut src).unwrap().unwrap();
        assert_eq!(cached.origin, Some(key_a));
    }

    #[test]
    fn shared_decoded_cache_evicts_lru_and_preserves_aliases() {
        let shared = SharedDecodedCache::new(8);
        let mk = |r: u8| DecodedImage {
            pixels: RgbaImage::new(1, 1, vec![r, 0, 0, 255]).unwrap(),
            alpha: true,
        };
        let key1 = ArchiveEntryKey {
            archive_id: 1,
            entry_index: 1,
        };
        let key2 = ArchiveEntryKey {
            archive_id: 1,
            entry_index: 2,
        };
        let key3 = ArchiveEntryKey {
            archive_id: 1,
            entry_index: 3,
        };
        shared.insert(1, &mk(10));
        shared.insert_alias(key1, 1, Vec::new());
        shared.insert(2, &mk(20));
        shared.insert_alias(key2, 2, Vec::new());
        // Touch entry 1 so entry 2 becomes least recently used.
        assert_eq!(shared.get(1).unwrap().pixels.pixels()[0], 10);
        // Inserting entry 3 (4 bytes) exceeds 8 bytes and must evict entry 2, keeping entry 1.
        shared.insert(3, &mk(30));
        shared.insert_alias(key3, 3, Vec::new());
        assert_eq!(shared.get(1).unwrap().pixels.pixels()[0], 10);
        assert!(shared.get(2).is_none());
        assert_eq!(shared.get(3).unwrap().pixels.pixels()[0], 30);
        assert_eq!(shared.lookup_alias(&key1).unwrap().0, 1);
        assert_eq!(shared.lookup_alias(&key3).unwrap().0, 3);

        // Pruning a stale alias removes key2 when entry 2 is still absent, but never removes
        // an alias whose identity has already been updated or re-inserted.
        assert!(shared.get_or_prune_alias(&key2, 2).is_none());
        assert!(shared.lookup_alias(&key2).is_none());

        // Rebind key1 -> identity 3, then simulate a stale lookup for evicted identity 2 on key1:
        // must not prune the newer alias pointing at identity 3.
        shared.insert_alias(key1, 3, Vec::new());
        assert!(shared.get_or_prune_alias(&key1, 2).is_none());
        assert_eq!(shared.lookup_alias(&key1).unwrap().0, 3);
        assert_eq!(
            shared.get_or_prune_alias(&key1, 3).unwrap().pixels.pixels()[0],
            30
        );

        // Zero-limit shared cache reports disabled without touching entries.
        let disabled = SharedDecodedCache::new(0);
        assert!(!disabled.is_enabled());
        assert!(shared.is_enabled());
    }
}
