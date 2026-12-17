use super::*;

pub(super) fn window_size(expanded: bool, preview: bool, monitor: Option<Vec2>) -> Vec2 {
    let mut size = vec2(
        if preview {
            PREVIEW_BAR_WIDTH
        } else {
            BAR_WIDTH
        },
        if expanded {
            EXPANDED_HEIGHT
        } else {
            COMPACT_HEIGHT
        },
    );
    if let Some(mon) = monitor {
        size.x = size.x.min(mon.x.max(680.));
        size.y = size.y.min((mon.y - 48.).max(380.));
    }
    size
}

pub(super) fn clamp_window_pos_to_monitor(
    pos: [f32; 2],
    monitor: Vec2,
    width: f32,
    height: f32,
) -> [f32; 2] {
    let max_x = (monitor.x - width).max(0.0);
    let max_y = (monitor.y - height).max(0.0);
    [pos[0].clamp(0.0, max_x), pos[1].clamp(0.0, max_y)]
}

impl OmniSearchApp {
    pub(super) fn ensure_hwnd(&self) -> isize {
        let mut hwnd = self.app_hwnd.load(Ordering::SeqCst);
        if hwnd == 0 {
            hwnd = platform_window::find_omnisearch_hwnd();
            if hwnd != 0 {
                self.app_hwnd.store(hwnd, Ordering::SeqCst);
            }
        }
        hwnd
    }

    pub(super) fn position_initial_window(&mut self, ctx: &egui::Context) {
        if let Some(mon) = ctx.input(|i| i.viewport().monitor_size) {
            let width = BAR_WIDTH.min(mon.x);
            let pos = if let Some(saved) = self.config.window_pos {
                clamp_window_pos_to_monitor(saved, mon, width, COMPACT_HEIGHT)
            } else {
                [((mon.x - width) * 0.5).max(0.0), (mon.y * 0.22).max(40.0)]
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                pos[0], pos[1],
            )));
            self.window.last_saved_pos = Some(pos);
            self.window.positioned_once = true;
        }
    }

    pub(super) fn hide_window(&mut self, ctx: &egui::Context) {
        if self.coordinator.usage().enabled() {
            self.tools.remember(&self.query_text);
        }
        if self.show_settings {
            self.save_glow_color();
        }
        self.clear_search_state();
        self.icon_cache.trim();
        self.window.window_visible = false;
        self.window.pending_focus = false;
        self.window.reveal = state::RevealAnimation::Idle;
        self.is_visible_shared.store(false, Ordering::SeqCst);
        self.window.was_focused = false;
        self.show_settings = false;
        // Hide natively before resetting size/position and avoid ViewportCommand::Visible(false),
        // because winit's set_visible rewrites GWL_EXSTYLE and strips WS_EX_LAYERED.
        platform_window::hide_native_window(self.ensure_hwnd());
        self.window.current_size =
            window_size(false, false, ctx.input(|i| i.viewport().monitor_size));
        self.restore_position(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(self.window.current_size));
        self.coordinator.release_idle_pages();
    }

    pub(super) fn show_window(&mut self, ctx: &egui::Context) {
        let was_visible = self.window.window_visible;
        self.apps.refresh(ctx, &self.config);
        self.window.window_visible = true;
        if self.suggesting() {
            self.refresh_search();
        }
        self.is_visible_shared.store(true, Ordering::SeqCst);
        self.window.last_shown_at = Instant::now();
        self.window.focus_search_box = true;
        self.window.pending_focus = true;
        if !was_visible {
            self.window.reveal = state::RevealAnimation::PendingShow;
        }
        platform_window::set_window_topmost(self.ensure_hwnd(), self.config.pinned);
    }

    pub(super) fn toggle_window(&mut self, ctx: &egui::Context) {
        let is_focused = ctx.input(|i| i.viewport().focused.unwrap_or(false));
        if !self.config.pinned && self.window.window_visible && is_focused {
            self.hide_window(ctx);
        } else {
            self.show_window(ctx);
        }
    }

    pub(super) fn drag_area(&mut self, ui: &mut egui::Ui, rect: Rect, id: &str) {
        let response = ui.interact(rect, ui.id().with(id), egui::Sense::drag());
        if response.drag_started_by(egui::PointerButton::Primary) {
            self.begin_window_drag(ui.ctx());
        }
    }

    pub(super) fn begin_window_drag(&mut self, ctx: &egui::Context) {
        self.window.compact_position = None;
        self.window.pending_pos_save = None;
        self.window.last_drag_at = Instant::now();
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }

    pub(super) fn restore_position(&mut self, ctx: &egui::Context) {
        if let Some(pos) = self.window.compact_position.take() {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
        }
    }

    pub(super) fn resize(&mut self, ctx: &egui::Context) {
        let expanded = self.show_results() || self.show_settings;
        let preview = expanded && !self.show_settings && self.show_preview;
        let (monitor, position) = ctx.input(|i| {
            (
                i.viewport().monitor_size,
                i.viewport().outer_rect.map(|r| r.min),
            )
        });
        let mut size = window_size(expanded, preview, monitor);
        // Only local app results are final in the input frame. Avoid resizing
        // between successive filename and content batches in blended search.
        if expanded
            && !self.show_settings
            && self.tools.popup.is_none()
            && (self.current_mode().0 == QueryIntent::AppsOnly || self.suggesting())
        {
            size.y = size.y.min(results::app_list_height(
                self.search.results.hits.len(),
                preview,
            ));
        }
        if self.window.current_size == size {
            return;
        }
        self.window.current_size = size;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));

        // Expansion can run off the bottom or right edge at high display scales.
        // Preserve the compact bar's anchor unless the user deliberately drags it.
        if !expanded {
            self.restore_position(ctx);
        } else if let (Some(mon), Some(pos)) = (monitor, self.window.compact_position.or(position))
        {
            if !Rect::from_min_size(Pos2::ZERO, mon).contains(pos) {
                return;
            }
            let work = vec2(mon.x, (mon.y - 48.).max(size.y));
            let fitted = clamp_window_pos_to_monitor([pos.x, pos.y], work, size.x, size.y);
            let adjusted = pos2(fitted[0], fitted[1]);
            if adjusted != pos || self.window.compact_position.is_some() {
                self.window.compact_position = Some(pos);
                self.window.pending_pos_save = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(adjusted));
            }
        }
    }

    pub(super) fn persist_window_position_if_moved(&mut self, ctx: &egui::Context) {
        if !(self.window.positioned_once
            && self.window.compact_position.is_none()
            && self.window.window_visible
            && self.window.last_shown_at.elapsed() > Duration::from_millis(450))
        {
            return;
        }
        if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
            let pos = [outer.min.x, outer.min.y];
            let moved = self
                .window
                .last_saved_pos
                .map(|p| (p[0] - pos[0]).abs() >= 2.0 || (p[1] - pos[1]).abs() >= 2.0)
                .unwrap_or(true);
            if moved {
                let pending_changed = self
                    .window
                    .pending_pos_save
                    .map(|(p, _)| (p[0] - pos[0]).abs() >= 1.0 || (p[1] - pos[1]).abs() >= 1.0)
                    .unwrap_or(true);
                if pending_changed {
                    self.window.pending_pos_save = Some((pos, Instant::now()));
                }
            } else {
                self.window.pending_pos_save = None;
            }
        }
        if let Some((pos, ts)) = self.window.pending_pos_save {
            if ts.elapsed() >= Duration::from_millis(400) {
                self.config.window_pos = Some(pos);
                self.window.last_saved_pos = Some(pos);
                self.window.pending_pos_save = None;
                let _ = self.config.save();
            }
        }
    }

    /// Returns `true` if focus loss caused the window to hide.
    pub(super) fn handle_focus_loss(&mut self, ctx: &egui::Context) -> bool {
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(false));
        if focused {
            self.window.was_focused = true;
        }
        if self.window.was_focused
            && !focused
            && !self.config.pinned
            && !self.show_settings
            && self.window.last_shown_at.elapsed() > Duration::from_millis(350)
            && self.window.last_drag_at.elapsed() > Duration::from_millis(350)
        {
            self.hide_window(ctx);
            return true;
        }
        false
    }
}
