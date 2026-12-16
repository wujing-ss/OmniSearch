use super::*;
use crate::plugins::manager::PluginManager;
use crate::plugins::status::PluginId;

#[derive(Default)]
pub(in crate::ui::app) struct ImageSearchPlugin {
    directory: String,
    confirm_remove: bool,
    manager: PluginManager,
}

impl ImageSearchPlugin {
    pub(in crate::ui::app) fn installing(&mut self) -> bool {
        [PluginId::RapidOcr, PluginId::ChineseClip]
            .into_iter()
            .any(|id| {
                self.manager.poll(id);
                self.manager.is_busy(id)
            })
    }

    pub(in crate::ui::app) fn start_install_if_allowed<F>(
        &mut self,
        id: PluginId,
        shutting_down: bool,
        task: F,
    ) -> bool
    where
        F: FnOnce(crate::plugins::status::StatusTracker) -> anyhow::Result<()> + Send + 'static,
    {
        if shutting_down {
            return false;
        }
        self.manager.start_install(id, task)
    }

    pub(in crate::ui::app) fn start_uninstall_if_allowed<F>(
        &mut self,
        id: PluginId,
        shutting_down: bool,
        task: F,
    ) -> bool
    where
        F: FnOnce() -> anyhow::Result<()> + Send + 'static,
    {
        if shutting_down {
            return false;
        }
        self.manager.start_uninstall(id, task)
    }

    fn uninstall(&mut self, ui: &mut Ui, shutting_down: bool) -> bool {
        if shutting_down || self.manager.is_busy(PluginId::RapidOcr) {
            self.confirm_remove = false;
            return false;
        }
        if !self.confirm_remove {
            if ui.button("卸载 RapidOCR…").clicked() {
                self.confirm_remove = true;
            }
            return false;
        }
        ui.label("将独立 Python 环境和模型移至回收站，保留图片和目录配置。");
        if ui.button("确认移至回收站").clicked() {
            self.confirm_remove = false;
            return self.start_uninstall_if_allowed(
                PluginId::RapidOcr,
                shutting_down,
                crate::ocr::uninstall_rapid,
            );
        }
        if ui.button("取消").clicked() {
            self.confirm_remove = false;
        }
        false
    }
}

impl OmniSearchApp {
    fn semantic_settings(&mut self, ui: &mut Ui) {
        use crate::clip;
        let shutting_down = self.is_shutting_down();
        let plugin = &mut self.image_search;
        plugin.manager.refresh(
            PluginId::ChineseClip,
            self.config.content_types.ocr && self.config.clip_enabled,
            self.coordinator.clip().lifecycle_state(),
            clip::ready,
        );
        if plugin.manager.is_busy(PluginId::ChineseClip) {
            ui.label("正在下载并校验 Chinese-CLIP，请保持程序运行…");
            ui.ctx().request_repaint_after(Duration::from_millis(600));
        } else if !plugin.manager.is_installed(PluginId::ChineseClip) {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("智能搜图").font(bold(14.)).color(INK));
                if ui
                    .add_enabled(
                        !shutting_down,
                        egui::Button::new("下载 Chinese-CLIP  ·  约 790 MB"),
                    )
                    .clicked()
                    && plugin.start_install_if_allowed(PluginId::ChineseClip, shutting_down, |t| {
                        crate::plugins::chinese_clip::install_with_tracker(Some(&t))
                    })
                {
                    ui.ctx().request_repaint();
                }
            });
            ui.label(
                RichText::new("按画面搜索猫咪、汽车、日落等。需要 Python 3.12 x64 和 py 启动器。")
                    .size(12.)
                    .color(MUTED),
            );
        } else {
            let changed = toggle(
                ui,
                self.palette,
                "智能搜图  ·  Chinese-CLIP",
                "在本机按画面搜索，如「橘猫」「海边日落」",
                &mut self.config.clip_enabled,
            );
            if changed {
                if let Err(e) = self.config.save() {
                    self.config.clip_enabled = !self.config.clip_enabled;
                    self.set_toast(format!("保存失败：{e}"));
                } else {
                    self.coordinator.clip().configure(
                        &self.config,
                        self.coordinator.index_db_path(),
                        ui.ctx(),
                    );
                    self.refresh_search();
                }
            }
            if self.config.clip_enabled {
                let s = self.coordinator.clip().status();
                let note = if self.config.content_types.ocr_dirs.is_empty() {
                    "请在下方添加识别目录".into()
                } else {
                    format!(
                        "画面索引  ·  已收录 {} / {} 张  ·  跳过 {} 张",
                        s.total.saturating_sub(s.pending + s.failed),
                        s.total,
                        s.failed
                    )
                };
                ui.label(RichText::new(note).size(12.5).color(self.palette.text));
                ui.label(
                    RichText::new("共用下方目录，画面索引独立于文字识别。关闭后保留本地缓存。")
                        .color(MUTED)
                        .size(12.),
                );
            }
        }
        if let Some(e) = self.image_search.manager.error(PluginId::ChineseClip) {
            ui.label(RichText::new(e).color(DANGER));
        }
    }

    pub(super) fn plugins(&mut self, ui: &mut Ui) -> bool {
        let palette = self.palette;
        let owner = self.ensure_hwnd();
        let shutting_down = self.is_shutting_down();
        let types = &mut self.config.content_types;
        use crate::ocr::{self, Backend};
        self.image_search.manager.refresh(
            PluginId::RapidOcr,
            types.ocr && types.ocr_backend == Backend::Rapid,
            self.coordinator.rapid_state(),
            ocr::rapid_ready,
        );
        let rapid_ready = self.image_search.manager.is_installed(PluginId::RapidOcr);
        let mut changed = toggle(
            ui,
            palette,
            "图片检索",
            "按文件名、文字或画面查找图片",
            &mut types.ocr,
        );
        if !types.ocr {
            if rapid_ready
                && self.image_search.uninstall(ui, shutting_down)
                && types.ocr_backend == Backend::Rapid
            {
                types.ocr_backend = Backend::Windows;
                changed = true;
            }
            if let Some(e) = self.image_search.manager.error(PluginId::RapidOcr) {
                ui.label(RichText::new(e).color(DANGER));
            }
            if changed {
                self.deactivate_image_search();
            }
            ui.add_space(12.);
            ui.label(
                RichText::new("未启用时隐藏「图片」标签，仍可通过文件名查找图片。")
                    .size(12.5)
                    .color(MUTED),
            );
            if self.image_search.manager.is_busy(PluginId::RapidOcr) {
                ui.label("RapidOCR 操作仍在后台进行");
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            }
            return changed;
        }
        ui.add_space(8.);
        self.semantic_settings(ui);
        ui.add_space(8.);
        let types = &mut self.config.content_types;
        let ready = rapid_ready;
        let before = types.ocr_backend.clone();
        ui.horizontal(|ui| {
            ui.label(RichText::new("识别引擎").font(bold(14.)).color(INK));
            ui.add_space(12.);
            ui.selectable_value(&mut types.ocr_backend, Backend::Windows, "Windows");
            let busy = self.image_search.manager.is_busy(PluginId::RapidOcr);
            ui.add_enabled_ui(ready && !busy, |ui| {
                ui.selectable_value(&mut types.ocr_backend, Backend::Rapid, "RapidOCR");
            });
            if busy {
                ui.spinner();
                ui.label("正在处理插件…");
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            } else if !ready
                && ui
                    .add_enabled(!shutting_down, egui::Button::new("下载 · 110 MB"))
                    .clicked()
            {
                self.image_search.start_install_if_allowed(
                    PluginId::RapidOcr,
                    shutting_down,
                    |t| {
                        let dir = crate::plugins::rapid_ocr::root()?;
                        crate::plugins::rapid_ocr::install_with_tracker(&dir, Some(&t))
                    },
                );
            }
        });
        ui.collapsing("管理本地插件", |ui| {
            ui.label(
                RichText::new(
                    "仅添加可信的 OCR 程序。启用后程序将收到图片路径，并以你的权限运行。",
                )
                .size(12.)
                .color(MUTED),
            );
            if ui.button("添加 OCR 插件…").clicked() {
                match actions::pick(owner, false) {
                    Ok(Some(p))
                        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                            && p.is_absolute()
                            && Some(&p) != std::env::current_exe().ok().as_ref() =>
                    {
                        if !self.config.ocr_plugins.contains(&p) {
                            self.config.ocr_plugins.push(p);
                            changed = true;
                        }
                    }
                    Ok(None) => {}
                    _ => self.toast = Some(("请选择兼容的插件 exe".into(), Instant::now())),
                }
            }
            for path in self.config.ocr_plugins.clone() {
                ui.horizontal(|ui| {
                    let backend = Backend::External(path.clone());
                    let label = path.file_name().unwrap_or_default().to_string_lossy();
                    ui.selectable_value(&mut types.ocr_backend, backend.clone(), label.as_ref())
                        .on_hover_text(path.display().to_string());
                    if ui.button("移除").clicked() {
                        if types.ocr_backend == backend {
                            types.ocr_backend = Backend::Windows;
                        }
                        self.config.ocr_plugins.retain(|p| p != &path);
                        changed = true;
                    }
                });
            }
            if ready && types.ocr_backend != Backend::Rapid {
                self.image_search.uninstall(ui, shutting_down);
            }
        });
        let hint = if ready {
            "切换后将重新识别所选目录中的图片。"
        } else {
            "RapidOCR 需要 Python 3.12 x64。下载后点击引擎名称切换。"
        };
        ui.label(RichText::new(hint).size(12.).color(MUTED));
        if let Some(e) = self.image_search.manager.error(PluginId::RapidOcr) {
            ui.label(RichText::new(e).color(DANGER));
        }
        changed |= before != types.ocr_backend;
        changed |= toggle(
            ui,
            palette,
            "仅空闲时识别文字",
            "停止操作 15 秒后开始",
            &mut types.ocr_idle,
        );
        ui.add_space(5.);
        self.index_speed(ui, true);
        let types = &mut self.config.content_types;
        ui.label(RichText::new("识别目录").font(bold(14.)).color(INK));
        ui.label(
            RichText::new("选择索引范围内的目录，排除规则仍然生效。")
                .size(12.)
                .color(MUTED),
        );
        let empty = self.image_search.directory.trim().is_empty();
        if add_field(
            ui,
            palette,
            &mut self.image_search.directory,
            "粘贴路径，或点击右侧选择",
            if empty {
                "选择目录"
            } else {
                "添加目录"
            },
        ) {
            if empty {
                match actions::pick_directory(owner) {
                    Ok(Some(dir)) => self.image_search.directory = dir.display().to_string(),
                    Ok(None) => return changed,
                    Err(e) => {
                        self.toast = Some((format!("无法选择目录：{e}"), Instant::now()));
                        return changed;
                    }
                }
            }
            let input = PathBuf::from(self.image_search.directory.trim().trim_matches('"'));
            let path = std::fs::canonicalize(&input)
                .ok()
                .and_then(|p| p.to_str()?.strip_prefix(r"\\?\").map(PathBuf::from))
                .unwrap_or(input);
            let allowed =
                path.is_absolute()
                    && self.config.index_roots.iter().any(|r| {
                        path.strip_prefix(r).is_ok_and(|s| {
                            s.components().all(|c| {
                                !self.config.exclude_dirs.iter().any(|d| {
                                    d.eq_ignore_ascii_case(&c.as_os_str().to_string_lossy())
                                })
                            })
                        })
                    });
            if !allowed
                || !path.is_dir()
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                self.toast = Some((
                    "请选择索引范围内未被排除的有效目录".to_string(),
                    Instant::now(),
                ));
            } else if !types.ocr_dirs.contains(&path) {
                types.ocr_dirs.push(path);
                self.image_search.directory.clear();
                changed = true;
            } else {
                self.toast = Some(("此目录已添加".into(), Instant::now()));
            }
        }
        let mut remove = None;
        for (i, dir) in types.ocr_dirs.iter().enumerate() {
            let (row, _) =
                ui.allocate_exact_size(vec2(ui.available_width() - 6., 31.), Sense::hover());
            line_text(
                ui.painter(),
                row.with_max_x(row.right() - 38.),
                &dir.display().to_string(),
                FontId::proportional(13.),
                SECONDARY,
            );
            if action(
                ui,
                &format!("ocr-remove-{i}"),
                Rect::from_center_size(row.right_center() - vec2(16., 0.), Vec2::splat(28.)),
                Glyph::Close,
                "移除识别目录",
                false,
            )
            .clicked()
            {
                remove = Some(i);
            }
        }
        if let Some(i) = remove {
            types.ocr_dirs.remove(i);
            changed = true;
        }
        if types.ocr_dirs.is_empty() {
            ui.label(
                RichText::new("添加目录后，即可在「图片」中检索。")
                    .size(12.)
                    .color(MUTED),
            );
        } else {
            let (done, pending, paused, err) = self.coordinator.ocr_status();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("本轮已处理 {done} 张 · 待处理 {pending} 张"))
                        .color(palette.text),
                );
                if ui
                    .button(if paused { "继续 OCR" } else { "暂停 OCR" })
                    .clicked()
                {
                    self.coordinator.pause_ocr(!paused);
                }
            });
            if let Some(e) = err
                .filter(|e| self.image_search.manager.error(PluginId::RapidOcr).as_ref() != Some(e))
            {
                ui.label(RichText::new(e).color(DANGER));
            }
            if pending > 0 {
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_operations_are_blocked_during_shutdown() {
        let mut plugin = ImageSearchPlugin::default();
        assert!(!plugin.start_install_if_allowed(PluginId::RapidOcr, true, |_| Ok(())));
        assert!(!plugin.start_install_if_allowed(PluginId::ChineseClip, true, |_| Ok(())));
        assert!(!plugin.start_uninstall_if_allowed(PluginId::RapidOcr, true, || Ok(())));
        assert!(!plugin.installing());
    }
}
