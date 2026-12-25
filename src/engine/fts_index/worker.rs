use super::database::metadata_mtime_ns;
use super::progress::Meter;
use super::scheduler::{ExtractionTask, PrioritizedTask};
use super::writer::{ExtractedBatchItem, PreparedBody};
use super::{FtsIndexEngine, TwoCharStrategy};
use crate::extract::extract_document_text;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

// Slots can stay alive while their model processes are idle and released.
// Count the processes, not the worker threads.
struct RapidLease<'a>(&'a std::sync::atomic::AtomicUsize);
impl<'a> RapidLease<'a> {
    fn acquire(count: &'a std::sync::atomic::AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}
impl Drop for RapidLease<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) fn extract_task_for_batch(
    task: &ExtractionTask,
    strategy: TwoCharStrategy,
) -> ExtractedBatchItem {
    let Ok(meta) = std::fs::metadata(&task.path) else {
        return ExtractedBatchItem::Failure(task.clone(), "无法读取文件属性".into());
    };
    let disk_size = meta.len() as i64;
    let disk_mtime = metadata_mtime_ns(&meta);
    if disk_size != task.expected_size || disk_mtime != task.expected_mtime_ns {
        return ExtractedBatchItem::Skip(task.clone());
    }

    match extract_document_text(&task.path, &task.ext) {
        Ok(body) => {
            if let Ok(meta2) = std::fs::metadata(&task.path) {
                if meta2.len() as i64 != task.expected_size
                    || metadata_mtime_ns(&meta2) != task.expected_mtime_ns
                {
                    return ExtractedBatchItem::Skip(task.clone());
                }
            } else {
                return ExtractedBatchItem::Skip(task.clone());
            }
            if body.trim().is_empty() {
                return ExtractedBatchItem::Failure(task.clone(), "未提取到文本".into());
            }
            ExtractedBatchItem::Success(task.clone(), PreparedBody::prepare(body, strategy))
        }
        Err(e) => ExtractedBatchItem::Failure(task.clone(), e.to_string()),
    }
}

impl FtsIndexEngine {
    pub(super) fn start_worker(self: &Arc<Self>) {
        let worker_count = self.doc_capacity;
        // Each result can carry 200,000 characters. Keep at most two queued
        // documents per extractor when SQLite is slower than extraction.
        let (batch_tx, batch_rx) = mpsc::sync_channel::<ExtractedBatchItem>(2 * worker_count);

        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let engine = Arc::clone(self);
            let tx = batch_tx.clone();
            handles.push(thread::spawn(move || {
                crate::platform::window::set_current_thread_below_normal_priority();
                let (lock, cv) = &*engine.queue;
                loop {
                    let task = {
                        let mut state = lock.lock().unwrap();
                        loop {
                            if state.shutdown {
                                return;
                            }
                            if state.pending.is_empty() {
                                if state.active_workers == 0 {
                                    engine.is_extracting.store(false, Ordering::Relaxed);
                                }
                                state = cv.wait(state).unwrap();
                            } else if state.active_workers >= state.limits.current() {
                                state = cv.wait_timeout(state, Duration::from_secs(1)).unwrap().0;
                            } else {
                                state.active_workers += 1;
                                state.meter.start();
                                engine.is_extracting.store(true, Ordering::Relaxed);
                                break state.pending.pop().unwrap().task;
                            }
                        }
                    };
                    let item = extract_task_for_batch(&task, engine.strategy);
                    let send_ok = tx.send(item).is_ok();

                    if let Ok(mut state) = lock.lock() {
                        state.active_workers -= 1;
                        if !state.pending.is_empty() && !state.shutdown {
                            cv.notify_one();
                        }
                    }
                    if !send_ok {
                        break;
                    }
                }
            }));
        }
        self.doc_workers.lock().unwrap().extend(handles);
        *self.writer.lock().unwrap() = Some(batch_tx);
        self.spawn_writer_thread(batch_rx);
    }

    pub(super) fn start_ocr(self: &Arc<Self>, slot: usize) {
        let engine = Arc::clone(self);
        let handle = thread::spawn(move || {
            crate::platform::window::set_current_thread_below_normal_priority();
            let (lock, cv) = &engine.ocr;
            let mut session = None;
            let mut active_backend = crate::ocr::Backend::Windows;
            let mut last = Instant::now();
            loop {
                let (task, generation, backend) = {
                    let mut q = lock.lock().unwrap();
                    loop {
                        if q.shutdown || q.dirs.is_empty() {
                            q.running.remove(&slot);
                            engine.active_ocr_kills.lock().unwrap().remove(&slot);
                            drop(q);
                            drop(session.take());
                            return;
                        }
                        let allowed = slot < q.limits.current();
                        if allowed
                            && !q.tasks.is_empty()
                            && !q.paused
                            && (!q.idle_only || crate::ocr::idle())
                        {
                            break;
                        }
                        if q.tasks.is_empty() && q.tasks.capacity() > 1024 {
                            q.tasks.shrink_to_fit();
                            q.seen.shrink_to_fit();
                        }
                        if session.is_some()
                            && (last.elapsed() >= Duration::from_secs(30)
                                || !allowed
                                || active_backend != q.backend
                                || q.paused)
                        {
                            engine.active_ocr_kills.lock().unwrap().remove(&slot);
                            drop(q);
                            drop(session.take());
                            q = lock.lock().unwrap();
                            continue;
                        }
                        q = if session.is_some()
                            || (!q.tasks.is_empty() && !q.paused && slot < q.limits.full)
                        {
                            cv.wait_timeout(q, Duration::from_secs(2)).unwrap().0
                        } else {
                            cv.wait(q).unwrap()
                        };
                    }
                    q.active += 1;
                    q.meter.start();
                    (q.tasks.pop().unwrap().task, q.generation, q.backend.clone())
                };
                let unchanged = || {
                    std::fs::metadata(&task.path).is_ok_and(|m| {
                        m.len() as i64 == task.expected_size
                            && metadata_mtime_ns(&m) == task.expected_mtime_ns
                    })
                };
                let result = if unchanged() {
                    let read = (|| -> anyhow::Result<_> {
                        if active_backend != backend {
                            engine.active_ocr_kills.lock().unwrap().remove(&slot);
                            drop(session.take());
                            active_backend = backend.clone();
                        }
                        if session.is_none() {
                            let proc = crate::ocr::Session::start(&backend)?;
                            let kill = proc.kill_handle();
                            let lease = (backend == crate::ocr::Backend::Rapid)
                                .then(|| RapidLease::acquire(&engine.rapid_sessions));
                            engine.active_ocr_kills.lock().unwrap().insert(slot, kill);
                            session = Some((proc, lease));
                            if lock.lock().is_ok_and(|q| q.shutdown) {
                                engine.active_ocr_kills.lock().unwrap().remove(&slot);
                                drop(session.take());
                                anyhow::bail!("引擎正在停止");
                            }
                        }
                        session.as_mut().unwrap().0.read(&task.path)
                    })();
                    last = Instant::now();
                    if read.is_err() {
                        engine.active_ocr_kills.lock().unwrap().remove(&slot);
                        drop(session.take());
                    }
                    Some(read)
                } else {
                    None
                };
                let mut q = lock.lock().unwrap();
                if q.shutdown {
                    q.active = q.active.saturating_sub(1);
                    q.running.remove(&slot);
                    engine.active_ocr_kills.lock().unwrap().remove(&slot);
                    drop(q);
                    drop(session.take());
                    return;
                }
                if generation != q.generation {
                    continue;
                }
                q.active -= 1;
                let Some(result) = result else {
                    q.seen.remove(&(task.file_id, task.expected_version));
                    if q.seen.is_empty() {
                        q.meter = Meter::default();
                    }
                    continue;
                };
                let lines = match result {
                    Ok(Ok(lines)) => lines,
                    Ok(Err(crate::ocr::RecognitionError::Image(e))) => {
                        q.error = Some(format!("已跳过无法识别的图片 · {e}"));
                        Vec::new()
                    }
                    other => {
                        q.error = Some(match other {
                            _ if matches!(backend, crate::ocr::Backend::External(_)) => {
                                "插件启动失败或返回格式错误，请检查插件".into()
                            }
                            _ if backend == crate::ocr::Backend::Rapid => {
                                "RapidOCR 不可用，请检查安装或切换引擎".into()
                            }
                            Ok(Err(_)) => "请在 Windows 语言设置中安装 OCR 语言包".into(),
                            _ => "识别进程不可用，点击继续重试".into(),
                        });
                        q.paused = true;
                        q.meter = Meter::default();
                        cv.notify_all();
                        q.tasks.push(PrioritizedTask::new(task));
                        engine.active_ocr_kills.lock().unwrap().remove(&slot);
                        drop(q);
                        drop(session.take());
                        continue;
                    }
                };
                drop(q);
                if !unchanged() {
                    let mut q = lock.lock().unwrap();
                    if generation == q.generation {
                        q.seen.remove(&(task.file_id, task.expected_version));
                        if q.seen.is_empty() {
                            q.meter = Meter::default();
                        }
                    }
                    continue;
                }
                let writer = engine.writer.lock().unwrap().clone();
                let Some(tx) = writer else {
                    engine.active_ocr_kills.lock().unwrap().remove(&slot);
                    drop(session.take());
                    return;
                };
                if tx
                    .send(ExtractedBatchItem::Image(task, generation, lines))
                    .is_err()
                {
                    engine.active_ocr_kills.lock().unwrap().remove(&slot);
                    drop(session.take());
                    return;
                }
            }
        });
        let mut workers = self.ocr_workers.lock().unwrap();
        workers.retain(|h| !h.is_finished());
        workers.push(handle);
    }
}

#[cfg(test)]
#[test]
fn rapid_stays_running_until_last_session_drops() {
    let count = std::sync::atomic::AtomicUsize::new(0);
    let first = RapidLease::acquire(&count);
    let second = RapidLease::acquire(&count);
    drop(first);
    assert_eq!(count.load(Ordering::Relaxed), 1);
    drop(second);
    assert_eq!(count.load(Ordering::Relaxed), 0);
}
