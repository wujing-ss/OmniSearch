use super::*;
use crate::engine::fts_index::Health;
use std::collections::{HashSet, VecDeque};

#[derive(Default)]
pub(super) struct Tools {
    pub popup: Option<UnifiedHit>,
    pub marked: HashSet<PathBuf>,
    history: VecDeque<String>,
    pub history_pos: Option<usize>,
    alias: String,
    pub issue_page: usize,
    pub health: Option<Health>,
    pub health_job: Option<std::thread::JoinHandle<anyhow::Result<Health>>>,
    pub retry: bool,
}

impl Tools {
    pub(super) fn remember(&mut self, text: &str) {
        let q = text.trim();
        if !q.is_empty() {
            self.history.retain(|s| s != q);
            self.history.push_front(q.to_owned());
            self.history.truncate(20);
        }
    }
    pub(super) fn clear_history(&mut self) {
        self.history.clear();
        self.history_pos = None;
    }
}

impl OmniSearchApp {
    pub(super) fn selected_paths(&self) -> Vec<PathBuf> {
        let Some(hit) = self.search.results.selected_hit() else {
            return vec![];
        };
        if self.tools.marked.contains(hit.path()) {
            self.search
                .results
                .hits
                .iter()
                .filter(|h| self.tools.marked.contains(h.path()))
                .map(|h| h.path().clone())
                .collect()
        } else {
            vec![hit.path().clone()]
        }
    }

    pub(super) fn open_actions(&mut self) {
        self.tools.popup = self.search.results.selected_hit().cloned();
        if let Some(UnifiedHit::App { name, .. }) = &self.tools.popup {
            self.tools.alias = self
                .config
                .app_aliases
                .get(name)
                .map(|a| a.join("，"))
                .unwrap_or_default();
        }
        self.window.focus_search_box = false;
    }

    pub(super) fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        use egui::{Key, Modifiers};
        let total = self.search.results.hits.len();
        let pressed = |m, k| ctx.input_mut(|i| i.consume_key(m, k));
        if self.tools.popup.is_some() {
            if pressed(Modifiers::NONE, Key::Escape) || pressed(Modifiers::CTRL, Key::K) {
                self.tools.popup = None;
                self.window.focus_search_box = true;
            }
            return;
        }
        if self.show_settings {
            if pressed(Modifiers::NONE, Key::Escape) {
                self.close_settings();
            }
            return;
        }
        if pressed(Modifiers::CTRL, Key::K) {
            self.open_actions();
            return;
        }
        if pressed(Modifiers::CTRL, Key::Tab) {
            let modes = search_tabs(0., self.config.content_types.ocr)
                .map(|v| v.0)
                .collect::<Vec<_>>();
            let current = self.current_mode().0;
            let idx = modes.iter().position(|v| *v == current).unwrap_or_default();
            self.select_mode(modes[(idx + 1) % modes.len()]);
            return;
        }
        if !self.suggesting()
            && (self.query_text.is_empty() || self.tools.history_pos.is_some())
            && !self.tools.history.is_empty()
            && pressed(Modifiers::NONE, Key::ArrowUp)
        {
            let pos = self
                .tools
                .history_pos
                .map_or(0, |p| (p + 1) % self.tools.history.len());
            self.tools.history_pos = Some(pos);
            self.query_text = self.tools.history[pos].clone();
            self.filter_override = QueryIntent::Blended;
            self.show_suggestions = false;
            self.refresh_search();
            return;
        }
        if self.search.results.user_navigated
            && !self.search.results.hits.is_empty()
            && pressed(Modifiers::NONE, Key::Space)
        {
            ctx.input_mut(|i| {
                i.events
                    .retain(|e| !matches!(e,egui::Event::Text(s) if s==" "))
            });
            self.show_preview = !self.show_preview;
            return;
        }
        if pressed(Modifiers::NONE, Key::Escape) {
            self.hide_window(ctx);
            return;
        }

        if pressed(Modifiers::ALT, Key::P) {
            self.show_preview = !self.show_preview;
        }

        // A paste/IME commit and Enter can arrive in one frame before TextEdit
        // has seen the new text. Never launch the previous selection in that case.
        if ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)))
        }) {
            return;
        }
        let quick_keys = [
            Key::Num1,
            Key::Num2,
            Key::Num3,
            Key::Num4,
            Key::Num5,
            Key::Num6,
            Key::Num7,
            Key::Num8,
            Key::Num9,
        ];
        for (idx, key) in quick_keys.into_iter().enumerate() {
            if idx < total && pressed(Modifiers::CTRL, key) {
                self.open_at_index(idx, ctx);
                return;
            }
        }

        // Leave horizontal arrows to the text cursor.
        if pressed(Modifiers::NONE, Key::ArrowDown) {
            if self.can_suggest() && !self.show_suggestions {
                self.show_suggestions = true;
                self.refresh_search();
                if self.search.results.hits.is_empty() && !self.apps.loading() {
                    self.show_suggestions = false;
                }
            } else if total > 0 {
                self.search.results.move_selection(1);
                self.scroll_to_selection = true;
            }
        } else if pressed(Modifiers::NONE, Key::ArrowUp) {
            if self.suggesting() && self.search.results.selected_idx == 0 {
                self.show_suggestions = false;
                self.refresh_search();
            } else if total > 0 {
                self.search.results.move_selection(-1);
                self.scroll_to_selection = true;
            }
        }

        if pressed(Modifiers::CTRL | Modifiers::SHIFT, Key::Enter) {
            self.open_at_index_with(self.search.results.selected_idx, ctx, true);
        } else if pressed(Modifiers::CTRL, Key::Enter) {
            self.reveal_selected();
        } else if pressed(Modifiers::NONE, Key::Enter) {
            self.open_at_index(self.search.results.selected_idx, ctx);
        }

        if pressed(Modifiers::NONE, Key::Tab) {
            if let Some(hit) = self
                .search
                .results
                .selected_hit()
                .filter(|hit| hit.is_dir())
            {
                self.lock_scope(hit.path().clone());
            }
            self.window.focus_search_box = true;
        }

        if pressed(Modifiers::CTRL, Key::O) {
            self.reveal_selected();
        }

        if !self.window.input_has_selection && pressed(Modifiers::CTRL, Key::C) {
            self.copy_selected_path();
        }
    }

    pub(super) fn save_apps(&mut self, ctx: &egui::Context) {
        if let Err(e) = self.config.save() {
            self.set_toast(format!("保存失败 · {e}"));
            return;
        }
        self.apps.reload(ctx, &self.config);
        self.refresh_search();
    }

    pub(super) fn show_actions(&mut self, ctx: &egui::Context) {
        let Some(hit) = self.tools.popup.clone() else {
            return;
        };
        let mut open = true;
        let mut close = false;
        let mut save = false;
        if self.search.results.selected_hit().map(|h| h.path()) != Some(hit.path()) {
            self.tools.popup = None;
            return;
        }
        let paths = self.selected_paths();
        let shown = egui::Window::new("快捷操作")
            .id(egui::Id::new("quick_actions"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .default_width(320.)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 9.;
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(hit.path().display().to_string())
                            .color(MUTED)
                            .size(12.),
                    )
                    .truncate(),
                );
                ui.horizontal(|ui| {
                    if ui.button("打开").clicked() {
                        self.open_at_index(self.search.results.selected_idx, ctx);
                        close = true;
                    }
                    if ui.button("定位").clicked() {
                        self.reveal_selected();
                        close = true;
                    }
                    let text = if paths.len() > 1 {
                        format!("复制 {} 条路径", paths.len())
                    } else {
                        "复制路径".into()
                    };
                    let copy = ui.button(text).clicked();
                    if copy && paths.len() == 1 {
                        self.copy_selected_path();
                        close = true;
                    } else if copy {
                        let text = paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join("\r\n");
                        match actions::copy_to_clipboard(&text) {
                            Ok(()) => self.set_toast("已复制路径"),
                            Err(e) => self.set_toast(e.to_string()),
                        }
                        close = true;
                    }
                    if ui.button("预览").clicked() {
                        self.show_preview = true;
                        close = true;
                    }
                });
                if let UnifiedHit::App { name, path, .. } = &hit {
                    ui.separator();
                    ui.label(format!("{name} · 搜索别名"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.tools.alias)
                            .hint_text("多个别名用逗号分隔")
                            .desired_width(310.),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("保存别名").clicked() {
                            let aliases = self
                                .tools
                                .alias
                                .split([',', '，'])
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .collect();
                            self.config.app_aliases.insert(name.clone(), aliases);
                            save = true;
                        }
                        let fav = &mut self.config.favorites;
                        let exists = fav.contains(path);
                        if ui
                            .button(if exists {
                                "取消收藏"
                            } else {
                                "收藏应用"
                            })
                            .clicked()
                        {
                            if exists {
                                fav.retain(|p| p != path);
                            } else {
                                fav.push(path.clone());
                            }
                            save = true;
                        }
                        if ui.button("以管理员身份运行").clicked() {
                            if let Err(e) = crate::platform::apps::launch_in(
                                path,
                                self.locked_scope.as_deref(),
                                true,
                            ) {
                                self.set_toast(format!("此应用无法提升权限 · {e}"));
                            }
                            close = true;
                        }
                    });
                }
            });
        if save {
            self.save_apps(ctx);
        }
        if !open
            || save
            || close
            || shown.is_some_and(|w| {
                w.response.clicked_elsewhere() && ctx.input(|i| i.pointer.primary_clicked())
            })
        {
            self.tools.popup = None;
            self.window.focus_search_box = true;
        }
    }

    pub(super) fn poll_health(&mut self, ctx: &egui::Context) {
        if self
            .tools
            .health_job
            .as_ref()
            .is_some_and(|h| h.is_finished())
        {
            let result = self.tools.health_job.take().unwrap().join();
            let retry = std::mem::take(&mut self.tools.retry);
            match result {
                Ok(Ok(report)) => {
                    self.tools.health = Some(report);
                    if retry {
                        self.rescan();
                    }
                }
                Ok(Err(e)) => {
                    self.tools.health = Some(Health {
                        status: e.to_string(),
                        ..Default::default()
                    })
                }
                Err(_) => {
                    self.tools.health = Some(Health {
                        status: "检查未完成".into(),
                        ..Default::default()
                    })
                }
            }
        }
        if self.tools.health_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
    pub(super) fn rescan(&mut self) {
        self.coordinator.reload_index_roots(
            self.config.index_roots.clone(),
            self.config.exclude_dirs.clone(),
            self.config.content_types.clone(),
        );
        self.refresh_search();
    }
}
