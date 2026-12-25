use super::bigram::{build_grams, insert_grams, insert_precomputed_grams};
use super::database::{descendant_pattern, metadata_mtime_ns, FtsDatabases};
use super::progress::Meter;
use super::scheduler::{ExtractionTask, PrioritizedTask};
use super::schema::normalize_body;
use super::{FtsIndexEngine, TwoCharStrategy};
use crate::engine::path_extension;
use crate::extract::is_supported_content_ext;
use crate::model::FileCategory;
use rusqlite::{params, OptionalExtension, Transaction};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct PreparedBody {
    pub body: String,
    pub grams: Option<String>,
}

impl PreparedBody {
    pub(super) fn prepare(raw_body: String, strategy: TwoCharStrategy) -> Self {
        let body = match normalize_body(&raw_body) {
            std::borrow::Cow::Borrowed(_) => raw_body,
            std::borrow::Cow::Owned(clean) => clean,
        };
        let grams = (strategy == TwoCharStrategy::BigramIndex).then(|| build_grams(&body));
        Self { body, grams }
    }
}

#[cfg(test)]
impl From<&str> for PreparedBody {
    fn from(raw: &str) -> Self {
        Self::prepare(raw.to_owned(), TwoCharStrategy::BigramIndex)
    }
}

pub(super) enum ExtractedBatchItem {
    Image(ExtractionTask, u64, Vec<crate::ocr::Line>),
    Success(ExtractionTask, PreparedBody),
    Failure(ExtractionTask, String),
    Skip(ExtractionTask),
}

pub(super) fn clear_doc_content_in_tx(tx: &Transaction<'_>, file_id: i64) -> anyhow::Result<()> {
    tx.prepare_cached("DELETE FROM doc_fts WHERE rowid = ?1")?
        .execute(params![file_id])?;
    tx.prepare_cached("DELETE FROM gram_fts WHERE rowid = ?1")?
        .execute(params![file_id])?;
    Ok(())
}

fn begin_extraction_apply_in_tx(
    tx: &Transaction<'_>,
    task: &ExtractionTask,
    has_body: bool,
) -> anyhow::Result<bool> {
    let next_ok: i64 = if has_body { 1 } else { 2 };
    let updated = tx
        .prepare_cached(
            "UPDATE files
             SET content_ok = ?1
             WHERE id = ?2 AND content_version = ?3 AND mtime_ns = ?4 AND size = ?5 AND content_ok = 0",
        )?
        .execute(params![
            next_ok,
            task.file_id,
            task.expected_version,
            task.expected_mtime_ns,
            task.expected_size
        ])?;

    if updated == 0 {
        return Ok(false);
    }

    clear_doc_content_in_tx(tx, task.file_id)?;
    tx.prepare_cached("DELETE FROM extraction_errors WHERE file_id=?1")?
        .execute([task.file_id])?;
    if crate::ocr::FORMATS.contains(&task.ext.as_str()) {
        tx.execute("DELETE FROM image_lines WHERE file_id=?1", [task.file_id])?;
    }
    Ok(true)
}

pub(super) fn apply_prepared_extraction_in_tx(
    tx: &Transaction<'_>,
    task: &ExtractionTask,
    prepared: Option<&PreparedBody>,
    strategy: TwoCharStrategy,
) -> anyhow::Result<bool> {
    if !begin_extraction_apply_in_tx(tx, task, prepared.is_some())? {
        return Ok(false);
    }
    if let Some(prepared) = prepared {
        tx.prepare_cached("INSERT INTO doc_fts(rowid, body) VALUES (?1, ?2)")?
            .execute(params![task.file_id, prepared.body])?;
        if strategy == TwoCharStrategy::BigramIndex {
            if let Some(grams) = &prepared.grams {
                insert_precomputed_grams(tx, task.file_id, grams)?;
            } else {
                insert_grams(tx, task.file_id, &prepared.body)?;
            }
        }
    }
    Ok(true)
}

pub(super) fn apply_extraction_in_tx(
    tx: &Transaction<'_>,
    task: &ExtractionTask,
    body: Option<&str>,
    strategy: TwoCharStrategy,
) -> anyhow::Result<bool> {
    if !begin_extraction_apply_in_tx(tx, task, body.is_some())? {
        return Ok(false);
    }

    if let Some(body) = body {
        let clean = normalize_body(body);
        let body = clean.as_ref();
        tx.prepare_cached("INSERT INTO doc_fts(rowid, body) VALUES (?1, ?2)")?
            .execute(params![task.file_id, body])?;
        if strategy == TwoCharStrategy::BigramIndex {
            insert_grams(tx, task.file_id, body)?;
        }
    }

    Ok(true)
}

pub(super) fn upsert_file_in_tx(
    tx: &Transaction<'_>,
    path: &Path,
    is_dir: bool,
    size: i64,
    mtime_ns: i64,
) -> anyhow::Result<Option<ExtractionTask>> {
    let path_str = path.to_string_lossy();
    let existing: Option<(i64, i64, i64, i64, i64)> = tx
        .prepare_cached(
            "SELECT id, size, mtime_ns, content_version, content_ok FROM files WHERE path = ?1",
        )?
        .query_row(params![path_str], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    if let Some((_, old_size, old_time, _, 1 | 2)) = existing {
        if old_size == size && old_time == mtime_ns {
            return Ok(None);
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| path_str.clone());
    let parent_dir = path
        .parent()
        .map(|p| p.to_string_lossy())
        .unwrap_or_default();
    let ext = if is_dir {
        String::new()
    } else {
        path_extension(path)
    };
    let category = FileCategory::from_ext(&ext, is_dir) as i64;
    let supported =
        !is_dir && (is_supported_content_ext(&ext) || crate::ocr::FORMATS.contains(&ext.as_str()));

    let scheduled = match existing {
        None => {
            let init_ok = if supported { 0 } else { 2 };
            let init_ver = 1i64;
            tx.execute(
                "INSERT INTO files(path, name, parent_dir, ext, category, is_dir, size, mtime_ns, content_version, content_ok)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    path_str,
                    name,
                    parent_dir,
                    ext,
                    category,
                    i64::from(is_dir),
                    size,
                    mtime_ns,
                    init_ver,
                    init_ok
                ],
            )?;
            supported.then_some((tx.last_insert_rowid(), init_ver))
        }
        Some((file_id, db_size, db_mtime, db_ver, db_ok)) => {
            if db_size != size || db_mtime != mtime_ns {
                let new_ver = db_ver + 1;
                let new_ok = if supported { 0 } else { 2 };
                tx.execute(
                    "UPDATE files
                     SET name = ?1, parent_dir = ?2, ext = ?3, category = ?4, is_dir = ?5,
                         size = ?6, mtime_ns = ?7, content_version = ?8, content_ok = ?9
                     WHERE id = ?10",
                    params![
                        name,
                        parent_dir,
                        ext,
                        category,
                        i64::from(is_dir),
                        size,
                        mtime_ns,
                        new_ver,
                        new_ok,
                        file_id
                    ],
                )?;

                if !supported {
                    clear_doc_content_in_tx(tx, file_id)?;
                    None
                } else {
                    Some((file_id, new_ver))
                }
            } else if supported && db_ok == 0 {
                Some((file_id, db_ver))
            } else {
                None
            }
        }
    };

    Ok(scheduled.map(|(file_id, expected_version)| ExtractionTask {
        file_id,
        path: path.to_path_buf(),
        ext,
        expected_version,
        expected_mtime_ns: mtime_ns,
        expected_size: size,
    }))
}

impl FtsIndexEngine {
    pub(super) fn spawn_writer_thread(
        self: &Arc<Self>,
        batch_rx: mpsc::Receiver<ExtractedBatchItem>,
    ) {
        // Single dedicated batched SQLite writer thread
        let engine = Arc::clone(self);
        let handle = thread::spawn(move || {
            crate::platform::window::set_current_thread_below_normal_priority();
            const BATCH_ITEMS: usize = 40;
            const BATCH_BYTES: usize = 4 * 1024 * 1024;
            let mut buffer = Vec::with_capacity(BATCH_ITEMS);
            let mut bytes = 0;
            let mut batch_start = Instant::now();

            loop {
                // Only a partial batch has a deadline. An empty writer can sleep indefinitely.
                let next = if buffer.is_empty() {
                    batch_rx
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                } else {
                    batch_rx.recv_timeout(
                        Duration::from_millis(150).saturating_sub(batch_start.elapsed()),
                    )
                };
                match next {
                    Ok(item) => {
                        if buffer.is_empty() {
                            batch_start = Instant::now();
                        }
                        let mut next = Some(item);
                        while let Some(item) = next {
                            bytes += match &item {
                                ExtractedBatchItem::Success(_, prepared) => {
                                    prepared.body.capacity()
                                        + prepared.grams.as_ref().map_or(0, String::capacity)
                                }
                                ExtractedBatchItem::Image(_, _, lines) => lines
                                    .iter()
                                    .map(|l| {
                                        l.text.capacity() + std::mem::size_of::<crate::ocr::Line>()
                                    })
                                    .sum(),
                                _ => 0,
                            };
                            buffer.push(item);
                            if buffer.len() >= BATCH_ITEMS || bytes >= BATCH_BYTES {
                                break;
                            }
                            next = batch_rx.try_recv().ok();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if !buffer.is_empty() {
                            engine.flush_extracted_batch(&mut buffer);
                            engine.refresh_counts();
                        }
                        engine.is_extracting.store(false, Ordering::Relaxed);
                        break;
                    }
                }

                if buffer.len() >= BATCH_ITEMS
                    || bytes >= BATCH_BYTES
                    || (!buffer.is_empty() && batch_start.elapsed() >= Duration::from_millis(150))
                {
                    engine.flush_extracted_batch(&mut buffer);
                    bytes = 0;
                    engine.refresh_counts();
                    let (lock, _) = &*engine.queue;
                    let idle = lock.lock().is_ok_and(|mut state| {
                        let idle = state.pending.is_empty()
                            && state.active_workers == 0
                            && state.in_flight.is_empty();
                        if idle {
                            engine.is_extracting.store(false, Ordering::Relaxed);
                            if state.pending.capacity() > 1024 {
                                state.pending.shrink_to_fit();
                            }
                            if state.in_flight.capacity() > 1024 {
                                state.in_flight.shrink_to_fit();
                            }
                        }
                        idle
                    });
                    if idle && engine.ocr.0.lock().unwrap().seen.is_empty() {
                        engine.release_idle_pages();
                    }
                    if let Some(notify) = &engine.on_change {
                        notify();
                    }
                }
            }
        });
        *self.writer_thread.lock().unwrap() = Some(handle);
    }

    pub(super) fn flush_extracted_batch(&self, buffer: &mut Vec<ExtractedBatchItem>) {
        if buffer.is_empty() {
            return;
        }
        let mut saved = vec![false; buffer.len()];
        let mut write = || -> anyhow::Result<()> {
            let mut conn = self.db.lock_write()?;
            let tx = conn.transaction()?;
            for (i, item) in buffer.iter().enumerate() {
                match item {
                    ExtractedBatchItem::Image(task, generation, lines) => {
                        // Never acquire the OCR queue while holding the SQLite writer.
                        if *generation == self.image_generation.load(Ordering::Acquire) {
                            saved[i] = self.save_image_in_tx(&tx, task, lines)?;
                        }
                    }
                    ExtractedBatchItem::Success(task, prepared) => {
                        apply_prepared_extraction_in_tx(&tx, task, Some(prepared), self.strategy)?;
                    }
                    ExtractedBatchItem::Failure(task, reason) => {
                        if apply_prepared_extraction_in_tx(&tx, task, None, self.strategy)? {
                            tx.execute(
                                "INSERT OR REPLACE INTO extraction_errors VALUES(?1,?2)",
                                params![task.file_id, reason],
                            )?;
                        }
                    }
                    ExtractedBatchItem::Skip(_) => {}
                }
            }
            tx.commit()?;
            Ok(())
        };
        let result = write();
        if let Err(e) = &result {
            *self.write_error.lock().unwrap() = Some(format!("索引写入失败，请重新核对 · {e}"));
        }
        {
            let mut state = self.queue.0.lock().unwrap();
            for item in buffer.iter() {
                let t = match item {
                    ExtractedBatchItem::Image(..) => continue,
                    ExtractedBatchItem::Success(t, _)
                    | ExtractedBatchItem::Failure(t, _)
                    | ExtractedBatchItem::Skip(t) => t,
                };
                if state.in_flight.remove(&(t.file_id, t.expected_version)) && result.is_ok() {
                    state.meter.finished += 1;
                }
            }
            if state.in_flight.is_empty() {
                state.meter = Meter::default();
            }
        }
        for (item, saved) in buffer.drain(..).zip(saved) {
            let ExtractedBatchItem::Image(task, generation, _) = item else {
                continue;
            };
            let mut q = self.ocr.0.lock().unwrap();
            if q.generation != generation {
                continue;
            }
            if let Err(e) = &result {
                q.error = Some(format!("保存识别结果失败 · {e}"));
                q.paused = true;
                q.tasks.push(PrioritizedTask::new(task));
                self.ocr.1.notify_all();
                continue;
            }
            q.seen.remove(&(task.file_id, task.expected_version));
            if saved {
                q.completed += 1;
                q.meter.finished += 1;
            }
            if q.seen.is_empty() {
                q.meter = Meter::default();
            }
        }
    }

    /// Upsert a batch of scanned entries in a single transaction, committing BEFORE returning tasks.
    pub(in crate::engine) fn sync_scanned_batch(
        &self,
        items: &[(PathBuf, bool, i64, i64)],
    ) -> anyhow::Result<Vec<ExtractionTask>> {
        let mut tasks = Vec::new();
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;

        for (path, is_dir, size, mtime_ns) in items {
            if let Some(task) = upsert_file_in_tx(&tx, path, *is_dir, *size, *mtime_ns)? {
                tasks.push(task);
            }
        }

        tx.commit()?;
        drop(conn);
        if !tasks.is_empty() {
            self.refresh_counts();
        }
        Ok(tasks)
    }

    pub(in crate::engine) fn upsert_single_file(
        &self,
        path: &Path,
        is_dir: bool,
        size: i64,
        mtime_ns: i64,
    ) -> anyhow::Result<Option<ExtractionTask>> {
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;
        let task = upsert_file_in_tx(&tx, path, is_dir, size, mtime_ns)?;
        tx.commit()?;
        drop(conn);
        if task.is_some() {
            self.refresh_counts();
        }
        Ok(task)
    }

    fn delete_file_ids(&self, ids: &[i64]) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;
        {
            let mut del_bg = tx.prepare_cached("DELETE FROM gram_fts WHERE rowid = ?1")?;
            let mut del_fts = tx.prepare_cached("DELETE FROM doc_fts WHERE rowid = ?1")?;
            let mut del_file = tx.prepare_cached("DELETE FROM files WHERE id = ?1")?;
            for &id in ids {
                del_bg.execute(params![id])?;
                del_fts.execute(params![id])?;
                del_file.execute(params![id])?;
            }
        }
        tx.commit()?;
        drop(conn);
        self.refresh_counts();
        self.clip.changed();
        Ok(())
    }

    pub(in crate::engine) fn delete_path_and_children(&self, target: &Path) -> anyhow::Result<()> {
        let target_str = target.to_string_lossy();
        let pattern = descendant_pattern(&target_str);
        let ids: Vec<i64> = {
            let conn = self.db.lock_write()?;
            let mut stmt = conn.prepare_cached(
                "SELECT id FROM files WHERE path = ?1 OR path LIKE ?2 ESCAPE '!'",
            )?;
            let rows = stmt
                .query_map(params![target_str, pattern], |r| r.get(0))?
                .flatten()
                .collect();
            rows
        };
        self.delete_file_ids(&ids)
    }

    /// Reuse the verified filename index instead of retaining a second set of full paths.
    pub(in crate::engine) fn reconcile_deleted_paths(
        &self,
        keep: impl Fn(&Path) -> bool,
    ) -> anyhow::Result<usize> {
        let mut to_delete = Vec::new();
        {
            // A full scan must not monopolize the connection used by previews.
            let conn = FtsDatabases::open_read_only(&self.db_path, Duration::from_secs(2))?;
            let mut stmt = conn.prepare("SELECT id, path FROM files")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            })?;

            for (id, path) in rows.flatten() {
                if !keep(&path) {
                    to_delete.push(id);
                }
            }
        }

        let deleted_count = to_delete.len();
        self.delete_file_ids(&to_delete)?;
        Ok(deleted_count)
    }

    // Keep the engine stamp and invalidation atomic, including empty OCR results.
    pub(super) fn select_backend(&self, backend: &crate::ocr::Backend) -> anyhow::Result<()> {
        let key = match backend {
            crate::ocr::Backend::Windows => "windows".to_owned(),
            crate::ocr::Backend::Rapid => "rapid-3.10.1".to_owned(),
            crate::ocr::Backend::External(p) => format!(
                "external:{}:{}",
                p.display(),
                metadata_mtime_ns(&std::fs::metadata(p)?)
            ),
        };
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;
        let prev: Option<String> = tx
            .query_row("SELECT backend FROM ocr_setting WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?;
        if prev.as_deref().unwrap_or("windows") != key {
            for ext in crate::ocr::FORMATS {
                tx.execute(
                    "UPDATE files SET content_version=content_version+1, content_ok=0 WHERE ext=?1",
                    [ext],
                )?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO ocr_setting(id,backend) VALUES(1,?1)",
                [key],
            )?;
            self.content_revision.fetch_add(1, Ordering::Relaxed);
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn save_image_in_tx(
        &self,
        tx: &Transaction<'_>,
        task: &ExtractionTask,
        lines: &[crate::ocr::Line],
    ) -> anyhow::Result<bool> {
        let body = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !apply_extraction_in_tx(
            tx,
            task,
            (!body.is_empty()).then_some(body.as_str()),
            self.strategy,
        )? {
            return Ok(false);
        }
        if !lines.is_empty() {
            tx.execute(
                "INSERT INTO image_lines(file_id,lines) VALUES(?1,?2)",
                params![task.file_id, serde_json::to_string(lines)?],
            )?;
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn save_image(
        &self,
        task: &ExtractionTask,
        lines: &[crate::ocr::Line],
    ) -> anyhow::Result<bool> {
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;
        let saved = self.save_image_in_tx(&tx, task, lines)?;
        tx.commit()?;
        Ok(saved)
    }

    #[cfg(test)]
    pub(super) fn commit_prepared_extraction(
        &self,
        task: &ExtractionTask,
        prepared: &PreparedBody,
    ) -> anyhow::Result<bool> {
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;
        let ok = apply_prepared_extraction_in_tx(&tx, task, Some(prepared), self.strategy)?;
        if ok {
            tx.commit()?;
        }
        Ok(ok)
    }

    #[cfg(test)]
    pub(super) fn commit_extraction(
        &self,
        task: &ExtractionTask,
        body: Option<&str>,
    ) -> anyhow::Result<bool> {
        let mut conn = self.db.lock_write()?;
        let tx = conn.transaction()?;
        let ok = apply_extraction_in_tx(&tx, task, body, self.strategy)?;
        if ok {
            tx.commit()?;
        }
        Ok(ok)
    }

    #[cfg(test)]
    pub(in crate::engine) fn commit_extraction_success(
        &self,
        task: &ExtractionTask,
        body: &str,
    ) -> anyhow::Result<bool> {
        self.commit_extraction(task, Some(body))
    }

    #[cfg(test)]
    pub(super) fn commit_extraction_failure(&self, task: &ExtractionTask) -> anyhow::Result<bool> {
        self.commit_extraction(task, None)
    }
}
