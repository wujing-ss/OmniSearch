use super::*;

pub(super) fn search_tabs(
    tab_width: f32,
    images: bool,
) -> impl Iterator<Item = (QueryIntent, &'static str, f32, &'static str)> + Clone {
    [
        (
            QueryIntent::Blended,
            "全部",
            tab_width,
            "搜索应用、文件名和正文",
        ),
        (
            QueryIntent::AppsOnly,
            "应用",
            tab_width,
            "仅搜索应用  ·  app:",
        ),
        (
            QueryIntent::FilenameOnly,
            "文件名",
            tab_width + 16.,
            "仅搜索文件名和拼音  ·  f:",
        ),
        (
            QueryIntent::ContentOnly,
            "正文",
            tab_width,
            "仅搜索文档正文  ·  /",
        ),
        (QueryIntent::Images, "图片", tab_width, "搜索图片  ·  img:"),
    ]
    .into_iter()
    .filter(move |t| images || t.0 != QueryIntent::Images)
}

impl OmniSearchApp {
    pub(super) fn search_bar(&mut self, ui: &mut egui::Ui, rect: Rect, intent: QueryIntent) {
        let palette = self.palette;
        let y = rect.center().y;
        let right = rect.right() - 16.;
        let logo = Rect::from_center_size(pos2(rect.left() + 36., y), Vec2::splat(36.));
        // Leave the controls out of the window drag hit regions. A click-only
        // button does not block a drag listener registered behind it in egui.
        let mid = rect.with_min_y(y - 21.).with_max_y(y + 21.);
        self.drag_area(ui, rect.with_max_y(mid.top()), "drag_header_top");
        self.drag_area(ui, rect.with_min_y(mid.bottom()), "drag_header_bottom");
        self.drag_area(ui, mid.with_max_x(logo.right() + 12.), "drag_logo");
        paint_image(ui.painter(), self.logo.id(), logo);
        ui.interact(logo, ui.id().with("logo_tip"), Sense::hover())
            .on_hover_cursor(egui::CursorIcon::Grab)
            .on_hover_text("拖动窗口");

        let settings = Rect::from_center_size(pos2(right - 16., y), Vec2::splat(32.));
        let pin = settings.translate(vec2(-37., 0.));
        if action(ui, "settings", settings, Glyph::Sliders, "搜索设置", false).clicked() {
            self.open_settings();
        }
        let pin_tip = if self.config.pinned {
            "取消置顶"
        } else {
            "固定到最前  ·  Esc 收起"
        };
        if action(ui, "pin", pin, Glyph::Pin, pin_tip, self.config.pinned).clicked() {
            self.config.pinned = !self.config.pinned;
            platform_window::set_window_topmost(self.ensure_hwnd(), self.config.pinned);
            if let Err(err) = self.config.save() {
                self.set_toast(format!("保存设置失败：{err}"));
            }
            self.window.focus_search_box = true;
        }
        let divider = pin.left() - 11.;
        rule(ui.painter(), pos2(divider, y - 11.), pos2(divider, y + 11.));
        let tab_width = if rect.width() < 680. { 39. } else { 47. };
        let tabs = search_tabs(tab_width, self.config.content_types.ocr);
        let track_width = tabs.clone().map(|t| t.2).sum::<f32>() + 6.;
        let track = Rect::from_center_size(
            pos2(divider - 14. - track_width / 2., y),
            vec2(track_width, 38.),
        );
        ui.painter().rect_filled(track, 19., palette.surface);
        let mut x = track.left() + 3.;
        let target = x + tabs
            .clone()
            .take_while(|t| t.0 != intent)
            .map(|t| t.2)
            .sum::<f32>();
        let active_width = tabs
            .clone()
            .find(|t| t.0 == intent)
            .map_or(tab_width, |t| t.2);
        let tab_time = if self.window.reveal.is_pending_show() {
            0.0
        } else {
            0.14
        };
        let slide = ui
            .ctx()
            .animate_value_with_time(ui.id().with("active-tab"), target, tab_time);
        let active = Rect::from_min_size(
            pos2(slide.clamp(x, track.right() - active_width - 3.), y - 16.),
            vec2(active_width, 32.),
        );
        ui.painter().rect_filled(active, 16., palette.selected);
        for (mode, label, w, tip) in tabs {
            let tab = Rect::from_min_size(pos2(x, y - 16.), vec2(w, 32.));
            x += w;
            let resp = ui
                .interact(tab, ui.id().with(label), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);
            let selected = intent == mode;
            if !selected && resp.hovered() && !active.intersects(tab) {
                ui.painter().rect_filled(tab, 16., palette.hover);
            }
            let color = if selected {
                palette.text
            } else if resp.hovered() {
                INK
            } else {
                SECONDARY
            };
            ui.painter().text(
                tab.center(),
                Align2::CENTER_CENTER,
                label,
                if selected {
                    bold(13.)
                } else {
                    FontId::proportional(13.)
                },
                color,
            );
            if resp.clicked() {
                self.select_mode(mode);
            }
        }

        let mut start = logo.right() + 12.;
        if let Some(scope) = &self.locked_scope {
            let label = scope
                .file_name()
                .unwrap_or(scope.as_os_str())
                .to_string_lossy();
            let width = (ui
                .painter()
                .layout_no_wrap(label.to_string(), FontId::proportional(13.), palette.text)
                .size()
                .x
                + 53.)
                .min((track.left() - start - 130.).clamp(64., 150.));
            let pill = Rect::from_min_size(pos2(start, y - 15.), vec2(width, 30.));
            ui.painter().rect_filled(pill, 15., palette.selected);
            glyph(
                ui.painter(),
                pos2(start + 15., y),
                Glyph::Folder,
                palette.text,
            );
            line_text(
                ui.painter(),
                Rect::from_min_max(pill.min + vec2(28., 0.), pill.max - vec2(22., 0.)),
                &label,
                FontId::proportional(13.),
                palette.text,
            );
            glyph(
                ui.painter(),
                pos2(pill.right() - 12., y),
                Glyph::Close,
                palette.text,
            );
            if ui
                .interact(pill, ui.id().with("scope"), Sense::click())
                .on_hover_text(format!("取消限定目录\n{}", scope.display()))
                .clicked()
            {
                self.locked_scope = None;
                self.show_suggestions = false;
                self.window.focus_search_box = true;
                self.refresh_search();
            }
            start = pill.right() + 9.;
        }
        let mut end = track.left() - 12.;
        if !self.query_text.is_empty() {
            let clear = Rect::from_center_size(pos2(end - 12., y), Vec2::splat(26.));
            if action(ui, "clear", clear, Glyph::Close, "清空搜索内容", false).clicked() {
                self.query_text.clear();
                self.show_suggestions = false;
                self.window.focus_search_box = true;
                self.refresh_search();
            }
            end = clear.left() - 4.;
        }
        let input = Rect::from_min_max(pos2(start, y - 21.), pos2(end.max(start + 50.), y + 21.));
        let mut edit_ui = region(ui, "search_input", input);
        let hint = match intent {
            _ if self.locked_scope.is_some() => "在此目录搜索",
            QueryIntent::Blended => "搜索应用、文件或正文",
            QueryIntent::AppsOnly => "搜索应用名称、缩写或拼音",
            QueryIntent::FilenameOnly => "搜索文件名或拼音首字母",
            QueryIntent::ContentOnly => "搜索文档正文",
            QueryIntent::Images if self.config.clip_enabled => "搜画面、图片名称或文字",
            QueryIntent::Images => "搜索图片名称或图中文字",
        };
        let out = egui::TextEdit::singleline(&mut self.query_text)
            .id(egui::Id::new(SEARCH_INPUT_ID))
            .frame(false)
            .margin(egui::Margin::ZERO)
            .min_size(input.size())
            .vertical_align(egui::Align::Center)
            .desired_width(input.width())
            .font(FontId::proportional(19.))
            .text_color(INK)
            .hint_text(RichText::new(hint).size(17.).color(MUTED))
            .show(&mut edit_ui);
        // TextEdit owns drag events across its entire rectangle, including the
        // hint and blank space. Decide from the press origin, never the current
        // cursor, so selecting beyond the last glyph cannot move the window.
        if out.response.drag_started_by(egui::PointerButton::Primary)
            && ui.input(|i| i.pointer.press_origin()).is_some_and(|p| {
                input.contains(p)
                    && (self.query_text.is_empty()
                        || p.x > out.galley_pos.x + out.galley.size().x + 5.)
            })
        {
            self.begin_window_drag(ui.ctx());
            out.response.request_focus();
        }
        self.window.input_has_selection = out
            .state
            .cursor
            .char_range()
            .is_some_and(|r| r.primary.index != r.secondary.index);
        if !self.show_settings
            && self.tools.popup.is_none()
            && (self.window.focus_search_box
                || (self.window.window_visible
                    && ui.input(|i| i.viewport().focused.unwrap_or(false))
                    && ui.memory(|m| m.focused()).is_none()))
        {
            out.response.request_focus();
            self.window.focus_search_box = false;
        }
        if out.response.changed() {
            self.tools.history_pos = None;
            self.show_suggestions = false;
            let start = Instant::now();
            self.refresh_search();
            if !self.query_text.trim().is_empty() {
                self.latency.pending = Some(start);
            }
        }
    }
}
