//! Raw image bytes: next-read hint (0x140035a90/0x140036820) and LRU
//! (0x140037370/0x140037470). This is separate from CPZ index and decoded-image storage.
use super::ImageRead;
use crate::{
    format::cpz::lookup_key,
    host::resources::{ArchiveEntryKey, ResourceSource},
};
use std::{collections::VecDeque, error::Error};

struct Entry {
    key: Vec<u8>,
    bytes: Vec<u8>,
    /// Immutable archive entry that supplied `bytes`, if any (None for loose files / mocks).
    origin: Option<ArchiveEntryKey>,
}

pub(super) struct Cache {
    armed: bool,
    entries: VecDeque<Entry>,
    bytes: usize,
    limit: usize,
    max_entries: usize,
}
impl Default for Cache {
    fn default() -> Self {
        Self {
            armed: false,
            entries: VecDeque::new(),
            bytes: 0,
            // 0x140037230 constructor; configurable original startup limits are not modeled.
            limit: 32 * 1024 * 1024,
            // Additional research bound, including zero-length file entries.
            max_entries: 1024,
        }
    }
}
impl Cache {
    pub(super) fn set_limit(&mut self, bytes: usize) {
        self.limit = bytes;
        while self.bytes > self.limit {
            self.bytes -= self.entries.pop_back().expect("over limit").bytes.len();
        }
    }
    pub(super) fn arm(&mut self) {
        self.armed = true;
    }
    pub(super) fn is_armed(&self) -> bool {
        self.armed
    }
    /// Returns `Some(origin)` when `name` is currently cached in the `0x203f` raw cache
    /// (`origin` is `Some(key)` when those bytes came from an immutable archive entry, or
    /// `None` when they came from a loose file / non-archive source), and `None` on a miss.
    pub(super) fn entry_origin(
        &self,
        name: &[u8],
    ) -> Result<Option<Option<ArchiveEntryKey>>, Box<dyn Error + Send + Sync>> {
        let key = lookup_key(name)?;
        Ok(self
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.origin))
    }
    pub(super) fn touch(&mut self, key: &[u8]) -> bool {
        let Some(index) = self.entries.iter().position(|entry| entry.key == key) else {
            return false;
        };
        let entry = self.entries.remove(index).expect("found above");
        self.entries.push_front(entry);
        true
    }
    pub(super) fn read(
        &mut self,
        name: &[u8],
        source: &mut impl ResourceSource,
    ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        let Some(read) = self.begin(name, source)? else {
            return Ok(None);
        };
        if read.cache_key.is_none() {
            return Ok(Some(read.bytes));
        }
        let bytes = read.bytes.clone();
        self.finish(read);
        Ok(Some(bytes))
    }
    pub(super) fn begin(
        &mut self,
        name: &[u8],
        source: &mut impl ResourceSource,
    ) -> Result<Option<ImageRead>, Box<dyn Error + Send + Sync>> {
        // The original resets +24792 before lookup, including missing/failed reads.
        if !std::mem::take(&mut self.armed) {
            return Ok(source.read_with_key(name)?.map(|read| ImageRead {
                bytes: read.bytes,
                cache_key: None,
                origin: read.key,
            }));
        }
        let key = lookup_key(name)?;
        if self.touch(&key) {
            let entry = self.entries.front().expect("touched above");
            return Ok(Some(ImageRead {
                bytes: entry.bytes.clone(),
                cache_key: None,
                origin: entry.origin,
            }));
        }
        let Some(read) = source.read_with_key(name)? else {
            return Ok(None);
        };
        Ok(Some(ImageRead {
            bytes: read.bytes,
            cache_key: Some(key),
            origin: read.key,
        }))
    }
    pub(super) fn finish(&mut self, read: ImageRead) {
        let ImageRead {
            bytes,
            cache_key: Some(key),
            origin,
        } = read
        else {
            return;
        };
        // Recursive reads may have inserted the same key in the meantime.
        if let Some(index) = self.entries.iter().position(|entry| entry.key == key) {
            self.bytes -= self.entries.remove(index).expect("found above").bytes.len();
        }
        // An oversized insertion evicts all entries, including itself, in the original.
        // Keep ownership of the returned bytes and never reproduce a freed buffer access.
        if bytes.len() > self.limit {
            self.entries.clear();
            self.bytes = 0;
        } else {
            self.bytes += bytes.len();
            self.entries.push_front(Entry { key, bytes, origin });
            while self.bytes > self.limit || self.entries.len() > self.max_entries {
                self.bytes -= self.entries.pop_back().expect("over limit").bytes.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Files(BTreeMap<Vec<u8>, Vec<u8>>);
    impl ResourceSource for Files {
        fn read(&mut self, name: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
            Ok(self.0.get(name).cloned())
        }
    }
    fn read(cache: &mut Cache, source: &mut Files, name: &[u8]) -> Option<Vec<u8>> {
        cache.arm();
        cache.read(name, source).unwrap()
    }
    #[test]
    fn byte_limit_evicts_least_recently_used_after_hits_promote() {
        let mut cache = Cache {
            limit: 4,
            ..Cache::default()
        };
        let mut source = Files::default();
        for name in [b"a", b"b", b"c"] {
            source.0.insert(name.to_vec(), vec![name[0]; 2]);
        }
        read(&mut cache, &mut source, b"a");
        read(&mut cache, &mut source, b"b");
        source.0.clear();
        assert_eq!(read(&mut cache, &mut source, b"A"), Some(b"aa".to_vec()));
        source.0.insert(b"c".to_vec(), b"cc".to_vec());
        read(&mut cache, &mut source, b"c");
        assert_eq!(read(&mut cache, &mut source, b"b"), None);
        assert_eq!(read(&mut cache, &mut source, b"a"), Some(b"aa".to_vec()));
        assert_eq!(cache.bytes, 4);
    }
    #[test]
    fn oversized_file_clears_cache_without_losing_returned_bytes() {
        let mut cache = Cache {
            limit: 2,
            ..Cache::default()
        };
        let mut source = Files::default();
        source.0.insert(b"a".to_vec(), vec![1]);
        source.0.insert(b"big".to_vec(), vec![2; 3]);
        read(&mut cache, &mut source, b"a");
        assert_eq!(read(&mut cache, &mut source, b"big"), Some(vec![2; 3]));
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
    }
    #[test]
    fn metadata_is_bounded_and_shift_jis_trail_bytes_are_not_case_folded() {
        let mut cache = Cache {
            max_entries: 2,
            ..Cache::default()
        };
        let mut source = Files::default();
        for name in [b"a".as_slice(), b"\x81A", b"\x81a"] {
            source.0.insert(name.to_vec(), vec![]);
            read(&mut cache, &mut source, name);
        }
        assert_eq!(cache.entries.len(), 2);
        source.0.clear();
        assert_eq!(read(&mut cache, &mut source, b"a"), None);
        assert_eq!(read(&mut cache, &mut source, b"\x81A"), Some(vec![]));
        assert_eq!(read(&mut cache, &mut source, b"\x81a"), Some(vec![]));
    }
    #[test]
    fn decode_reads_insert_in_recursive_completion_order() {
        let mut cache = Cache {
            max_entries: 2,
            ..Cache::default()
        };
        let mut source = Files::default();
        for name in [b"outer", b"inner"] {
            source.0.insert(name.to_vec(), vec![1]);
        }
        cache.arm();
        let outer = cache.begin(b"outer", &mut source).unwrap().unwrap();
        cache.arm();
        let inner = cache.begin(b"inner", &mut source).unwrap().unwrap();
        assert!(cache.entries.is_empty());
        cache.finish(inner);
        cache.finish(outer);
        assert_eq!(cache.entries.front().unwrap().key, b"outer");
        source.0.insert(b"third".to_vec(), vec![3]);
        read(&mut cache, &mut source, b"third");
        source.0.clear();
        assert_eq!(read(&mut cache, &mut source, b"inner"), None);
        assert_eq!(read(&mut cache, &mut source, b"outer"), Some(vec![1]));
    }
}
