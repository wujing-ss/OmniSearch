use crate::config::ContentFileTypes;
use crate::engine::fts_index::FtsIndexEngine;
use crate::engine::local_index::LocalIndexEngine;
use crate::engine::providers::{
    content::ContentProvider, filename::FilenameProvider, image_text::ImageTextProvider,
    image_visual::ImageVisualProvider, AsyncSearchProvider, CancelToken, ExecutionMode,
    ProviderOutput, ProviderRegistry, ProviderRequest,
};
use crate::model::{IndexStatus, QueryIntent, SearchEvent, UnifiedQuery};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
use crate::engine::query_parser::parse_query;
#[cfg(test)]
use crate::engine::ranking::include_index_location;
#[cfg(test)]
use crate::engine::result_merger::ResultListState;

struct SearchRequest {
    id: u64,
    query: UnifiedQuery,
    filename_limit: usize,
    content_limit: usize,
    content_due: Instant,
}

pub struct Coordinator {
    filename_engine: Arc<LocalIndexEngine>,
    fts_engine: Arc<FtsIndexEngine>,
    request_id: Arc<AtomicU64>,
    requests: Mutex<Option<Sender<SearchRequest>>>,
    filename_worker: Mutex<Option<thread::JoinHandle<()>>>,
    content_worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Coordinator {
    pub fn new(
        filename_engine: Arc<LocalIndexEngine>,
        fts_engine: Arc<FtsIndexEngine>,
        event_tx: Sender<SearchEvent>,
        egui_ctx: egui::Context,
    ) -> Self {
        let request_id = Arc::new(AtomicU64::new(0));
        let (requests, filename_rx) = mpsc::channel::<SearchRequest>();
        let (content_tx, content_rx) = mpsc::channel::<SearchRequest>();

        // Hand off only after publishing filename hits, so content can only append.
        // A slow SQLite query must never hold up the next filename search.
        let filename_provider =
            FilenameProvider::new(Arc::clone(&filename_engine), fts_engine.db_path.clone());
        let latest = Arc::clone(&request_id);
        let events = event_tx.clone();
        let ctx = egui_ctx.clone();
        let filename_worker = thread::spawn(move || {
            for req in filename_rx {
                let cancel = CancelToken::new(Arc::clone(&latest), req.id);
                if cancel.is_cancelled() {
                    continue;
                }
                let q = &req.query;
                if q.intent.searches_filenames() {
                    let provider_req = ProviderRequest {
                        query: q,
                        limit: req.filename_limit,
                        cancel: &cancel,
                    };
                    let output = ProviderRegistry(&[&filename_provider])
                        .search_stage(ExecutionMode::FilenameStage, &provider_req);
                    if cancel.is_cancelled() {
                        continue;
                    }
                    if events
                        .send(SearchEvent::FilenameResults {
                            request_id: req.id,
                            hits: output.hits,
                            notice: output.notice,
                        })
                        .is_err()
                    {
                        break;
                    }
                    ctx.request_repaint();
                }
                if q.intent.searches_content() && content_tx.send(req).is_err() {
                    break;
                }
            }
        });

        let content =
            ContentProvider::new(Arc::clone(&fts_engine), Arc::clone(&filename_engine.usage));
        let images =
            ImageTextProvider::new(Arc::clone(&fts_engine), Arc::clone(&filename_engine.usage));
        let latest = Arc::clone(&request_id);
        let content_worker = thread::spawn(move || {
            content_worker(
                content_rx,
                latest,
                ProviderRegistry(&[&content, &images]),
                event_tx,
                egui_ctx,
            )
        });

        Self {
            filename_engine,
            fts_engine,
            request_id,
            requests: Mutex::new(Some(requests)),
            filename_worker: Mutex::new(Some(filename_worker)),
            content_worker: Mutex::new(Some(content_worker)),
        }
    }

    /// Deterministically stops search workers, local index scanning/watching,
    /// FTS/OCR/CLIP workers & subprocesses, and closes all SQLite databases within a
    /// single shared deadline.
    #[cfg(test)]
    pub fn shutdown(&self, timeout: Duration) -> crate::lifecycle::ShutdownReport {
        self.shutdown_until(Instant::now() + timeout)
    }

    pub fn shutdown_until(&self, deadline: Instant) -> crate::lifecycle::ShutdownReport {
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

        // 1. Cancel active queries and close search channels.
        self.cancel_search();
        if let Ok(mut tx) = self.requests.lock() {
            tx.take();
        }
        let search_budget = deadline
            .saturating_duration_since(Instant::now())
            .mul_f32(0.2);
        let search_deadline = (Instant::now() + search_budget).min(deadline);
        let mut search_workers_stopped = true;
        if let Ok(mut h) = self.filename_worker.lock() {
            if let Some(handle) = h.take() {
                search_workers_stopped &= join_until(handle, search_deadline);
            }
        }
        if let Ok(mut h) = self.content_worker.lock() {
            if let Some(handle) = h.take() {
                search_workers_stopped &= join_until(handle, search_deadline);
            }
        }

        // 2. Stop directory scanner and filesystem watcher before stopping FTS.
        let local_budget = deadline
            .saturating_duration_since(Instant::now())
            .mul_f32(0.35);
        let local_deadline = (Instant::now() + local_budget).min(deadline);
        let local_index_stopped = self.filename_engine.shutdown_until(local_deadline);

        // 3. Stop FTS extraction/OCR workers, flush writer queue, stop CLIP, close index.db.
        let fts_report = self.fts_engine.shutdown_until(deadline);

        // 4. Close usage.db within the same deadline.
        let usage_closed = self.filename_engine.usage.close_until(deadline);

        crate::lifecycle::ShutdownReport {
            local_index_stopped,
            fts_workers_stopped: fts_report.workers_stopped,
            fts_writer_flushed: fts_report.writer_flushed,
            fts_write_error: fts_report.write_error,
            fts_db_closed: fts_report.db_closed,
            clip_stopped: fts_report.clip_stopped,
            usage_closed,
            search_workers_stopped,
            hotkey_stopped: false,
            tray_stopped: false,
        }
    }

    pub fn usage(&self) -> &super::usage::Usage {
        &self.filename_engine.usage
    }

    pub fn revisions(&self) -> (usize, usize) {
        (self.filename_engine.revision(), self.content_revision())
    }

    pub fn index_status(&self) -> IndexStatus {
        let (indexed_files, is_scanning_files) = self.filename_engine.counts();
        let (content_indexed, content_pending, is_extracting_content) = self.fts_engine.counts();
        IndexStatus {
            indexed_files,
            is_scanning_files,
            content_indexed,
            content_pending,
            is_extracting_content,
        }
    }

    pub fn reload_index_roots(
        &self,
        roots: Vec<PathBuf>,
        exclude_dirs: Vec<String>,
        content_types: ContentFileTypes,
    ) {
        self.filename_engine
            .reload_roots(roots, exclude_dirs, content_types);
    }

    pub fn count_by_root(&self, roots: &[PathBuf]) -> Vec<(PathBuf, usize)> {
        self.fts_engine.count_by_root(roots)
    }

    pub fn index_db_path(&self) -> &Path {
        &self.fts_engine.db_path
    }

    pub fn content_revision(&self) -> usize {
        self.fts_engine
            .content_revision()
            .wrapping_add(self.clip().revision.load(Ordering::Acquire))
    }

    pub fn clip(&self) -> &crate::clip::Service {
        &self.fts_engine.clip
    }

    pub fn query_visual(&self, request_id: u64, query: &UnifiedQuery) -> bool {
        self.is_current(request_id)
            && ImageVisualProvider::new(self.clip()).submit(request_id, query)
    }

    pub fn poll_visual(&self) -> Option<(u64, ProviderOutput)> {
        ImageVisualProvider::new(self.clip()).poll()
    }

    pub fn watch_error(&self) -> Option<String> {
        self.filename_engine.watch_error.lock().unwrap().clone()
    }
    pub fn health_job(
        &self,
        retry: bool,
        check: bool,
    ) -> thread::JoinHandle<anyhow::Result<super::fts_index::Health>> {
        let fts = self.fts_engine.clone();
        thread::spawn(move || fts.health(retry, check))
    }

    pub fn set_index_policy(&self, policy: crate::config::IndexPolicy) {
        self.fts_engine.set_index_policy(policy);
    }

    pub fn progress(&self, images: bool) -> super::fts_index::Progress {
        self.fts_engine.progress(images)
    }

    pub fn rapid_state(&self) -> crate::plugins::lifecycle::PluginState {
        self.fts_engine.rapid_state()
    }

    pub fn ocr_status(&self) -> (usize, usize, bool, Option<String>) {
        self.fts_engine.ocr_status()
    }
    pub fn pause_ocr(&self, paused: bool) {
        self.fts_engine.pause_ocr(paused)
    }
    pub fn preview_reader(
        &self,
    ) -> impl FnOnce(&Path) -> (Option<String>, Vec<crate::ocr::Line>) + Send + 'static {
        let engine = Arc::clone(&self.fts_engine);
        move |path| {
            if crate::ocr::FORMATS.contains(&super::path_extension(path).as_str()) {
                (None, engine.image_lines(path))
            } else {
                (engine.get_cached_body(path), vec![])
            }
        }
    }

    pub fn release_idle_pages(&self) {
        self.fts_engine.release_idle_pages();
    }

    pub fn cancel_search(&self) {
        self.request_id.fetch_add(1, Ordering::AcqRel);
    }

    pub fn is_current(&self, id: u64) -> bool {
        self.request_id.load(Ordering::Acquire) == id
    }

    pub fn search(&self, query: UnifiedQuery, filename_limit: usize, content_limit: usize) {
        let id = self.request_id.fetch_add(1, Ordering::AcqRel) + 1;
        if query.intent == QueryIntent::AppsOnly {
            return;
        }
        // Count filename matching against the debounce. Explicit content
        // searches do not compete with a filename scan.
        let delay = match query.intent {
            QueryIntent::ContentOnly => 18,
            _ if query.keyword.chars().nth(2).is_some() => 28,
            _ => 42,
        };
        if let Ok(guard) = self.requests.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(SearchRequest {
                    id,
                    query,
                    filename_limit,
                    content_limit,
                    content_due: Instant::now() + Duration::from_millis(delay),
                });
            }
        }
    }
}

fn content_worker(
    requests: Receiver<SearchRequest>,
    latest: Arc<AtomicU64>,
    registry: ProviderRegistry,
    events: Sender<SearchEvent>,
    ctx: egui::Context,
) {
    while let Ok(mut req) = requests.recv() {
        // Coalesce rapid input. Count the time spent matching filenames towards the debounce.
        while req.query.keyword.chars().nth(1).is_some() {
            match requests.recv_timeout(req.content_due.saturating_duration_since(Instant::now())) {
                Ok(newer) => req = newer,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        let cancel = CancelToken::new(Arc::clone(&latest), req.id);
        if cancel.is_cancelled() {
            continue;
        }
        let q = &req.query;
        let provider_req = ProviderRequest {
            query: q,
            limit: req.content_limit,
            cancel: &cancel,
        };
        let output = registry.search_stage(ExecutionMode::ContentStage, &provider_req);
        if !cancel.is_cancelled() {
            let event = SearchEvent::ContentResults {
                request_id: req.id,
                hits: output.hits,
                notice: output.notice,
            };
            if events.send(event).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::UnifiedHit;

    #[test]
    fn index_location_is_searchable_without_scanning_appdata() {
        let dir = PathBuf::from(r"C:\Users\test\AppData\Roaming\OmniSearch");
        let db = dir.join("index.db");
        let files = LocalIndexEngine::new_empty();
        let project = PathBuf::from(r"D:\Projects\OmniSearch");
        files.insert_entry_for_test(project.clone(), true);
        for i in 0..150 {
            files.insert_entry_for_test(project.join(format!("file{i}")), false);
        }
        let search = |text, scope, limit| {
            let query = parse_query(text, QueryIntent::FilenameOnly, scope);
            let mut hits = files.search_cancellable(
                &query.keyword,
                query.scope.as_ref(),
                &query.extensions,
                limit,
                || false,
            );
            include_index_location(&mut hits, &db, &query, limit);
            hits.into_iter()
                .map(|hit| hit.path().clone())
                .collect::<Vec<_>>()
        };
        let hits = search("OmniSearch", None, 3);
        assert_eq!(hits, [dir.clone(), db.clone(), project.clone()]);
        assert_eq!(
            search(db.to_str().unwrap(), None, 1),
            std::slice::from_ref(&db)
        );
        assert_eq!(search("f: INDEX.DB", None, 1), std::slice::from_ref(&db));
        assert_eq!(search("索引位置", None, 1), std::slice::from_ref(&dir));
        assert_eq!(
            search("OmniSearch ext:db", None, 10),
            std::slice::from_ref(&db)
        );
        assert!(search("index.db ext:txt", None, 10).is_empty());
        assert!(search("index.db", Some(project), 10).is_empty());
        assert!(search("index.db", None, 0).is_empty());
        assert_eq!(
            search("index.db", Some(dir.clone()), 10),
            std::slice::from_ref(&db)
        );
        assert!(search("index.db-wal", None, 10).is_empty());
        files.insert_entry_for_test(dir.clone(), true);
        files.insert_entry_for_test(db.clone(), false);
        assert_eq!(search("index.db", None, 10), std::slice::from_ref(&db));
        let hits = search("omnisearch", None, 100);
        assert_eq!(hits.iter().filter(|p| **p == db || **p == dir).count(), 2);
    }

    #[test]
    fn app_selection_survives_async_files_and_content() {
        let mut state = ResultListState::default();
        let app = |name: &str| UnifiedHit::App {
            name: name.into(),
            path: PathBuf::from(format!(r"shell:AppsFolder\{name}")),
            alias: None,
        };
        let file = |name: &str, ext: &str| UnifiedHit::Filename {
            name: name.into(),
            path: PathBuf::from(r"D:\Documents").join(name),
            is_dir: false,
            ext: ext.into(),
            score: 1,
            content_snippet: None,
        };
        state.set_filename_hits(vec![app("Armoury Crate"), app("Arke")]);
        state.select_index(1);
        state.merge_filename_hits(
            vec![
                file("ARKE.lnk", "lnk"),
                file("archive.txt", "txt"),
                file("art.md", "md"),
            ],
            3,
        );
        assert_eq!(state.hits.len(), 3);
        assert_eq!(state.hits[2].name(), "archive.txt");
        state.merge_content_hits(vec![UnifiedHit::Content {
            name: "Budget.pdf".into(),
            path: PathBuf::from(r"D:\Budget.pdf"),
            ext: "pdf".into(),
            snippet: "ar".into(),
        }]);
        assert_eq!(state.selected_hit().unwrap().name(), "Arke");
        assert_eq!(state.hits.len(), 4);
        state.reset();
        state.merge_filename_hits(vec![file("ARKE.lnk", "lnk")], 3);
        assert_eq!(state.selected_hit().unwrap().name(), "ARKE.lnk");
    }

    #[test]
    fn workers_deliver_filenames_first_and_invalidate_queued_events() {
        use crate::engine::fts_index::TwoCharStrategy;
        let db = std::env::temp_dir().join(format!("omnisearch-workers-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let fts = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let files = LocalIndexEngine::new_empty();
        let path = PathBuf::from(r"D:\Docs\预算.txt");
        files.insert_entry_for_test(path.clone(), false);
        let task = fts
            .upsert_single_file(&path, false, 10, 1)
            .unwrap()
            .unwrap();
        assert!(fts
            .commit_extraction_success(&task, "年度预算计划")
            .unwrap());
        let (tx, rx) = mpsc::channel();
        let coordinator = Coordinator::new(files, fts, tx, egui::Context::default());
        let submit =
            |text| coordinator.search(parse_query(text, QueryIntent::Blended, None), 10, 10);
        let receive = || rx.recv_timeout(Duration::from_secs(3)).unwrap();

        submit(db.file_name().unwrap().to_str().unwrap());
        let SearchEvent::FilenameResults { hits, .. } = receive() else {
            panic!("expected the active database before content")
        };
        assert_eq!(hits[0].path(), &db);
        assert!(matches!(receive(), SearchEvent::ContentResults { .. }));

        submit("预算");
        let SearchEvent::FilenameResults {
            request_id, hits, ..
        } = receive()
        else {
            panic!("filename hits must arrive before content");
        };
        assert_eq!(hits[0].path(), &path);
        let SearchEvent::ContentResults {
            request_id: content_id,
            hits,
            notice,
        } = receive()
        else {
            panic!("expected content hits");
        };
        assert_eq!(request_id, content_id);
        assert!(notice.is_none());
        assert_eq!(hits[0].path(), &path);
        coordinator.cancel_search();
        assert!(!coordinator.is_current(content_id));

        submit("/年度预算");
        submit("f: 预算");
        loop {
            match receive() {
                SearchEvent::FilenameResults {
                    request_id, hits, ..
                } => {
                    assert!(coordinator.is_current(request_id));
                    assert_eq!(hits.len(), 1);
                    break;
                }
                SearchEvent::ContentResults { request_id, .. } => {
                    assert!(!coordinator.is_current(request_id));
                }
            }
        }
        submit("/预");
        let SearchEvent::ContentResults {
            request_id,
            hits,
            notice,
        } = receive()
        else {
            panic!("content-only search should skip filenames");
        };
        assert!(coordinator.is_current(request_id));
        assert!(hits.is_empty() && notice.is_some());
        drop(coordinator);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(3)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn image_mode_intersects_extensions_and_keeps_scope() {
        let scope = Some(PathBuf::from(r"D:\shots"));
        let query = parse_query("img: 奥创", QueryIntent::Blended, scope.clone());
        assert_eq!(query.intent, QueryIntent::Images);
        assert_eq!(query.keyword, "奥创");
        assert_eq!(query.extensions, crate::ocr::FORMATS);
        assert_eq!(query.scope, scope);
        let query = parse_query("ext:PNG,txt 预算", QueryIntent::Images, None);
        assert_eq!(query.extensions, ["png"]);
        assert!(parse_query("ext:txt 预算", QueryIntent::Images, None)
            .keyword
            .is_empty());
    }

    #[test]
    fn test_parse_query_intents_and_filters() {
        let q1 = parse_query("预算", QueryIntent::Blended, None);
        assert_eq!(q1.intent, QueryIntent::Blended);
        assert_eq!(q1.keyword, "预算");

        let q2 = parse_query("/ext:xlsx,pdf 预算", QueryIntent::Blended, None);
        assert_eq!(q2.intent, QueryIntent::ContentOnly);
        assert_eq!(q2.extensions, vec!["xlsx", "pdf"]);
        assert_eq!(q2.keyword, "预算");

        let q3 = parse_query("f: 周报", QueryIntent::Blended, None);
        assert_eq!(q3.intent, QueryIntent::FilenameOnly);
        assert_eq!(q3.keyword, "周报");
    }

    #[test]
    fn test_selection_auto_selects_first_content_hit_and_stays_stable_on_nav() {
        let mut state = ResultListState::default();

        // Case A: Only content hit arrives (0 filename hits), Enter directly opens row 0
        state.set_filename_hits(Vec::new());
        state.merge_content_hits(vec![UnifiedHit::Content {
            name: "Q3表格.xlsx".into(),
            path: PathBuf::from(r"D:\Work\Q3表格.xlsx"),
            ext: "xlsx".into(),
            snippet: "...年度\x01预算\x02表...".into(),
        }]);
        assert_eq!(state.selected_idx, 0);
        assert_eq!(
            state.selected_hit().unwrap().path(),
            &PathBuf::from(r"D:\Work\Q3表格.xlsx")
        );

        // Case B: User navigates to row 1, async content arrives & deduplicates row 0 -> selection stays on row 1
        state.reset();
        state.set_filename_hits(vec![
            UnifiedHit::Filename {
                name: "预算汇总.xlsx".into(),
                path: PathBuf::from(r"D:\Work\预算汇总.xlsx"),
                is_dir: false,
                ext: "xlsx".into(),
                score: 100,
                content_snippet: None,
            },
            UnifiedHit::Filename {
                name: "部门预算.docx".into(),
                path: PathBuf::from(r"D:\Work\部门预算.docx"),
                is_dir: false,
                ext: "docx".into(),
                score: 90,
                content_snippet: None,
            },
        ]);
        state.move_selection(1);
        assert_eq!(
            state.selected_path(),
            Some(&PathBuf::from(r"D:\Work\部门预算.docx"))
        );

        state.merge_content_hits(vec![
            UnifiedHit::Content {
                name: "预算汇总.xlsx".into(),
                path: PathBuf::from(r"D:\Work\预算汇总.xlsx"),
                ext: "xlsx".into(),
                snippet: "...\x01预算\x02明细...".into(),
            },
            UnifiedHit::Content {
                name: "立项报告.pdf".into(),
                path: PathBuf::from(r"D:\Work\立项报告.pdf"),
                ext: "pdf".into(),
                snippet: "...核心\x01预算\x02...".into(),
            },
        ]);

        // Deduplicated into 3 rows, user's selected file stays on 部门预算.docx
        assert_eq!(state.hits.len(), 3);
        assert!(state.hits[0].snippet().is_some());
        assert_eq!(
            state.selected_hit().unwrap().path(),
            &PathBuf::from(r"D:\Work\部门预算.docx")
        );
    }

    #[test]
    fn test_rapid_query_switch_resets_selection_and_filename_only_skips_content() {
        let mut state = ResultListState::default();
        state.set_filename_hits(vec![UnifiedHit::Filename {
            name: "旧文件.docx".into(),
            path: PathBuf::from(r"D:\Work\旧文件.docx"),
            is_dir: false,
            ext: "docx".into(),
            score: 100,
            content_snippet: None,
        }]);
        state.move_selection(0);
        assert!(state.user_navigated);

        // Switching query resets selection state
        state.reset();
        assert!(!state.user_navigated);
        assert!(state.selected_path().is_none());

        state.merge_content_hits(vec![UnifiedHit::Content {
            name: "新方案.xlsx".into(),
            path: PathBuf::from(r"D:\Work\新方案.xlsx"),
            ext: "xlsx".into(),
            snippet: "...\x01主力\x02...".into(),
        }]);
        assert_eq!(state.selected_idx, 0);
        assert_eq!(
            state.selected_hit().unwrap().path(),
            &PathBuf::from(r"D:\Work\新方案.xlsx")
        );

        // FilenameOnly intent must skip SQLite content search
        let q = parse_query("预算", QueryIntent::FilenameOnly, None);
        assert_eq!(q.intent, QueryIntent::FilenameOnly);
    }

    #[test]
    fn coordinator_shutdown_stops_cleanly_within_budget() {
        use crate::engine::fts_index::TwoCharStrategy;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("coord-shutdown.db");
        let fts = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, true).unwrap();
        let files = LocalIndexEngine::new_empty();
        let (tx, _rx) = mpsc::channel();
        let coordinator = Coordinator::new(files, fts, tx, egui::Context::default());
        let started = Instant::now();
        let report = coordinator.shutdown(Duration::from_secs(3));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(report.is_engine_clean());
    }
}
