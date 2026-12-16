use super::progress::{Meter, Progress};
use super::FtsIndexEngine;
use crate::config::{IndexPolicy, IndexSpeed};
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(in crate::engine) struct ExtractionTask {
    pub file_id: i64,
    pub path: PathBuf,
    pub ext: String,
    pub expected_version: i64,
    pub expected_mtime_ns: i64,
    pub expected_size: i64,
}

fn is_primary_document_ext(ext_lower: &str) -> bool {
    matches!(
        ext_lower,
        "docx" | "xlsx" | "xlsm" | "pptx" | "pdf" | "md" | "txt"
    )
}

#[derive(Debug, Clone)]
pub(super) struct PrioritizedTask {
    primary: bool,
    mtime_ns: i64,
    file_id: i64,
    pub(super) task: ExtractionTask,
}

impl PrioritizedTask {
    pub(super) fn new(task: ExtractionTask) -> Self {
        Self {
            primary: is_primary_document_ext(&task.ext),
            mtime_ns: task.expected_mtime_ns,
            file_id: task.file_id,
            task,
        }
    }

    fn key(&self) -> (bool, i64, i64) {
        (self.primary, self.mtime_ns, self.file_id)
    }
}

impl PartialEq for PrioritizedTask {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for PrioritizedTask {}

impl PartialOrd for PrioritizedTask {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for PrioritizedTask {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.key().cmp(&other.key())
    }
}

// Limits apply to new tasks. An in-flight extraction always finishes.
#[derive(Clone, Copy, Default)]
pub(super) struct Limits {
    pub(super) full: usize,
    pub(super) busy: usize,
}

impl Limits {
    pub(super) fn new(policy: IndexPolicy, images: bool, capacity: usize) -> Self {
        let (docs, ocr) = match policy.speed {
            IndexSpeed::Eco => (1, 1),
            IndexSpeed::Balanced => (4, 2),
            IndexSpeed::Fast => (6, 4),
            IndexSpeed::Turbo => (8, 6),
        };
        let full = capacity.min(if images { ocr } else { docs });
        Self {
            full,
            busy: if policy.adaptive {
                full.div_ceil(2)
            } else {
                full
            },
        }
    }

    pub(super) fn current(self) -> usize {
        if self.busy == self.full || crate::ocr::idle() {
            self.full
        } else {
            self.busy
        }
    }
}

#[derive(Default)]
pub(super) struct ImageQueue {
    pub(super) running: HashSet<usize>,
    pub(super) limits: Limits,
    pub(super) meter: Meter,
    pub(super) backend: crate::ocr::Backend,
    pub(super) tasks: BinaryHeap<PrioritizedTask>,
    pub(super) seen: HashSet<(i64, i64)>,
    pub(super) dirs: Vec<PathBuf>,
    pub(super) generation: u64,
    pub(super) idle_only: bool,
    pub(super) paused: bool,
    pub(super) active: usize,
    pub(super) completed: usize,
    pub(super) error: Option<String>,
    pub(super) shutdown: bool,
}

#[derive(Default)]
pub(super) struct QueueState {
    pub(super) limits: Limits,
    pub(super) meter: Meter,
    pub(super) pending: BinaryHeap<PrioritizedTask>,
    pub(super) in_flight: HashSet<(i64, i64)>,
    pub(super) active_workers: usize,
    pub(super) shutdown: bool,
}

impl FtsIndexEngine {
    pub(super) fn adaptive_worker_count(logical_cores: usize) -> usize {
        (logical_cores / 2).clamp(2, 8)
    }

    pub(in crate::engine) fn clear_pending_queue(&self) {
        let (lock, _) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.meter = Meter::default();
            state.pending.clear();
            state.in_flight.clear();
        }
    }

    pub(in crate::engine) fn enqueue_task(&self, task: ExtractionTask) {
        if crate::ocr::FORMATS.contains(&task.ext.as_str()) {
            let (lock, cv) = &self.ocr;
            let mut q = lock.lock().unwrap();
            if q.shutdown {
                return;
            }
            if q.dirs.iter().any(|d| task.path.starts_with(d))
                && q.seen.insert((task.file_id, task.expected_version))
            {
                q.tasks.push(PrioritizedTask::new(task));
                cv.notify_all();
                self.clip.changed();
            }
            return;
        }
        let (lock, cv) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            if state.shutdown {
                return;
            }
            if state
                .in_flight
                .insert((task.file_id, task.expected_version))
            {
                state.pending.push(PrioritizedTask::new(task));
                cv.notify_one();
            }
        }
    }

    pub fn set_index_policy(&self, policy: IndexPolicy) {
        self.queue.0.lock().unwrap().limits = Limits::new(policy, false, self.doc_capacity);
        self.ocr.0.lock().unwrap().limits = Limits::new(policy, true, self.image_capacity);
        self.queue.1.notify_all();
        self.ocr.1.notify_all();
    }

    pub fn progress(&self, images: bool) -> Progress {
        if images {
            let q = self.ocr.0.lock().unwrap();
            let limit = if q.paused || (q.idle_only && !crate::ocr::idle()) {
                0
            } else {
                q.limits.current()
            };
            q.meter.snapshot(q.active, limit, q.seen.len())
        } else {
            let q = self.queue.0.lock().unwrap();
            q.meter
                .snapshot(q.active_workers, q.limits.current(), q.in_flight.len())
        }
    }

    pub(in crate::engine) fn configure_ocr(
        self: &Arc<Self>,
        types: &crate::config::ContentFileTypes,
    ) {
        let mut q = self.ocr.0.lock().unwrap();
        if q.shutdown {
            return;
        }
        let generation = q.generation + 1;
        self.image_generation.store(generation, Ordering::Release);
        let switched = q.backend != types.ocr_backend;
        let error = if types.ocr && !types.ocr_dirs.is_empty() {
            self.select_backend(&types.ocr_backend)
                .err()
                .map(|e| format!("引擎切换失败，请重新选择 · {e}"))
        } else {
            None
        };
        let paused = error.is_some() || (q.paused && types.ocr && !switched);
        *q = ImageQueue {
            running: std::mem::take(&mut q.running),
            limits: q.limits,
            backend: types.ocr_backend.clone(),
            error,
            generation,
            paused,
            idle_only: types.ocr_idle,
            dirs: if types.ocr {
                types.ocr_dirs.clone()
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        if self.spawn_workers && !q.dirs.is_empty() {
            for slot in 0..self.image_capacity {
                if q.running.insert(slot) {
                    self.start_ocr(slot);
                }
            }
        }
        self.ocr.1.notify_all();
    }

    pub fn ocr_enabled(&self) -> bool {
        !self.ocr.0.lock().unwrap().dirs.is_empty()
    }

    pub fn rapid_state(&self) -> crate::plugins::lifecycle::PluginState {
        use crate::plugins::lifecycle::PluginState;
        let q = self.ocr.0.lock().unwrap();
        if q.backend != crate::ocr::Backend::Rapid || q.dirs.is_empty() {
            return PluginState::Disabled;
        }
        if q.paused {
            if let Some(error) = &q.error {
                return PluginState::RuntimeError(error.clone());
            }
        }
        if self.rapid_sessions.load(Ordering::Relaxed) > 0 {
            PluginState::Running
        } else if q.paused || q.completed > 0 {
            PluginState::IdleReleased
        } else {
            PluginState::Enabled
        }
    }

    pub fn ocr_status(&self) -> (usize, usize, bool, Option<String>) {
        let q = self.ocr.0.lock().unwrap();
        (q.completed, q.seen.len(), q.paused, q.error.clone())
    }

    pub fn pause_ocr(&self, paused: bool) {
        let mut q = self.ocr.0.lock().unwrap();
        q.paused = paused;
        q.meter = Meter::default();
        if !paused {
            q.error = None;
        }
        self.ocr.1.notify_all();
    }
}
