mod bigram;
mod database;
mod health;
mod progress;
mod query;
mod scheduler;
mod schema;
#[cfg(test)]
mod tests;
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
use std::time::Instant;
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
    pub fn shutdown(&self, timeout: std::time::Duration) -> FtsShutdownReport {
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
            workers_stopped &= crate::lifecycle::join_until(h, worker_deadline.min(deadline));
        }

        // 4. Close the main writer channel and wait for the writer thread to commit buffered items.
        if let Ok(mut tx) = self.writer.lock() {
            tx.take();
        }
        let mut writer_panicked = false;
        let writer_flushed = match self.writer_thread.lock().ok().and_then(|mut w| w.take()) {
            Some(handle) => match crate::lifecycle::try_join_until(handle, deadline) {
                Some(Ok(())) => true,
                Some(Err(_)) => {
                    writer_panicked = true;
                    false
                }
                None => false,
            },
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
        match worker::extract_task_for_batch(task, self.strategy) {
            ExtractedBatchItem::Image(..) => unreachable!(),
            ExtractedBatchItem::Success(t, prepared) => {
                let _ = self.commit_prepared_extraction(&t, &prepared);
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
