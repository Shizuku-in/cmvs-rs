//! Shared resource lookup across registered directories and CPZ archives.
//!
//! Create [`ResourceArchives`] for a game root, then use [`ResourceArchives::with_paths`]
//! to bind one [`ResourceKind`] to its registered slots. The returned
//! [`RegisteredResources`] implements [`ResourceSource`]. Slots are searched in order:
//! the first hit wins, a missing file is `Ok(None)`, and malformed data or I/O failures
//! are errors. Paths must stay inside the game root.
use crate::host::filesystem::{File, HostFs, PathError, resolve_under_with_fs};
use crate::{
    MAX_PAYLOAD,
    format::cpz::{ArchiveIndex, Cpz7Parameters},
};
use std::{
    collections::BTreeMap,
    error::Error,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_ARCHIVE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_FS_NAMESPACE_ID: AtomicU64 = AtomicU64::new(1);

type SharedArchiveKey = (u64, PathBuf, Cpz7Parameters);
type SharedArchiveEntry = (u64, Arc<ArchiveIndex>);

struct LoadGate {
    done: Mutex<bool>,
    condvar: Condvar,
}

impl LoadGate {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.condvar.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn notify(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.condvar.notify_all();
    }
}

enum SlotState {
    Loading(Arc<LoadGate>),
    Ready(SharedArchiveEntry),
}

#[derive(Default)]
struct SharedArchiveState {
    namespaces: Vec<(u64, Weak<dyn HostFs>)>,
    indices: BTreeMap<SharedArchiveKey, SlotState>,
}

impl SharedArchiveState {
    fn namespace_id(&mut self, fs: &Arc<dyn HostFs>) -> u64 {
        let mut found = None;
        let mut dead = Vec::new();
        self.namespaces.retain(|(id, weak)| match weak.upgrade() {
            Some(existing) => {
                if Arc::ptr_eq(&existing, fs) {
                    found = Some(*id);
                }
                true
            }
            None => {
                dead.push(*id);
                false
            }
        });
        for dead_id in dead {
            self.indices.retain(|(ns_id, _, _), _| *ns_id != dead_id);
        }
        if let Some(id) = found {
            return id;
        }
        let id = NEXT_FS_NAMESPACE_ID.fetch_add(1, Ordering::Relaxed);
        self.namespaces.push((id, Arc::downgrade(fs)));
        id
    }
}

struct LoadGuard<'a> {
    cache: &'a SharedArchiveCache,
    key: Option<SharedArchiveKey>,
    gate: Arc<LoadGate>,
}

impl LoadGuard<'_> {
    fn finish(&mut self, entry: SharedArchiveEntry) {
        if let Some(key) = self.key.take() {
            let mut state = self.cache.state.lock().unwrap_or_else(|e| e.into_inner());
            state.indices.insert(key, SlotState::Ready(entry));
        }
    }
}

impl Drop for LoadGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self.cache.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                state.indices.get(&key),
                Some(SlotState::Loading(gate)) if Arc::ptr_eq(gate, &self.gate)
            ) {
                state.indices.remove(&key);
            }
        }
        self.gate.notify();
    }
}

/// Process-local cache of parsed read-only CPZ archive indices shared across sessions.
///
/// Sharing indices avoids re-reading and decrypting archive headers when many sessions open
/// the same game directory, and assigns each `(filesystem namespace, canonical path, CPZ7
/// parameters)` tuple one stable `archive_id` so shared decoded-image caches hit across
/// sessions on the same [`HostFs`] without cross-contaminating distinct filesystems.
/// Concurrent opens of the same key wait for one index parse while unrelated archives open
/// in parallel.
///
/// Callers must only share this cache over read-only archive files that remain immutable on
/// disk for the lifetime of the cache. This is an internal multi-session tooling hook and
/// is not part of the stable public API.
#[doc(hidden)]
#[derive(Default)]
pub struct SharedArchiveCache {
    state: Mutex<SharedArchiveState>,
}

impl SharedArchiveCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn get_or_open(
        &self,
        fs: &Arc<dyn HostFs>,
        resolved: &Path,
        parameters: Cpz7Parameters,
        file: &mut File,
    ) -> Result<SharedArchiveEntry, Box<dyn Error + Send + Sync>> {
        loop {
            let (key, gate) = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let ns_id = state.namespace_id(fs);
                let key = (ns_id, resolved.to_path_buf(), parameters);
                match state.indices.get(&key) {
                    Some(SlotState::Ready((id, index))) => {
                        return Ok((*id, Arc::clone(index)));
                    }
                    Some(SlotState::Loading(gate)) => (None, Arc::clone(gate)),
                    None => {
                        let gate = Arc::new(LoadGate::new());
                        state
                            .indices
                            .insert(key.clone(), SlotState::Loading(Arc::clone(&gate)));
                        (Some(key), gate)
                    }
                }
            };
            let Some(key) = key else {
                gate.wait();
                continue;
            };
            let mut guard = LoadGuard {
                cache: self,
                key: Some(key),
                gate,
            };
            let parsed = Arc::new(ArchiveIndex::read_with_cpz7_parameters(file, parameters)?);
            let id = NEXT_ARCHIVE_ID.fetch_add(1, Ordering::Relaxed);
            let entry = (id, Arc::clone(&parsed));
            guard.finish((id, parsed));
            return Ok(entry);
        }
    }
}

/// Resource families with independent registration slots and archive caches.
///
/// Images have ten slots; each other family has four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    /// Scene and interface images.
    Image,
    /// Short sound effects.
    SoundEffect,
    /// Background music.
    Music,
    // Engine +4808, registered by 0x2014 (0x140071b30); 0x2820-byte list class.
    /// Spoken dialogue audio.
    Voice,
    // Engine +4824, 0x201a / 0x140071c40.
    /// Movies bound to scene objects.
    SceneMovie,
}
impl ResourceKind {
    /// System command that registers paths for this family.
    pub const fn command(self) -> u16 {
        match self {
            Self::Image => 0x2011,
            Self::SoundEffect => 0x2012,
            Self::Music => 0x2013,
            Self::Voice => 0x2014,
            Self::SceneMovie => 0x201a,
        }
    }
    /// Further tables searched after the primary one. cmvs-20070119 keeps stand images in
    /// a separate 0x2017 table; only its hash-bound variant registers that table.
    const fn extra_tables(self) -> &'static [(u16, u32)] {
        match self {
            Self::Image => &[(0x2017, 10)],
            _ => &[],
        }
    }
    /// Number of slots in the family's primary registration table.
    pub const fn slot_count(self) -> u32 {
        match self {
            Self::Image => 10,
            Self::SoundEffect | Self::Music | Self::Voice | Self::SceneMovie => 4,
        }
    }
}
/// Stable identity of an immutable archive entry across resource sources in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArchiveEntryKey {
    pub archive_id: u64,
    pub entry_index: usize,
}

/// Raw resource bytes together with the immutable archive identity that supplied them
/// (`None` for loose directory files or non-archive sources).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRead {
    pub bytes: Vec<u8>,
    pub key: Option<ArchiveEntryKey>,
}

/// Read raw resource bytes by their encoded resource name.
pub trait ResourceSource {
    /// Return the first hit, None for missing resources, or an explicit format/I/O error.
    fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>>;
    /// Read raw resource bytes together with the immutable archive identity of the source
    /// that actually supplied them (`None` for loose directory files or non-archive sources).
    fn read_with_key(
        &mut self,
        name: &[u8],
    ) -> Result<Option<ResourceRead>, Box<dyn Error + Send + Sync>> {
        Ok(self
            .read(name)?
            .map(|bytes| ResourceRead { bytes, key: None }))
    }
    /// Locate an immutable archive entry without reading or decrypting its payload.
    ///
    /// Returns `Ok(None)` when `name` resolves to a loose directory file, is missing, or
    /// when the source does not expose immutable archive identities.
    fn locate(
        &mut self,
        _name: &[u8],
    ) -> Result<Option<ArchiveEntryKey>, Box<dyn Error + Send + Sync>> {
        Ok(None)
    }
}

struct OpenArchive {
    id: u64,
    path: Vec<u8>,
    file: File,
    index: Arc<ArchiveIndex>,
}

/// Read-only resource access rooted in one game directory.
///
/// Archives open lazily and are cached by family and slot. Changing a registered
/// path or its CPZ7 parameters invalidates the cached archive for that slot.
// 0x140035b00 destroys the old archive object when a slot path changes.
pub struct ResourceArchives {
    fs: Arc<dyn HostFs>,
    root: PathBuf,
    open: BTreeMap<(u16, u32), OpenArchive>,
    parameters: BTreeMap<(u16, u32), Cpz7Parameters>,
    shared: Option<Arc<SharedArchiveCache>>,
}

impl ResourceArchives {
    /// Canonicalize an existing game directory using `fs` without opening any archives.
    ///
    /// Returns an error if the root cannot be resolved or is not a directory.
    pub fn with_fs(
        root: impl AsRef<Path>,
        fs: Arc<dyn HostFs>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let root = fs.canonicalize(root.as_ref())?;
        if !fs.is_dir(&root) {
            return Err("resource root is not a directory".into());
        }
        Ok(Self {
            fs,
            root,
            open: BTreeMap::new(),
            parameters: BTreeMap::new(),
            shared: None,
        })
    }

    /// Share parsed archive indices and stable archive IDs across sessions.
    ///
    /// Clears any already-opened archive slots so subsequent accesses bind to the shared
    /// cache's stable archive IDs.
    #[doc(hidden)]
    pub fn set_shared_archive_cache(&mut self, cache: Arc<SharedArchiveCache>) {
        self.open.clear();
        self.shared = Some(cache);
    }

    /// Canonicalize an existing game directory without opening any archives.
    ///
    /// Returns an error if the root cannot be resolved or is not a directory.
    #[cfg(feature = "std-fs")]
    pub fn new(root: impl AsRef<Path>) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::with_fs(root, crate::host::filesystem::default_fs())
    }

    /// Reopen a slot when its keys change, even if its path stays the same.
    pub fn configure_parameters(&mut self, parameters: &BTreeMap<(u16, u32), Cpz7Parameters>) {
        self.open
            .retain(|slot, _| self.parameters.get(slot) == parameters.get(slot));
        self.parameters.clone_from(parameters);
    }

    /// Bind one resource family to a view of the current path registrations.
    ///
    /// `paths` maps `(registration command, slot)` to a game-relative path. The
    /// view borrows both the cache and the table; use [`ResourceSource::read`]
    /// to search it. Binding alone performs no I/O.
    pub fn with_paths<'a>(
        &'a mut self,
        paths: &'a BTreeMap<(u16, u32), Vec<u8>>,
        kind: ResourceKind,
    ) -> RegisteredResources<'a> {
        RegisteredResources {
            archives: self,
            paths,
            command: kind.command(),
            entries: kind.slot_count(),
            extra: kind.extra_tables(),
        }
    }

    /// Directory entry: 0x1400087c0 reads root + entry path + name; a missing file is a miss.
    fn read_file(&self, path: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        let Some(path) = resolve_present(&*self.fs, &self.root, path)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        self.fs
            .open_read(&path)?
            .take(MAX_PAYLOAD as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_PAYLOAD {
            return Err("resource file exceeds research limit".into());
        }
        Ok(Some(bytes))
    }

    fn ensure_archive(
        &mut self,
        command: u16,
        slot: u32,
        path: &[u8],
    ) -> Result<Option<&mut OpenArchive>, Box<dyn Error + Send + Sync>> {
        if self
            .open
            .get(&(command, slot))
            .is_none_or(|open| open.path != path)
        {
            self.open.remove(&(command, slot));
            let Some(resolved) = resolve_present(&*self.fs, &self.root, path)? else {
                return Ok(None);
            };
            let mut file = self.fs.open_read(&resolved)?;
            let parameters = self
                .parameters
                .get(&(command, slot))
                .copied()
                .unwrap_or_default();
            let (id, index) = match &self.shared {
                Some(shared) => shared.get_or_open(&self.fs, &resolved, parameters, &mut file)?,
                None => {
                    let index = Arc::new(ArchiveIndex::read_with_cpz7_parameters(
                        &mut file, parameters,
                    )?);
                    let id = NEXT_ARCHIVE_ID.fetch_add(1, Ordering::Relaxed);
                    (id, index)
                }
            };
            self.open.insert(
                (command, slot),
                OpenArchive {
                    id,
                    path: path.to_vec(),
                    file,
                    index,
                },
            );
        }
        Ok(self.open.get_mut(&(command, slot)))
    }

    /// Archive entry: an archive that cannot be opened is a miss, a malformed one an error
    /// (the original exits). Resources are checksum-verified as with PACK_DATA_CHECK=1.
    fn read_archive_with_key(
        &mut self,
        command: u16,
        slot: u32,
        path: &[u8],
        name: &[u8],
    ) -> Result<Option<ResourceRead>, Box<dyn Error + Send + Sync>> {
        let Some(open) = self.ensure_archive(command, slot, path)? else {
            return Ok(None);
        };
        let Some(entry_index) = open.index.lookup(name)? else {
            return Ok(None);
        };
        let key = ArchiveEntryKey {
            archive_id: open.id,
            entry_index,
        };
        Ok(Some(ResourceRead {
            bytes: open
                .index
                .read_entry_verified(&mut open.file, entry_index)?,
            key: Some(key),
        }))
    }

    fn locate_archive(
        &mut self,
        command: u16,
        slot: u32,
        path: &[u8],
        name: &[u8],
    ) -> Result<Option<ArchiveEntryKey>, Box<dyn Error + Send + Sync>> {
        let Some(open) = self.ensure_archive(command, slot, path)? else {
            return Ok(None);
        };
        let Some(entry_index) = open.index.lookup(name)? else {
            return Ok(None);
        };
        Ok(Some(ArchiveEntryKey {
            archive_id: open.id,
            entry_index,
        }))
    }
}

fn resolve_present(
    fs: &dyn HostFs,
    root: &Path,
    name: &[u8],
) -> Result<Option<PathBuf>, PathError> {
    match resolve_under_with_fs(fs, root, name) {
        Ok(path) => Ok(Some(path)),
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e),
    }
}

/// A borrowed resource-family view returned by [`ResourceArchives::with_paths`].
pub struct RegisteredResources<'a> {
    archives: &'a mut ResourceArchives,
    paths: &'a BTreeMap<(u16, u32), Vec<u8>>,
    command: u16,
    entries: u32,
    extra: &'static [(u16, u32)],
}

impl ResourceSource for RegisteredResources<'_> {
    fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        Ok(self.read_with_key(name)?.map(|read| read.bytes))
    }

    fn read_with_key(
        &mut self,
        name: &[u8],
    ) -> Result<Option<ResourceRead>, Box<dyn Error + Send + Sync>> {
        let tables =
            std::iter::once((self.command, self.entries)).chain(self.extra.iter().copied());
        for (command, entries) in tables {
            for slot in 0..entries {
                let Some(path) = self.paths.get(&(command, slot)).filter(|p| !p.is_empty()) else {
                    continue;
                };
                // A trailing backslash marks a directory; anything else is an archive.
                if path.ends_with(b"\\") {
                    if let Some(bytes) =
                        self.archives.read_file(&[path.as_slice(), name].concat())?
                    {
                        return Ok(Some(ResourceRead { bytes, key: None }));
                    }
                } else if let Some(read) = self
                    .archives
                    .read_archive_with_key(command, slot, path, name)?
                {
                    return Ok(Some(read));
                }
            }
        }
        Ok(None)
    }

    fn locate(
        &mut self,
        name: &[u8],
    ) -> Result<Option<ArchiveEntryKey>, Box<dyn Error + Send + Sync>> {
        let tables =
            std::iter::once((self.command, self.entries)).chain(self.extra.iter().copied());
        for (command, entries) in tables {
            for slot in 0..entries {
                let Some(path) = self.paths.get(&(command, slot)).filter(|p| !p.is_empty()) else {
                    continue;
                };
                if path.ends_with(b"\\") {
                    if resolve_present(
                        &*self.archives.fs,
                        &self.archives.root,
                        &[path.as_slice(), name].concat(),
                    )?
                    .is_some()
                    {
                        // Loose file shadows later archives; never bypass reading it.
                        return Ok(None);
                    }
                } else if let Some(key) = self.archives.locate_archive(command, slot, path, name)? {
                    return Ok(Some(key));
                }
            }
        }
        Ok(None)
    }
}
