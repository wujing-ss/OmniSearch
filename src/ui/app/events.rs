use super::*;

impl OmniSearchApp {
    pub(super) fn open_settings(&mut self) {
        self.latency.pending = None;
        self.autostart_enabled = autostart::is_autostart_enabled();
        self.show_settings = true;
    }

    pub(super) fn close_settings(&mut self) {
        self.save_glow_color();
        self.show_settings = false;
        self.window.focus_search_box = true;
    }

    pub(super) fn refresh_search(&mut self) {
        self.latency.pending = None;
        self.tools.marked.clear();
        self.search.results.reset();
        self.submit_search();
    }

    pub(super) fn submit_search(&mut self) {
        self.scroll_to_selection = true;
        self.search.submit(
            &self.query_text,
            self.filter_override,
            self.locked_scope.as_deref(),
            self.show_suggestions,
            &self.config,
            &self.apps,
            &self.coordinator,
        );
    }

    pub(super) fn drain_search_events(&mut self) {
        self.search.drain_events(
            &self.search_rx,
            &self.coordinator,
            self.config.max_file_results,
        );
    }

    pub(super) fn handle_hotkey_toggle(&mut self, ctx: &egui::Context) {
        let mut toggled = false;
        while self.hotkey_rx.try_recv().is_ok() {
            toggled = true;
        }
        if toggled {
            self.toggle_window(ctx);
        }
    }

    pub(super) fn handle_tray_commands(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            self.pending_tray.push_back(cmd);
        }
        while let Some(cmd) = self.pending_tray.pop_front() {
            match cmd {
                TrayCommand::ToggleWindow => {
                    if !self.is_shutting_down() {
                        self.toggle_window(ctx);
                    }
                }
                TrayCommand::OpenSettings => {
                    if !self.is_shutting_down() {
                        self.open_settings();
                        self.show_window(ctx);
                    }
                }
                TrayCommand::ToggleAutostart(next) => {
                    self.autostart_enabled = next;
                    self.set_toast(if next {
                        "已开启开机自动启动"
                    } else {
                        "已关闭开机自动启动"
                    });
                }
                TrayCommand::Quit => {
                    self.request_shutdown(ShutdownRequest::Exit);
                }
            }
        }
    }

    pub(super) fn poll_background_updates(&mut self, ctx: &egui::Context) {
        if self.apps.poll()
            && self.tools.popup.is_none()
            && self.window.window_visible
            && !self.search.results.user_navigated
            && (self.show_results() || self.suggesting())
            && self.current_mode().0.searches_apps()
        {
            self.refresh_search();
        }
        // Retry empty queries as results become available. Refresh partial filename hits
        // once the scan ends, keeping the old list visible until the replacement arrives.
        if self.window.window_visible && !self.show_settings {
            if let Some(delay) = self.search.auto_refresh_delay(
                &self.query_text,
                self.config.content_types.ocr,
                self.current_mode().0,
                &self.coordinator,
            ) {
                if delay.is_zero() {
                    self.submit_search();
                } else {
                    ctx.request_repaint_after(delay);
                }
            }
        }
    }

    pub(super) fn expire_toast(&mut self, ctx: &egui::Context) {
        if let Some((_, ts)) = &self.toast {
            if ts.elapsed() >= Duration::from_secs(3) {
                self.toast = None;
            } else {
                ctx.request_repaint_after(Duration::from_secs(3).saturating_sub(ts.elapsed()));
            }
        }
    }

    pub(super) fn lock_scope(&mut self, dir: PathBuf) {
        self.locked_scope = Some(dir);
        self.query_text.clear();
        self.show_suggestions = false;
        self.window.focus_search_box = true;
        self.refresh_search();
    }

    pub(super) fn open_at_index(&mut self, idx: usize, ctx: &egui::Context) {
        self.open_at_index_with(idx, ctx, false);
    }

    pub(super) fn open_at_index_with(&mut self, idx: usize, ctx: &egui::Context, elevate: bool) {
        let Some(hit) = self.search.results.hits.get(idx) else {
            return;
        };
        let work_dir = self.locked_scope.as_deref();
        let opened = match hit {
            UnifiedHit::App { path, .. } => {
                crate::platform::apps::launch_in(path, work_dir, elevate)
            }
            _ if elevate => crate::platform::apps::launch_in(hit.path(), None, true),
            _ => actions::open_path(hit.path()),
        };
        if let Err(e) = opened {
            let label = if elevate {
                "管理员启动失败"
            } else {
                "打开失败"
            };
            self.set_toast(format!("{label}: {e}"));
            return;
        }

        let keyword = match hit {
            UnifiedHit::App { .. } => self.parsed_query().keyword,
            _ => String::new(),
        };
        if self.config.pinned && self.coordinator.usage().enabled() {
            self.tools.remember(&self.query_text);
        }
        if let Err(e) = self.coordinator.usage().record_choice(hit.path(), &keyword) {
            self.set_toast(format!("无法更新使用记录：{e}"));
        }
        if self.config.pinned {
            self.clear_search_state();
            if self.suggesting() {
                self.refresh_search();
            }
        } else {
            self.hide_window(ctx);
        }
    }

    pub(super) fn reveal_selected(&mut self) {
        if let Some(hit) = self.search.results.selected_hit() {
            let revealed = match hit {
                UnifiedHit::App { path, .. } => crate::platform::apps::reveal(path),
                _ => actions::reveal_in_explorer(hit.path()),
            };
            if let Err(e) = revealed {
                self.set_toast(format!("定位失败: {e}"));
            }
        }
    }

    pub(super) fn copy_selected_path(&mut self) {
        if let Some(hit) = self.search.results.selected_hit() {
            let real = if matches!(hit, UnifiedHit::App { .. }) {
                crate::platform::apps::target_path(hit.path())
            } else {
                None
            };
            let text = real.as_ref().unwrap_or(hit.path()).display().to_string();
            match actions::copy_to_clipboard(&text) {
                Ok(()) => self.set_toast(format!("已复制路径: {text}")),
                Err(e) => self.set_toast(format!("复制失败: {e}")),
            }
        }
    }
}
