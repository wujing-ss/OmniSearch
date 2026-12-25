use super::*;
use egui::{Stroke, Ui};
mod appearance;
mod plugins;
mod storage;
mod updates;
pub(super) use appearance::Appearance;
pub(super) use plugins::ImageSearchPlugin;

const ROOT_COUNTS_THROTTLE: Duration = Duration::from_millis(1500);

type RootCountResult = (usize, Vec<(PathBuf, usize)>);

#[derive(Default)]
pub(super) struct RootCountsState {
    counts: std::collections::HashMap<PathBuf, usize>,
    applied_revision: Option<usize>,
    last_refresh_at: Option<Instant>,
    generation: u64,
    in_flight: Option<(u64, std::thread::JoinHandle<RootCountResult>)>,
}

impl RootCountsState {
    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.applied_revision = None;
        self.last_refresh_at = None;
    }

    pub(super) fn cancel(&mut self) {
        self.invalidate();
        self.in_flight.take();
    }

    pub(super) fn poll(&mut self) -> bool {
        let finished = self
            .in_flight
            .as_ref()
            .is_some_and(|(_, handle)| handle.is_finished());
        if !finished {
            return false;
        }
        let (job_gen, handle) = self.in_flight.take().unwrap();
        if job_gen != self.generation {
            return false;
        }
        if let Ok((rev, items)) = handle.join() {
            self.counts.clear();
            for (root, count) in items {
                self.counts.insert(root, count);
            }
            self.applied_revision = Some(rev);
            self.last_refresh_at = Some(Instant::now());
            return true;
        }
        false
    }

    fn sync(
        &mut self,
        roots: &[PathBuf],
        revision: usize,
        coordinator: &Arc<Coordinator>,
        ctx: &egui::Context,
    ) {
        self.poll();
        if roots.is_empty() {
            self.counts.clear();
            self.applied_revision = Some(revision);
            return;
        }
        if self.in_flight.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        if self.applied_revision == Some(revision)
            && roots.iter().all(|r| self.counts.contains_key(r))
        {
            return;
        }
        if let Some(last) = self.last_refresh_at {
            let elapsed = last.elapsed();
            if elapsed < ROOT_COUNTS_THROTTLE {
                ctx.request_repaint_after(ROOT_COUNTS_THROTTLE.saturating_sub(elapsed));
                return;
            }
        }
        let job_gen = self.generation;
        let roots_owned = roots.to_vec();
        let coordinator = Arc::clone(coordinator);
        let ctx_clone = ctx.clone();
        let handle = std::thread::spawn(move || {
            let items = coordinator.count_by_root(&roots_owned);
            ctx_clone.request_repaint();
            (revision, items)
        });
        self.in_flight = Some((job_gen, handle));
    }

    fn get(&self, root: &std::path::Path) -> Option<usize> {
        self.counts.get(root).copied()
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Page {
    #[default]
    Roots,
    Formats,
    Plugins,
    Exclusions,
    Appearance,
    General,
    Health,
    Launchers,
}

const PAGES: [(Page, Glyph, &str, &str); 8] = [
    (
        Page::Roots,
        Glyph::Folder,
        "索引范围",
        "管理搜索目录。系统与缓存目录默认排除。",
    ),
    (
        Page::Formats,
        Glyph::Document,
        "正文类型",
        "选择需要检索正文的文件类型。所有类型均可按文件名查找。",
    ),
    (
        Page::Plugins,
        Glyph::Search,
        "插件",
        "按需开启扩展功能。图片识别在本机运行，模型可单独下载。",
    ),
    (
        Page::Exclusions,
        Glyph::Exclude,
        "排除目录",
        "按文件夹名称精确匹配，忽略大小写。点击标签即可移除。",
    ),
    (
        Page::Appearance,
        Glyph::Palette,
        "外观",
        "选择主题色，同步调整光晕、图标和选中项。",
    ),
    (
        Page::Launchers,
        Glyph::Pin,
        "应用启动",
        "添加免安装应用。右键应用结果可收藏或设置搜索别名。",
    ),
    (
        Page::Health,
        Glyph::Preview,
        "索引健康",
        "检查文件监听和正文索引，查看无法提取文字的文档。",
    ),
    (
        Page::General,
        Glyph::Sliders,
        "通用设置",
        "管理启动方式、搜索排序和本地索引。",
    ),
];

impl OmniSearchApp {
    pub(super) fn settings(&mut self, ui: &mut Ui, card: Rect) {
        let palette = self.palette;
        let header = Rect::from_min_size(card.min, vec2(card.width(), HEADER_HEIGHT));
        self.drag_area(ui, header, "drag_settings");
        let y = header.center().y;
        let back = Rect::from_center_size(pos2(card.left() + 36., y), Vec2::splat(36.));
        ui.painter()
            .circle_filled(back.center(), 18., palette.surface);
        if action(ui, "back", back, Glyph::Back, "返回搜索  ·  Esc", false).clicked() {
            self.close_settings();
        }
        let p = ui.painter();
        p.text(
            pos2(back.right() + 9., y),
            Align2::LEFT_CENTER,
            "设置",
            bold(19.),
            INK,
        );
        let status = self.coordinator.index_status();
        let busy = results::index_busy(&status);
        let info = if busy {
            format!("正在索引   ·   {} 篇待处理", status.content_pending)
        } else {
            results::idle_index_summary(&status)
        };
        let label = p.text(
            pos2(card.right() - 24., y),
            Align2::RIGHT_CENTER,
            info,
            FontId::proportional(12.5),
            SECONDARY,
        );
        p.circle_filled(
            label.left_center() - vec2(11., 0.),
            3.5,
            if busy { palette.accent } else { READY },
        );
        let side = Rect::from_min_max(
            header.left_bottom(),
            pos2(card.left() + 174., card.bottom()),
        )
        .shrink(0.5);
        p.rect_filled(
            side,
            egui::Rounding {
                sw: CARD_ROUNDING,
                ..Default::default()
            },
            palette.surface,
        );

        let row_step = ((side.height() - 68.) / (PAGES.len() - 1) as f32).min(47.);
        for (idx, (page, icon, title, _)) in PAGES.iter().enumerate() {
            let rect = Rect::from_min_size(
                side.min + vec2(12., 17. + idx as f32 * row_step),
                vec2(side.width() - 24., row_step.min(41.)),
            );
            let resp = ui
                .interact(rect, ui.id().with(title), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                if *page == Page::Health && self.settings_page != *page {
                    self.tools.health = None;
                    self.tools.issue_page = 0;
                }
                self.settings_page = *page;
            }
            let active = *page == self.settings_page;
            if active {
                p.rect_filled(rect, 21., palette.selected);
            } else if resp.hovered() {
                p.rect_filled(rect, 21., Color32::WHITE);
            }
            let color = if active { palette.text } else { SECONDARY };
            glyph(p, rect.left_center() + vec2(23., 0.), *icon, color);
            p.text(
                rect.left_center() + vec2(45., 0.),
                Align2::LEFT_CENTER,
                *title,
                if active {
                    bold(14.)
                } else {
                    FontId::proportional(14.)
                },
                color,
            );
        }
        if side.height() > 342. {
            let brand = side.left_bottom() + vec2(23., -28.);
            paint_image(
                p,
                self.logo.id(),
                Rect::from_center_size(brand + vec2(7., 0.), Vec2::splat(24.)),
            );
            p.text(
                brand + vec2(25., 0.),
                Align2::LEFT_CENTER,
                "OmniSearch",
                bold(13.),
                MUTED,
            );
        }
        let &(_, _, title, desc) = PAGES
            .iter()
            .find(|(page, ..)| *page == self.settings_page)
            .unwrap();
        let content =
            Rect::from_min_max(side.right_top() + vec2(26., 23.), card.max - vec2(26., 18.));
        p.text(content.min, Align2::LEFT_TOP, title, bold(20.), INK);
        let compact = self.settings_page == Page::Appearance && content.height() < 310.;
        if !compact {
            line_text(
                p,
                Rect::from_min_size(content.min + vec2(0., 32.), vec2(content.width(), 22.)),
                desc,
                FontId::proportional(13.),
                MUTED,
            );
        }
        let footer = Rect::from_min_size(
            content.left_bottom() - vec2(0., 30.),
            vec2(content.width(), 30.),
        );
        let message = self
            .toast
            .as_ref()
            .map_or("更改会自动保存", |(s, _)| s.as_str());
        line_text(
            p,
            footer,
            message,
            FontId::proportional(12.),
            if self.toast.is_some() {
                palette.text
            } else {
                MUTED
            },
        );
        let mut inner = region(
            ui,
            "settings_content",
            Rect::from_min_max(
                content.min + vec2(0., if compact { 36. } else { 74. }),
                footer.right_top() - vec2(0., 8.),
            ),
        );
        let shutting_down = self.is_shutting_down();
        let reload = egui::ScrollArea::vertical()
            .id_salt(("settings", self.settings_page as usize))
            .show(&mut inner, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add_enabled_ui(!shutting_down, |ui| match self.settings_page {
                    Page::Roots => self.roots(ui),
                    Page::Formats => self.formats(ui),
                    Page::Plugins => self.plugins(ui),
                    Page::Exclusions => self.exclusions(ui),
                    Page::Appearance => {
                        self.appearance.show(ui, compact, palette);
                        if self.appearance.color() != palette.seed {
                            ui.ctx().request_repaint();
                        }
                        false
                    }
                    Page::General => self.general(ui),
                    Page::Launchers => self.launchers(ui),
                    Page::Health => self.health(ui),
                })
                .inner
            })
            .inner;
        // A drag can generate many frames. Commit once on release, without rebuilding the index.
        if !ui.input(|i| i.pointer.primary_down()) {
            self.save_glow_color();
        }
        if reload && !shutting_down {
            self.root_counts.invalidate();
            if let Err(e) = self.config.save() {
                self.set_toast(format!("保存配置失败：{e}"));
            } else {
                self.coordinator.clip().configure(
                    &self.config,
                    self.coordinator.index_db_path(),
                    ui.ctx(),
                );
                self.rescan();
                self.set_toast("配置已保存，正在重新索引…");
            }
        }
    }

    pub(super) fn save_glow_color(&mut self) {
        let color = self.appearance.color();
        if self.config.glow_color != color {
            self.config.glow_color = color;
            if let Err(e) = self.config.save() {
                self.set_toast(format!("保存配置失败：{e}"));
            }
        }
    }

    fn roots(&mut self, ui: &mut Ui) -> bool {
        let palette = self.palette;
        let mut changed = false;
        if add_field(
            ui,
            palette,
            &mut self.new_root_input,
            r"输入目录路径，例如 D:\Projects",
            "添加目录",
        ) {
            let path = PathBuf::from(self.new_root_input.trim());
            if !path.is_dir() {
                self.set_toast("找不到这个目录，请检查路径");
            } else if self.config.index_roots.contains(&path) {
                self.set_toast("该目录已在列表中");
            } else {
                self.config.index_roots.push(path);
                self.new_root_input.clear();
                changed = true;
            }
        }
        ui.add_space(9.);
        let revision = self.coordinator.content_revision();
        self.root_counts.sync(
            &self.config.index_roots,
            revision,
            &self.coordinator,
            ui.ctx(),
        );
        let mut remove = None;
        for (idx, root) in self.config.index_roots.iter().enumerate() {
            let (r, _) =
                ui.allocate_exact_size(vec2(ui.available_width() - 6., 52.), Sense::hover());
            let p = ui.painter();
            let icon = Rect::from_center_size(r.left_center() + vec2(18., 0.), Vec2::splat(34.));
            p.rect_filled(icon, 14., palette.surface);
            glyph(p, icon.center(), Glyph::Folder, palette.accent);
            let text = Rect::from_min_max(r.min + vec2(48., 0.), r.max - vec2(149., 0.));
            line_text(
                p,
                text,
                &root.display().to_string(),
                FontId::proportional(14.),
                INK,
            );
            ui.interact(text, ui.id().with(("path", idx)), Sense::hover())
                .on_hover_text(root.display().to_string());
            let count_label = match self.root_counts.get(root) {
                Some(count) => format!("{count} 篇文档"),
                None => "统计中…".to_owned(),
            };
            p.text(
                r.right_center() - vec2(50., 0.),
                Align2::RIGHT_CENTER,
                count_label,
                FontId::proportional(12.),
                MUTED,
            );
            let close = Rect::from_center_size(r.right_center() - vec2(18., 0.), Vec2::splat(28.));
            if ui
                .push_id(idx, |ui| {
                    action(ui, "remove", close, Glyph::Close, "移出索引范围", false)
                })
                .inner
                .clicked()
            {
                remove = Some(idx);
            }
            rule(ui.painter(), r.left_bottom(), r.right_bottom());
        }
        if self.config.index_roots.is_empty() {
            ui.label(RichText::new("还没有添加搜索目录").color(MUTED));
        }
        if let Some(idx) = remove {
            self.config.index_roots.remove(idx);
            changed = true;
        }
        ui.add_space(10.);
        self.data_directory(ui);
        changed
    }

    fn index_speed(&mut self, ui: &mut Ui, images: bool) {
        use crate::config::IndexSpeed;
        let before = self.config.indexing;
        let policy = &mut self.config.indexing;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("索引速度").font(bold(14.)).color(INK));
            for (speed, title) in [
                (IndexSpeed::Eco, "节能"),
                (IndexSpeed::Balanced, "均衡"),
                (IndexSpeed::Fast, "高速"),
                (IndexSpeed::Turbo, "极速"),
            ] {
                ui.selectable_value(&mut policy.speed, speed, title);
            }
        });
        ui.checkbox(&mut policy.adaptive, "使用电脑时降低并发，空闲 15 秒后恢复");
        if *policy != before {
            self.coordinator.set_index_policy(*policy);
            if let Err(e) = self.config.save() {
                self.config.indexing = before;
                self.coordinator.set_index_policy(before);
                self.set_toast(format!("保存设置失败：{e}"));
            }
        }
        ui.label(
            RichText::new(if self.config.content_types.ocr {
                "正文与图片共用档位。多路识别会增加内存占用。"
            } else {
                "档位控制正文提取的并发数，按处理器核心数自动限制。"
            })
            .size(12.)
            .color(MUTED),
        );
        let p = self.coordinator.progress(images);
        let (name, unit) = if images {
            ("图片", "张")
        } else {
            ("正文", "篇")
        };
        let mut text = if p.active > p.limit {
            format!(
                "{name}  ·  正在完成 {} 个任务，新上限 {}",
                p.active, p.limit
            )
        } else if p.limit == 0 {
            if self.coordinator.ocr_status().2 {
                "图片  ·  已暂停".to_owned()
            } else {
                "图片  ·  等待电脑空闲".to_owned()
            }
        } else {
            format!("{name}  ·  并发 {}/{}", p.active, p.limit)
        };
        if p.pending > 0 {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            if !images {
                text.push_str(&format!("  ·  待处理 {} 篇", p.pending));
            }
            if p.rate > 0. && p.limit > 0 {
                let secs = (p.pending as f64 / p.rate).ceil() as u64;
                let eta = if secs < 60 {
                    format!("{secs} 秒")
                } else {
                    format!("{} 分钟", secs.div_ceil(60))
                };
                text.push_str(&format!("  ·  {:.2} {unit}/秒  ·  约剩 {eta}", p.rate));
            }
        }
        ui.label(RichText::new(text).size(12.5).color(self.palette.text))
            .on_hover_text(
                "正在处理的任务数 / 当前上限。剩余时间按已排队的任务和本轮平均速度估算。",
            );
        ui.add_space(8.);
    }

    fn formats(&mut self, ui: &mut Ui) -> bool {
        self.index_speed(ui, false);
        let types = &mut self.config.content_types;
        let mut changed = false;
        for (title, detail, value) in [
            ("Office 文档", "DOCX、XLSX、XLSM、PPTX", &mut types.office),
            ("PDF 文档", "带文本层的 PDF", &mut types.pdf),
            ("Markdown", "MD、Markdown", &mut types.markdown),
            ("纯文本", "TXT、CSV", &mut types.plain_text),
            ("网页", "HTML、HTM", &mut types.html),
            (
                "代码与配置",
                "Rust、Python、JS、JSON 等",
                &mut types.code_and_config,
            ),
        ] {
            changed |= toggle(ui, self.palette, title, detail, value);
        }
        changed
    }

    fn exclusions(&mut self, ui: &mut Ui) -> bool {
        let palette = self.palette;
        let mut changed = false;
        if add_field(
            ui,
            palette,
            &mut self.new_exclude_input,
            "输入文件夹名，例如 dist",
            "添加排除",
        ) {
            let name = self.new_exclude_input.trim();
            if !name.is_empty()
                && !self
                    .config
                    .exclude_dirs
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(name))
            {
                self.config.exclude_dirs.push(name.to_owned());
                self.new_exclude_input.clear();
                changed = true;
            } else {
                self.set_toast("请填写未添加过的目录名");
            }
        }
        ui.add_space(12.);
        let mut remove = None;
        ui.horizontal_wrapped(|ui| {
            for (idx, exc) in self.config.exclude_dirs.iter().enumerate() {
                let tag = egui::Button::new(
                    RichText::new(format!("{exc}   ×"))
                        .size(12.5)
                        .color(SECONDARY),
                )
                .rounding(15.)
                .fill(palette.surface)
                .stroke(Stroke::new(1_f32, LINE));
                if ui.add(tag).on_hover_text(format!("移除 {exc}")).clicked() {
                    remove = Some(idx);
                }
            }
        });
        if let Some(idx) = remove {
            self.config.exclude_dirs.remove(idx);
            changed = true;
        }
        changed
    }

    fn launchers(&mut self, ui: &mut Ui) -> bool {
        if ui
            .add(primary_button(self.palette, "添加本地应用", 128.))
            .clicked()
        {
            match actions::pick(self.ensure_hwnd(), false) {
                Ok(Some(p)) if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) => {
                    if !self.config.portable_apps.contains(&p) {
                        self.config.portable_apps.push(p);
                        self.save_apps(ui.ctx());
                    }
                }
                Ok(Some(_)) => self.set_toast("请选择 .exe 程序"),
                Err(e) => self.set_toast(e.to_string()),
                _ => {}
            }
        }
        ui.add_space(10.);
        for (label, list) in [
            ("本地应用", self.config.portable_apps.clone()),
            ("已收藏", self.config.favorites.clone()),
        ] {
            ui.label(RichText::new(format!("{label} · {}", list.len())).font(bold(14.)));
            for p in list {
                ui.horizontal(|ui| {
                    if ui.button("移除").clicked() {
                        if label == "本地应用" {
                            self.config.portable_apps.retain(|v| v != &p);
                        }
                        self.config.favorites.retain(|v| v != &p);
                        self.save_apps(ui.ctx());
                    }
                    ui.add(egui::Label::new(p.display().to_string()).truncate());
                });
            }
            ui.add_space(12.);
        }
        false
    }

    fn health(&mut self, ui: &mut Ui) -> bool {
        if let Some(e) = self.coordinator.watch_error() {
            ui.colored_label(DANGER, e);
        } else {
            ui.colored_label(READY, "文件监听 · 未报告异常");
        }
        let busy = self.tools.health_job.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("刷新").clicked() || (!busy && self.tools.health.is_none()) {
                    self.tools.health_job = Some(self.coordinator.health_job(false, false));
                }
                if ui.button("快速检查").clicked() {
                    self.tools.health_job = Some(self.coordinator.health_job(false, true));
                }
                if ui.button("重试未提取文档").clicked() {
                    self.tools.retry = true;
                    self.tools.health_job = Some(self.coordinator.health_job(true, false));
                }
                if ui.button("重新核对目录").clicked() {
                    self.coordinator.clip().configure(
                        &self.config,
                        self.coordinator.index_db_path(),
                        ui.ctx(),
                    );
                    self.rescan();
                }
            });
        });
        if self.tools.health_job.is_some() {
            ui.spinner();
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
        if let Some(h) = &self.tools.health {
            ui.add_space(10.);
            ui.label(
                RichText::new(format!(
                    "数据库 {:.1} MiB   ·   {} 篇未提取正文",
                    h.bytes as f64 / 1048576.,
                    h.issues.len()
                ))
                .font(bold(14.)),
            );
            if !h.status.is_empty() {
                ui.label(&h.status);
            }
            let pages = h.issues.len().div_ceil(50).max(1);
            self.tools.issue_page = self.tools.issue_page.min(pages - 1);
            if pages > 1 {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.tools.issue_page > 0, egui::Button::new("上一页"))
                        .clicked()
                    {
                        self.tools.issue_page -= 1;
                    }
                    ui.label(format!("{} / {pages}", self.tools.issue_page + 1));
                    if ui
                        .add_enabled(
                            self.tools.issue_page + 1 < pages,
                            egui::Button::new("下一页"),
                        )
                        .clicked()
                    {
                        self.tools.issue_page += 1;
                    }
                });
            }
            for (path, reason) in h.issues.iter().skip(self.tools.issue_page * 50).take(50) {
                ui.add_space(6.);
                if issue_path(ui, path, self.palette.text).clicked() {
                    let _ = actions::reveal_in_explorer(path);
                }
                ui.label(RichText::new(reason).color(MUTED).size(12.));
            }
        }
        false
    }

    fn data_directory(&mut self, ui: &mut Ui) {
        let dir = crate::storage::directory();
        let default = crate::storage::default_dir();
        let shutting_down = self.is_shutting_down();
        let plugins_busy = self.plugins_busy();
        let Some(action) = storage::show(
            ui,
            &dir,
            &default,
            !shutting_down && !plugins_busy,
            plugins_busy,
        ) else {
            return;
        };
        match action {
            storage::StorageAction::RevealIndexDb => {
                if let Err(e) = actions::reveal_in_explorer(self.coordinator.index_db_path()) {
                    self.set_toast(format!("定位失败：{e}"));
                }
            }
            storage::StorageAction::PickNewDirectory => {
                let owner = self.ensure_hwnd();
                match actions::pick_directory(owner) {
                    Ok(Some(target)) => self.begin_storage_migration(owner, target),
                    Ok(None) => {}
                    Err(err) => self.set_toast(format!("无法迁移：{err}")),
                }
            }
            storage::StorageAction::ReturnToDefault => {
                let owner = self.ensure_hwnd();
                self.begin_storage_migration(owner, default);
            }
        }
    }

    fn begin_storage_migration(&mut self, owner: isize, target: PathBuf) {
        match crate::storage::prepare_move_request(owner, &target, &self.config) {
            Ok(true) => {
                self.request_shutdown(ShutdownRequest::RestartForStorage { target });
            }
            Ok(false) => {}
            Err(err) => self.set_toast(format!("无法迁移：{err}")),
        }
    }

    fn general(&mut self, ui: &mut Ui) -> bool {
        let palette = self.palette;
        if toggle(
            ui,
            palette,
            "开机启动",
            "登录后在系统托盘中运行",
            &mut self.autostart_enabled,
        ) {
            match autostart::set_autostart(self.autostart_enabled) {
                Ok(()) => self.set_toast(if self.autostart_enabled {
                    "已开启开机启动"
                } else {
                    "已关闭开机启动"
                }),
                Err(e) => {
                    self.autostart_enabled = !self.autostart_enabled;
                    self.set_toast(format!("设置开机启动失败：{e}"));
                }
            }
        }
        let plugins_busy = self.plugins_busy();
        let shutting_down = self.is_shutting_down();
        let phase = self.updater.phase();
        if let Some(action) = updates::show(
            ui,
            palette,
            &mut self.config.auto_update,
            &phase,
            plugins_busy,
            shutting_down,
        ) {
            match action {
                updates::UpdateAction::ToggleAutoUpdate(next) => {
                    if let Err(e) = self.config.save() {
                        self.config.auto_update = !next;
                        self.set_toast(format!("保存设置失败：{e}"));
                    } else {
                        self.updater.set_auto_update(next, Instant::now());
                    }
                }
                updates::UpdateAction::CheckNow => {
                    self.updater.check_manual(Instant::now());
                }
                updates::UpdateAction::InstallNow => {
                    self.install_update_manual();
                }
            }
        }
        if toggle(
            ui,
            palette,
            "空搜索推荐",
            "空输入时按 ↓ 展示最多 4 个收藏或常用应用",
            &mut self.config.suggest_apps,
        ) {
            if !self.config.suggest_apps {
                self.show_suggestions = false;
            }
            self.refresh_search();
            if let Err(e) = self.config.save() {
                self.set_toast(format!("保存设置失败：{e}"));
            }
        }
        if let Some((n, p95)) = self.latency.summary() {
            ui.label(RichText::new(format!("本次运行 · 最近 {n} 次搜索首屏 P95  {p95} ms")).size(12.5).color(MUTED))
            .on_hover_text("从输入变更到首个结果或空状态完成布局，含防抖，不含显示器刷新。仅在内存中记录耗时。");
        }
        let mut enabled = self.coordinator.usage().enabled();
        if toggle(
            ui,
            palette,
            "智能排序",
            "根据近期打开次数调整排名",
            &mut enabled,
        ) {
            match self.coordinator.usage().set_enabled(enabled) {
                Ok(()) => {
                    if !enabled {
                        self.tools.clear_history();
                    }
                    self.refresh_search()
                }
                Err(e) => self.set_toast(format!("无法更新排序设置：{e}")),
            }
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("在本机记录路径、应用关键词、次数和时间")
                    .size(12.5)
                    .color(MUTED),
            );
            if ui
                .add(egui::Button::new("清除使用记录").rounding(15.))
                .clicked()
            {
                match self.coordinator.usage().clear() {
                    Ok(()) => {
                        self.refresh_search();
                        self.tools.clear_history();
                        self.set_toast("已清除使用记录");
                    }
                    Err(e) => self.set_toast(format!("清除失败：{e}")),
                }
            }
        });
        ui.add_space(10.);
        self.data_directory(ui);
        ui.add_space(20.);
        let reload = ui
            .add(primary_button(palette, "保存并重新索引", 90.))
            .clicked();
        ui.add_space(10.);
        if ui
            .add_enabled(
                !self.is_shutting_down(),
                egui::Button::new(RichText::new("退出 OmniSearch").color(DANGER))
                    .rounding(15.)
                    .fill(palette.surface),
            )
            .clicked()
        {
            self.request_shutdown(ShutdownRequest::Exit);
        }
        reload
    }
}

fn add_field(ui: &mut Ui, palette: Palette, value: &mut String, hint: &str, label: &str) -> bool {
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 106.).max(100.);
        let (field, _) = ui.allocate_exact_size(vec2(width, 34.), Sense::hover());
        let field = field.shrink(0.75);
        ui.painter().rect_filled(field, 17., palette.surface);
        let text = field.shrink2(vec2(11., 0.));
        let mut child = region(ui, "path_input", text);
        let resp = child.add(
            egui::TextEdit::singleline(value)
                .frame(false)
                .margin(egui::Margin::ZERO)
                .desired_width(text.width())
                .min_size(text.size())
                .vertical_align(egui::Align::Center)
                .font(FontId::proportional(13.))
                .hint_text(RichText::new(hint).color(MUTED)),
        );
        ui.painter().rect_stroke(
            field,
            17.,
            Stroke::new(
                1_f32,
                if resp.has_focus() {
                    palette.accent
                } else {
                    palette.edge
                },
            ),
        );
        ui.add(primary_button(palette, label, 90.)).clicked()
            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
    })
    .inner
}

fn toggle(ui: &mut Ui, palette: Palette, title: &str, detail: &str, value: &mut bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width() - 6., 46.), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        *value = !*value;
    }
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(r, 13., palette.hover);
    }
    let title_rect = p.text(
        r.left_center() + vec2(6., 0.),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.),
        INK,
    );
    let track = Rect::from_center_size(r.right_center() - vec2(26., 0.), vec2(36., 21.));
    let detail_left = (r.left() + 140.).max(title_rect.right() + 14.);
    let detail_right = track.left() - 12.;
    if detail_right > detail_left + 16. {
        line_text(
            p,
            Rect::from_min_max(pos2(detail_left, r.top()), pos2(detail_right, r.bottom())),
            detail,
            FontId::proportional(12.5),
            MUTED,
        );
    }
    p.rect_filled(track, 11., if *value { palette.accent } else { SWITCH_OFF });
    p.circle_filled(
        track.center() + vec2(if *value { 7.5 } else { -7.5 }, 0.),
        7.7,
        Color32::WHITE,
    );
    rule(p, r.left_bottom(), r.right_bottom());
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_long_title_never_overlaps_detail_or_switch() {
        let ctx = egui::Context::default();
        crate::load_chinese_fonts(&ctx);
        let palette = Palette::new(crate::config::default_glow_color());
        let mut enabled = true;
        let title = "智能搜图  ·  Chinese-CLIP";
        let detail = "在本机按画面搜索，如「橘猫」「海边日落」";
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(520., 80.))),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                toggle(ui, palette, title, detail, &mut enabled);
            });
        });

        let mut title_box = None;
        let mut detail_box = None;
        for clipped in &out.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                let text = t.galley.text();
                let rect = Rect::from_min_size(t.pos, t.galley.size());
                if text == title {
                    title_box = Some(rect);
                } else if text.starts_with("在本机按画面搜索") {
                    detail_box = Some(rect);
                }
            }
        }
        let title_box = title_box.expect("title text rendered");
        let detail_box = detail_box.expect("detail text rendered");
        assert!(
            detail_box.left() >= title_box.right() + 12.,
            "detail {:?} overlapped title {:?}",
            detail_box,
            title_box
        );
        // Rightmost switch track starts around width - 6 - 44 = 470
        assert!(
            detail_box.right() <= 470.,
            "detail {:?} overlapped right switch track",
            detail_box
        );
    }

    #[test]
    fn root_counts_loads_async_throttles_bursts_and_invalidates_immediately() {
        let (mut app, ctx, db) = super::super::tests::test_app("root-counts-async");
        let root_a = PathBuf::from(r"D:\MockRootA");
        let root_b = PathBuf::from(r"D:\MockRootB");
        app.config.index_roots = vec![root_a.clone()];

        // Initial sync spawns background count immediately without blocking UI.
        app.root_counts
            .sync(&app.config.index_roots, 1, &app.coordinator, &ctx);
        assert!(app.root_counts.in_flight.is_some());

        let deadline = Instant::now() + Duration::from_secs(2);
        while !app.root_counts.poll() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.root_counts.get(&root_a), Some(0));

        // Bursting a newer revision inside throttle window must NOT spawn another query immediately.
        app.root_counts
            .sync(&app.config.index_roots, 2, &app.coordinator, &ctx);
        assert!(app.root_counts.in_flight.is_none());

        // Directory change invalidates throttle and stale results, refreshing immediately.
        app.config.index_roots.push(root_b.clone());
        app.root_counts.invalidate();
        app.root_counts
            .sync(&app.config.index_roots, 2, &app.coordinator, &ctx);
        assert!(app.root_counts.in_flight.is_some());
        while !app.root_counts.poll() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.root_counts.get(&root_b), Some(0));

        drop(app);
        let _ = std::fs::remove_file(db);
    }
}

fn issue_path(ui: &mut Ui, path: &std::path::Path, color: Color32) -> egui::Response {
    // Truncated egui labels already show the full text on hover.
    ui.add(
        egui::Label::new(RichText::new(path.display().to_string()).color(color))
            .truncate()
            .sense(Sense::click()),
    )
}

#[test]
fn truncated_issue_has_one_tooltip() {
    let ctx = egui::Context::default();
    ctx.style_mut(|style| style.interaction.tooltip_delay = 0.);
    let path = "long-directory/".repeat(6) + "example.txt";
    let mut count = 0;
    for i in 0..5 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640., 400.))),
            time: Some(i as f64),
            events: vec![egui::Event::PointerMoved(pos2(25., 16.))],
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_max_width(170.);
                issue_path(ui, path.as_ref(), INK);
            });
        });
        count = out.shapes.iter().filter(|s| {
            matches!(&s.shape, egui::Shape::Text(t) if !t.galley.elided && t.galley.text() == path)
        }).count();
    }
    assert_eq!(count, 1);
}
