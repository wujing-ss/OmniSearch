use crate::config::AppConfig;
use crate::engine::apps::Catalog;
use crate::engine::coordinator::Coordinator;
use crate::engine::providers::{
    application::ApplicationProvider, CancelToken, ExecutionMode, ProviderRegistry, ProviderRequest,
};
use crate::engine::query_parser::{parse_mode, query_mode, should_suggest_apps};
use crate::engine::result_merger::ResultListState;
use crate::model::{QueryIntent, SearchEvent, UnifiedQuery};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// Manages the lifecycle of an active user search request, including
/// multi-stage event draining, stale result rejection, visual follow-up
/// triggering, and auto-refresh scheduling when index revisions advance.
pub struct SearchSession {
    pub results: ResultListState,
    pub search_revision: (usize, usize),
    pub search_during_scan: bool,
    pub last_query: Instant,
    pub filename_searching: bool,
    pub content_searching: bool,
    pub visual_start: Option<usize>,
    pub content_notice: Option<String>,
    active_query: Option<UnifiedQuery>,
    clip_enabled: bool,
}

impl Default for SearchSession {
    fn default() -> Self {
        Self {
            results: ResultListState::default(),
            search_revision: (0, 0),
            search_during_scan: false,
            last_query: Instant::now(),
            filename_searching: false,
            content_searching: false,
            visual_start: None,
            content_notice: None,
            active_query: None,
            clip_enabled: false,
        }
    }
}

impl SearchSession {
    pub fn cancel(&mut self, coordinator: &Coordinator) {
        coordinator.cancel_search();
        self.filename_searching = false;
        self.content_searching = false;
        self.active_query = None;
    }

    pub fn clear(&mut self, coordinator: &Coordinator) {
        self.results.reset();
        self.visual_start = None;
        self.content_notice = None;
        self.cancel(coordinator);
    }

    pub fn is_searching(&self) -> bool {
        self.filename_searching || self.content_searching
    }

    pub fn is_settled(&self) -> bool {
        !self.results.hits.is_empty() || !self.is_searching()
    }

    pub fn is_visual_hit(&self, idx: usize) -> bool {
        self.visual_start.is_some_and(|start| idx >= start)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        query_text: &str,
        filter_override: QueryIntent,
        locked_scope: Option<&Path>,
        show_suggestions: bool,
        config: &AppConfig,
        apps: &Catalog,
        coordinator: &Coordinator,
    ) {
        self.last_query = Instant::now();
        self.search_revision = coordinator.revisions();
        self.search_during_scan = false;
        self.visual_start = None;
        self.content_notice = None;
        self.clip_enabled = config.clip_enabled;

        let mode = query_mode(query_text, filter_override, config.content_types.ocr);
        let parsed = parse_mode(mode, locked_scope.map(PathBuf::from));
        let suggesting = show_suggestions
            && should_suggest_apps(
                config.suggest_apps,
                query_text,
                locked_scope,
                filter_override,
            );

        let ranking = coordinator.usage().snapshot();
        let app_provider = ApplicationProvider::new(apps, &ranking);

        if parsed.keyword.is_empty() && parsed.intent != QueryIntent::AppsOnly {
            if suggesting {
                let hits = app_provider.suggestions();
                self.results.set_filename_hits(hits);
            } else {
                self.results.reset();
            }
            self.cancel(coordinator);
            return;
        }

        if parsed.intent.searches_apps() {
            let cancel = CancelToken::never();
            let req = ProviderRequest {
                query: &parsed,
                limit: config.max_file_results,
                cancel: &cancel,
            };
            let output =
                ProviderRegistry(&[&app_provider]).search_stage(ExecutionMode::Immediate, &req);
            self.content_notice = output.notice;
            if !output.hits.is_empty() || parsed.intent == QueryIntent::AppsOnly {
                self.results.set_filename_hits(output.hits);
            }
        }

        self.filename_searching = parsed.intent.searches_filenames();
        self.search_during_scan =
            self.filename_searching && coordinator.index_status().is_scanning_files;
        self.content_searching = parsed.intent.searches_content()
            && (parsed.keyword.chars().nth(1).is_some()
                || (parsed.intent == QueryIntent::Images && config.clip_enabled));
        self.active_query = Some(parsed.clone());

        coordinator.search(parsed, config.max_file_results, config.max_content_results);
    }

    pub fn drain_events(
        &mut self,
        search_rx: &Receiver<SearchEvent>,
        coordinator: &Coordinator,
        max_file_results: usize,
    ) {
        while let Ok(evt) = search_rx.try_recv() {
            match evt {
                SearchEvent::FilenameResults {
                    request_id,
                    hits,
                    notice,
                } if coordinator.is_current(request_id) => {
                    self.filename_searching = false;
                    self.content_notice = notice.or(self.content_notice.take());
                    self.results.merge_filename_hits(hits, max_file_results);
                }
                SearchEvent::ContentResults {
                    request_id,
                    hits,
                    notice,
                } if coordinator.is_current(request_id) => {
                    self.content_searching = false;
                    self.content_notice = notice.or(self.content_notice.take());
                    self.results.merge_content_hits(hits);
                    if self.clip_enabled {
                        if let Some(query) = &self.active_query {
                            if query.intent == QueryIntent::Images {
                                self.content_searching =
                                    coordinator.query_visual(request_id, query);
                            }
                        }
                    }
                }
                _ => {} // Already queued when a newer query or cancellation arrived.
            }
        }
        while let Some((id, output)) = coordinator.poll_visual() {
            if coordinator.is_current(id) {
                self.content_searching = false;
                let start = self.results.hits.len();
                self.results.append_visual_hits(output.hits);
                if self.results.hits.len() > start {
                    self.visual_start = Some(start);
                }
                if let Some(error) = output.notice {
                    self.content_notice = Some(error);
                }
            }
        }
    }

    /// Returns `Some(delay)` if the current search should be re-submitted after
    /// `delay` (possibly zero) because new index revisions arrived while idle.
    pub fn auto_refresh_delay(
        &self,
        query_text: &str,
        images_enabled: bool,
        current_mode: QueryIntent,
        coordinator: &Coordinator,
    ) -> Option<Duration> {
        let should_retry = !self.results.user_navigated
            && (self.results.hits.is_empty()
                || (self.search_during_scan && !coordinator.index_status().is_scanning_files)
                || (images_enabled
                    && current_mode == QueryIntent::Images
                    && self.search_revision.1 != coordinator.content_revision()))
            && !self.filename_searching
            && !self.content_searching
            && !query_text.trim().is_empty()
            && self.search_revision != coordinator.revisions();
        if should_retry {
            Some(Duration::from_millis(350).saturating_sub(self.last_query.elapsed()))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fts_index::{FtsIndexEngine, TwoCharStrategy};
    use crate::engine::local_index::LocalIndexEngine;
    use crate::model::UnifiedHit;
    use std::sync::mpsc;

    fn make_session_fixture(
        name: &str,
    ) -> (
        Coordinator,
        mpsc::Sender<SearchEvent>,
        mpsc::Receiver<SearchEvent>,
        PathBuf,
    ) {
        let db =
            std::env::temp_dir().join(format!("omnisearch-sess-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let fts = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let files = LocalIndexEngine::new_empty();
        let (tx, rx) = mpsc::channel();
        let coordinator = Coordinator::new(files, fts, tx.clone(), egui::Context::default());
        (coordinator, tx, rx, db)
    }

    #[test]
    fn rapid_consecutive_inputs_cancel_prior_requests_and_drop_stale_events() {
        let (coordinator, tx, rx, db) = make_session_fixture("rapid");
        let apps = Catalog::default();
        let config = AppConfig::default();
        let mut session = SearchSession::default();

        // Rapidly type a -> ar -> arm
        session.submit(
            "a",
            QueryIntent::Blended,
            None,
            false,
            &config,
            &apps,
            &coordinator,
        );
        session.submit(
            "ar",
            QueryIntent::Blended,
            None,
            false,
            &config,
            &apps,
            &coordinator,
        );
        session.submit(
            "arm",
            QueryIntent::Blended,
            None,
            false,
            &config,
            &apps,
            &coordinator,
        );

        // Inject stale events for request_id 1 and 2; only current request_id (3) may apply.
        tx.send(SearchEvent::FilenameResults {
            notice: None,
            request_id: 1,
            hits: vec![UnifiedHit::Filename {
                name: "stale_a.txt".into(),
                path: PathBuf::from(r"D:\stale_a.txt"),
                is_dir: false,
                ext: "txt".into(),
                score: 10,
                content_snippet: None,
            }],
        })
        .unwrap();
        tx.send(SearchEvent::ContentResults {
            request_id: 2,
            hits: vec![UnifiedHit::Content {
                name: "stale_ar.txt".into(),
                path: PathBuf::from(r"D:\stale_ar.txt"),
                ext: "txt".into(),
                snippet: "stale".into(),
            }],
            notice: Some("stale error".into()),
        })
        .unwrap();
        tx.send(SearchEvent::FilenameResults {
            notice: None,
            request_id: 3,
            hits: vec![UnifiedHit::Filename {
                name: "armoury.txt".into(),
                path: PathBuf::from(r"D:\armoury.txt"),
                is_dir: false,
                ext: "txt".into(),
                score: 100,
                content_snippet: None,
            }],
        })
        .unwrap();

        session.drain_events(&rx, &coordinator, 100);
        assert_eq!(session.results.hits.len(), 1);
        assert_eq!(session.results.hits[0].name(), "armoury.txt");
        assert!(session.content_notice.is_none());

        // Cancelling invalidates even request_id 3
        session.cancel(&coordinator);
        assert!(!coordinator.is_current(3));
        assert!(!session.is_searching());

        drop(coordinator);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn visual_followup_gating_respects_image_mode_and_clip_toggle() {
        let (coordinator, tx, rx, db) = make_session_fixture("clip-gate");
        let apps = Catalog::default();
        let mut config = AppConfig::default();
        config.content_types.ocr = true;
        config.clip_enabled = true;

        let mut session = SearchSession::default();
        // Single-char keyword in Images mode with clip enabled marks content_searching = true
        session.submit(
            "猫",
            QueryIntent::Images,
            None,
            false,
            &config,
            &apps,
            &coordinator,
        );
        assert!(session.content_searching);

        // When ContentResults arrive and CLIP is not configured/installed, query_visual returns false
        // so content_searching settles cleanly to false without hanging.
        tx.send(SearchEvent::ContentResults {
            request_id: 1,
            hits: vec![],
            notice: None,
        })
        .unwrap();
        session.drain_events(&rx, &coordinator, 100);
        assert!(!session.content_searching);

        // With clip_enabled = false and single-char keyword in Images mode, content_searching is false
        config.clip_enabled = false;
        session.submit(
            "猫",
            QueryIntent::Images,
            None,
            false,
            &config,
            &apps,
            &coordinator,
        );
        assert!(!session.content_searching);

        drop(coordinator);
        let _ = std::fs::remove_file(db);
    }
}
