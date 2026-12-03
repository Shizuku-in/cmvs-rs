use cmvs_core::{
    host::resources::ResourceArchives, host::resources::ResourceKind,
    host::resources::ResourceSource,
};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "cmvs-resources-{}-{id}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        for dir in ["a", "b", "c"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        Self(root.canonicalize().unwrap())
    }
    fn put(&self, path: &str, bytes: &[u8]) {
        fs::write(self.0.join(path), bytes).unwrap();
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        for dir in ["a", "b", "c"] {
            for name in ["same.bin", "later.bin"] {
                let _ = fs::remove_file(self.0.join(dir).join(name));
            }
            let _ = fs::remove_dir(self.0.join(dir));
        }
        let _ = fs::remove_dir(&self.0);
    }
}
#[test]
fn resource_families_and_slot_limits_are_independent() {
    let root = Root::new();
    root.put("a/same.bin", b"image");
    root.put("b/same.bin", b"SE");
    root.put("c/same.bin", b"BGM");
    root.put("c/later.bin", b"outside SE slots");
    let paths = BTreeMap::from([
        ((0x2011, 9), b"a\\".to_vec()),
        ((0x2012, 3), b"b\\".to_vec()),
        ((0x2012, 4), b"c\\".to_vec()),
        ((0x2013, 3), b"c\\".to_vec()),
    ]);
    let mut archives = ResourceArchives::new(&root.0).unwrap();
    for (kind, expected) in [
        (ResourceKind::Image, b"image".as_slice()),
        (ResourceKind::SoundEffect, b"SE"),
        (ResourceKind::Music, b"BGM"),
    ] {
        assert_eq!(
            archives
                .with_paths(&paths, kind)
                .read(b"same.bin")
                .unwrap()
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::SoundEffect)
            .read(b"later.bin")
            .unwrap(),
        None
    );
}

#[test]
fn keyed_archives_reopen_when_only_the_parameters_change() {
    use cmvs_core::{format::cpz::ArchiveIndex, format::cpz::Cpz7Parameters};
    let root = Root::new();
    let bytes: Vec<_> = include_str!("../fixtures/cpz7-keyed.hex")
        .trim()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect();
    let keys = Cpz7Parameters::from([0x10203040, 0x89abcdef, 0xfedcba98, 0x76543210]);
    let index =
        ArchiveIndex::read_with_cpz7_parameters(&mut std::io::Cursor::new(&bytes), keys).unwrap();
    let name = &index.entries()[0].name;
    root.put("a/same.bin", &bytes);
    let paths = BTreeMap::from([((0x2011, 0), b"a\\same.bin".to_vec())]);
    let mut archives = ResourceArchives::new(&root.0).unwrap();
    archives.configure_parameters(&BTreeMap::from([((0x2011, 0), keys)]));
    let key = archives
        .with_paths(&paths, ResourceKind::Image)
        .locate(name)
        .unwrap()
        .unwrap();
    let mut other = ResourceArchives::new(&root.0).unwrap();
    other.configure_parameters(&BTreeMap::from([((0x2011, 0), keys)]));
    let other_key = other
        .with_paths(&paths, ResourceKind::Image)
        .locate(name)
        .unwrap()
        .unwrap();
    assert_ne!(key, other_key);
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::Image)
            .read(name)
            .unwrap()
            .unwrap(),
        b"synthetic CPZ7 payload 0!!!"
    );
    archives.configure_parameters(&BTreeMap::new());
    assert!(
        archives
            .with_paths(&paths, ResourceKind::Image)
            .read(name)
            .is_err()
    );
    archives.configure_parameters(&BTreeMap::from([((0x2011, 0), keys)]));
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::Image)
            .read(name)
            .unwrap()
            .unwrap(),
        b"synthetic CPZ7 payload 0!!!"
    );
}
#[test]
fn audio_roots_search_in_order_and_follow_reregistration() {
    let root = Root::new();
    root.put("a/same.bin", b"first");
    root.put("b/same.bin", b"second");
    root.put("b/later.bin", b"fallback");
    let mut paths = BTreeMap::from([
        ((0x2012, 0), b"a\\".to_vec()),
        ((0x2012, 1), b"b\\".to_vec()),
    ]);
    let mut archives = ResourceArchives::new(&root.0).unwrap();
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::SoundEffect)
            .read(b"same.bin")
            .unwrap()
            .unwrap(),
        b"first"
    );
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::SoundEffect)
            .read(b"later.bin")
            .unwrap()
            .unwrap(),
        b"fallback"
    );
    paths.insert((0x2012, 0), b"c\\".to_vec());
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::SoundEffect)
            .read(b"same.bin")
            .unwrap()
            .unwrap(),
        b"second"
    );
    paths.insert((0x2012, 0), b"missing.cpz".to_vec());
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::SoundEffect)
            .read(b"same.bin")
            .unwrap()
            .unwrap(),
        b"second"
    );
}
#[test]
fn shared_reader_confines_audio_paths_and_rejects_file_roots() {
    let root = Root::new();
    root.put("a/same.bin", b"valid");
    assert!(ResourceArchives::new(root.0.join("a/same.bin")).is_err());
    let paths = BTreeMap::from([((0x2013, 0), b"a\\".to_vec())]);
    let mut archives = ResourceArchives::new(&root.0).unwrap();
    assert!(
        archives
            .with_paths(&paths, ResourceKind::Music)
            .read(b"..\\..\\outside.bin")
            .is_err()
    );
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::Music)
            .read(b"absent.bin")
            .unwrap(),
        None
    );
}

#[test]
fn repeated_interior_separators_resolve_without_accepting_rooted_or_dot_paths() {
    use cmvs_core::{host::platform::DirectoryAssets, host::platform::PlatformAssets};
    let root = Root::new();
    root.put("a/same.bin", b"valid");
    let mut assets = DirectoryAssets::new(&root.0).unwrap();
    for name in [b"a\\\\same.bin".as_slice(), b"a//same.bin", b"a\\/same.bin"] {
        assert_eq!(assets.read(name).unwrap(), b"valid");
    }
    for name in [
        b"\\a\\same.bin".as_slice(),
        b"//a/same.bin",
        b"a/same.bin/",
        b"a//../a/same.bin",
        b"a//./same.bin",
        b"a//C:/same.bin",
    ] {
        assert!(assets.read(name).is_err(), "{name:?}");
    }
}

#[test]
fn scene_movie_registration_is_independent_and_searches_only_four_slots() {
    let root = Root::new();
    root.put("a/same.bin", b"image");
    root.put("b/same.bin", b"movie");
    root.put("c/later.bin", b"outside movie slots");
    let paths = BTreeMap::from([
        ((0x2011, 0), b"a\\".to_vec()),
        ((0x201a, 3), b"b\\".to_vec()),
        ((0x201a, 4), b"c\\".to_vec()),
    ]);
    let mut archives = ResourceArchives::new(&root.0).unwrap();
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::SceneMovie)
            .read(b"same.bin")
            .unwrap()
            .unwrap(),
        b"movie"
    );
    assert!(
        archives
            .with_paths(&paths, ResourceKind::SceneMovie)
            .read(b"later.bin")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::Image)
            .read(b"same.bin")
            .unwrap()
            .unwrap(),
        b"image"
    );
}

#[test]
fn resolve_under_distinguishes_missing_files_from_invalid_paths() {
    use cmvs_core::{host::filesystem::PathError, host::filesystem::resolve_under};
    let root = Root::new();
    let missing = resolve_under(&root.0, b"a/missing.bin").unwrap_err();
    assert!(missing.is_not_found());
    assert!(matches!(missing, PathError::Io(_)));

    let invalid = resolve_under(&root.0, b"../outside.bin").unwrap_err();
    assert!(!invalid.is_not_found());
    assert!(matches!(invalid, PathError::Format(_)));
}

#[test]
fn resolve_under_and_loose_directory_reads_fold_ascii_case_without_escaping_root() {
    use cmvs_core::host::filesystem::resolve_under;
    let root = Root::new();
    fs::create_dir_all(root.0.join("DATA/Music")).unwrap();
    fs::write(root.0.join("DATA/Music/BGM30.ogg"), b"vorbis").unwrap();

    let resolved = resolve_under(&root.0, br"data\music\bgm30.ogg").unwrap();
    assert_eq!(fs::read(resolved).unwrap(), b"vorbis");

    let mut archives = ResourceArchives::new(&root.0).unwrap();
    let paths = BTreeMap::from([((0x2013, 0), b"data\\music\\".to_vec())]);
    assert_eq!(
        archives
            .with_paths(&paths, ResourceKind::Music)
            .read(b"bgm30.ogg")
            .unwrap()
            .as_deref(),
        Some(&b"vorbis"[..])
    );

    #[cfg(unix)]
    {
        use cmvs_core::host::filesystem::PathError;

        let outside = crate::support::temp_dir::TempDir::new("escape");
        fs::write(outside.join("SECRET.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, root.0.join("LINKDIR")).unwrap();
        let escaped = resolve_under(&root.0, b"linkdir/secret.txt").unwrap_err();
        assert!(!escaped.is_not_found());
        assert!(matches!(escaped, PathError::Format(_)));
    }
}

#[test]
fn read_with_key_reports_archive_identity_and_omits_it_for_loose_overrides() {
    use cmvs_core::format::cpz::{ArchiveIndex, Cpz7Parameters};
    let root = Root::new();
    let archive_bytes: Vec<_> = include_str!("../fixtures/cpz7-keyed.hex")
        .trim()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect();
    let keys = Cpz7Parameters::from([0x10203040, 0x89abcdef, 0xfedcba98, 0x76543210]);
    let index =
        ArchiveIndex::read_with_cpz7_parameters(&mut std::io::Cursor::new(&archive_bytes), keys)
            .unwrap();
    let name = index.entries()[0].name.clone();
    root.put("b/same.bin", &archive_bytes);

    let paths = BTreeMap::from([
        ((0x2011, 0), b"a\\".to_vec()),
        ((0x2011, 1), b"b\\same.bin".to_vec()),
    ]);
    let mut archives = ResourceArchives::new(&root.0).unwrap();
    archives.configure_parameters(&BTreeMap::from([((0x2011, 1), keys)]));

    let read = archives
        .with_paths(&paths, ResourceKind::Image)
        .read_with_key(&name)
        .unwrap()
        .unwrap();
    assert_eq!(read.bytes, b"synthetic CPZ7 payload 0!!!");
    assert!(read.key.is_some());
    let archive_key = read.key;

    // A higher-priority loose file returns its bytes with key = None instead of the archive key.
    let loose_path = root.0.join("a").join(std::str::from_utf8(&name).unwrap());
    fs::write(&loose_path, b"loose override").unwrap();
    let loose = archives
        .with_paths(&paths, ResourceKind::Image)
        .read_with_key(&name)
        .unwrap()
        .unwrap();
    assert_eq!(loose.bytes, b"loose override");
    assert_eq!(loose.key, None);

    // Removing the loose override restores the archive payload and its original identity.
    fs::remove_file(&loose_path).unwrap();
    let restored = archives
        .with_paths(&paths, ResourceKind::Image)
        .read_with_key(&name)
        .unwrap()
        .unwrap();
    assert_eq!(restored.bytes, b"synthetic CPZ7 payload 0!!!");
    assert_eq!(restored.key, archive_key);
}

#[test]
fn shared_archive_cache_shares_ids_and_clears_preopened_slots() {
    use cmvs_core::{
        format::cpz::{ArchiveIndex, Cpz7Parameters},
        host::resources::SharedArchiveCache,
    };
    use std::sync::Arc;

    let root = Root::new();
    let archive_bytes: Vec<_> = include_str!("../fixtures/cpz7-keyed.hex")
        .trim()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect();
    let keys = Cpz7Parameters::from([0x10203040, 0x89abcdef, 0xfedcba98, 0x76543210]);
    let index =
        ArchiveIndex::read_with_cpz7_parameters(&mut std::io::Cursor::new(&archive_bytes), keys)
            .unwrap();
    let name = index.entries()[0].name.clone();
    root.put("a/same.bin", &archive_bytes);

    let paths = BTreeMap::from([((0x2011, 0), b"a\\same.bin".to_vec())]);
    let params = BTreeMap::from([((0x2011, 0), keys)]);

    let mut first = ResourceArchives::new(&root.0).unwrap();
    first.configure_parameters(&params);
    let local_key = first
        .with_paths(&paths, ResourceKind::Image)
        .locate(&name)
        .unwrap()
        .unwrap();

    // Attaching a shared cache after opening must drop the stale local slot so the
    // archive adopts the shared cache's stable archive_id.
    let shared = Arc::new(SharedArchiveCache::new());
    first.set_shared_archive_cache(Arc::clone(&shared));
    let first_shared_key = first
        .with_paths(&paths, ResourceKind::Image)
        .locate(&name)
        .unwrap()
        .unwrap();
    assert_ne!(first_shared_key, local_key);

    let mut second = ResourceArchives::new(&root.0).unwrap();
    second.configure_parameters(&params);
    second.set_shared_archive_cache(shared);
    let second_shared_key = second
        .with_paths(&paths, ResourceKind::Image)
        .locate(&name)
        .unwrap()
        .unwrap();
    assert_eq!(first_shared_key, second_shared_key);
}

#[test]
fn shared_archive_cache_scopes_identities_to_host_fs_namespace() {
    use cmvs_core::{
        format::{
            cpz::{ArchiveDirectory, ArchiveFile, Cpz6Index},
            pb3::{self, EncodeDepth},
        },
        host::{
            filesystem::{File, HostFile, HostFs, Metadata, OpenOptions},
            image::{self, ImageArchives, SharedDecodedCache},
            resources::SharedArchiveCache,
        },
        render::raster::RgbaImage,
    };
    use std::{
        io::{self, Cursor, Read, Seek, SeekFrom, Write},
        path::Path,
        sync::Arc,
    };

    struct MemFile(Cursor<Vec<u8>>);
    impl Read for MemFile {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Write for MemFile {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::ReadOnlyFilesystem,
                "read-only",
            ))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for MemFile {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }
    impl HostFile for MemFile {
        fn metadata(&self) -> io::Result<Metadata> {
            Ok(Metadata {
                len: self.0.get_ref().len() as u64,
                is_file: true,
                is_dir: false,
                is_symlink: false,
            })
        }
        fn sync_all(&self) -> io::Result<()> {
            Ok(())
        }
        fn try_lock(&self) -> io::Result<()> {
            Ok(())
        }
    }

    struct MemFs {
        files: BTreeMap<PathBuf, Vec<u8>>,
    }
    impl HostFs for MemFs {
        fn open(&self, path: &Path, _options: &OpenOptions) -> io::Result<File> {
            let data = self
                .files
                .get(path)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
            Ok(File::from_host(Box::new(MemFile(Cursor::new(
                data.clone(),
            )))))
        }
        fn metadata(&self, path: &Path) -> io::Result<Metadata> {
            if path == Path::new("/virtual") {
                return Ok(Metadata {
                    len: 0,
                    is_file: false,
                    is_dir: true,
                    is_symlink: false,
                });
            }
            let data = self
                .files
                .get(path)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
            Ok(Metadata {
                len: data.len() as u64,
                is_file: true,
                is_dir: false,
                is_symlink: false,
            })
        }
        fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
            self.metadata(path)
        }
        fn try_exists(&self, path: &Path) -> io::Result<bool> {
            Ok(path == Path::new("/virtual") || self.files.contains_key(path))
        }
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            if self.try_exists(path)? {
                Ok(path.to_path_buf())
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            }
        }
        fn absolute(&self, path: &Path) -> io::Result<PathBuf> {
            Ok(path.to_path_buf())
        }
        fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }
        fn remove_file(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }
        fn rename(&self, _from: &Path, _to: &Path) -> io::Result<()> {
            Ok(())
        }
    }

    let make_archive = |rgba: [u8; 4]| {
        let img = RgbaImage::new(2, 2, rgba.repeat(4)).unwrap();
        let pb3_bytes = pb3::encode(&img, EncodeDepth::Rgba32).unwrap();
        let mut out = Cursor::new(Vec::new());
        Cpz6Index::write(
            &mut out,
            &[ArchiveDirectory {
                name: Vec::new(),
                files: vec![ArchiveFile {
                    name: b"sprite.pb3".to_vec(),
                    data: pb3_bytes,
                }],
            }],
        )
        .unwrap();
        out.into_inner()
    };

    let red_fs: Arc<dyn HostFs> = Arc::new(MemFs {
        files: BTreeMap::from([(
            PathBuf::from("/virtual/same.cpz"),
            make_archive([255, 0, 0, 255]),
        )]),
    });
    let blue_fs: Arc<dyn HostFs> = Arc::new(MemFs {
        files: BTreeMap::from([(
            PathBuf::from("/virtual/same.cpz"),
            make_archive([0, 0, 255, 255]),
        )]),
    });

    let shared_archives = Arc::new(SharedArchiveCache::new());
    let shared_images = Arc::new(SharedDecodedCache::new(4 * 1024 * 1024));
    let paths = BTreeMap::from([((0x2011, 0), b"same.cpz".to_vec())]);

    let mut red_res_a = ResourceArchives::with_fs("/virtual", Arc::clone(&red_fs)).unwrap();
    red_res_a.set_shared_archive_cache(Arc::clone(&shared_archives));
    let mut red_res_b = ResourceArchives::with_fs("/virtual", Arc::clone(&red_fs)).unwrap();
    red_res_b.set_shared_archive_cache(Arc::clone(&shared_archives));
    let mut blue_res = ResourceArchives::with_fs("/virtual", Arc::clone(&blue_fs)).unwrap();
    blue_res.set_shared_archive_cache(Arc::clone(&shared_archives));

    let red_key_a = red_res_a
        .with_paths(&paths, ResourceKind::Image)
        .locate(b"sprite.pb3")
        .unwrap()
        .unwrap();
    let red_key_b = red_res_b
        .with_paths(&paths, ResourceKind::Image)
        .locate(b"sprite.pb3")
        .unwrap()
        .unwrap();
    let blue_key = blue_res
        .with_paths(&paths, ResourceKind::Image)
        .locate(b"sprite.pb3")
        .unwrap()
        .unwrap();
    assert_eq!(
        red_key_a, red_key_b,
        "same HostFs must share archive identity"
    );
    assert_ne!(red_key_a, blue_key, "distinct HostFs must not collide");

    let mut red_a = ImageArchives::with_fs("/virtual", Arc::clone(&red_fs)).unwrap();
    red_a.set_shared_archive_cache(Arc::clone(&shared_archives));
    red_a.set_shared_decoded_cache(Arc::clone(&shared_images));

    let mut blue = ImageArchives::with_fs("/virtual", Arc::clone(&blue_fs)).unwrap();
    blue.set_shared_archive_cache(Arc::clone(&shared_archives));
    blue.set_shared_decoded_cache(Arc::clone(&shared_images));

    let decoded_red = image::load(&mut red_a.with_paths(&paths), b"sprite.pb3")
        .unwrap()
        .unwrap();
    assert_eq!(&decoded_red.pixels.pixels()[..4], &[255, 0, 0, 255]);

    // SharedDecodedCache must not return red_fs's cached pixels for blue_fs.
    let decoded_blue = image::load(&mut blue.with_paths(&paths), b"sprite.pb3")
        .unwrap()
        .unwrap();
    assert_eq!(&decoded_blue.pixels.pixels()[..4], &[0, 0, 255, 255]);
}

#[test]
fn shared_archive_cache_coalesces_concurrent_parses_and_recovers_on_error() {
    use cmvs_core::{
        format::cpz::{ArchiveDirectory, ArchiveFile, Cpz6Index},
        host::{
            filesystem::{File, HostFile, HostFs, Metadata, OpenOptions},
            resources::SharedArchiveCache,
        },
    };
    use std::{
        io::{self, Cursor, Read, Seek, SeekFrom, Write},
        path::Path,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
        },
        thread,
    };

    struct Gate {
        entered: Mutex<bool>,
        released: Mutex<bool>,
        cv: Condvar,
    }
    impl Gate {
        fn new() -> Self {
            Self {
                entered: Mutex::new(false),
                released: Mutex::new(false),
                cv: Condvar::new(),
            }
        }
        fn enter_and_wait(&self) {
            *self.entered.lock().unwrap() = true;
            self.cv.notify_all();
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.cv.wait(released).unwrap();
            }
        }
        fn wait_entered(&self) {
            let mut entered = self.entered.lock().unwrap();
            while !*entered {
                entered = self.cv.wait(entered).unwrap();
            }
        }
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.cv.notify_all();
        }
    }

    struct InstrumentedFile {
        cursor: Cursor<Vec<u8>>,
        parse_reads: Arc<AtomicUsize>,
        counted: bool,
        gate: Option<Arc<Gate>>,
        fail_read: bool,
    }
    impl Read for InstrumentedFile {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.counted {
                self.counted = true;
                self.parse_reads.fetch_add(1, AtomicOrdering::SeqCst);
                if let Some(gate) = self.gate.take() {
                    gate.enter_and_wait();
                }
                if self.fail_read {
                    return Err(io::Error::other("injected header read failure"));
                }
            }
            self.cursor.read(buf)
        }
    }
    impl Write for InstrumentedFile {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::ReadOnlyFilesystem,
                "read-only",
            ))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for InstrumentedFile {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(pos)
        }
    }
    impl HostFile for InstrumentedFile {
        fn metadata(&self) -> io::Result<Metadata> {
            Ok(Metadata {
                len: self.cursor.get_ref().len() as u64,
                is_file: true,
                is_dir: false,
                is_symlink: false,
            })
        }
        fn sync_all(&self) -> io::Result<()> {
            Ok(())
        }
        fn try_lock(&self) -> io::Result<()> {
            Ok(())
        }
    }

    struct TestFs {
        files: BTreeMap<PathBuf, Vec<u8>>,
        reads: BTreeMap<PathBuf, Arc<AtomicUsize>>,
        first_open_gate: Mutex<BTreeMap<PathBuf, (Arc<Gate>, bool)>>,
    }
    impl HostFs for TestFs {
        fn open(&self, path: &Path, _options: &OpenOptions) -> io::Result<File> {
            let data = self
                .files
                .get(path)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
            let reads = Arc::clone(&self.reads[path]);
            let (gate, fail_read) = self
                .first_open_gate
                .lock()
                .unwrap()
                .remove(path)
                .map_or((None, false), |(g, f)| (Some(g), f));
            Ok(File::from_host(Box::new(InstrumentedFile {
                cursor: Cursor::new(data.clone()),
                parse_reads: reads,
                counted: false,
                gate,
                fail_read,
            })))
        }
        fn metadata(&self, path: &Path) -> io::Result<Metadata> {
            if path == Path::new("/virtual") {
                return Ok(Metadata {
                    len: 0,
                    is_file: false,
                    is_dir: true,
                    is_symlink: false,
                });
            }
            let data = self
                .files
                .get(path)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
            Ok(Metadata {
                len: data.len() as u64,
                is_file: true,
                is_dir: false,
                is_symlink: false,
            })
        }
        fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
            self.metadata(path)
        }
        fn try_exists(&self, path: &Path) -> io::Result<bool> {
            Ok(path == Path::new("/virtual") || self.files.contains_key(path))
        }
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            if self.try_exists(path)? {
                Ok(path.to_path_buf())
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            }
        }
        fn absolute(&self, path: &Path) -> io::Result<PathBuf> {
            Ok(path.to_path_buf())
        }
        fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }
        fn remove_file(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }
        fn rename(&self, _from: &Path, _to: &Path) -> io::Result<()> {
            Ok(())
        }
    }

    let build = |entry: &[u8], payload: &[u8]| {
        let mut out = Cursor::new(Vec::new());
        Cpz6Index::write(
            &mut out,
            &[ArchiveDirectory {
                name: Vec::new(),
                files: vec![ArchiveFile {
                    name: entry.to_vec(),
                    data: payload.to_vec(),
                }],
            }],
        )
        .unwrap();
        out.into_inner()
    };

    let same_path = PathBuf::from("/virtual/same.cpz");
    let other_path = PathBuf::from("/virtual/other.cpz");
    let fail_path = PathBuf::from("/virtual/fail.cpz");
    let same_reads = Arc::new(AtomicUsize::new(0));
    let other_reads = Arc::new(AtomicUsize::new(0));
    let fail_reads = Arc::new(AtomicUsize::new(0));
    let same_gate = Arc::new(Gate::new());
    let fail_gate = Arc::new(Gate::new());

    let fs: Arc<dyn HostFs> = Arc::new(TestFs {
        files: BTreeMap::from([
            (same_path.clone(), build(b"a.bin", b"alpha")),
            (other_path.clone(), build(b"b.bin", b"beta")),
            (fail_path.clone(), build(b"c.bin", b"gamma")),
        ]),
        reads: BTreeMap::from([
            (same_path.clone(), Arc::clone(&same_reads)),
            (other_path.clone(), Arc::clone(&other_reads)),
            (fail_path.clone(), Arc::clone(&fail_reads)),
        ]),
        first_open_gate: Mutex::new(BTreeMap::from([
            (same_path, (Arc::clone(&same_gate), false)),
            (fail_path, (Arc::clone(&fail_gate), true)),
        ])),
    });
    let shared = Arc::new(SharedArchiveCache::new());

    // 1. Thread 1 stalls inside same.cpz parse; Thread 2 waits on same.cpz; Thread 3
    //    opens unrelated other.cpz immediately without blocking on same.cpz.
    let same_paths = BTreeMap::from([((0x2011, 0), b"same.cpz".to_vec())]);
    let other_paths = BTreeMap::from([((0x2011, 0), b"other.cpz".to_vec())]);

    let t1 = {
        let fs = Arc::clone(&fs);
        let shared = Arc::clone(&shared);
        let paths = same_paths.clone();
        thread::spawn(move || {
            let mut archives = ResourceArchives::with_fs("/virtual", fs).unwrap();
            archives.set_shared_archive_cache(shared);
            archives
                .with_paths(&paths, ResourceKind::Image)
                .locate(b"a.bin")
                .unwrap()
                .unwrap()
        })
    };
    same_gate.wait_entered();

    let t2 = {
        let fs = Arc::clone(&fs);
        let shared = Arc::clone(&shared);
        let paths = same_paths.clone();
        thread::spawn(move || {
            let mut archives = ResourceArchives::with_fs("/virtual", fs).unwrap();
            archives.set_shared_archive_cache(shared);
            archives
                .with_paths(&paths, ResourceKind::Image)
                .locate(b"a.bin")
                .unwrap()
                .unwrap()
        })
    };

    // Unrelated archive opens and finishes while same.cpz is still stalled.
    let mut unrelated = ResourceArchives::with_fs("/virtual", Arc::clone(&fs)).unwrap();
    unrelated.set_shared_archive_cache(Arc::clone(&shared));
    let other_key = unrelated
        .with_paths(&other_paths, ResourceKind::Image)
        .locate(b"b.bin")
        .unwrap()
        .unwrap();
    assert_eq!(other_reads.load(AtomicOrdering::SeqCst), 1);

    // Give t2 a brief moment to enqueue behind t1, then release t1.
    thread::sleep(std::time::Duration::from_millis(20));
    same_gate.release();

    let k1 = t1.join().unwrap();
    let k2 = t2.join().unwrap();
    assert_eq!(k1, k2);
    assert_ne!(k1.archive_id, other_key.archive_id);
    assert_eq!(
        same_reads.load(AtomicOrdering::SeqCst),
        1,
        "concurrent opens of the same archive must parse its index only once"
    );

    // 2. If the first loader fails, waiting callers must not deadlock and must succeed
    //    when retrying on their own handle.
    let fail_paths = BTreeMap::from([((0x2011, 0), b"fail.cpz".to_vec())]);
    let f1 = {
        let fs = Arc::clone(&fs);
        let shared = Arc::clone(&shared);
        let paths = fail_paths.clone();
        thread::spawn(move || {
            let mut archives = ResourceArchives::with_fs("/virtual", fs).unwrap();
            archives.set_shared_archive_cache(shared);
            archives
                .with_paths(&paths, ResourceKind::Image)
                .locate(b"c.bin")
        })
    };
    fail_gate.wait_entered();
    let f2 = {
        let fs = Arc::clone(&fs);
        let shared = Arc::clone(&shared);
        let paths = fail_paths.clone();
        thread::spawn(move || {
            let mut archives = ResourceArchives::with_fs("/virtual", fs).unwrap();
            archives.set_shared_archive_cache(shared);
            archives
                .with_paths(&paths, ResourceKind::Image)
                .locate(b"c.bin")
                .unwrap()
                .unwrap()
        })
    };
    thread::sleep(std::time::Duration::from_millis(20));
    fail_gate.release();

    assert!(f1.join().unwrap().is_err());
    let recovered = f2.join().unwrap();
    assert_eq!(recovered.entry_index, 0);
    assert_eq!(fail_reads.load(AtomicOrdering::SeqCst), 2);
}
