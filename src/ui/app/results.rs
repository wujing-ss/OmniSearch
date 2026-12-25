use super::*;
use crate::model::UnifiedQuery;
use egui::{Rounding, Stroke, Ui};

const LIST_TOP: f32 = 44.;
const LIST_BOTTOM: f32 = 7.;
const ROW_HEIGHT: f32 = 60.;
const ROW_GAP: f32 = 2.;

pub(super) fn app_list_height(count: usize, preview: bool) -> f32 {
    let rows = count.min(6) as f32;
    let list = LIST_TOP + LIST_BOTTOM + rows * (ROW_HEIGHT + ROW_GAP) - ROW_GAP;
    let min: f32 = if preview {
        284.
    } else if count == 0 {
        222.
    } else {
        0.
    };
    RESULTS_TOP + RESULTS_BOTTOM + FOOTER_HEIGHT + list.max(min).ceil() + 1.
}

impl OmniSearchApp {
    pub(super) fn results_panel(&mut self, ui: &mut Ui, body: Rect, parsed: &UnifiedQuery) {
        let palette = self.palette;
        let mut list = body;
        let preview_visible = self.show_preview;
        if preview_visible {
            list.max.x = body.left() + body.width() * 0.60;
        }
        let total = self.search.results.hits.len();
        let y = body.top() + 22.;
        let p = ui.painter();
        let title = p.text(
            pos2(list.left() + 22., y),
            Align2::LEFT_CENTER,
            if self.suggesting() {
                "常用应用"
            } else if parsed.intent == QueryIntent::AppsOnly {
                "应用"
            } else if parsed.intent == QueryIntent::Images {
                "图片"
            } else {
                "搜索结果"
            },
            bold(13.),
            SECONDARY,
        );
        let count = total.to_string();
        let count_width = (count.len() as f32 * 8. + 13.).max(22.);
        let count_rect =
            Rect::from_min_size(pos2(title.right() + 8., y - 10.), vec2(count_width, 20.));
        badge(
            p,
            count_rect,
            10.,
            palette.hover,
            &count,
            bold(12.),
            palette.text,
        );

        let toggle = Rect::from_min_size(pos2(list.right() - 126., y - 14.), vec2(112., 28.));
        let resp = ui
            .interact(toggle, ui.id().with("preview_toggle"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let color = if self.show_preview {
            palette.text
        } else {
            SECONDARY
        };
        if self.show_preview || resp.hovered() {
            p.rect_filled(
                toggle,
                14.,
                if self.show_preview {
                    palette.selected
                } else {
                    palette.hover
                },
            );
        }
        glyph(p, pos2(toggle.left() + 15., y), Glyph::Preview, color);
        p.text(
            pos2(toggle.left() + 31., y),
            Align2::LEFT_CENTER,
            "预览",
            FontId::proportional(13.),
            color,
        );
        key(
            p,
            Rect::from_center_size(pos2(toggle.right() - 28., y), vec2(43., 19.)),
            "Alt+P",
        );
        if resp.clicked() {
            self.show_preview = !self.show_preview;
        }

        let items = Rect::from_min_max(
            list.min + vec2(13., LIST_TOP),
            list.max - vec2(9., LIST_BOTTOM),
        );
        if total == 0 {
            let (title, desc) = if parsed.intent == QueryIntent::AppsOnly && self.apps.loading() {
                ("正在读取应用列表…", "正在获取 Windows 应用")
            } else if parsed.intent == QueryIntent::AppsOnly && self.apps.unavailable {
                ("暂时无法读取应用列表", "稍后重新唤醒窗口再试")
            } else if parsed.intent == QueryIntent::AppsOnly {
                ("没有找到匹配的应用", "试试应用名称、英文缩写或拼音")
            } else if let Some(note) = &self.search.content_notice {
                (
                    if parsed.intent == QueryIntent::Images {
                        "暂时无法检索图片"
                    } else {
                        "暂时无法检索正文"
                    },
                    note.as_str(),
                )
            } else if self.search.is_searching() {
                ("正在搜索…", "正在查找匹配的文件")
            } else if parsed.intent == QueryIntent::Images
                && self.config.content_types.ocr_dirs.is_empty()
            {
                ("没有匹配的图片文件名", "在设置 → 插件 → 图片检索中添加目录")
            } else if parsed.intent == QueryIntent::Images {
                let (_, pending, paused, _) = self.coordinator.ocr_status();
                if self.coordinator.clip().status().pending > 0 {
                    ("正在识别图片画面", "新结果会在画面索引完成后显示")
                } else if paused {
                    ("图片识别已暂停", "前往设置 → 插件 → 图片检索查看或继续")
                } else if pending > 0 && self.config.content_types.ocr_idle {
                    (
                        "仍有图片待识别",
                        "停止键鼠操作 15 秒后继续，可在插件设置中关闭空闲限制",
                    )
                } else if pending > 0 || self.coordinator.index_status().is_scanning_files {
                    ("暂未找到匹配的图片", "图片仍在索引中，请稍后再试")
                } else {
                    ("没有匹配的图片", "试试其他关键词，或检查图片检索目录")
                }
            } else if self.coordinator.index_status().content_pending > 0
                && parsed.intent != QueryIntent::FilenameOnly
            {
                ("暂未找到匹配项", "正文仍在索引中，请稍后再试")
            } else if self.locked_scope.is_some() {
                ("当前目录下没有匹配项", "试试取消目录限定，或换个关键词")
            } else {
                ("没有找到匹配项", "试试更短的关键词，或切换搜索范围")
            };
            empty_state(ui, items, title, desc, palette);
        } else {
            if self.search.content_searching || self.search.content_notice.is_some() {
                let text = self.search.content_notice.as_deref().unwrap_or(
                    if parsed.intent == QueryIntent::Images && self.config.clip_enabled {
                        "正在检索图片…"
                    } else {
                        "正在检索正文…"
                    },
                );
                line_text(
                    p,
                    Rect::from_min_max(
                        count_rect.min + vec2(count_width + 12., 0.),
                        pos2(toggle.left() - 5., y + 10.),
                    ),
                    text,
                    FontId::proportional(12.),
                    MUTED,
                );
            }
            let mut rows = region(ui, "list", items);
            rows.spacing_mut().item_spacing.y = ROW_GAP;
            let mut action = None;
            let scope_name = self.locked_scope.as_deref().map(|p| {
                p.file_name()
                    .unwrap_or(p.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            });
            egui::ScrollArea::vertical()
                .id_salt("results_scroll")
                .auto_shrink([false, false])
                .show(&mut rows, |ui| {
                    for (idx, hit) in self.search.results.hits.iter().enumerate() {
                        let selected = self.search.results.selected_idx == idx;
                        let h = if hit.snippet().is_some() {
                            84.
                        } else {
                            ROW_HEIGHT
                        };
                        let (id, r) = ui.allocate_space(vec2(ui.available_width() - 5., h));
                        if selected && self.scroll_to_selection {
                            ui.scroll_to_rect(r, None);
                        }
                        // Reserve height for every row, including off-screen snippets.
                        // Only visible ones need glyph layout, interaction or shell I/O.
                        if !ui.is_rect_visible(r) {
                            continue;
                        }
                        if selected || self.tools.marked.contains(hit.path()) {
                            ui.painter().rect_filled(r, 17., palette.selected);
                        }
                        let resp = ui.interact(
                            r,
                            id,
                            if matches!(hit, UnifiedHit::App { .. }) {
                                Sense::click()
                            } else {
                                Sense::click_and_drag()
                            },
                        );
                        if let Some(cmd) = result_row(
                            ui,
                            hit,
                            idx,
                            selected,
                            palette,
                            &parsed.keyword,
                            scope_name.as_deref(),
                            self.search.is_visual_hit(idx),
                            resp,
                            &mut self.icon_cache,
                        ) {
                            action = Some((idx, cmd));
                        }
                    }
                });
            self.scroll_to_selection = false;
            if let Some((idx, cmd)) = action {
                self.search.results.select_index(idx);
                match cmd {
                    RowAction::Select => {
                        self.tools.marked.clear();
                    }
                    RowAction::Mark => {
                        let p = self.search.results.hits[idx].path().clone();
                        if !self.tools.marked.insert(p.clone()) {
                            self.tools.marked.remove(&p);
                        }
                    }
                    RowAction::Menu => self.open_actions(),
                    RowAction::Drag => {
                        let paths = self.selected_paths();
                        self.window.last_drag_at = Instant::now();
                        if let Err(e) =
                            crate::platform::apps::drag_files(self.ensure_hwnd(), &paths)
                        {
                            self.set_toast(format!("无法拖出文件 · {e}"));
                        }
                        self.window.last_drag_at = Instant::now();
                    }
                    RowAction::Open => self.open_at_index(idx, ui.ctx()),
                    RowAction::Copy => self.copy_selected_path(),
                    RowAction::Reveal => self.reveal_selected(),
                }
            }
        }
        if preview_visible {
            let panel =
                Rect::from_min_max(list.right_top() + vec2(2., 12.), body.max - vec2(14., 12.));
            ui.painter().rect_filled(panel, 19., palette.surface);
            let mut side = region(ui, "preview", panel.shrink2(vec2(16., 14.)));
            let selected = self.search.results.selected_hit();
            if let Some(hit @ UnifiedHit::App { .. }) = selected {
                self.preview_cache.clear();
                if Self::app_preview(&mut side, hit, &mut self.icon_cache, palette) {
                    self.open_at_index(self.search.results.selected_idx, ui.ctx());
                }
                return;
            }
            if self.preview_cache.show(
                &mut side,
                selected,
                &parsed.keyword,
                self.coordinator.content_revision(),
                palette,
                self.coordinator.preview_reader(),
            ) {
                if let Some(hit) = selected.filter(|h| h.is_dir()) {
                    self.lock_scope(hit.path().clone());
                }
            }
        }
    }

    fn app_preview(
        ui: &mut Ui,
        hit: &UnifiedHit,
        icons: &mut IconTextureCache,
        palette: Palette,
    ) -> bool {
        let UnifiedHit::App { name, alias, .. } = hit else {
            return false;
        };
        let bounds = ui.max_rect();
        let p = ui.painter();
        let mut title = egui::text::LayoutJob::simple_singleline(name.to_owned(), bold(19.), INK);
        title.wrap.max_rows = 2;
        title.wrap.max_width = bounds.width() - 6.;
        title.wrap.break_anywhere = true;
        title.halign = egui::Align::Center;
        let label = p.layout_job(title);
        let tile = (bounds.height() - label.size().y - 94.).clamp(0., 74.);
        let tile = if tile < 42. { 0. } else { tile };
        let top = bounds.center().y - (tile + label.size().y + 94.) * 0.5;
        let c = pos2(bounds.center().x, top + tile / 2.);
        if tile > 0. {
            p.rect_filled(
                Rect::from_center_size(c, Vec2::splat(tile)),
                tile * 0.31,
                Color32::WHITE,
            );
            file_icon(
                p,
                Rect::from_center_size(c, Vec2::splat((tile - 10.).min(44.))),
                hit,
                icons,
                palette,
            );
        }
        let origin = pos2(c.x, top + tile + 13.);
        let y = origin.y + label.size().y;
        p.galley(origin, label, INK);
        p.text(
            pos2(c.x, y + 16.),
            Align2::CENTER_CENTER,
            alias.as_deref().unwrap_or("Windows 应用"),
            FontId::proportional(14.),
            MUTED,
        );
        let btn = Rect::from_center_size(pos2(c.x, y + 62.), vec2(132., 38.));
        let resp = ui
            .interact(btn, ui.id().with("launch"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        p.rect_filled(btn, 19., palette.primary);
        if resp.hovered() {
            p.rect_filled(btn, 19., Color32::from_black_alpha(18));
        }
        p.text(
            btn.center() - vec2(11., 0.),
            Align2::CENTER_CENTER,
            "启动应用",
            bold(14.),
            Color32::WHITE,
        );
        glyph(
            p,
            btn.center() + vec2(34., 0.),
            Glyph::Enter,
            Color32::WHITE,
        );
        resp.clicked()
    }

    pub(super) fn footer(&mut self, ui: &mut Ui, r: Rect) {
        let palette = self.palette;
        self.drag_area(ui, r, "footer_drag");
        let p = ui.painter();
        let y = r.center().y;
        p.rect_filled(
            r.shrink(0.5),
            Rounding {
                sw: CARD_ROUNDING,
                se: CARD_ROUNDING,
                ..Default::default()
            },
            palette.surface,
        );
        let status = self.coordinator.index_status();
        let busy = index_busy(&status);
        let dot = pos2(r.left() + 24., y);
        let status_color = if busy { palette.accent } else { READY };
        p.circle_filled(dot, 6.5, status_color.gamma_multiply(0.12));
        p.circle_filled(dot, 3.5, status_color);
        let status_text = if status.content_pending > 0 || status.is_extracting_content {
            format!(
                "正文索引中   {} / {}",
                status.content_indexed,
                status.content_indexed + status.content_pending
            )
        } else if status.is_scanning_files {
            format!("正在扫描   {} 项", compact_count(status.indexed_files))
        } else {
            idle_index_summary(&status)
        };
        let mut right = r.right() - 20.;
        for (keys, label, w) in [
            ("Ctrl+Enter", "定位", 72.),
            ("Enter", "打开", 42.),
            ("↑ ↓", "选择", 34.),
        ] {
            let t = p.text(
                pos2(right, y),
                Align2::RIGHT_CENTER,
                label,
                FontId::proportional(12.),
                SECONDARY,
            );
            let cap = Rect::from_min_size(pos2(t.left() - w - 6., y - 10.), vec2(w, 20.));
            key(p, cap, keys);
            right = cap.left() - 18.;
        }
        let text = self.toast.as_ref().map_or(status_text.as_str(), |(s, _)| s);
        line_text(
            p,
            Rect::from_min_max(r.min + vec2(36., 0.), pos2(right, r.bottom())),
            text,
            FontId::proportional(12.),
            SECONDARY,
        );
    }
}

pub(super) fn index_busy(status: &crate::model::IndexStatus) -> bool {
    status.is_scanning_files || status.is_extracting_content || status.content_pending > 0
}

pub(super) fn idle_index_summary(status: &crate::model::IndexStatus) -> String {
    format!(
        "已索引 {} 项   ·   {} 篇正文",
        compact_count(status.indexed_files),
        compact_count(status.content_indexed)
    )
}

fn compact_count(n: usize) -> String {
    if n >= 10_000 {
        format!("{:.1} 万", n as f64 / 10_000.)
    } else {
        n.to_string()
    }
}

fn empty_state(ui: &Ui, r: Rect, title: &str, note: &str, palette: Palette) {
    let c = r.center() - vec2(0., 44.);
    let p = ui.painter();
    p.circle_filled(c, 25., palette.selected);
    glyph(p, c, Glyph::Search, palette.accent);
    p.text(
        c + vec2(0., 48.),
        Align2::CENTER_CENTER,
        title,
        bold(16.),
        INK,
    );
    let text = p.layout(
        note.to_owned(),
        FontId::proportional(13.),
        MUTED,
        r.width() - 60.,
    );
    p.galley(c + vec2(-text.size().x * 0.5, 67.), text, MUTED);
}

enum RowAction {
    Menu,
    Mark,
    Drag,
    Select,
    Open,
    Copy,
    Reveal,
}

#[allow(clippy::too_many_arguments)]
fn result_row(
    ui: &mut Ui,
    hit: &UnifiedHit,
    idx: usize,
    selected: bool,
    palette: Palette,
    keyword: &str,
    scope_name: Option<&str>,
    visual: bool,
    resp: egui::Response,
    icons: &mut IconTextureCache,
) -> Option<RowAction> {
    let r = resp.rect;
    let hovered = ui.rect_contains_pointer(r);
    let p = ui.painter();
    if hovered && !selected {
        p.rect_filled(r, 17., palette.hover);
    }
    let app = matches!(hit, UnifiedHit::App { .. });
    let icon = Rect::from_center_size(
        r.min + vec2(33., 31.),
        Vec2::splat(if app { 34. } else { 30. }),
    );
    file_icon(p, icon, hit, icons, palette);
    let left = r.left() + 65.;
    let end = r.right() - 14.;
    let shortcut = idx < 9 && ui.input(|i| i.modifiers.ctrl);
    let text_end = if shortcut {
        end - 58.
    } else if hovered {
        end - 148.
    } else if selected {
        end - 80.
    } else {
        end
    };
    let band = |y: f32, x: f32| {
        Rect::from_min_max(pos2(left, r.top() + y - 11.), pos2(x, r.top() + y + 11.))
    };
    let mut title = egui::text::LayoutJob::default();
    let font = if selected {
        bold(16.)
    } else {
        FontId::proportional(16.)
    };
    if matches!(hit, UnifiedHit::Content { .. }) {
        title.append(
            hit.name(),
            0.,
            TextFormat {
                font_id: font,
                color: INK,
                ..Default::default()
            },
        );
    } else {
        append_filename_highlighted(&mut title, hit.name(), keyword, font, INK, palette.text);
    }
    paint_line(p, band(20., text_end), title);
    if let UnifiedHit::App { alias, .. } = hit {
        let detail = if let Some(scope) = scope_name {
            alias.as_ref().map_or_else(
                || format!("在 {scope} 中打开"),
                |a| format!("在 {scope} 中打开  ·  {a}"),
            )
        } else {
            alias
                .as_ref()
                .map_or_else(|| "Windows 应用".to_owned(), |a| format!("应用  ·  {a}"))
        };
        line_text(
            p,
            band(43., text_end),
            &detail,
            FontId::proportional(12.5),
            MUTED,
        );
    } else {
        let parent = hit.path().parent().unwrap_or(hit.path());
        let left = if visual {
            let tag = Rect::from_min_size(pos2(left, r.top() + 34.), vec2(61., 18.));
            badge(
                p,
                tag,
                8.,
                palette.selected,
                "画面匹配",
                bold(11.),
                palette.text,
            );
            left + 67.
        } else {
            left
        };
        line_text(
            p,
            band(43., text_end).with_min_x(left),
            &compact_path(&parent.to_string_lossy(), text_end - left),
            FontId::proportional(12.5),
            MUTED,
        );
    }
    if let Some(snippet) = hit.snippet() {
        let mut job = egui::text::LayoutJob::default();
        append_snippet_markers(&mut job, snippet, FontId::proportional(13.), palette);
        paint_line(p, band(64., end), job);
    }
    let mut over_button = false;
    if hovered && !shortcut {
        for (offset, icon, tip, cmd) in [
            (46., Glyph::Copy, "复制路径", RowAction::Copy),
            (13., Glyph::Folder, "在资源管理器中定位", RowAction::Reveal),
        ] {
            let button =
                Rect::from_center_size(pos2(end - offset - 76., r.top() + 30.), Vec2::splat(29.));
            let click = ui
                .interact(button, resp.id.with(tip), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);
            over_button |= ui.rect_contains_pointer(button);
            if click.hovered() {
                p.rect_filled(button, 14.5, Color32::WHITE);
            }
            glyph(
                p,
                button.center(),
                icon,
                if click.hovered() {
                    palette.text
                } else {
                    SECONDARY
                },
            );
            if click.clicked() {
                return Some(cmd);
            }
        }
    }
    if shortcut {
        let hint = Rect::from_center_size(pos2(end - 23., r.top() + 30.), vec2(48., 21.));
        key(p, hint, &format!("Ctrl+{}", idx + 1));
    } else if hovered || selected {
        let hint = Rect::from_center_size(pos2(end - 34., r.top() + 31.), vec2(68., 29.));
        let activate = ui
            .interact(hint, resp.id.with("open"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if app {
                "启动应用  ·  Enter\n管理员运行  ·  Ctrl+Shift+Enter"
            } else {
                "打开  ·  Enter"
            });
        over_button |= ui.rect_contains_pointer(hint);
        if activate.clicked() {
            return Some(RowAction::Open);
        }
        p.rect_filled(
            hint,
            14.5,
            if activate.hovered() {
                Color32::WHITE
            } else {
                Color32::from_white_alpha(210)
            },
        );
        p.text(
            hint.center() - vec2(10., 0.),
            Align2::CENTER_CENTER,
            if app { "启动" } else { "打开" },
            bold(13.),
            palette.text,
        );
        glyph(p, hint.center() + vec2(17., 0.), Glyph::Enter, palette.text);
    }
    if hovered && !over_button && !app {
        resp.clone().on_hover_ui(|ui| {
            ui.label(hit.path().display().to_string());
        });
    }
    if resp.secondary_clicked() {
        Some(RowAction::Menu)
    } else if !app && resp.drag_started_by(egui::PointerButton::Primary) {
        Some(RowAction::Drag)
    } else if !app && resp.clicked() && ui.input(|i| i.modifiers.ctrl) {
        Some(RowAction::Mark)
    } else if resp.double_clicked() {
        Some(RowAction::Open)
    } else if resp.clicked() {
        Some(RowAction::Select)
    } else {
        None
    }
}

// Keep the drive and nearest folders visible in narrow or split views.
fn compact_path(path: &str, width: f32) -> std::borrow::Cow<'_, str> {
    let units = |c: char| if c.is_ascii() { 7. } else { 13. };
    if path.chars().map(units).sum::<f32>() <= width {
        return path.into();
    }
    let Some((root, _)) = path.split_once('\\') else {
        return path.into();
    };
    let mut budget = width - 35. - root.chars().map(units).sum::<f32>();
    let mut start = path.len();
    for (i, c) in path.char_indices().rev() {
        budget -= units(c);
        if budget < 0. {
            break;
        }
        start = i;
    }
    let tail = &path[start..];
    if let Some((_, folders)) = tail
        .split_once('\\')
        .filter(|(_, s)| s.len() > tail.len() / 2)
    {
        format!("{root}\\…\\{folders}").into()
    } else {
        format!("{root}\\…{tail}").into()
    }
}

fn file_icon(
    p: &egui::Painter,
    r: Rect,
    hit: &UnifiedHit,
    icons: &mut IconTextureCache,
    palette: Palette,
) {
    let at = |x, y| r.center() + vec2(x, y);
    let rect = |x, y, w, h| Rect::from_min_size(at(x, y), vec2(w, h));
    if hit.is_dir() {
        let amber = Color32::from_rgb(228, 153, 42);
        p.rect_filled(rect(-14., -11., 13., 9.), 3., amber);
        p.rect_filled(rect(-14., -8., 28., 18.), 3., amber);
        p.rect_filled(
            rect(-12., -6., 24., 9.),
            2.,
            Color32::from_rgb(255, 249, 221),
        );
        p.rect_filled(
            rect(-14., -4., 28., 15.),
            3.,
            Color32::from_rgb(255, 196, 76),
        );
        return;
    }
    let ext = match hit {
        UnifiedHit::App { path, .. } => {
            if let Some(tex) =
                icons.get_or_request(crate::platform::shell_icon::IconCacheKey::App(path.clone()))
            {
                paint_image(p, tex, r);
            } else {
                for x in [-10., 1.] {
                    for y in [-10., 1.] {
                        p.rect_filled(rect(x, y, 9., 9.), 2., palette.accent);
                    }
                }
            }
            return;
        }
        UnifiedHit::Filename { ext, .. } | UnifiedHit::Content { ext, .. } => ext.as_str(),
    };
    if crate::ocr::FORMATS.contains(&ext) {
        if let Some((id, size)) = icons.thumbnail(hit.path()) {
            let scale = (r.width() / size.x).min(r.height() / size.y);
            paint_image(p, id, Rect::from_center_size(r.center(), size * scale));
        } else {
            glyph(p, r.center(), Glyph::Preview, palette.accent);
        }
        return;
    }
    let (label, color) = match ext {
        "doc" | "docx" => ("DOC", Color32::from_rgb(55, 112, 218)),
        "xls" | "xlsx" | "xlsm" => ("XLS", Color32::from_rgb(23, 139, 100)),
        "ppt" | "pptx" => ("PPT", Color32::from_rgb(209, 97, 42)),
        "pdf" => ("PDF", Color32::from_rgb(217, 74, 83)),
        "md" => ("MD", Color32::from_rgb(119, 95, 197)),
        "csv" => ("CSV", Color32::from_rgb(23, 139, 100)),
        "log" => ("LOG", Color32::from_rgb(87, 114, 135)),
        "txt" => ("TXT", Color32::from_rgb(87, 114, 135)),
        "rs" | "py" | "js" | "ts" | "html" | "css" | "cpp" | "java" => ("</>", palette.text),
        _ => {
            if let Some(tex) = icons.get_or_request(icon_key_for_hit(hit.path(), ext, false)) {
                paint_image(p, tex, r);
            } else {
                glyph(p, r.center(), Glyph::Document, MUTED);
            }
            return;
        }
    };
    p.add(egui::Shape::convex_polygon(
        vec![
            at(-9., -14.),
            at(4., -14.),
            at(11., -7.),
            at(11., 14.),
            at(-9., 14.),
        ],
        Color32::WHITE.lerp_to_gamma(color, 0.09),
        Stroke::new(1.1_f32, color),
    ));
    p.add(egui::Shape::convex_polygon(
        vec![at(4., -14.), at(11., -7.), at(4., -7.)],
        color,
        Stroke::NONE,
    ));
    let tag = rect(-13., -2., 25., 13.);
    badge(p, tag, 3., color, label, bold(9.), Color32::WHITE);
}

fn append_filename_highlighted(
    job: &mut egui::text::LayoutJob,
    name: &str,
    query: &str,
    font: FontId,
    base_color: Color32,
    match_color: Color32,
) {
    let base_fmt = TextFormat {
        font_id: font.clone(),
        color: base_color,
        ..Default::default()
    };
    let q = query.trim();
    if q.is_empty() {
        job.append(name, 0.0, base_fmt);
        return;
    }

    let match_fmt = TextFormat {
        font_id: font,
        color: match_color,
        ..Default::default()
    };
    let name_lower = name.to_lowercase();
    let q_lower = q.to_lowercase();
    if let Some(byte_start) = name_lower.find(&q_lower) {
        let byte_end = byte_start + q_lower.len();
        if name.is_char_boundary(byte_start) && name.is_char_boundary(byte_end) {
            if byte_start > 0 {
                job.append(&name[..byte_start], 0.0, base_fmt.clone());
            }
            job.append(&name[byte_start..byte_end], 0.0, match_fmt);
            if byte_end < name.len() {
                job.append(&name[byte_end..], 0.0, base_fmt);
            }
            return;
        }
    }

    // Only highlight a complete subsequence. A partial prefix is misleading
    // when the hit actually came from an alias or its parent directory.
    use pinyin::ToPinyin;
    let mut remaining = q_lower.chars().peekable();
    let mut ranges = Vec::new();
    for (idx, ch) in name.char_indices() {
        let Some(&want) = remaining.peek() else { break };
        if ch.to_lowercase().next() == Some(want)
            || (want.is_ascii_lowercase()
                && ch.to_pinyin().is_some_and(|p| p.plain().starts_with(want)))
        {
            ranges.push(idx..idx + ch.len_utf8());
            remaining.next();
        }
    }
    if remaining.peek().is_some() {
        job.append(name, 0., base_fmt);
        return;
    }
    let mut start = 0;
    for range in ranges {
        if start < range.start {
            job.append(&name[start..range.start], 0., base_fmt.clone());
        }
        start = range.end;
        job.append(&name[range], 0., match_fmt.clone());
    }
    if start < name.len() {
        job.append(&name[start..], 0., base_fmt);
    }
}

#[test]
fn highlight_pinyin_only_when_complete() {
    for (q, count) in [("wx", 2), ("wz", 0)] {
        let mut job = egui::text::LayoutJob::default();
        append_filename_highlighted(
            &mut job,
            "微信",
            q,
            FontId::proportional(14.),
            INK,
            Color32::RED,
        );
        assert_eq!(job.text, "微信");
        assert_eq!(
            job.sections
                .iter()
                .filter(|s| s.format.color == Color32::RED)
                .count(),
            count
        );
    }
}

fn append_snippet_markers(
    job: &mut egui::text::LayoutJob,
    snippet: &str,
    font: FontId,
    palette: Palette,
) {
    let base_fmt = TextFormat {
        font_id: font.clone(),
        color: SECONDARY,
        ..Default::default()
    };
    let hl_fmt = TextFormat {
        font_id: font,
        color: palette.matched,
        background: palette.highlight,
        ..Default::default()
    };
    let mut in_hl = false;
    let mut seg_start = 0usize;

    for (idx, ch) in snippet.char_indices() {
        if ch == '\x01' || ch == '\x02' {
            if idx > seg_start {
                let fmt = if in_hl { &hl_fmt } else { &base_fmt };
                job.append(&snippet[seg_start..idx], 0.0, fmt.clone());
            }
            in_hl = ch == '\x01';
            seg_start = idx + ch.len_utf8();
        }
    }
    if seg_start < snippet.len() {
        job.append(
            &snippet[seg_start..],
            0.0,
            if in_hl { hl_fmt } else { base_fmt },
        );
    }
}
