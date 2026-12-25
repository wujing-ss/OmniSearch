use super::usage::Usage;
use super::{normalize_extensions, path_extension};
use crate::config::{dedupe_roots, ContentFileTypes};
use crate::engine::fts_index::{metadata_mtime_ns, FtsIndexEngine};
use crate::model::UnifiedHit;
mod store;
use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use store::IndexStore;

enum WatchMessage {
    Changed(Event),
    Lost,
    Stop,
}

struct WatchHandle(mpsc::Sender<WatchMessage>);

impl Drop for WatchHandle {
    fn drop(&mut self) {
        // Interrupt the blocking receive both on reload and on engine shutdown.
        let _ = self.0.send(WatchMessage::Stop);
    }
}

pub struct LocalIndexEngine {
    pub(super) usage: Arc<Usage>,
    scan_lock: Arc<Mutex<()>>,
    revision: Arc<AtomicUsize>,
    store: Arc<RwLock<IndexStore>>,
    is_scanning: Arc<AtomicBool>,
    indexed_count: Arc<AtomicUsize>,
    generation: Arc<AtomicU64>,
    fts: Option<Arc<FtsIndexEngine>>,
    content_types: Arc<RwLock<ContentFileTypes>>,
    on_change: Option<super::IndexChanged>,
    watcher: Mutex<Option<WatchHandle>>,
    scanner_threads: Mutex<Vec<thread::JoinHandle<()>>>,
    watcher_threads: Mutex<Vec<thread::JoinHandle<()>>>,
    shutdown: AtomicBool,
    pub(super) watch_error: Mutex<Option<String>>,
    reload_lock: Mutex<()>,
}

impl LocalIndexEngine {
    pub fn new(
        roots: Vec<PathBuf>,
        exclude_dirs: Vec<String>,
        content_types: ContentFileTypes,
        fts: Option<Arc<FtsIndexEngine>>,
        on_change: Option<super::IndexChanged>,
        usage: Arc<Usage>,
    ) -> Arc<Self> {
        let engine = Arc::new(Self {
            usage,
            scan_lock: Arc::default(),
            revision: Arc::default(),
            store: Arc::new(RwLock::new(IndexStore::default())),
            is_scanning: Arc::new(AtomicBool::new(false)),
            indexed_count: Arc::new(AtomicUsize::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            fts,
            content_types: Arc::new(RwLock::new(content_types.clone())),
            on_change,
            watcher: Mutex::new(None),
            scanner_threads: Mutex::new(Vec::new()),
            watcher_threads: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            watch_error: Mutex::default(),
            reload_lock: Mutex::default(),
        });

        engine.reload_roots(roots, exclude_dirs, content_types);
        engine
    }

    #[cfg(test)]
    pub fn new_empty() -> Arc<Self> {
        Arc::new(Self {
            usage: Arc::new(Usage::open(Path::new(":memory:")).unwrap()),
            scan_lock: Arc::default(),
            revision: Arc::default(),
            store: Arc::new(RwLock::new(IndexStore::default())),
            is_scanning: Arc::new(AtomicBool::new(false)),
            indexed_count: Arc::new(AtomicUsize::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            fts: None,
            content_types: Arc::new(RwLock::new(ContentFileTypes::default())),
            on_change: None,
            watcher: Mutex::new(None),
            scanner_threads: Mutex::new(Vec::new()),
            watcher_threads: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            watch_error: Mutex::default(),
            reload_lock: Mutex::default(),
        })
    }

    #[cfg(test)]
    pub fn insert_entry_for_test(&self, path: PathBuf, is_dir: bool) {
        let mut store = self.store.write().unwrap();
        store.upsert(&path, is_dir);
        self.indexed_count.store(store.len, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn remove_entry_for_test(&self, path: &Path) {
        let mut store = self.store.write().unwrap();
        store.remove_path_and_children(path);
        self.indexed_count.store(store.len, Ordering::Relaxed);
    }

    pub fn revision(&self) -> usize {
        self.revision.load(Ordering::Acquire)
    }

    pub fn counts(&self) -> (usize, bool) {
        (
            self.indexed_count.load(Ordering::Relaxed),
            self.is_scanning.load(Ordering::Relaxed),
        )
    }

    pub fn reload_roots(
        self: &Arc<Self>,
        roots: Vec<PathBuf>,
        exclude_dirs: Vec<String>,
        content_types: ContentFileTypes,
    ) {
        let _guard = self.reload_lock.lock().unwrap();
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        self.restart(roots, exclude_dirs, content_types);
    }

    pub fn shutdown_until(&self, deadline: Instant) -> bool {
        self.shutdown.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.is_scanning.store(false, Ordering::Release);

        // Acquire reload_lock within the shared deadline so an active reload cannot stall shutdown.
        let _reload_guard = crate::lifecycle::try_lock_until(&self.reload_lock, deadline);
        if let Ok(mut w) = self.watcher.lock() {
            w.take();
        }

        let mut all_stopped = _reload_guard.is_some();
        let watchers = self
            .watcher_threads
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let scanners = self
            .scanner_threads
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        for handle in watchers.into_iter().chain(scanners) {
            all_stopped &= crate::lifecycle::join_until(handle, deadline);
        }
        all_stopped
    }
    fn restart(
        self: &Arc<Self>,
        roots: Vec<PathBuf>,
        exclude_dirs: Vec<String>,
        content_types: ContentFileTypes,
    ) {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        if let Ok(mut ct) = self.content_types.write() {
            *ct = content_types.clone();
        }

        if let Some(fts_ref) = &self.fts {
            fts_ref.clear_pending_queue();
            fts_ref.configure_ocr(&content_types);
        }

        self.watcher.lock().unwrap().take();

        let exclude_set: HashSet<String> =
            exclude_dirs.into_iter().map(|s| s.to_lowercase()).collect();

        let valid_roots = dedupe_roots(roots);
        self.watch_error.lock().unwrap().take();

        self.is_scanning.store(true, Ordering::Release);
        let (ready_tx, ready_rx) = mpsc::channel();
        self.start_watcher(gen, valid_roots.clone(), exclude_set.clone(), ready_tx);
        self.start_scanner(
            gen,
            valid_roots.into_iter().filter(|p| p.is_dir()).collect(),
            exclude_set,
            content_types,
            ready_rx,
        );
    }

    fn start_scanner(
        &self,
        gen: u64,
        roots: Vec<PathBuf>,
        exclude_set: HashSet<String>,
        content_types: ContentFileTypes,
        watcher_ready: mpsc::Receiver<()>,
    ) {
        let store = Arc::clone(&self.store);
        let is_scanning = Arc::clone(&self.is_scanning);
        let indexed_count = Arc::clone(&self.indexed_count);
        let generation = Arc::clone(&self.generation);
        let fts = self.fts.clone();
        let on_change = self.on_change.clone();

        let scan_lock = self.scan_lock.clone();
        let revision = self.revision.clone();
        let usage = self.usage.snapshot();

        let handle = thread::spawn(move || {
            crate::platform::window::set_current_thread_below_normal_priority();
            let _exclusive = scan_lock.lock().unwrap();
            let current = || generation.load(Ordering::Acquire) == gen;
            if !current() {
                return;
            }
            let mut last_paint = Instant::now();
            let mut publish = |n: usize| {
                let old = indexed_count.swap(n, Ordering::Relaxed);
                if old != n && (old == 0 || last_paint.elapsed() >= Duration::from_millis(180)) {
                    notify_change(&revision, on_change.as_ref());
                    last_paint = Instant::now();
                }
            };
            // Restore in the background, making each directory searchable as soon as it arrives.
            if gen == 1 {
                if let Some(fts) = &fts {
                    if let Err(e) = store::restore(
                        &fts.db_path,
                        &roots,
                        &exclude_set,
                        &store,
                        &mut publish,
                        current,
                    ) {
                        eprintln!("Filename cache unavailable: {e}");
                    }
                }
            }
            // Subscribe before enumeration so changes behind the scan cursor aren't lost.
            // If the watcher is unavailable its sender drops and scanning still proceeds.
            let _ = watcher_ready.recv();
            if !current() {
                return;
            }
            store.write().unwrap().begin_scan();
            notify_change(&revision, on_change.as_ref());

            // Bound the metadata backlog while letting file enumeration and SQLite overlap.
            let (meta_tx, meta_rx) = mpsc::sync_channel::<Vec<(PathBuf, bool, i64, i64)>>(16);
            let meta_sync_handle = fts.as_ref().map(|fts_ref| {
                let fts_bg = Arc::clone(fts_ref);
                let gen_bg = Arc::clone(&generation);
                thread::spawn(move || {
                    crate::platform::window::set_current_thread_below_normal_priority();
                    while let Ok(chunk) = meta_rx.recv() {
                        if gen_bg.load(Ordering::Acquire) != gen {
                            return;
                        }
                        if let Ok(tasks) = fts_bg.sync_scanned_batch(&chunk) {
                            for t in tasks {
                                fts_bg.enqueue_task(t);
                            }
                        }
                    }
                })
            });
            let (mut walk_targets, root_files) =
                expand_and_prioritize_roots(&roots, &exclude_set, &content_types);
            let used = usage.by_directory();
            walk_targets.sort_by_cached_key(|(path, _)| {
                let hot = used.keys().any(|dir| dir.starts_with(path));
                (
                    !hot,
                    subdir_priority_rank(&path.file_name().unwrap_or_default().to_string_lossy()),
                )
            });
            let mut batch = Vec::with_capacity(1024);
            let mut meta = Vec::with_capacity(200);
            let mut flush = |batch: &mut Vec<(PathBuf, bool)>| {
                if batch.is_empty() {
                    return;
                }
                let mut guard = store.write().unwrap();
                for (path, is_dir) in batch.drain(..) {
                    guard.upsert(&path, is_dir);
                }
                let n = guard.len;
                drop(guard);
                publish(n);
            };
            for (path, size, time, supported) in root_files {
                if supported {
                    meta.push((path.clone(), false, size, time));
                }
                batch.push((path, false));
            }
            let mut last_batch = Instant::now();
            let scan_pool = scan_parallelism();
            for (target, include_root) in walk_targets {
                if !current() {
                    return;
                }
                for item in walk(&target, &exclude_set)
                    .parallelism(scan_pool.clone())
                    .into_iter()
                    .flatten()
                {
                    if !current() {
                        return;
                    }
                    if !include_root && item.depth() == 0 {
                        continue;
                    }
                    let path = item.path();
                    if crate::storage::is_data_file(&path) {
                        continue;
                    }
                    let is_dir = item.file_type().is_dir();
                    if !is_dir && content_types.allows_path(&path) {
                        if let Ok(m) = item.metadata() {
                            meta.push((path.clone(), false, m.len() as i64, metadata_mtime_ns(&m)));
                        }
                    }
                    batch.push((path, is_dir));
                    if batch.len() >= 1024 || last_batch.elapsed() >= Duration::from_millis(75) {
                        flush(&mut batch);
                        last_batch = Instant::now();
                    }
                    if meta.len() >= 200 {
                        let _ = meta_tx.send(std::mem::replace(&mut meta, Vec::with_capacity(200)));
                    }
                }
                // A small Documents or Desktop folder shouldn't wait behind a large drive.
                flush(&mut batch);
                if !meta.is_empty() {
                    let _ = meta_tx.send(std::mem::take(&mut meta));
                }
            }
            drop(scan_pool);
            flush(&mut batch);
            if !meta.is_empty() {
                let _ = meta_tx.send(meta);
            }
            drop(meta_tx);
            if let Some(handle) = meta_sync_handle {
                let _ = handle.join();
            }
            if !current() {
                return;
            }
            {
                let mut guard = store.write().unwrap();
                guard.finish_scan();
                indexed_count.store(guard.len, Ordering::Relaxed);
            }
            if let Some(fts) = &fts {
                {
                    let names = store.read().unwrap();
                    if let Err(e) = fts.reconcile_deleted_paths(|path| {
                        names.contains_file(path) && content_types.allows_path(path)
                    }) {
                        eprintln!("Content reconciliation failed: {e}");
                    }
                }
                fts.release_idle_pages();
                if let Err(e) = store::persist(&fts.db_path, &store, current) {
                    eprintln!("Filename cache write failed: {e}");
                }
            }
            if !current() {
                return;
            }
            store.write().unwrap().release_scan_cache();
            // Release temporary scan allocations before asking the Windows heap
            // to decommit free pages. Never evict live data from the working set.
            drop(batch);
            trim_scan_heap();
            is_scanning.store(false, Ordering::Release);
            notify_change(&revision, on_change.as_ref());
        });
        let mut threads = self.scanner_threads.lock().unwrap();
        threads.retain(|h| !h.is_finished());
        threads.push(handle);
    }

    fn start_watcher(
        self: &Arc<Self>,
        gen: u64,
        roots: Vec<PathBuf>,
        exclude_set: HashSet<String>,
        ready: mpsc::Sender<()>,
    ) {
        if roots.is_empty() {
            return;
        }

        let weak = Arc::downgrade(self);
        let (evt_tx, evt_rx) = mpsc::channel();
        *self.watcher.lock().unwrap() = Some(WatchHandle(evt_tx.clone()));

        let store = Arc::clone(&self.store);
        let indexed_count = Arc::clone(&self.indexed_count);
        let generation = Arc::clone(&self.generation);
        let fts = self.fts.clone();
        let content_types = Arc::clone(&self.content_types);
        let scan_lock = self.scan_lock.clone();
        let revision = self.revision.clone();
        let scanning = self.is_scanning.clone();
        let on_change = self.on_change.clone();

        let handle = thread::spawn(move || {
            // Only retry this generation. A settings change cancels stale recovery.
            let recover = |message: String, delay: u64| {
                if let Some(engine) = weak.upgrade() {
                    if generation.load(Ordering::Acquire) != gen {
                        return;
                    }
                    *engine.watch_error.lock().unwrap() = Some(message);
                    notify_change(&revision, on_change.as_ref());
                }
                let weak = weak.clone();
                let roots = roots.clone();
                let excluded = exclude_set.iter().cloned().collect();
                thread::spawn(move || {
                    thread::sleep(if cfg!(test) {
                        Duration::from_millis(80)
                    } else {
                        Duration::from_secs(delay)
                    });
                    if let Some(engine) = weak.upgrade() {
                        let _guard = engine.reload_lock.lock().unwrap();
                        if !engine.shutdown.load(Ordering::Acquire)
                            && engine.generation.load(Ordering::Acquire) == gen
                        {
                            let types = engine.content_types.read().unwrap().clone();
                            engine.restart(roots, excluded, types);
                        }
                    }
                });
            };
            let Ok(mut watcher) = RecommendedWatcher::new(
                move |res: notify::Result<Event>| {
                    let msg = match res {
                        Ok(event) if !event.need_rescan() => WatchMessage::Changed(event),
                        _ => WatchMessage::Lost,
                    };
                    let _ = evt_tx.send(msg);
                },
                NotifyConfig::default(),
            ) else {
                recover("文件监听启动失败，将自动重试".into(), 120);
                return;
            };
            let mut retry = false;
            for root in &roots {
                if watcher.watch(root, RecursiveMode::Recursive).is_err() && !retry {
                    retry = true;
                    recover(format!("无法监听 {}，稍后自动重试", root.display()), 300);
                }
            }

            let _ = ready.send(());
            let mut dirty_paths: HashSet<PathBuf> = HashSet::new();
            let mut last_event_at: Option<Instant> = None;
            let mut first_event = Instant::now();

            while generation.load(Ordering::Acquire) == gen {
                // Only wake on a filesystem event or stop signal until there is a batch to flush.
                let next = if let Some(last) = last_event_at {
                    let quiet = Duration::from_millis(400).saturating_sub(last.elapsed());
                    let limit = Duration::from_secs(2).saturating_sub(first_event.elapsed());
                    // The scan owns the store until it finishes. Don't spin on a past deadline.
                    let delay = if scanning.load(Ordering::Acquire) {
                        Duration::from_millis(400)
                    } else {
                        quiet.min(limit)
                    };
                    evt_rx.recv_timeout(delay)
                } else {
                    evt_rx
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                };
                match next {
                    Ok(WatchMessage::Lost) => {
                        recover("文件变更通知遗漏，将重新核对索引".into(), 10);
                        return;
                    }
                    Ok(WatchMessage::Changed(event)) => {
                        let should_process = matches!(
                            event.kind,
                            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_)
                        );
                        if should_process {
                            for path in event.paths {
                                let path = normalize_watch_path(path, &roots);
                                if !crate::storage::is_data_file(&path)
                                    && in_scope(&path, &roots, &exclude_set)
                                {
                                    if dirty_paths.is_empty() {
                                        first_event = Instant::now();
                                    }
                                    dirty_paths.insert(path);
                                    last_event_at = Some(Instant::now());
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(WatchMessage::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }

                // Coalesce bursts, but flush even during sustained activity.
                if let Some(ts) = last_event_at {
                    if !scanning.load(Ordering::Acquire)
                        && (ts.elapsed() >= Duration::from_millis(400)
                            || first_event.elapsed() >= Duration::from_secs(2))
                    {
                        let _exclusive = scan_lock.lock().unwrap();
                        let current = || generation.load(Ordering::Acquire) == gen;
                        if !current() {
                            return;
                        }
                        let paths_to_sync: Vec<PathBuf> = dirty_paths.drain().collect();
                        if dirty_paths.capacity() > 4096 {
                            dirty_paths.shrink_to_fit();
                        }
                        last_event_at = None;
                        let types_snapshot =
                            content_types.read().map(|g| g.clone()).unwrap_or_default();
                        sync_dirty_paths(
                            &store,
                            &indexed_count,
                            &fts,
                            &types_snapshot,
                            paths_to_sync,
                            &exclude_set,
                        );
                        if let Some(fts) = &fts {
                            if let Err(e) = store::persist(&fts.db_path, &store, current) {
                                eprintln!("Watcher cache write failed: {e}");
                            }
                        }
                        notify_change(&revision, on_change.as_ref());
                    }
                }
            }
        });
        let mut threads = self.watcher_threads.lock().unwrap();
        threads.retain(|h| !h.is_finished());
        threads.push(handle);
    }

    #[cfg(test)]
    fn search(
        &self,
        query: &str,
        scope: Option<&PathBuf>,
        extensions: &[String],
        max_results: usize,
    ) -> Vec<UnifiedHit> {
        self.search_cancellable(query, scope, extensions, max_results, || false)
    }

    pub fn search_cancellable(
        &self,
        query: &str,
        scope: Option<&PathBuf>,
        extensions: &[String],
        max_results: usize,
        cancelled: impl Fn() -> bool,
    ) -> Vec<UnifiedHit> {
        let trimmed = query.trim();
        if trimmed.is_empty() || max_results == 0 {
            return Vec::new();
        }

        let ext_set = normalize_extensions(extensions);

        let store = match self.store.read() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };

        let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
        let mut name_matcher = Matcher::new(MatcherConfig::DEFAULT);
        let mut path_matcher = Matcher::new(MatcherConfig::DEFAULT.match_paths());
        let mut utf32_buf = Vec::new();
        let query_lower = trimmed.to_lowercase();
        let ascii_only = trimmed.is_ascii();
        // Only literal words have a mandatory subsequence. Leave operators,
        // normalization of Unicode paths and pinyin matching to nucleo.
        let literal = trimmed.bytes().all(|b| b.is_ascii_alphanumeric());
        let han = !ascii_only
            && trimmed
                .chars()
                .all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));

        // For a single literal atom, a contiguous self-match gets the highest
        // boundary bonus on every character (start of word for names, start
        // of a path component for match_paths). Measure each mode separately.
        let atom = Utf32Str::Ascii(trimmed.as_bytes());
        let path_ceiling = (literal && trimmed.len() <= 255)
            .then(|| pattern.score(atom, &mut path_matcher))
            .flatten();
        let prefix_score = (path_ceiling.is_some()
            && trimmed.bytes().all(|b| b.is_ascii_lowercase()))
        .then(|| pattern.score(atom, &mut name_matcher))
        .flatten();
        let mut paths_competitive = true;
        let ranking = self.usage.snapshot();
        let bonuses = ranking.by_directory();
        let mut best = BinaryHeap::with_capacity(max_results.min(store.len));
        let mut scanned = 0usize;
        let mut full = String::new();
        for (parent, dir) in &store.dirs {
            let scoped_name = match scope {
                Some(s) if !parent.starts_with(s) => {
                    if s.parent() != Some(parent.as_path()) {
                        continue;
                    }
                    s.file_name()
                }
                _ => None,
            };
            let parent_bytes = parent.as_os_str().as_encoded_bytes();
            let ascii_parent = parent_bytes.is_ascii();
            if han && ascii_parent && !dir.has_non_ascii {
                if cancelled() {
                    return Vec::new();
                }
                continue;
            }
            let recent = bonuses.get(parent.as_path());
            let names_only = !paths_competitive && recent.is_none();
            let suffix = if names_only {
                query_lower.as_bytes()
            } else if literal && ascii_parent {
                unmatched_suffix(query_lower.as_bytes(), parent_bytes)
            } else {
                &[]
            };
            let parent_text = parent.to_string_lossy();
            let separator = !parent_text.is_empty() && !parent_text.ends_with(['\\', '/']);
            let prefix_len = parent_text.len() + usize::from(separator);
            // Most directory scans only score names. Build the path on first use.
            full.clear();
            for entry in dir.iter() {
                let raw = entry.name;
                if scanned.is_multiple_of(256) && cancelled() {
                    return Vec::new();
                }
                scanned += 1;
                if scoped_name.is_some_and(|n| n != raw) {
                    continue;
                }
                let bytes = raw.as_encoded_bytes();
                let prefix =
                    prefix_score.filter(|_| entry.ascii && bytes.starts_with(trimmed.as_bytes()));
                if prefix.is_none()
                    && entry.ascii
                    && entry.initials.is_none()
                    && ((han && ascii_parent)
                        || (!suffix.is_empty()
                            && (bytes.len() < suffix.len()
                                || !unmatched_suffix(suffix, bytes).is_empty())))
                {
                    continue;
                }
                if !ext_set.is_empty()
                    && (entry.is_dir || !matches_extension(Path::new(raw), &ext_set))
                {
                    continue;
                }
                let rank = |score| {
                    (
                        Reverse(score),
                        prefix_len + bytes.len(),
                        raw,
                        parent.as_path(),
                        entry.is_dir,
                    )
                };
                let score = if let Some(ns) = prefix {
                    ns.saturating_mul(2)
                        .saturating_add(if bytes.len() == trimmed.len() {
                            500
                        } else {
                            200
                        })
                        .saturating_add(if entry.is_dir { 20 } else { 0 })
                } else {
                    let name = raw.to_string_lossy();
                    if let Some(ns) =
                        pattern.score(Utf32Str::new(&name, &mut utf32_buf), &mut name_matcher)
                    {
                        ns.saturating_mul(2)
                            .saturating_add(name_prefix_bonus(&name, &query_lower))
                            .saturating_add(if entry.is_dir { 20 } else { 0 })
                    } else if let Some((py, score)) =
                        entry.initials.filter(|_| ascii_only).and_then(|py| {
                            pattern
                                .score(Utf32Str::new(py, &mut utf32_buf), &mut name_matcher)
                                .map(|score| (py, score))
                        })
                    {
                        score
                            .saturating_mul(2)
                            .saturating_add(if py.starts_with(&query_lower) { 180 } else { 0 })
                    } else {
                        // Thousands of siblings can match the same parent. If
                        // even a perfect path match loses on length or lexical
                        // order, skip the full path allocation and scoring.
                        if names_only
                            || (recent.is_none()
                                && best.len() == max_results
                                && path_ceiling.is_some_and(|limit| {
                                    best.peek().is_some_and(|worst| rank(limit) >= *worst)
                                }))
                        {
                            continue;
                        }
                        if full.is_empty() {
                            full.push_str(&parent_text);
                            if separator {
                                full.push('\\');
                            }
                        }
                        full.truncate(prefix_len);
                        full.push_str(&name);
                        let Some(ps) =
                            pattern.score(Utf32Str::new(&full, &mut utf32_buf), &mut path_matcher)
                        else {
                            continue;
                        };
                        ps
                    }
                };
                let bonus = recent.and_then(|m| m.get(raw)).copied().unwrap_or_default();
                let key = rank(score.saturating_add(bonus));
                if best.len() < max_results {
                    best.push(key);
                } else if best.peek().is_some_and(|worst| key < *worst) {
                    *best.peek_mut().unwrap() = key;
                }
                // Keep ties (length/path order) and directories with usage bonuses.
                if paths_competitive && best.len() == max_results {
                    if let (Some(limit), Some(&(Reverse(worst), ..))) = (path_ceiling, best.peek())
                    {
                        paths_competitive = worst <= limit;
                    }
                }
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|(Reverse(score), _, raw, parent, is_dir)| {
                let path = parent.join(raw);
                UnifiedHit::Filename {
                    name: raw.to_string_lossy().into_owned(),
                    ext: if is_dir {
                        String::new()
                    } else {
                        path_extension(&path)
                    },
                    path,
                    is_dir,
                    score,
                    content_snippet: None,
                }
            })
            .collect()
    }
}

// Greedy matching leaves the shortest possible suffix for each child.
// A hit here is only a candidate. The matcher still decides case and score.
#[inline]
fn unmatched_suffix<'a>(mut needle: &'a [u8], text: &[u8]) -> &'a [u8] {
    if !needle.is_empty() {
        for &b in text {
            if b.to_ascii_lowercase() == needle[0] {
                needle = &needle[1..];
                if needle.is_empty() {
                    break;
                }
            }
        }
    }
    needle
}

fn matches_extension(path: &Path, extensions: &[String]) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if ext.is_ascii() {
        extensions.iter().any(|e| ext.eq_ignore_ascii_case(e))
    } else {
        extensions.contains(&ext.to_lowercase())
    }
}

fn notify_change(revision: &AtomicUsize, on_change: Option<&super::IndexChanged>) {
    revision.fetch_add(1, Ordering::Release);
    if let Some(notify) = on_change {
        notify();
    }
}

// Share a small pool across roots and release it when the scan completes.
// jwalk's global pool otherwise retains one worker per logical CPU indefinitely.
fn scan_parallelism() -> jwalk::Parallelism {
    let cores = thread::available_parallelism().map_or(2, usize::from);
    if cores < 3 {
        return jwalk::Parallelism::Serial;
    }
    match jwalk::rayon::ThreadPoolBuilder::new()
        .num_threads((cores / 2).clamp(2, 6))
        .thread_name(|n| format!("omnisearch-scan-{n}"))
        .start_handler(|_| crate::platform::window::set_current_thread_below_normal_priority())
        .build()
    {
        Ok(pool) => jwalk::Parallelism::RayonExistingPool {
            pool: Arc::new(pool),
            busy_timeout: None,
        },
        Err(_) => jwalk::Parallelism::Serial,
    }
}

fn walk(target: &Path, excluded: &HashSet<String>) -> jwalk::WalkDir {
    let excluded = excluded.clone();
    jwalk::WalkDir::new(target)
        .skip_hidden(false)
        .process_read_dir(move |_, _, _, children| {
            children.retain(|item| {
                !item.as_ref().is_ok_and(|e| {
                    e.file_type().is_dir()
                        && excluded.contains(&e.file_name().to_string_lossy().to_lowercase())
                })
            });
            children.sort_by_cached_key(|item| match item {
                Ok(e) if e.file_type().is_dir() => {
                    subdir_priority_rank(&e.file_name().to_string_lossy())
                }
                _ => 1,
            });
        })
}

fn name_prefix_bonus(name: &str, query_lower: &str) -> u32 {
    let folded;
    let comparable = if name.is_ascii() {
        name
    } else {
        folded = name.to_lowercase();
        folded.as_str()
    };
    let prefix = comparable
        .get(..query_lower.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(query_lower));
    if !prefix {
        0
    } else if comparable.len() == query_lower.len() {
        500
    } else {
        200
    }
}

fn sync_dirty_paths(
    store: &Arc<RwLock<IndexStore>>,
    indexed_count: &Arc<AtomicUsize>,
    fts: &Option<Arc<FtsIndexEngine>>,
    content_types: &ContentFileTypes,
    paths: Vec<PathBuf>,
    excluded: &HashSet<String>,
) {
    for path in paths {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                let is_dir = meta.is_dir();
                let known = store.read().unwrap().dirs.contains_key(&path);
                let update = |path: &Path, meta: &std::fs::Metadata| {
                    if crate::storage::is_data_file(path) {
                        return;
                    }
                    {
                        let mut guard = store.write().unwrap();
                        guard.upsert(path, meta.is_dir());
                        indexed_count.store(guard.len, Ordering::Relaxed);
                    }
                    if !meta.is_dir() && content_types.allows_path(path) {
                        if let Some(fts) = fts {
                            if let Ok(Some(task)) = fts.upsert_single_file(
                                path,
                                false,
                                meta.len() as i64,
                                metadata_mtime_ns(meta),
                            ) {
                                fts.enqueue_task(task);
                            }
                        }
                    }
                };
                update(&path, &meta);
                if is_dir && !known {
                    for child in walk(&path, excluded)
                        .parallelism(jwalk::Parallelism::Serial)
                        .into_iter()
                        .flatten()
                        .skip(1)
                    {
                        if let Ok(m) = child.metadata() {
                            update(&child.path(), &m);
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                {
                    let mut guard = store.write().unwrap();
                    guard.remove_path_and_children(&path);
                    indexed_count.store(guard.len, Ordering::Relaxed);
                }
                if let Some(fts) = fts {
                    let _ = fts.delete_path_and_children(&path);
                }
            }
            Err(_) => {}
        }
    }
}

fn trim_scan_heap() {
    use windows_sys::Win32::System::Memory::{
        GetProcessHeap, HeapOptimizeResources, HeapSetInformation,
    };
    // HEAP_OPTIMIZE_RESOURCES_INFORMATION v1: Version and Flags (DWORDs).
    let info = [1u32, 0];
    unsafe {
        HeapSetInformation(
            GetProcessHeap(),
            HeapOptimizeResources,
            info.as_ptr().cast(),
            std::mem::size_of_val(&info),
        );
    }
}

fn subdir_priority_rank(name: &str) -> u8 {
    let lower = name.to_lowercase();
    if matches!(
        lower.as_str(),
        "users"
            | "documents"
            | "desktop"
            | "downloads"
            | "code"
            | "projects"
            | "work"
            | "icloud"
            | "notes"
            | "obsidian"
    ) || !name.is_ascii()
    {
        return 0;
    }
    if lower.starts_with('.') || lower == "app" {
        return 2;
    }
    1
}

fn prioritize_subdir_list(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort_by(|a, b| {
        let na = a
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        let nb = b
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        subdir_priority_rank(&na)
            .cmp(&subdir_priority_rank(&nb))
            .then_with(|| na.to_lowercase().cmp(&nb.to_lowercase()))
    });
    dirs
}

type WalkTarget = (PathBuf, bool);
type RootFile = (PathBuf, i64, i64, bool);

/// Expands drive roots (e.g. `D:\`) into prioritized immediate subdirectories so user
/// document/code folders are crawled before large app/toolchain directories.
fn expand_and_prioritize_roots(
    roots: &[PathBuf],
    exclude_set: &HashSet<String>,
    content_types: &ContentFileTypes,
) -> (Vec<WalkTarget>, Vec<RootFile>) {
    let mut walk_targets = Vec::new();
    let mut root_files = Vec::new();

    for root in roots {
        if root.parent().is_none() {
            let mut subdirs = Vec::new();
            if let Ok(rd) = std::fs::read_dir(root) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    let name_lower = entry.file_name().to_string_lossy().to_lowercase();
                    if exclude_set.contains(&name_lower) || crate::storage::is_data_file(&path) {
                        continue;
                    }
                    if let Ok(ft) = entry.file_type() {
                        if ft.is_dir() {
                            subdirs.push(path);
                        } else if ft.is_file() {
                            let is_content = content_types.allows_path(&path);
                            let (sz, mtime) = entry
                                .metadata()
                                .map(|m| (m.len() as i64, metadata_mtime_ns(&m)))
                                .unwrap_or((0, 0));
                            root_files.push((path, sz, mtime, is_content));
                        }
                    }
                }
            }
            for sub in prioritize_subdir_list(subdirs) {
                walk_targets.push((sub, true));
            }
        } else {
            walk_targets.push((root.clone(), false));
        }
    }

    (walk_targets, root_files)
}

// ReadDirectoryChangesW can report an 8.3 spelling for a directory that
// the scanner already indexed by long name. Expand the surviving parent
// as well when a delete notification arrives after the file disappeared.
fn normalize_watch_path(path: PathBuf, roots: &[PathBuf]) -> PathBuf {
    if !path.as_os_str().as_encoded_bytes().contains(&b'~') {
        return path;
    }
    // Keep the spelling of explicitly selected roots (including %TEMP%).
    let Some(root) = roots.iter().find(|r| path.starts_with(r)) else {
        return path;
    };
    let relative = path.strip_prefix(root).unwrap();
    if !relative.as_os_str().as_encoded_bytes().contains(&b'~') {
        return path;
    }
    let long = long_watch_path(path);
    if long.starts_with(root) {
        return long;
    }
    match long.strip_prefix(long_watch_path(root.clone())) {
        Ok(tail) => root.join(tail),
        Err(_) => long,
    }
}

fn long_watch_path(path: PathBuf) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    if !path
        .as_os_str()
        .as_encoded_bytes()
        .windows(2)
        .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
    {
        return path;
    }
    for ancestor in path.ancestors() {
        if !ancestor.as_os_str().as_encoded_bytes().contains(&b'~') {
            break;
        }
        let wide = crate::platform::to_wide_null(ancestor);
        let mut buf = vec![0_u16; wide.len() + 256];
        let mut n =
            unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n >= buf.len() {
            buf.resize(n + 1, 0);
            n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
                as usize;
        }
        if n != 0 && n < buf.len() {
            let mut out = PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
            if ancestor != path {
                if let Ok(tail) = path.strip_prefix(ancestor) {
                    out.push(tail);
                }
            }
            return out;
        }
    }
    path
}

fn in_scope(path: &Path, roots: &[PathBuf], excluded: &HashSet<String>) -> bool {
    roots.iter().any(|root| {
        path.strip_prefix(root).is_ok_and(|relative| {
            excluded.is_empty()
                || !relative.components().any(|component| {
                    excluded.contains(&component.as_os_str().to_string_lossy().to_lowercase())
                })
        })
    })
}

#[cfg(test)]
mod tests;
