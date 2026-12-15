use super::*;
use std::collections::VecDeque;

pub const BAR_WIDTH: f32 = 812.;
pub const PREVIEW_BAR_WIDTH: f32 = 1182.;
pub(super) const HEADER_HEIGHT: f32 = 82.;
pub(super) const FOOTER_HEIGHT: f32 = 44.;
pub(super) const SHADOW_PAD: f32 = 12.;
pub(super) const SEARCH_TOP: f32 = 64.;
pub(super) const RESULTS_TOP: f32 = SEARCH_TOP + HEADER_HEIGHT + 16.;
pub(super) const RESULTS_BOTTOM: f32 = 30.;
pub const COMPACT_HEIGHT: f32 = HEADER_HEIGHT + 2. * SEARCH_TOP;
pub const EXPANDED_HEIGHT: f32 = RESULTS_TOP + 422. + FOOTER_HEIGHT + RESULTS_BOTTOM;
pub(super) const CARD_ROUNDING: f32 = 26.0;
pub(super) const SEARCH_INPUT_ID: &str = "omnisearch_main_input";

#[derive(Default)]
pub(super) struct SearchLatency {
    pub pending: Option<Instant>,
    pub recent: VecDeque<Duration>,
}

impl SearchLatency {
    pub(super) fn finish(&mut self) {
        if let Some(start) = self.pending.take() {
            if self.recent.len() == 100 {
                self.recent.pop_front();
            }
            self.recent.push_back(start.elapsed());
        }
    }

    pub(super) fn summary(&self) -> Option<(usize, u128)> {
        let mut v: Vec<_> = self.recent.iter().copied().collect();
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        Some((v.len(), v[(v.len() * 95).div_ceil(100) - 1].as_millis()))
    }
}

pub(super) struct WindowState {
    pub focus_search_box: bool,
    pub input_has_selection: bool,
    pub window_visible: bool,
    pub was_focused: bool,
    pub last_shown_at: Instant,
    pub last_drag_at: Instant,
    pub current_size: Vec2,
    pub compact_position: Option<Pos2>,
    pub positioned_once: bool,
    pub last_saved_pos: Option<[f32; 2]>,
    pub pending_pos_save: Option<([f32; 2], Instant)>,
}

impl WindowState {
    pub(super) fn new(start_hidden: bool, last_saved_pos: Option<[f32; 2]>) -> Self {
        Self {
            focus_search_box: !start_hidden,
            input_has_selection: false,
            window_visible: !start_hidden,
            was_focused: false,
            last_shown_at: Instant::now(),
            last_drag_at: Instant::now() - Duration::from_secs(10),
            current_size: vec2(BAR_WIDTH, COMPACT_HEIGHT),
            compact_position: None,
            positioned_once: false,
            last_saved_pos,
            pending_pos_save: None,
        }
    }
}

impl OmniSearchApp {
    pub(super) fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub(super) fn clear_search_state(&mut self) {
        self.latency.pending = None;
        self.tools.popup = None;
        self.tools.history_pos = None;
        self.tools.marked.clear();
        self.query_text.clear();
        self.locked_scope = None;
        self.show_preview = false;
        self.preview_cache.clear();
        self.filter_override = QueryIntent::Blended;
        self.search.clear(&self.coordinator);
    }

    pub(super) fn current_mode(&self) -> (QueryIntent, &str) {
        query_mode(
            &self.query_text,
            self.filter_override,
            self.config.content_types.ocr,
        )
    }

    // Both the tab bar and Ctrl+Tab replace an explicit prefix.
    pub(super) fn select_mode(&mut self, mode: QueryIntent) {
        let (current, rest) = self.current_mode();
        if current != mode {
            self.query_text = rest.to_owned();
            if mode == QueryIntent::AppsOnly {
                self.locked_scope = None;
            }
            self.filter_override = mode;
            self.refresh_search();
        }
        self.window.focus_search_box = true;
    }

    pub(super) fn deactivate_image_search(&mut self) {
        let (next_text, next_override) =
            deactivate_image_query(&self.query_text, self.filter_override);
        if let Some(text) = next_text {
            self.query_text = text;
        }
        self.filter_override = next_override;
        self.preview_cache.clear();
        self.icon_cache.trim();
    }

    pub(super) fn parsed_query(&self) -> crate::model::UnifiedQuery {
        parse_mode(self.current_mode(), self.locked_scope.clone())
    }

    pub(super) fn suggesting(&self) -> bool {
        should_suggest_apps(
            self.config.suggest_apps,
            &self.query_text,
            self.locked_scope.as_deref(),
            self.filter_override,
        )
    }

    pub(super) fn show_results(&self) -> bool {
        self.filter_override == QueryIntent::AppsOnly
            || !self.query_text.trim().is_empty()
            || (self.suggesting() && !self.search.results.hits.is_empty())
    }
}
