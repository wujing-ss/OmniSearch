mod bigram;
mod database;
mod health;
mod progress;
mod query;
mod scheduler;
mod schema;
mod worker;
mod writer;

pub use health::Health;
pub use progress::Progress;
pub use query::tokenize_content_query;

pub(in crate::engine) use database::metadata_mtime_ns;
#[cfg(test)]
use scheduler::ExtractionTask;

use crate::config::IndexPolicy;
use crate::plugins::process::ProcessKillHandle;
use database::{default_db_path, query_counts, FtsDatabases};
use scheduler::{ImageQueue, QueueState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use writer::ExtractedBatchItem;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FtsShutdownReport {
    pub workers_stopped: bool,
    pub writer_flushed: bool,
    pub write_error: Option<String>,
    pub db_closed: bool,
    pub clip_stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoCharStrategy {
    #[cfg(test)]
    DirectBodyScan,
    BigramIndex,
}

pub struct FtsIndexEngine {
    pub(in crate::engine) clip: crate::clip::Service,
    write_error: Mutex<Option<String>>,
    pub(in crate::engine) db_path: PathBuf,
    db: FtsDatabases,
    content_revision: AtomicUsize,
    strategy: TwoCharStrategy,
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    ocr: (Mutex<ImageQueue>, Condvar),
    spawn_workers: bool,
    writer: Mutex<Option<mpsc::SyncSender<ExtractedBatchItem>>>,
    doc_workers: Mutex<Vec<thread::JoinHandle<()>>>,
    ocr_workers: Mutex<Vec<thread::JoinHandle<()>>>,
    writer_thread: Mutex<Option<thread::JoinHandle<()>>>,
    active_ocr_kills: Mutex<HashMap<usize, ProcessKillHandle>>,
    rapid_sessions: AtomicUsize,
    image_generation: AtomicU64,
    doc_capacity: usize,
    image_capacity: usize,
    content_indexed: Arc<AtomicUsize>,
    content_pending: Arc<AtomicUsize>,
    is_extracting: Arc<AtomicBool>,
    on_change: Option<super::IndexChanged>,
}

impl FtsIndexEngine {
    pub fn default_db_path() -> PathBuf {
        default_db_path()
    }

    pub fn open(
        db_path: &Path,
        strategy: TwoCharStrategy,
        on_change: Option<super::IndexChanged>,
        spawn_worker: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let db = FtsDatabases::open(db_path)?;
        let (indexed, pending) = {
            let conn = db.lock_read()?;
            query_counts(&conn)
        };

        let cores = thread::available_parallelism().map_or(4, usize::from);
        let engine = Arc::new(Self {
            clip: Default::default(),
            writer: Mutex::new(None),
            doc_workers: Mutex::new(Vec::new()),
            ocr_workers: Mutex::new(Vec::new()),
            writer_thread: Mutex::new(None),
            active_ocr_kills: Mutex::new(HashMap::new()),
            rapid_sessions: AtomicUsize::new(0),
            image_generation: AtomicU64::new(0),
            doc_capacity: Self::adaptive_worker_count(cores),
            image_capacity: (cores / 2).clamp(1, 6),
            db_path: db_path.to_owned(),
            write_error: Mutex::default(),
            db,
            content_revision: AtomicUsize::new(0),
            strategy,
            queue: Arc::new((Mutex::new(QueueState::default()), Condvar::new())),
            ocr: Default::default(),
            spawn_workers: spawn_worker,
            content_indexed: Arc::new(AtomicUsize::new(indexed)),
            content_pending: Arc::new(AtomicUsize::new(pending)),
            is_extracting: Arc::new(AtomicBool::new(false)),
            on_change,
        });

        engine.set_index_policy(IndexPolicy::default());
        if spawn_worker {
            // Reconciliation schedules pending tasks after checking the current roots and metadata.
            engine.start_worker();
        }

        Ok(engine)
    }

    pub(in crate::engine) fn release_idle_pages(&self) {
        self.db.release_idle_pages();
    }

    pub fn counts(&self) -> (usize, usize, bool) {
        (
            self.content_indexed.load(Ordering::Relaxed),
            self.content_pending.load(Ordering::Relaxed),
            self.is_extracting.load(Ordering::Relaxed),
        )
    }

    pub fn count_by_root(&self, roots: &[PathBuf]) -> Vec<(PathBuf, usize)> {
        self.db.count_by_root(roots)
    }

    pub fn content_revision(&self) -> usize {
        self.content_revision.load(Ordering::Acquire)
    }

    pub(super) fn refresh_counts(&self) {
        self.content_revision.fetch_add(1, Ordering::Release);
        if let Ok(conn) = self.db.lock_read() {
            let (indexed, pending) = query_counts(&conn);
            self.content_indexed.store(indexed, Ordering::Relaxed);
            self.content_pending.store(pending, Ordering::Relaxed);
        }
    }

    /// Deterministically stops accepting new work, interrupts active OCR/CLIP subprocesses,
    /// drains and flushes the SQLite writer queue, joins background threads within `timeout`,
    /// and closes all database connections within the single shared deadline.
    #[cfg(test)]
    pub fn shutdown(&self, timeout: Duration) -> FtsShutdownReport {
        self.shutdown_until(Instant::now() + timeout)
    }

    pub fn shutdown_until(&self, deadline: Instant) -> FtsShutdownReport {
        // 1. Stop accepting new tasks and wake document workers.
        {
            let (lock, cv) = &*self.queue;
            if let Ok(mut state) = lock.lock() {
                state.shutdown = true;
                state.pending.clear();
                cv.notify_all();
            }
        }

        // 2. Stop OCR queue and terminate any blocked OCR subprocesses immediately.
        {
            let (lock, cv) = &self.ocr;
            if let Ok(mut q) = lock.lock() {
                q.shutdown = true;
                q.generation += 1;
                self.image_generation.store(q.generation, Ordering::Release);
                q.dirs.clear();
                q.tasks.clear();
                cv.notify_all();
            }
            if let Ok(mut kills) = self.active_ocr_kills.lock() {
                for (_, kill) in kills.drain() {
                    kill.kill();
                }
            }
        }

        // 3. Join document and OCR worker threads so all sender clones drop.
        let join_until = |handle: thread::JoinHandle<()>, until: Instant| -> bool {
            while !handle.is_finished() {
                let now = Instant::now();
                if now >= until {
                    return false;
                }
                thread::sleep(
                    until
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(10)),
                );
            }
            handle.join().is_ok()
        };

        let mut workers_stopped = true;
        let doc_handles = self
            .doc_workers
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let ocr_handles = self
            .ocr_workers
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let worker_deadline = Instant::now() + remaining.mul_f32(0.5);
        for h in doc_handles.into_iter().chain(ocr_handles) {
            workers_stopped &= join_until(h, worker_deadline.min(deadline));
        }

        // 4. Close the main writer channel and wait for the writer thread to commit buffered items.
        if let Ok(mut tx) = self.writer.lock() {
            tx.take();
        }
        let mut writer_panicked = false;
        let writer_flushed = match self.writer_thread.lock().ok().and_then(|mut w| w.take()) {
            Some(handle) => {
                while !handle.is_finished() {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    thread::sleep(
                        deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(10)),
                    );
                }
                if handle.is_finished() {
                    match handle.join() {
                        Ok(()) => true,
                        Err(_) => {
                            writer_panicked = true;
                            false
                        }
                    }
                } else {
                    false
                }
            }
            None => true,
        };

        // 5. Stop Chinese-CLIP worker and reclaim its subprocess within the same deadline.
        let clip_stopped = self.clip.shutdown_until(deadline);

        // 6. Checkpoint and release all SQLite connections within the same deadline
        // without forcefully killing threads holding DB locks.
        let db_closed = self.db.close_until(deadline);
        let mut write_error = self.write_error.lock().ok().and_then(|e| e.clone());
        if writer_panicked && write_error.is_none() {
            write_error = Some("索引写入线程异常中止".into());
        }

        FtsShutdownReport {
            workers_stopped,
            writer_flushed,
            write_error,
            db_closed,
            clip_stopped,
        }
    }

    #[cfg(test)]
    fn process_single_task(&self, task: &ExtractionTask) {
        match worker::extract_task_for_batch(task) {
            ExtractedBatchItem::Image(..) => unreachable!(),
            ExtractedBatchItem::Success(t, body) => {
                let _ = self.commit_extraction_success(&t, &body);
            }
            ExtractedBatchItem::Failure(t, _) => {
                let _ = self.commit_extraction_failure(&t);
            }
            ExtractedBatchItem::Skip(_) => {}
        }
    }
}

impl Drop for FtsIndexEngine {
    fn drop(&mut self) {
        let (lock, cv) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            state.pending.clear();
            cv.notify_all();
        }
        let (ocr_lock, ocr_cv) = &self.ocr;
        if let Ok(mut q) = ocr_lock.lock() {
            q.shutdown = true;
            q.dirs.clear();
            q.tasks.clear();
            ocr_cv.notify_all();
        }
        if let Ok(mut kills) = self.active_ocr_kills.lock() {
            for (_, kill) in kills.drain() {
                kill.kill();
            }
        }
        if let Ok(mut tx) = self.writer.lock() {
            tx.take();
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "checks a private offline database copy with the linked SQLite version"]
fn verify_fts_copy() {
    let path = std::env::var_os("OMNI_AUDIT_COPY").unwrap();
    assert_eq!(Path::new(&path).file_name().unwrap(), "dec15-check.db");
    let conn = rusqlite::Connection::open(path).unwrap();
    println!("SQLite {}", rusqlite::version());
    schema::init_schema(&conn).unwrap();
    conn.execute_batch("INSERT INTO gram_fts(gram_fts) VALUES('integrity-check')")
        .unwrap();
    conn.execute_batch("INSERT INTO doc_fts(doc_fts) VALUES('integrity-check')")
        .unwrap();
    assert_eq!(
        conn.query_row("pragma quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[cfg(test)]
#[test]
#[ignore = "offline migration benchmark on a private database copy"]
fn verify_compact_copy() {
    let db = PathBuf::from(std::env::var_os("OMNI_TEST_COPY").unwrap());
    assert!(db.ends_with("dec15-test.db"));
    let conn = rusqlite::Connection::open(db).unwrap();
    let terms = [
        "项目", "系统", "管理", "文件", "ab", "in", "中文", "搜索", "预算", "测试", "::", "20",
    ];
    let sample = |old: bool| {
        terms.map(|t| {
            let mut stmt = conn
                .prepare(if old {
                    "SELECT file_id FROM doc_bigrams WHERE gram=?1 ORDER BY file_id"
                } else {
                    "SELECT rowid FROM gram_fts WHERE gram_fts MATCH ?1 ORDER BY rowid"
                })
                .unwrap();
            stmt.query_map(
                [if old {
                    t.to_owned()
                } else {
                    bigram::gram_key(t)
                }],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
        })
    };
    let expected = sample(true);
    let start = std::time::Instant::now();
    schema::init_schema(&conn).unwrap();
    println!("migration {:?}", start.elapsed());
    assert_eq!(expected, sample(false));
    assert_eq!(
        conn.query_row("pragma quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[cfg(test)]
mod tests {
    use super::bigram::{gram_key, insert_grams};
    use super::query::build_multi_token_snippet;
    use super::scheduler::{Limits, PrioritizedTask};
    use super::schema::{init_schema, normalize_legacy_bodies};
    use super::*;
    use crate::config::IndexSpeed;
    use crate::extract::office::tests::write_test_docx;
    use rusqlite::Connection;
    use std::collections::BinaryHeap;
    use std::time::{Duration, Instant};

    #[test]
    fn legacy_nul_normalization_preserves_phrases_and_updates_both_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO doc_fts(rowid,body) VALUES(1,?1)",
            ["before\0测试结束"],
        )
        .unwrap();
        insert_grams(&conn, 1, "before\0测试结束").unwrap();
        normalize_legacy_bodies(&conn).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT body FROM doc_fts WHERE doc_fts MATCH '测试结束'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "before 测试结束"
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM gram_fts WHERE gram_fts MATCH ?1",
                [gram_key("测试")],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn compact_index_replaces_and_deletes_tokens_and_retries_failures() {
        let db = temp_db("compact-cycle");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let path = Path::new("audit.md");
        let task = |n| {
            engine
                .upsert_single_file(path, false, n, n)
                .unwrap()
                .unwrap()
        };
        let count = |word| engine.search_content(word, None, &[], 5).len();
        engine
            .commit_extraction_success(&task(1), "项目 aa 🦉木")
            .unwrap();
        assert_eq!(count("项目"), 1);
        assert_eq!(count("aa"), 1);
        engine
            .commit_extraction_success(&task(2), "测试 BB")
            .unwrap();
        assert_eq!(count("项目"), 0);
        assert_eq!(count("bb"), 1);
        engine.flush_extracted_batch(&mut vec![ExtractedBatchItem::Failure(
            task(3),
            "受保护".into(),
        )]);
        assert_eq!(count("bb"), 0);
        assert_eq!(engine.health(false, true).unwrap().issues[0].1, "受保护");
        engine.health(true, false).unwrap();
        engine.commit_extraction_success(&task(3), "重试").unwrap();
        assert!(engine.health(false, false).unwrap().issues.is_empty());
        assert_eq!(count("重试"), 1);
        engine.delete_path_and_children(path).unwrap();
        assert_eq!(count("重试"), 0);
    }

    #[test]
    fn ocr_text_and_boxes_follow_file_versions() {
        let db = temp_db("ocr-version");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let image = PathBuf::from(r"D:\shots\IMG_101.PNG");
        let cfg = crate::config::ContentFileTypes {
            ocr: true,
            ocr_dirs: vec![image.parent().unwrap().to_owned()],
            ..Default::default()
        };
        engine.configure_ocr(&cfg);
        let first = engine
            .upsert_single_file(&image, false, 1, 1)
            .unwrap()
            .unwrap();
        let line = |s: &str| crate::ocr::Line {
            text: s.into(),
            bounds: [0.1, 0.2, 0.6, 0.3],
        };
        assert!(engine.save_image(&first, &[line("华硕奥创中心")]).unwrap());
        assert_eq!(engine.image_lines(&image).len(), 1);
        let count = |term: &str| {
            engine
                .search_cancellable(term, None, &[], 10, || false)
                .unwrap()
                .len()
        };
        assert_eq!(count("奥创"), 1);
        engine.configure_ocr(&Default::default());
        assert!(engine.image_lines(&image).is_empty());
        assert_eq!(count("奥创"), 0);
        assert_eq!(count("奥创中心"), 0);
        engine.configure_ocr(&cfg);
        assert_eq!(count("奥创中心"), 1);
        assert!(engine
            .upsert_single_file(&image, false, 1, 1)
            .unwrap()
            .is_none());
        let next = engine
            .upsert_single_file(&image, false, 1, 2)
            .unwrap()
            .unwrap();
        assert!(!engine.save_image(&first, &[line("过期")]).unwrap());
        assert!(engine.image_lines(&image).is_empty());
        assert!(engine.save_image(&next, &[line("新图片")]).unwrap());
        assert_eq!(engine.get_cached_body(&image).as_deref(), Some("新图片"));
        engine.delete_path_and_children(&image).unwrap();
        assert!(engine.image_lines(&image).is_empty());
        assert!(engine.get_cached_body(&image).is_none());
    }

    #[test]
    #[ignore = "needs a built Windows worker and a Chinese test image"]
    fn local_ocr_worker_roundtrip() {
        use crate::config::ContentFileTypes;
        let path = PathBuf::from(std::env::var_os("OMNI_OCR_TEST_IMAGE").unwrap());
        let db = temp_db("ocr-worker");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, true).unwrap();
        let cfg = ContentFileTypes {
            ocr: true,
            ocr_dirs: vec![path.parent().unwrap().to_owned()],
            ocr_backend: if std::env::var_os("OMNI_TEST_RAPID").is_some() {
                crate::ocr::Backend::Rapid
            } else {
                crate::ocr::Backend::Windows
            },
            ocr_idle: false,
            ..Default::default()
        };
        engine.configure_ocr(&cfg);
        engine.pause_ocr(true);
        let meta = std::fs::metadata(&path).unwrap();
        let task = engine
            .upsert_single_file(&path, false, meta.len() as i64, metadata_mtime_ns(&meta))
            .unwrap()
            .unwrap();
        engine.enqueue_task(task);
        assert_eq!(engine.ocr_status().1, 1);
        engine.pause_ocr(false);
        let start = Instant::now();
        while engine.get_cached_body(&path).is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "{:?}",
                engine.ocr_status()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let _rt = crate::ocr::initialize();
        assert!(crate::ocr::pixels(&path, 80).unwrap().width <= 80);
        assert!(engine.image_lines(&path).len() >= 2);
        let words = if std::env::var_os("OMNI_TEST_SCREENSHOT").is_some() {
            vec!["奥创", "暂未找到"]
        } else {
            vec!["华硕", "奥创中心", "omnisearch", "2026"]
        };
        for term in words {
            let hits = engine
                .search_cancellable(
                    term,
                    None,
                    &["png".into(), "webp".into(), "jpg".into()],
                    10,
                    || false,
                )
                .unwrap();
            assert_eq!(hits[0].path(), &path);
        }
        engine.pause_ocr(true);
    }

    #[test]
    fn switching_ocr_requeues_unchanged_images_only() {
        use crate::ocr::Backend;
        let db = temp_db("ocr-switch");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let image = PathBuf::from("shot.png");
        let doc = PathBuf::from("note.txt");
        let upsert = |p: &Path| engine.upsert_single_file(p, false, 1, 1).unwrap();
        let first = upsert(&image).unwrap();
        engine.save_image(&first, &[]).unwrap();
        let text = upsert(&doc).unwrap();
        engine.select_backend(&Backend::Rapid).unwrap();
        assert_eq!(
            upsert(&doc).unwrap().expected_version,
            text.expected_version
        );
        let next = upsert(&image).unwrap();
        assert!(!engine.save_image(&first, &[]).unwrap());
        assert!(engine.save_image(&next, &[]).unwrap());
        engine.select_backend(&Backend::Rapid).unwrap();
        assert!(upsert(&image).is_none());
        engine.select_backend(&Backend::Windows).unwrap();
        assert!(upsert(&image).is_some());
    }

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("omnisearch_fts_tests");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join(format!("{name}_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn filters_apply_before_limiting_ranked_content_results() {
        let db = temp_db("filtered_limit");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let scope = Path::new(r"D:\Work_100%");
        let target = scope.join("target.txt");
        let mut items = vec![(target.clone(), false, 100, 1)];
        for i in 0..210 {
            items.push((
                PathBuf::from(format!(r"D:\WorkX1000\{i}.md")),
                false,
                100,
                i + 2,
            ));
        }
        let tasks = engine.sync_scanned_batch(&items).unwrap();
        for (i, task) in tasks.iter().enumerate() {
            let body = if i == 0 {
                "年度预算和核心主力的完整财务文件"
            } else {
                "年度预算"
            };
            assert!(engine.commit_extraction_success(task, body).unwrap());
        }
        for query in ["预算", "年度预算"] {
            for hits in [
                engine.search_content(query, Some(scope), &[], 1),
                engine.search_content(query, None, &[".TXT".into()], 1),
                engine.search_content(&format!("{query} 主力"), None, &[], 1),
            ] {
                assert_eq!(hits.len(), 1, "missing match for {query}");
                assert_eq!(hits[0].path(), &target);
            }
            assert!(engine.search_content(query, Some(scope), &[], 0).is_empty());
        }
        drop(engine);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn direct_and_indexed_search_agree_on_mixed_text_and_filters() {
        for strategy in [
            TwoCharStrategy::DirectBodyScan,
            TwoCharStrategy::BigramIndex,
        ] {
            let db = temp_db(&format!("mixed_{strategy:?}"));
            let engine = FtsIndexEngine::open(&db, strategy, None, false).unwrap();
            let path = Path::new(r"D:\季度!\汇报.txt");
            let task = engine
                .upsert_single_file(path, false, 12, 1)
                .unwrap()
                .unwrap();
            assert!(engine
                .commit_extraction_success(&task, "Q3 预算及季度目标")
                .unwrap());
            for keyword in ["预算", "q3 预算", "q3 季度目标", "Q3"] {
                let hits = engine.search_content(keyword, Some(Path::new(r"d:\季度!")), &[], 1);
                assert_eq!(hits.len(), 1);
                assert!(hits[0].snippet().unwrap().contains('\x01'));
            }
            for keyword in ["Q4", "预算 Q4", "季度目标 Q4", "收 预算", "预算", "Q3"] {
                let ext = if keyword == "预算" || keyword == "Q3" {
                    "pdf"
                } else {
                    "txt"
                };
                assert!(engine
                    .search_content(keyword, None, &[ext.into()], 1)
                    .is_empty());
            }
            assert!(engine
                .search_cancellable("季度目标", None, &[], 1, || true)
                .unwrap()
                .is_empty());
            drop(engine);
            let _ = std::fs::remove_file(db);
        }
    }

    #[test]
    fn wildcard_characters_in_directory_names_are_literal() {
        let db = temp_db("literal_path");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let roots = [
            PathBuf::from(r"D:\Work_100%"),
            PathBuf::from(r"D:\WorkX1000"),
        ];
        for root in &roots {
            let task = engine
                .upsert_single_file(&root.join("doc.txt"), false, 12, 1)
                .unwrap()
                .unwrap();
            assert!(engine.commit_extraction_success(&task, "财务预算").unwrap());
        }
        assert_eq!(engine.count_by_root(&roots)[0].1, 1);
        engine.delete_path_and_children(&roots[0]).unwrap();
        let hits = engine.search_content("预算", None, &[], 20);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path(), &roots[1].join("doc.txt"));
        drop(engine);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn test_body_only_does_not_match_filename() {
        let db = temp_db("body_only");
        let engine =
            FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();

        let p = PathBuf::from(r"D:\Fake\年度预算表.txt");
        let task = engine
            .upsert_single_file(&p, false, 12, 1000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&task, "现金流分析")
            .unwrap());

        let hits = engine.search_content("年度预算", None, &[], 20);
        assert!(
            hits.is_empty(),
            "content search must NOT match filename only"
        );

        let hits2 = engine.search_content("现金流", None, &[], 20);
        assert_eq!(hits2.len(), 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_same_version_duplicate_task_rejected() {
        let db = temp_db("same_ver");
        let engine =
            FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();

        let p = PathBuf::from(r"D:\Fake\budget.xlsx");
        let task = engine
            .upsert_single_file(&p, false, 100, 5000)
            .unwrap()
            .unwrap();

        // Simulate duplicate task with same (file_id, content_version)
        let dup_task = task.clone();
        assert!(engine
            .commit_extraction_success(&task, "2026年度预算方案")
            .unwrap());

        // Late failure for same version must affect 0 rows and leave content searchable
        assert!(!engine.commit_extraction_failure(&dup_task).unwrap());
        let hits = engine.search_content("年度预算", None, &[], 20);
        assert_eq!(hits.len(), 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_delete_and_recreate_old_task_rejected() {
        let db = temp_db("del_recreate");
        let engine =
            FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();

        let p = PathBuf::from(r"D:\Fake\plan.txt");
        let old_task = engine
            .upsert_single_file(&p, false, 50, 1000)
            .unwrap()
            .unwrap();

        // Delete & recreate with identical path, size, and mtime_ns
        engine.delete_path_and_children(&p).unwrap();
        let new_task = engine
            .upsert_single_file(&p, false, 50, 1000)
            .unwrap()
            .unwrap();
        assert_ne!(
            old_task.file_id, new_task.file_id,
            "AUTOINCREMENT must never reuse deleted ID"
        );

        // Stale task referencing old_task.file_id affects 0 rows
        assert!(!engine
            .commit_extraction_success(&old_task, "旧正文内容")
            .unwrap());
        assert!(engine
            .commit_extraction_success(&new_task, "新正文内容")
            .unwrap());

        assert!(engine.search_content("旧正文", None, &[], 20).is_empty());
        assert_eq!(engine.search_content("新正文", None, &[], 20).len(), 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_readable_to_failed_cleans_old_body() {
        let db = temp_db("fail_clean");
        let engine =
            FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();

        let p = PathBuf::from(r"D:\Fake\doc.pdf");
        let t1 = engine
            .upsert_single_file(&p, false, 100, 1000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t1, "第一版可读正文内容")
            .unwrap());
        assert_eq!(engine.search_content("可读正文", None, &[], 20).len(), 1);

        // Replace with encrypted/unreadable PDF (new mtime_ns)
        let t2 = engine
            .upsert_single_file(&p, false, 120, 2000)
            .unwrap()
            .unwrap();
        assert!(engine.commit_extraction_failure(&t2).unwrap());

        // Old body must be gone & preview must return None
        assert!(engine.search_content("可读正文", None, &[], 20).is_empty());
        assert!(engine.get_cached_body(&p).is_none());

        // Now replace with readable PDF v3, then replay stale failure t2 -> must not overwrite v3
        let t3 = engine
            .upsert_single_file(&p, false, 130, 3000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t3, "第三版恢复可读")
            .unwrap());
        assert!(!engine.commit_extraction_failure(&t2).unwrap());
        assert_eq!(engine.search_content("恢复可读", None, &[], 20).len(), 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_docx_past_16kb_full_lifecycle_and_equal_byte_reconcile() {
        let dir = std::env::temp_dir().join("omnisearch_lifecycle_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = temp_db("lifecycle");

        let docx_path = dir.join("document_without_keyword.docx");
        let padding = "无关背景段落文本".repeat(1200); // > 20KB
        write_test_docx(&docx_path, &[&padding, "本阶段的核心主力团队继续推进"]);

        {
            let engine =
                FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();
            let meta = std::fs::metadata(&docx_path).unwrap();
            let t1 = engine
                .upsert_single_file(
                    &docx_path,
                    false,
                    meta.len() as i64,
                    metadata_mtime_ns(&meta),
                )
                .unwrap()
                .unwrap();
            engine.process_single_task(&t1);

            let hits = engine.search_content("主力", None, &[], 20);
            assert_eq!(hits.len(), 1);
            assert!(hits[0].snippet().unwrap().contains("\x01主力\x02"));
            assert!(engine
                .get_cached_body(&docx_path)
                .unwrap()
                .contains("核心主力"));

            // Modify docx to 核心团队
            std::thread::sleep(Duration::from_millis(5));
            write_test_docx(&docx_path, &[&padding, "本阶段的核心团队成员继续推进"]);
            let meta2 = std::fs::metadata(&docx_path).unwrap();
            let t2 = engine
                .upsert_single_file(
                    &docx_path,
                    false,
                    meta2.len() as i64,
                    metadata_mtime_ns(&meta2),
                )
                .unwrap()
                .unwrap();
            engine.process_single_task(&t2);

            assert!(engine.search_content("主力", None, &[], 20).is_empty());
            assert_eq!(engine.search_content("核心团队", None, &[], 20).len(), 1);
        }

        // Delete docx and reopen DB -> startup reconciliation removes it completely
        std::fs::remove_file(&docx_path).unwrap();
        {
            let engine2 =
                FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();
            engine2.reconcile_deleted_paths(|_| false).unwrap();
            assert!(engine2.search_content("核心团队", None, &[], 20).is_empty());
            assert!(engine2.search_content("主力", None, &[], 20).is_empty());
        }

        // Equal-byte same-second mtime_ns reconciliation test
        let txt_path = dir.join("equal_bytes.txt");
        std::fs::write(&txt_path, "甲乙预算").unwrap();
        {
            let engine =
                FtsIndexEngine::open(&db, TwoCharStrategy::DirectBodyScan, None, false).unwrap();
            let m1 = std::fs::metadata(&txt_path).unwrap();
            let t1 = engine
                .upsert_single_file(&txt_path, false, m1.len() as i64, metadata_mtime_ns(&m1))
                .unwrap()
                .unwrap();
            engine.process_single_task(&t1);
            assert_eq!(engine.search_content("预算", None, &[], 20).len(), 1);

            std::thread::sleep(Duration::from_millis(2));
            std::fs::write(&txt_path, "丙丁结余").unwrap(); // exact same UTF-8 byte length (12 bytes)
            let m2 = std::fs::metadata(&txt_path).unwrap();
            let t2 = engine
                .upsert_single_file(&txt_path, false, m2.len() as i64, metadata_mtime_ns(&m2))
                .unwrap()
                .expect("mtime_ns difference must trigger re-extraction on equal-byte rewrite");
            engine.process_single_task(&t2);
            assert!(engine.search_content("预算", None, &[], 20).is_empty());
            assert_eq!(engine.search_content("结余", None, &[], 20).len(), 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_priority_heap_orders_primary_docs_and_newest_first() {
        let mut heap = BinaryHeap::new();
        heap.push(PrioritizedTask::new(ExtractionTask {
            file_id: 1,
            path: PathBuf::from("a.json"),
            ext: "json".into(),
            expected_version: 1,
            expected_mtime_ns: 9_000,
            expected_size: 100,
        }));
        heap.push(PrioritizedTask::new(ExtractionTask {
            file_id: 2,
            path: PathBuf::from("old.docx"),
            ext: "docx".into(),
            expected_version: 1,
            expected_mtime_ns: 1_000,
            expected_size: 100,
        }));
        heap.push(PrioritizedTask::new(ExtractionTask {
            file_id: 3,
            path: PathBuf::from("new.pdf"),
            ext: "pdf".into(),
            expected_version: 1,
            expected_mtime_ns: 5_000,
            expected_size: 100,
        }));

        assert_eq!(heap.pop().unwrap().task.ext, "pdf");
        assert_eq!(heap.pop().unwrap().task.ext, "docx");
        assert_eq!(heap.pop().unwrap().task.ext, "json");
    }

    #[test]
    fn policy_caps_and_busy_limits() {
        for (speed, docs, images) in [
            (IndexSpeed::Eco, 1usize, 1usize),
            (IndexSpeed::Balanced, 4, 2),
            (IndexSpeed::Fast, 6, 4),
            (IndexSpeed::Turbo, 8, 6),
        ] {
            let policy = IndexPolicy {
                speed,
                adaptive: true,
            };
            for (image, n) in [(false, docs), (true, images)] {
                let limit = Limits::new(policy, image, 8);
                assert_eq!((limit.full, limit.busy), (n, n.div_ceil(2)));
                assert_eq!(Limits::new(policy, image, 1).full, 1);
                assert_eq!(
                    Limits::new(
                        IndexPolicy {
                            adaptive: false,
                            ..policy
                        },
                        image,
                        8
                    )
                    .current(),
                    n
                );
            }
        }
    }

    #[test]
    fn mixed_batch_rejects_stale_ocr_and_commits_text() {
        let db = temp_db("parallel-batch");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let image = engine
            .upsert_single_file(Path::new("samples/test.png"), false, 123, 1)
            .unwrap()
            .unwrap();
        let doc = engine
            .upsert_single_file(Path::new("test.txt"), false, 123, 1)
            .unwrap()
            .unwrap();
        let line = || crate::ocr::Line {
            text: "图片测试".into(),
            bounds: [0., 0., 1., 1.],
        };
        engine.configure_ocr(&crate::config::ContentFileTypes {
            ocr: true,
            ocr_dirs: vec![PathBuf::from("samples")],
            ..Default::default()
        });
        engine.flush_extracted_batch(&mut vec![
            ExtractedBatchItem::Image(image.clone(), 0, vec![line()]),
            ExtractedBatchItem::Success(doc, "文档测试".into()),
        ]);
        assert!(engine.get_cached_body(&image.path).is_none());
        assert_eq!(
            engine.get_cached_body(Path::new("test.txt")).as_deref(),
            Some("文档测试")
        );
        engine.flush_extracted_batch(&mut vec![
            ExtractedBatchItem::Image(image.clone(), 1, vec![line()]),
            ExtractedBatchItem::Image(image.clone(), 1, vec![line()]),
        ]);
        assert_eq!(
            engine.get_cached_body(&image.path).as_deref(),
            Some("图片测试")
        );
        assert_eq!(engine.ocr_status().0, 1);
        assert_eq!(engine.image_lines(&image.path).len(), 1);
    }

    #[test]
    #[ignore = "requires installed RapidOCR and bundled launcher screenshot"]
    fn parallel_rapid_documents() {
        let serial = std::env::var_os("OMNI_TEST_SERIAL").is_some();
        let db = temp_db("parallel-rapid");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, true).unwrap();
        let root = db.with_extension("samples");
        std::fs::create_dir(&root).unwrap();
        engine.configure_ocr(&crate::config::ContentFileTypes {
            ocr: true,
            ocr_idle: false,
            ocr_backend: crate::ocr::Backend::Rapid,
            ocr_dirs: vec![root.clone()],
            ..Default::default()
        });
        engine.pause_ocr(true);
        let mut paths = Vec::new();
        for i in 0..88 {
            let path = if i < 24 {
                let path = root.join(format!("shot{i}.png"));
                std::fs::copy("docs/ui/launcher.png", &path).unwrap();
                path
            } else {
                let path = root.join(format!("doc{i}.txt"));
                std::fs::write(&path, "并发索引样本".repeat(4000)).unwrap();
                path
            };
            let m = std::fs::metadata(&path).unwrap();
            paths.push((path, false, m.len() as i64, metadata_mtime_ns(&m)));
        }
        let tasks = engine.sync_scanned_batch(&paths).unwrap();
        assert_eq!(tasks.len(), 88);
        engine.set_index_policy(IndexPolicy {
            speed: IndexSpeed::Eco,
            adaptive: false,
        });
        for task in tasks {
            engine.enqueue_task(task.clone());
            engine.enqueue_task(task);
        }
        assert_eq!(engine.ocr_status().1, 24);
        assert_eq!(engine.progress(true).active, 0);
        engine.set_index_policy(IndexPolicy {
            speed: if serial {
                IndexSpeed::Eco
            } else {
                IndexSpeed::Fast
            },
            adaptive: false,
        });
        engine.pause_ocr(false);
        let mut peak = [0; 2];
        let start = Instant::now();
        loop {
            let o = engine.progress(true);
            let d = engine.progress(false);
            peak[0] = peak[0].max(o.active);
            peak[1] = peak[1].max(d.active);
            assert!(
                !engine.ocr_status().2 && start.elapsed() < Duration::from_secs(80),
                "{:?}",
                engine.ocr_status()
            );
            if o.pending + d.pending == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        println!("peak OCR/docs={peak:?} elapsed={:?}", start.elapsed());
        assert_eq!(
            peak[0],
            if serial {
                1
            } else {
                4.min(engine.image_capacity)
            }
        );
        assert_eq!(engine.ocr_status().0, 24);
        let hits = engine.search_content("并发索引样本", None, &[], 100);
        assert_eq!(hits.len(), 64);
        assert!(engine.health(false, true).unwrap().issues.is_empty());
        for (p, ..) in paths {
            let text = engine.get_cached_body(&p).expect("indexed body");
            if p.extension().unwrap() == "png" {
                assert!(!engine.image_lines(&p).is_empty());
            } else {
                assert!(text.contains("并发索引样本"));
            }
            std::fs::remove_file(p).unwrap();
        }
        use crate::plugins::lifecycle::PluginState;
        assert_eq!(engine.rapid_state(), PluginState::Running);
        engine.pause_ocr(true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.rapid_state() == PluginState::Running && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(engine.rapid_state(), PluginState::IdleReleased);
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn test_adaptive_worker_count_bounds() {
        assert_eq!(FtsIndexEngine::adaptive_worker_count(2), 2);
        assert_eq!(FtsIndexEngine::adaptive_worker_count(4), 2);
        assert_eq!(FtsIndexEngine::adaptive_worker_count(8), 4);
        assert_eq!(FtsIndexEngine::adaptive_worker_count(12), 6);
        assert_eq!(FtsIndexEngine::adaptive_worker_count(16), 8);
        assert_eq!(FtsIndexEngine::adaptive_worker_count(32), 8);
    }

    #[test]
    fn test_punctuation_and_multi_token_content_search() {
        let db = temp_db("punct_multi");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();

        let p1 = PathBuf::from(r"D:\Bench\README.md");
        let t1 = engine
            .upsert_single_file(&p1, false, 100, 1000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t1, "and selection stability. A recovery test")
            .unwrap());

        let p2 = PathBuf::from(r"D:\Bench\design_doc_v2.md");
        let t2 = engine
            .upsert_single_file(&p2, false, 100, 2000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t2, "实现选中稳定性（Selection Stability）与合并去重")
            .unwrap());

        let hits = engine.search_content("Selection Stability)", None, &[], 20);
        assert_eq!(hits.len(), 2, "must strip trailing ')' and match both docs");

        let p3 = PathBuf::from(r"D:\Bench\p95.md");
        let t3 = engine
            .upsert_single_file(&p3, false, 100, 3000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t3, "最后一次按键 → 首屏可操作 P95（含防抖）与查询派发耗时")
            .unwrap());
        let hits_p95 =
            engine.search_content("最后一次按键 → 首屏可操作 P95（含防抖）", None, &[], 20);
        assert_eq!(
            hits_p95.len(),
            1,
            "must split internal punctuation P95（含防抖）"
        );

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_build_multi_token_snippet_highlights_long_and_two_char() {
        let body = "前置背景说明若干内容，然后记录：\ndb 体积、单文件更新成本（覆盖全局及限定目录的 预算、主力 二字词与长词查询），作为二字词最终实现选型依据。后续还有更多补充说明文本。";
        let tokens = vec!["覆盖全局及限定目录的".to_string(), "预算".to_string()];
        let snip = build_multi_token_snippet(body, &body.to_lowercase(), &tokens)
            .expect("snippet must be generated");
        assert!(
            snip.contains("\x01覆盖全局及限定目录的\x02"),
            "long token must be highlighted: {}",
            snip
        );
        assert!(
            snip.contains("\x01预算\x02"),
            "2-char token must also be highlighted: {}",
            snip
        );
        assert!(
            snip.contains("作为二字词最终实现选型依据"),
            "richer trailing context (~110 chars) should be preserved: {}",
            snip
        );
    }

    #[test]
    fn file_create_rename_and_delete_updates_fts_and_bigrams() {
        let db = temp_db("create-rename-delete");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();

        let original = PathBuf::from(r"D:\Workspace\原始方案.txt");
        let renamed = PathBuf::from(r"D:\Workspace\最终方案.txt");

        // Create
        let t1 = engine
            .upsert_single_file(&original, false, 64, 1000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t1, "项目排期与预算评估文档")
            .unwrap());
        assert_eq!(engine.search_content("排期", None, &[], 10).len(), 1);
        assert_eq!(engine.search_content("预算评估", None, &[], 10).len(), 1);

        // Rename = delete old path + upsert new path
        engine.delete_path_and_children(&original).unwrap();
        let t2 = engine
            .upsert_single_file(&renamed, false, 64, 1000)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t2, "项目排期与预算评估文档")
            .unwrap());
        let hits = engine.search_content("排期", None, &[], 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path(), &renamed);
        assert!(engine.get_cached_body(&original).is_none());

        // Delete
        engine.delete_path_and_children(&renamed).unwrap();
        assert!(engine.search_content("排期", None, &[], 10).is_empty());
        assert!(engine.search_content("预算评估", None, &[], 10).is_empty());

        drop(engine);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn chinese_bigram_search_covers_multi_token_scope_ext_and_updates() {
        let db = temp_db("zh-bigram-regression");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();

        let p1 = PathBuf::from(r"D:\Finance\报销制度.docx");
        let p2 = PathBuf::from(r"D:\Engineering\架构评审.md");
        let t1 = engine
            .upsert_single_file(&p1, false, 100, 10)
            .unwrap()
            .unwrap();
        let t2 = engine
            .upsert_single_file(&p2, false, 100, 20)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t1, "差旅报销流程与发票核对说明")
            .unwrap());
        assert!(engine
            .commit_extraction_success(&t2, "报销系统架构评审结论")
            .unwrap());

        assert_eq!(engine.search_content("报销", None, &[], 10).len(), 2);
        assert_eq!(engine.search_content("报销 发票", None, &[], 10).len(), 1);
        assert_eq!(
            engine.search_content("报销", Some(Path::new(r"D:\Finance")), &[], 10)[0].path(),
            &p1
        );
        assert_eq!(
            engine.search_content("报销", None, &["md".into()], 10)[0].path(),
            &p2
        );

        // Re-index p1 removing "报销" -> bigram index must not return stale hit
        let t1_v2 = engine
            .upsert_single_file(&p1, false, 120, 30)
            .unwrap()
            .unwrap();
        assert!(engine
            .commit_extraction_success(&t1_v2, "差旅审批与归档说明")
            .unwrap());
        let after = engine.search_content("报销", None, &[], 10);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].path(), &p2);

        drop(engine);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn ocr_pause_and_resume_controls_limit_and_clears_error() {
        let db = temp_db("ocr-pause-resume");
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let dir = PathBuf::from(r"D:\Captures");
        engine.configure_ocr(&crate::config::ContentFileTypes {
            ocr: true,
            ocr_idle: false,
            ocr_dirs: vec![dir.clone()],
            ..Default::default()
        });
        engine.set_index_policy(IndexPolicy {
            speed: IndexSpeed::Balanced,
            adaptive: false,
        });

        let img = dir.join("receipt.png");
        let task = engine
            .upsert_single_file(&img, false, 42, 100)
            .unwrap()
            .unwrap();
        engine.enqueue_task(task);
        assert_eq!(engine.ocr_status().1, 1);
        assert!(!engine.ocr_status().2);
        assert!(engine.progress(true).limit >= 1);

        // Pause -> effective concurrency drops to 0 while pending queue stays intact
        engine.pause_ocr(true);
        assert!(engine.ocr_status().2);
        assert_eq!(engine.ocr_status().1, 1);
        assert_eq!(engine.progress(true).limit, 0);

        // Simulate a write error recorded while paused, then resume -> error clears & limit returns
        engine.ocr.0.lock().unwrap().error = Some("临时错误".into());
        assert!(engine.ocr_status().3.is_some());
        engine.pause_ocr(false);
        assert!(!engine.ocr_status().2);
        assert!(engine.ocr_status().3.is_none());
        assert!(engine.progress(true).limit >= 1);

        drop(engine);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn legacy_doc_bigrams_database_migrates_cleanly_to_gram_fts() {
        let db = temp_db("legacy-doc-bigrams");
        {
            // Seed a legacy database schema with old `doc_bigrams` table and embedded NUL byte.
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE files (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    path TEXT NOT NULL UNIQUE,
                    name TEXT NOT NULL,
                    parent_dir TEXT NOT NULL,
                    ext TEXT NOT NULL,
                    category INTEGER NOT NULL,
                    is_dir INTEGER NOT NULL,
                    size INTEGER NOT NULL,
                    mtime_ns INTEGER NOT NULL,
                    content_version INTEGER NOT NULL DEFAULT 0,
                    content_ok INTEGER NOT NULL DEFAULT 0
                );
                CREATE VIRTUAL TABLE doc_fts USING fts5(body, tokenize='trigram');
                CREATE TABLE doc_bigrams(gram TEXT NOT NULL, file_id INTEGER NOT NULL);
                INSERT INTO files(id, path, name, parent_dir, ext, category, is_dir, size, mtime_ns, content_version, content_ok)
                VALUES (1, 'D:\\Legacy\\old.txt', 'old.txt', 'D:\\Legacy', 'txt', 1, 0, 50, 1000, 1, 1);
                ",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO doc_fts(rowid, body) VALUES (1, ?1)",
                ["旧版\0财务预算报表"],
            )
            .unwrap();
            conn.execute("INSERT INTO doc_bigrams VALUES('预算', 1)", [])
                .unwrap();
        }

        // Open with current FtsIndexEngine -> migrates doc_bigrams -> gram_fts and normalizes NUL
        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let hits = engine.search_content("预算", None, &[], 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path(), &PathBuf::from(r"D:\Legacy\old.txt"));
        assert_eq!(
            engine
                .get_cached_body(Path::new(r"D:\Legacy\old.txt"))
                .as_deref(),
            Some("旧版 财务预算报表")
        );
        let health = engine.health(false, true).unwrap();
        assert_eq!(health.status, "数据库快速检查通过");

        // Verify legacy table was dropped
        let conn = Connection::open(&db).unwrap();
        let has_legacy: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='doc_bigrams')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!has_legacy);

        drop(conn);
        drop(engine);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    #[ignore]
    fn benchmark_two_char_strategies() {
        let doc_count = 2000usize;
        let filler = "公司日常经营管理规范与项目实施记录文本样本内容分析总结".repeat(160); // ~13.4 KB UTF-8

        for strategy in [
            TwoCharStrategy::DirectBodyScan,
            TwoCharStrategy::BigramIndex,
        ] {
            let tag = match strategy {
                TwoCharStrategy::DirectBodyScan => "OptionA_DirectScan",
                TwoCharStrategy::BigramIndex => "OptionB_BigramIndex",
            };
            let db = temp_db(&format!("bench_{tag}"));
            let engine = FtsIndexEngine::open(&db, strategy, None, false).unwrap();

            let build_start = Instant::now();
            let items: Vec<(PathBuf, bool, i64, i64)> = (0..doc_count)
                .map(|i| {
                    let scope_dir = if i % 4 == 0 { "Finance" } else { "General" };
                    (
                        PathBuf::from(format!(r"D:\Bench\{scope_dir}\doc_{i:04}.txt")),
                        false,
                        15000,
                        1_700_000_000_000_000_000 + i as i64,
                    )
                })
                .collect();
            let tasks = engine.sync_scanned_batch(&items).unwrap();

            for (i, t) in tasks.iter().enumerate() {
                let body = if i % 20 == 0 {
                    format!("{filler}\n本季度财务预算与核心主力资源分配方案第{i}版")
                } else {
                    format!("{filler}\n第{i}份普通归档文档")
                };
                engine.commit_extraction_success(t, &body).unwrap();
            }
            let build_elapsed = build_start.elapsed();
            engine
                .db
                .lock_write()
                .unwrap()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            let db_size = std::fs::metadata(&db).unwrap().len();

            // Measure single-file update cost
            let upd_start = Instant::now();
            let upd_task = engine
                .upsert_single_file(&items[0].0, false, 15010, 1_700_000_000_000_999_999)
                .unwrap()
                .unwrap();
            engine
                .commit_extraction_success(&upd_task, &format!("{filler}\n更新后预算方案"))
                .unwrap();
            let upd_elapsed = upd_start.elapsed();

            // Warm read cache + measure P95 of query dispatch -> highlighted hits
            let _ = engine.search_content("预算", None, &[], 30);
            let mut latencies_us = Vec::new();
            let scope = PathBuf::from(r"D:\Bench\Finance");
            for round in 0..20 {
                let q = if round % 2 == 0 { "预算" } else { "主力" };
                let s = if round % 4 == 1 {
                    Some(scope.as_path())
                } else {
                    None
                };
                let t0 = Instant::now();
                let res = engine.search_content(q, s, &[], 30);
                latencies_us.push(t0.elapsed().as_micros());
                assert!(!res.is_empty());
            }
            latencies_us.sort_unstable();
            let p95_us = latencies_us[(latencies_us.len() * 95).div_ceil(100) - 1];

            println!(
                "[{tag}] docs={doc_count} build={:.2?} db_size={:.2} MB single_update={:.2?} query_p95={:.2} ms (estimated_with_60ms_debounce_p95={:.2} ms)",
                build_elapsed,
                db_size as f64 / (1024.0 * 1024.0),
                upd_elapsed,
                p95_us as f64 / 1000.0,
                60.0 + p95_us as f64 / 1000.0
            );

            drop(engine);
            let _ = std::fs::remove_file(&db);
        }
    }

    #[test]
    fn fts_shutdown_flushes_writes_preserves_pending_and_reclaims_subprocesses() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!(
            "omni-fts-shutdown-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("index.db");
        let done_doc = dir.join("committed.txt");
        std::fs::write(&done_doc, "第一阶段优雅退出写入队列刷盘验证正文").unwrap();

        let engine = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, true).unwrap();

        // Spawn a real long-running child process and register it as an active OCR subprocess.
        let mut sleep_cmd = Command::new("cmd.exe");
        sleep_cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
        let proc = crate::plugins::process::JsonLineProcess::spawn(
            sleep_cmd,
            crate::plugins::process::ProcessConfig::default(),
        )
        .unwrap();
        let kill = proc.kill_handle();
        engine.active_ocr_kills.lock().unwrap().insert(0, kill);

        // Enqueue one real file to be extracted and committed, plus several pending rows in DB.
        let meta = std::fs::metadata(&done_doc).unwrap();
        let real_task = engine
            .upsert_single_file(
                &done_doc,
                false,
                meta.len() as i64,
                metadata_mtime_ns(&meta),
            )
            .unwrap()
            .unwrap();
        engine.enqueue_task(real_task);

        let mut pending_items = Vec::new();
        for i in 0..8 {
            pending_items.push((dir.join(format!("queued_{i}.txt")), false, 16, i + 10));
        }
        let pending_tasks = engine.sync_scanned_batch(&pending_items).unwrap();
        assert_eq!(pending_tasks.len(), 8);

        // Wait until the real document is extracted and handed to the writer queue.
        let wait_start = Instant::now();
        while engine.search_content("优雅退出", None, &[], 5).is_empty()
            && wait_start.elapsed() < Duration::from_secs(3)
        {
            thread::sleep(Duration::from_millis(20));
        }

        // Shutdown while OCR subprocess is active and pending rows exist.
        let report = engine.shutdown(Duration::from_secs(5));
        assert!(report.workers_stopped);
        assert!(report.writer_flushed);
        assert!(report.db_closed);
        assert!(report.clip_stopped);
        assert!(report.write_error.is_none());

        // The registered subprocess must have been killed immediately.
        let err = proc
            .recv_line(Duration::from_secs(2), "subprocess still alive")
            .unwrap_err();
        assert!(err.to_string().contains("异常退出"), "unexpected: {err}");
        drop(proc);

        // Enqueueing after shutdown is ignored safely.
        engine.enqueue_task(pending_tasks[0].clone());
        assert_eq!(engine.queue.0.lock().unwrap().pending.len(), 0);
        drop(engine);

        // Reopen database cleanly: quick_check passes, committed doc is searchable,
        // and untouched pending items remain recoverable (content_ok = 0).
        let reopened =
            FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        assert_eq!(reopened.search_content("优雅退出", None, &[], 5).len(), 1);
        let (indexed, pending, _) = reopened.counts();
        assert_eq!(indexed, 1);
        assert_eq!(pending, 8);
        let check: String = reopened
            .db
            .lock_read()
            .unwrap()
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        drop(reopened);

        let _ = Command::new("cmd.exe")
            .args(["/C", "exit", "0"])
            .creation_flags(crate::plugins::process::HIDDEN_BELOW_NORMAL_FLAGS)
            .status();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[test]
fn audit_cases_shutdown_deadline() {
    let d = tempfile::tempdir().unwrap();
    let engine = FtsIndexEngine::open(
        &d.path().join("index.db"),
        TwoCharStrategy::BigramIndex,
        None,
        false,
    )
    .unwrap();
    let e = engine.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _g = e.db.lock_read().unwrap();
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(7100));
    });
    rx.recv().unwrap();
    let t = Instant::now();
    let r = engine.shutdown(Duration::from_millis(6000));
    let elapsed = t.elapsed();
    assert!(
        elapsed < Duration::from_millis(6600),
        "shutdown exceeded 6s budget: elapsed={elapsed:?}"
    );
    assert!(
        !r.db_closed,
        "shutdown must report db_closed=false when read lock is held past deadline"
    );
    worker.join().unwrap();
}

#[cfg(test)]
#[test]
fn audit2_wal_deadline() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("index.db");
    let e = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
    e.db.lock_write()
        .unwrap()
        .execute_batch("CREATE TABLE audit2(x); INSERT INTO audit2 VALUES(1);")
        .unwrap();
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader
        .execute_batch("BEGIN; SELECT * FROM audit2;")
        .unwrap();
    e.db.lock_write()
        .unwrap()
        .execute_batch("INSERT INTO audit2 VALUES(2);")
        .unwrap();
    let copy = e.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _g = copy.db.lock_read().unwrap();
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(5300));
    });
    rx.recv().unwrap();
    let t = Instant::now();
    let r = e.shutdown(Duration::from_secs(6));
    let elapsed = t.elapsed();
    worker.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(6600),
        "WAL checkpoint exceeded 6s budget: elapsed={elapsed:?}"
    );
    assert!(r.db_closed);
    // Committed WAL rows remain durable even when truncation was skipped due to an external reader.
    drop(reader);
    let verify = rusqlite::Connection::open(&db).unwrap();
    let count: i64 = verify
        .query_row("SELECT COUNT(*) FROM audit2", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[cfg(test)]
#[test]
fn audit2_writer_panic() {
    let d = tempfile::tempdir().unwrap();
    let e = FtsIndexEngine::open(
        &d.path().join("index.db"),
        TwoCharStrategy::BigramIndex,
        None,
        false,
    )
    .unwrap();
    *e.writer_thread.lock().unwrap() = Some(std::thread::spawn(|| panic!("injected writer panic")));
    let r = e.shutdown(Duration::from_secs(2));
    assert!(!r.writer_flushed);
    assert!(r.write_error.is_some());
}
