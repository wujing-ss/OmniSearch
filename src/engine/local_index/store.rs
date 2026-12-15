use super::*;
use hashbrown::HashTable;
use indexmap::IndexMap;
use rusqlite::{params, Connection};
use std::ffi::OsStr;
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

#[derive(Default)]
pub(super) struct IndexStore {
    pub(super) dirs: IndexMap<PathBuf, Directory>,
    pub(super) len: usize,
    dirty: HashSet<PathBuf>,
}

fn compute_pinyin_initials(name: &str) -> Option<String> {
    use pinyin::ToPinyin;
    let mut initials = String::new();
    let mut has_hanzi = false;

    for ch in name.chars() {
        if let Some(py) = ch.to_pinyin() {
            if let Some(first) = py.plain().chars().next() {
                initials.push(first.to_ascii_lowercase());
                has_hanzi = true;
            }
        } else if ch.is_ascii_alphanumeric() {
            initials.push(ch.to_ascii_lowercase());
        }
    }

    has_hanzi.then_some(initials)
}

fn hash(name: &OsStr) -> u64 {
    static HASHER: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    HASHER.hash_one(name)
}

// Small folders need only one allocation. Larger ones have a secondary
// offset index for efficient updates. Searches always walk the packed bytes.
const INDEX_THRESHOLD: usize = 48;
#[derive(Default)]
pub(super) struct Directory {
    data: Vec<u8>,
    offsets: Option<Box<HashTable<usize>>>,
    count: usize,
    discarded: usize,
    dirty: bool,
    pub(super) has_non_ascii: bool,
}

// Common case: flags + one byte of name length. Wide names and pinyin
// use two u16 lengths. Only the low flag bits change during reconciliation.
// The SQLite cache remains portable JSON and never supplies raw offsets.
const WIDE: u8 = 16;
fn header_len(name: usize, initials: usize) -> usize {
    if name <= u8::MAX as usize && initials == 0 {
        2
    } else {
        5
    }
}
const DIR: u8 = 1;
const ASCII: u8 = 2;
const SEEN: u8 = 4;
const REMOVED: u8 = 8;

pub(super) struct Entry<'a> {
    pub(super) name: &'a OsStr,
    pub(super) initials: Option<&'a str>,
    pub(super) is_dir: bool,
    pub(super) ascii: bool,
}

impl<'a> Entry<'a> {
    fn read(data: &'a [u8]) -> (Self, usize) {
        let flags = data[0];
        let (start, end, next) = if flags & WIDE == 0 {
            let end = 2 + usize::from(data[1]);
            (2, end, end)
        } else {
            let end = 5 + usize::from(u16::from_le_bytes([data[1], data[2]]));
            (
                5,
                end,
                end + usize::from(u16::from_le_bytes([data[3], data[4]])),
            )
        };
        // SAFETY: insert writes the exact length and bytes from a single OsStr.
        // Only flags are mutated. compact moves complete records, including headers.
        let name = unsafe { OsStr::from_encoded_bytes_unchecked(&data[start..end]) };
        let initials = if end == next {
            None
        } else {
            std::str::from_utf8(&data[end..next]).ok()
        };
        (
            Self {
                name,
                initials,
                is_dir: flags & DIR != 0,
                ascii: flags & ASCII != 0,
            },
            next,
        )
    }
}

#[test]
fn packed_entries_preserve_boundaries_after_compaction() {
    let mut d = Directory::default();
    let wide = "高".repeat(90);
    let short = "x".repeat(255);
    for (name, py) in [
        ("old", None),
        (short.as_str(), None),
        (wide.as_str(), None),
        ("微信", Some("wx")),
    ] {
        d.insert(OsStr::new(name), false, py, true);
    }
    assert_eq!(d.remove(OsStr::new("old")), Some(false));
    d.compact(true);
    assert_eq!(d.data.len(), 2 + 255 + 5 + 270 + 5 + 6 + 2);
    let entries: Vec<_> = d
        .iter()
        .map(|e| (e.name.to_str().unwrap(), e.initials))
        .collect();
    assert_eq!(
        entries,
        [
            (short.as_str(), None),
            (wide.as_str(), None),
            ("微信", Some("wx"))
        ]
    );
}

impl Directory {
    pub(super) fn iter(&self) -> impl Iterator<Item = Entry<'_>> {
        self.records().map(|(_, e)| e)
    }

    fn records(&self) -> impl Iterator<Item = (usize, Entry<'_>)> {
        let mut pos = 0;
        std::iter::from_fn(move || {
            while pos < self.data.len() {
                let start = pos;
                let (e, len) = Entry::read(&self.data[pos..]);
                pos += len;
                if self.data[start] & REMOVED == 0 {
                    return Some((start, e));
                }
            }
            None
        })
    }

    fn find(&self, name: &OsStr) -> Option<usize> {
        match &self.offsets {
            Some(offsets) => offsets
                .find(hash(name), |&at| {
                    Entry::read(&self.data[at..]).0.name == name
                })
                .copied(),
            None => self
                .records()
                .find(|(_, e)| e.name == name)
                .map(|(at, _)| at),
        }
    }

    fn find_for_update(&mut self, name: &OsStr) -> Option<usize> {
        // Search walks the records directly. Only an actual change or rescan
        // needs to rebuild a large directory's lookup table.
        if self.offsets.is_none() && self.count >= INDEX_THRESHOLD {
            self.reindex();
        }
        self.find(name)
    }

    fn reindex(&mut self) {
        self.offsets = (self.count >= INDEX_THRESHOLD).then(|| {
            let mut table = HashTable::with_capacity(self.count);
            for (pos, e) in self.records() {
                table.insert_unique(hash(e.name), pos, |&at| {
                    hash(Entry::read(&self.data[at..]).0.name)
                });
            }
            Box::new(table)
        });
    }

    fn insert(&mut self, name: &OsStr, is_dir: bool, initials: Option<&str>, seen: bool) {
        let raw = name.as_encoded_bytes();
        let py = initials.unwrap_or_default().as_bytes();
        let pos = self.data.len();
        let mut flags = if is_dir { DIR } else { 0 };
        if seen {
            flags |= SEEN;
        }
        if raw.is_ascii() {
            flags |= ASCII;
        } else {
            self.has_non_ascii = true;
        }
        if header_len(raw.len(), py.len()) == 2 {
            self.data.extend_from_slice(&[flags, raw.len() as u8]);
        } else {
            self.data.push(flags | WIDE);
            // Windows path components are at most 255 UTF-16 code units.
            self.data
                .extend_from_slice(&u16::try_from(raw.len()).unwrap().to_le_bytes());
            self.data
                .extend_from_slice(&u16::try_from(py.len()).unwrap().to_le_bytes());
        }
        self.data.extend_from_slice(raw);
        self.data.extend_from_slice(py);
        self.count += 1;
        if let Some(offsets) = &mut self.offsets {
            offsets.insert_unique(hash(name), pos, |&at| {
                hash(Entry::read(&self.data[at..]).0.name)
            });
        } else if self.count == INDEX_THRESHOLD {
            self.reindex();
        }
    }

    fn remove(&mut self, name: &OsStr) -> Option<bool> {
        let pos = self.find_for_update(name)?;
        let (entry, len) = Entry::read(&self.data[pos..]);
        let was_dir = entry.is_dir;
        if let Some(offsets) = &mut self.offsets {
            offsets
                .find_entry(hash(name), |&at| at == pos)
                .unwrap()
                .remove();
        }
        self.data[pos] |= REMOVED;
        self.discarded += len;
        self.count -= 1;
        if self.discarded > self.data.len() / 4 {
            self.compact(false);
        }
        Some(was_dir)
    }

    fn begin_scan(&mut self) {
        let mut pos = 0;
        while pos < self.data.len() {
            self.data[pos] &= !SEEN;
            pos += Entry::read(&self.data[pos..]).1;
        }
    }

    fn compact(&mut self, keep_seen_only: bool) {
        let mut dst = 0;
        let mut src = 0;
        let mut count = 0;
        self.has_non_ascii = false;
        while src < self.data.len() {
            let flags = self.data[src];
            let len = Entry::read(&self.data[src..]).1;
            if flags & REMOVED == 0 && (!keep_seen_only || flags & SEEN != 0) {
                if src != dst {
                    self.data.copy_within(src..src + len, dst);
                }
                self.has_non_ascii |= flags & ASCII == 0;
                dst += len;
                count += 1;
            }
            src += len;
        }
        if dst != self.data.len() {
            self.count = count;
            self.discarded = 0;
            self.data.truncate(dst);
            self.reindex();
        }
        if self.data.capacity() > dst + 16 {
            self.data.shrink_to_fit();
        }
    }
}

impl IndexStore {
    pub(super) fn upsert(&mut self, path: &Path, is_dir: bool) {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return;
        };
        let dir = if let Some(dir) = self.dirs.get_mut(parent) {
            dir
        } else {
            // Avoid doubling a mostly stable directory table on the first new folder.
            if self.dirs.len() == self.dirs.capacity() && self.dirs.len() >= 4096 {
                self.dirs.reserve_exact(self.dirs.len() / 8);
            }
            self.dirs.entry(parent.to_owned()).or_default()
        };
        if let Some(pos) = dir.find_for_update(name) {
            let flags = &mut dir.data[pos];
            *flags |= SEEN;
            if (*flags & DIR != 0) == is_dir {
                return;
            }
            *flags ^= DIR;
        } else {
            let ascii = name.as_encoded_bytes().is_ascii();
            let initials = if ascii {
                None
            } else {
                compute_pinyin_initials(&name.to_string_lossy())
            };
            dir.insert(name, is_dir, initials.as_deref(), true);
            self.len += 1;
        }
        if !dir.dirty {
            dir.dirty = true;
            self.dirty.insert(parent.to_owned());
        }
    }

    pub(super) fn remove_path_and_children(&mut self, path: &Path) {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            if let Some(dir) = self.dirs.get_mut(parent) {
                if let Some(was_dir) = dir.remove(name) {
                    self.len -= 1;
                    self.dirty.insert(parent.to_owned());
                    if dir.count == 0 {
                        self.dirs.swap_remove(parent);
                    }
                    if !was_dir {
                        return;
                    }
                }
            }
        }
        self.dirs.retain(|parent, dir| {
            if !parent.starts_with(path) {
                return true;
            }
            self.len -= dir.count;
            self.dirty.insert(parent.clone());
            false
        });
    }

    pub(super) fn contains_file(&self, path: &Path) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        self.dirs
            .get(parent)
            .is_some_and(|dir| dir.find(name).is_some_and(|pos| dir.data[pos] & DIR == 0))
    }

    pub(super) fn release_scan_cache(&mut self) {
        for dir in self.dirs.values_mut() {
            dir.offsets = None;
        }
        if self.dirs.capacity() > self.dirs.len() + 4096 {
            self.dirs.shrink_to_fit();
        }
        // The first scan can dirty tens of thousands of directories.
        if self.dirty.capacity() > 1024 {
            self.dirty.shrink_to_fit();
        }
    }

    pub(super) fn begin_scan(&mut self) {
        for dir in self.dirs.values_mut() {
            dir.begin_scan();
        }
    }

    pub(super) fn finish_scan(&mut self) {
        self.dirs.retain(|parent, dir| {
            let old = dir.count;
            dir.compact(true);
            if dir.count != old {
                self.len -= old - dir.count;
                self.dirty.insert(parent.clone());
            }
            dir.count != 0
        });
    }
}

#[derive(serde::Deserialize)]
struct CachedName<'a>(
    #[serde(borrow)] std::borrow::Cow<'a, str>,
    bool,
    Option<Box<str>>,
);

/// Restore a directory at a time. The scanner verifies membership before reusing the cache.
pub(super) fn restore(
    db: &Path,
    roots: &[PathBuf],
    excluded: &HashSet<String>,
    store: &RwLock<IndexStore>,
    mut publish: impl FnMut(usize),
    current: impl Fn() -> bool,
) -> anyhow::Result<()> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // The cache often sits after the much larger text index. This read-only
    // mapping lives only until restore returns and faults in accessed pages.
    if cfg!(target_pointer_width = "64") {
        conn.execute_batch("PRAGMA mmap_size=2147418112")?;
    }
    // Keep directory records contiguous for the hot linear search loop.
    let count: usize = conn.query_row("SELECT count(*) FROM name_cache", [], |r| r.get(0))?;
    store.write().unwrap().dirs.reserve_exact(count + 256);
    let mut stmt =
        conn.prepare("SELECT parent,children FROM name_cache ORDER BY priority, parent")?;
    let mut rows = stmt.query([])?;
    let mut found = false;
    while let Some(row) = rows.next()? {
        if !current() {
            return Ok(());
        }
        found = true;
        let parent = PathBuf::from(row.get::<_, String>(0)?);
        if !in_scope(&parent, roots, excluded) {
            store.write().unwrap().dirty.insert(parent);
            continue;
        }
        let Ok(names) = serde_json::from_slice::<Vec<CachedName>>(row.get_ref(1)?.as_blob()?)
        else {
            store.write().unwrap().dirty.insert(parent);
            continue;
        };
        let mut dir = Directory {
            data: Vec::with_capacity(
                names
                    .iter()
                    .map(|CachedName(name, _, py)| {
                        let n = py.as_deref().map_or(0, str::len);
                        header_len(name.len(), n) + name.len() + n
                    })
                    .sum(),
            ),
            ..Default::default()
        };
        for CachedName(name, is_dir, initials) in names {
            if name.len() > u16::MAX as usize
                || initials
                    .as_deref()
                    .is_some_and(|s| s.len() > u16::MAX as usize)
                || Path::new(name.as_ref()).file_name() != Some(OsStr::new(name.as_ref()))
                || (is_dir && excluded.contains(&name.to_lowercase()))
            {
                dir.dirty = true;
                continue;
            }
            let raw = OsStr::new(name.as_ref());
            if dir.find(raw).is_some() {
                dir.dirty = true;
                continue;
            }
            dir.insert(raw, is_dir, initials.as_deref(), false);
        }
        let mut guard = store.write().unwrap();
        if !current() {
            return Ok(());
        }
        if dir.dirty {
            guard.dirty.insert(parent.clone());
        }
        guard.len += dir.count;
        guard.dirs.insert(parent, dir);
        let n = guard.len;
        drop(guard);
        publish(n);
    }
    // On upgrade the original database only knows files with an indexed body.
    if !found {
        let mut stmt = conn.prepare("SELECT path FROM files")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if !current() {
                break;
            }
            let path = PathBuf::from(row.get::<_, String>(0)?);
            if in_scope(&path, roots, excluded) {
                let mut guard = store.write().unwrap();
                if !current() {
                    break;
                }
                guard.upsert(&path, false);
                let n = guard.len;
                drop(guard);
                publish(n);
            }
        }
    }
    Ok(())
}

/// Commit only directories whose names changed; do not hold the search lock during disk I/O.
pub(super) fn persist(
    db: &Path,
    store: &RwLock<IndexStore>,
    current: impl Fn() -> bool,
) -> anyhow::Result<usize> {
    let dirty: Vec<_> = store.read().unwrap().dirty.iter().cloned().collect();
    if dirty.is_empty() {
        return Ok(0);
    }
    let mut conn = Connection::open(db)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA journal_size_limit=16777216;")?;
    for batch in dirty.chunks(128) {
        if !current() {
            break;
        }
        let mut updates = Vec::with_capacity(batch.len());
        for parent in batch {
            let guard = store.read().unwrap();
            let data = if let Some(dir) = guard.dirs.get(parent) {
                let rows: Vec<_> = dir
                    .iter()
                    .filter_map(|e| Some((e.name.to_str()?, e.is_dir, e.initials)))
                    .collect();
                Some(serde_json::to_vec(&rows)?)
            } else {
                None
            };
            updates.push((parent, data));
        }
        let tx = conn.transaction()?;
        for (parent, data) in updates {
            let Some(path) = parent.to_str() else {
                continue;
            };
            if let Some(bytes) = data {
                let priority = path
                    .split(['\\', '/'])
                    .map(subdir_priority_rank)
                    .min()
                    .unwrap_or(1);
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO name_cache(parent,children,priority) VALUES(?1,?2,?3)",
                )?
                .execute(params![path, bytes, priority])?;
            } else {
                tx.prepare_cached("DELETE FROM name_cache WHERE parent=?1")?
                    .execute([path])?;
            }
        }
        if !current() {
            break;
        }
        tx.commit()?;
        let mut guard = store.write().unwrap();
        if !current() {
            break;
        }
        for parent in batch {
            guard.dirty.remove(parent);
            if let Some(dir) = guard.dirs.get_mut(parent) {
                dir.dirty = false;
                dir.offsets = None;
            }
        }
    }
    Ok(dirty.len())
}
