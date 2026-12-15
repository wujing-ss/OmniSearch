use crate::engine::fts_index::tokenize_content_query;
use crate::extract::text::decode_text_bytes;
use crate::model::UnifiedHit;
use crate::ui::theme::*;
use egui::{pos2, vec2, Align2, Color32, FontId, Rect, RichText, Sense, TextFormat};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::SystemTime;

const MAX_RAW_PREVIEW_BYTES: usize = 64 * 1024;
enum PreviewData {
    Image {
        texture: egui::TextureHandle,
        lines: Vec<crate::ocr::Line>,
        tokens: Vec<String>,
    },
    Directory {
        path: PathBuf,
        modified: Option<SystemTime>,
    },
    BinaryOrUnavailable {
        path: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
        note: String,
    },
    Text {
        lines: Vec<(usize, String)>,
        target_line: Option<usize>,
        tokens: Vec<String>,
        truncated: bool,
    },
    Error {
        path: PathBuf,
        message: String,
    },
}

type PreviewJob = Box<dyn FnOnce() -> PreviewData + Send>;

// A slow disk can leave one read in progress. Replace the pending job rather
// than filling a queue while the user holds an arrow key.
struct PreviewWorker {
    pending: Arc<Mutex<Option<(u64, PreviewJob)>>>,
    wake: mpsc::SyncSender<()>,
    ready: mpsc::Receiver<(u64, PreviewData)>,
}

impl PreviewWorker {
    fn start(ctx: egui::Context) -> std::io::Result<Self> {
        let (wake, rx) = mpsc::sync_channel(1);
        let (tx, ready) = mpsc::channel();
        let worker = Self {
            pending: Arc::default(),
            wake,
            ready,
        };
        let pending = Arc::clone(&worker.pending);
        std::thread::Builder::new()
            .name("omnisearch-preview".into())
            .spawn(move || {
                let _runtime = crate::ocr::initialize();
                while rx.recv().is_ok() {
                    let job = pending.lock().unwrap().take();
                    if let Some((id, read)) = job {
                        if tx.send((id, read())).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                }
            })?;
        Ok(worker)
    }

    fn request(&self, id: u64, job: PreviewJob) -> bool {
        *self.pending.lock().unwrap() = Some((id, job));
        !matches!(
            self.wake.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    }
}

#[derive(Default)]
pub struct PreviewCache {
    key: Option<(PathBuf, String, usize)>,
    data: Option<PreviewData>,
    generation: u64,
    worker: Option<PreviewWorker>,
}

impl PreviewCache {
    pub fn clear(&mut self) {
        self.key = None;
        self.data = None;
        if let Some(worker) = &self.worker {
            worker.pending.lock().unwrap().take();
            worker.ready.try_iter().for_each(drop);
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        selected: Option<&UnifiedHit>,
        keyword: &str,
        revision: usize,
        palette: Palette,
        get_body: impl FnOnce(&Path) -> (Option<String>, Vec<crate::ocr::Line>) + Send + 'static,
    ) -> bool {
        let Some(hit) = selected else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("选中一个文件即可预览").size(14.).color(MUTED));
            });
            return false;
        };

        let path = hit.path();
        let keyword = keyword.trim();
        let new_selection = !self
            .key
            .as_ref()
            .is_some_and(|(p, q, _)| p == path && q == keyword);
        if new_selection {
            self.data = None;
        }
        let mut changed = false;
        if let Some(worker) = &self.worker {
            for (id, data) in worker.ready.try_iter() {
                if !new_selection && id == self.generation {
                    changed = self.data.is_none();
                    self.data = Some(data);
                }
            }
        }
        if new_selection
            || (self.data.is_some() && self.key.as_ref().is_some_and(|(_, _, r)| *r != revision))
        {
            if self.worker.is_none() {
                self.worker = PreviewWorker::start(ui.ctx().clone()).ok();
            }
            self.generation += 1;
            self.key = Some((path.clone(), keyword.to_owned(), revision));
            let file = path.clone();
            let query = keyword.to_owned();
            let is_dir = hit.is_dir();
            let ctx = ui.ctx().clone();
            let job = Box::new(move || {
                let (body, lines) = if is_dir {
                    (None, vec![])
                } else {
                    get_body(&file)
                };
                if !is_dir
                    && crate::ocr::FORMATS.contains(&crate::engine::path_extension(&file).as_str())
                {
                    return match crate::ocr::pixels(&file, 1024) {
                        Ok(pixels) => PreviewData::Image {
                            texture: ctx.load_texture(
                                "picture",
                                egui::ColorImage::from_rgba_unmultiplied(
                                    [pixels.width, pixels.height],
                                    &pixels.rgba,
                                ),
                                egui::TextureOptions::LINEAR,
                            ),
                            lines,
                            tokens: tokenize_content_query(&query)
                                .iter()
                                .map(|s| s.to_lowercase())
                                .collect(),
                        },
                        Err(e) => PreviewData::Error {
                            path: file,
                            message: e.to_string(),
                        },
                    };
                }
                load_preview(&file, &query, body.as_deref())
            });
            if !self
                .worker
                .as_ref()
                .is_some_and(|w| w.request(self.generation, job))
            {
                self.worker = None;
                self.data = Some(PreviewData::Error {
                    path: path.clone(),
                    message: "无法启动预览线程".into(),
                });
            }
        }
        let mut request_lock_scope = false;
        let Some(data) = &self.data else {
            ui.label(RichText::new("正在读取预览…").size(13.).color(MUTED));
            return false;
        };
        let (header, resp) =
            ui.allocate_exact_size(vec2(ui.available_width(), 39.), Sense::hover());
        let title_end = if let PreviewData::Text {
            target_line: Some(n),
            ..
        } = data
        {
            let pill =
                Rect::from_center_size(header.right_center() - vec2(47., 5.), vec2(94., 23.));
            badge(
                ui.painter(),
                pill,
                12.,
                palette.selected,
                &format!("命中第 {n} 行"),
                FontId::proportional(12.),
                palette.text,
            );
            pill.left() - 10.
        } else {
            header.right()
        };
        let icon = if hit.is_dir() {
            Glyph::Folder
        } else {
            Glyph::Document
        };
        glyph(
            ui.painter(),
            header.left_center() + vec2(10., -5.),
            icon,
            palette.accent,
        );
        line_text(
            ui.painter(),
            Rect::from_min_max(
                header.min + vec2(28., 0.),
                pos2(title_end, header.bottom() - 10.),
            ),
            hit.name(),
            bold(15.),
            INK,
        );
        rule(ui.painter(), header.left_bottom(), header.right_bottom());
        resp.on_hover_text(path.display().to_string());
        ui.add_space(5.);

        let mut area = egui::ScrollArea::vertical()
            .id_salt("preview_text")
            .auto_shrink([false, false]);
        if changed {
            area = area.vertical_scroll_offset(0.);
        }
        area.show(ui, |ui| {
            ui.style_mut().interaction.selectable_labels = true;
            match data {
                PreviewData::Image {
                    texture,
                    lines,
                    tokens,
                } => {
                    let size = texture.size_vec2();
                    let scale = (ui.available_width() / size.x).min(240. / size.y).min(1.);
                    let (r, _) = ui.allocate_exact_size(size * scale, Sense::hover());
                    paint_image(ui.painter(), texture.id(), r);
                    for line in lines {
                        if tokens.iter().any(|t| line.text.to_lowercase().contains(t)) {
                            let [l, t, x, y] = line.bounds;
                            let rect = Rect::from_min_max(
                                r.min + vec2(l, t) * r.size(),
                                r.min + vec2(x, y) * r.size(),
                            );
                            ui.painter().rect(
                                rect.expand(1.),
                                2.,
                                palette.accent.gamma_multiply(0.15),
                                egui::Stroke::new(1.5_f32, palette.accent),
                            );
                        }
                    }
                    ui.add_space(8.);
                    if lines.is_empty() {
                        ui.label(RichText::new("暂无识别文字").color(MUTED));
                    } else {
                        ui.label(
                            RichText::new("图中文字")
                                .font(bold(13.))
                                .color(palette.text),
                        );
                        for line in lines {
                            let mut job = egui::text::LayoutJob::default();
                            append_keyword_highlighted(
                                &mut job,
                                &line.text,
                                tokens,
                                FontId::proportional(13.),
                                INK,
                                palette,
                            );
                            ui.label(job);
                        }
                    }
                }
                PreviewData::Directory { path, modified } => {
                    show_metadata(ui, path, *modified);
                    ui.add_space(12.);
                    request_lock_scope = ui
                        .add(primary_button(palette, "在此目录搜索    Tab", 150.))
                        .clicked();
                }
                PreviewData::BinaryOrUnavailable {
                    path,
                    size,
                    modified,
                    note,
                } => {
                    show_metadata(ui, path, *modified);
                    ui.label(
                        RichText::new(format!("文件大小    {}", format_bytes(*size)))
                            .color(SECONDARY),
                    );
                    ui.add_space(12.);
                    ui.label(RichText::new(note).size(13.).color(MUTED));
                }
                PreviewData::Error { path, message } => {
                    ui.label(RichText::new("无法预览").size(14.).color(DANGER));
                    ui.label(RichText::new(path.display().to_string()).color(SECONDARY));
                    ui.label(RichText::new(message).size(13.).color(MUTED));
                }
                PreviewData::Text {
                    lines,
                    target_line,
                    tokens,
                    truncated,
                } => {
                    ui.spacing_mut().item_spacing.y = 4.;
                    let digits = lines.last().map_or(1, |(n, _)| n.to_string().len());
                    let gutter = digits.max(2) as f32 * 8. + 16.;
                    for (n, text) in lines {
                        let target = *target_line == Some(*n);
                        let mut job = egui::text::LayoutJob::default();
                        append_keyword_highlighted(
                            &mut job,
                            text,
                            tokens,
                            FontId::proportional(14.),
                            if target { INK } else { SECONDARY },
                            palette,
                        );
                        for section in &mut job.sections {
                            section.format.line_height = Some(21.);
                        }
                        let response = ui
                            .horizontal_top(|ui| {
                                let start = ui.cursor().min;
                                let p = ui.painter();
                                p.text(
                                    start + vec2(gutter - 15., 10.5),
                                    Align2::RIGHT_CENTER,
                                    n.to_string(),
                                    FontId::monospace(11.5),
                                    if target { palette.text } else { MUTED },
                                );
                                if target {
                                    p.rect_filled(
                                        Rect::from_min_size(
                                            start + vec2(gutter - 9., 3.),
                                            vec2(2., 15.),
                                        ),
                                        1.,
                                        palette.accent,
                                    );
                                }
                                ui.add_space(gutter);
                                if text.is_empty() {
                                    ui.allocate_space(vec2(1., 14.));
                                } else {
                                    ui.add(egui::Label::new(job).wrap());
                                }
                            })
                            .response;
                        if target && changed {
                            ui.scroll_to_rect(
                                Rect::from_min_size(response.rect.min, vec2(1., 21.)),
                                Some(egui::Align::Center),
                            );
                        }
                    }
                    if *truncated {
                        ui.add_space(8.);
                        ui.label(RichText::new("仅显示部分正文").size(12.).color(MUTED));
                    }
                }
            }
        });
        request_lock_scope
    }
}

fn show_metadata(ui: &mut egui::Ui, path: &Path, modified: Option<SystemTime>) {
    ui.label(
        RichText::new(path.display().to_string())
            .size(14.)
            .color(INK),
    );
    if let Some(m) = modified {
        ui.label(RichText::new(format!("上次修改    {}", format_system_time(m))).color(SECONDARY));
    }
}

fn append_keyword_highlighted(
    job: &mut egui::text::LayoutJob,
    line: &str,
    tokens: &[String],
    font_id: FontId,
    base_color: Color32,
    palette: Palette,
) {
    let base_fmt = TextFormat {
        font_id: font_id.clone(),
        color: base_color,
        ..Default::default()
    };
    if tokens.is_empty() {
        job.append(line, 0.0, base_fmt);
        return;
    }

    let hl_fmt = TextFormat {
        font_id,
        color: palette.matched,
        background: palette.highlight,
        ..Default::default()
    };
    let line_lower = line.to_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for tok in tokens {
        let mut pos = 0usize;
        while let Some(rel) = line_lower[pos..].find(tok.as_str()) {
            let start = pos + rel;
            let end = start + tok.len();
            if line.is_char_boundary(start) && line.is_char_boundary(end) {
                ranges.push((start, end));
            }
            pos = end.max(pos + 1);
        }
    }
    ranges.sort_by_key(|r| (r.0, std::cmp::Reverse(r.1)));

    let mut cursor = 0usize;
    for (start, end) in ranges {
        if start < cursor {
            continue;
        }
        if start > cursor {
            job.append(&line[cursor..start], 0.0, base_fmt.clone());
        }
        job.append(&line[start..end], 0.0, hl_fmt.clone());
        cursor = end;
    }

    if cursor < line.len() {
        job.append(&line[cursor..], 0.0, base_fmt);
    }
}

fn load_preview(path: &Path, keyword: &str, cached_body: Option<&str>) -> PreviewData {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            return PreviewData::Error {
                path: path.to_path_buf(),
                message: format!("读取元信息失败: {e}"),
            };
        }
    };

    if meta.is_dir() {
        return PreviewData::Directory {
            path: path.to_path_buf(),
            modified: meta.modified().ok(),
        };
    }

    if let Some(body) = cached_body {
        return slice_text_for_preview(body, keyword);
    }

    let ext = crate::engine::path_extension(path);
    if matches!(
        ext.as_str(),
        "docx" | "xlsx" | "xlsm" | "pptx" | "pdf" | "doc" | "xls" | "ppt"
    ) {
        let note = match ext.as_str() {
            "doc" | "xls" | "ppt" => {
                "旧版二进制 Office 格式 (.doc/.xls/.ppt) 暂不支持正文预览，按 Enter 可用默认程序打开。"
            }
            _ => "正文尚未入库或文件已加密/为纯扫描件，按 Enter 可直接打开文件。",
        };
        return PreviewData::BinaryOrUnavailable {
            path: path.to_path_buf(),
            size: meta.len(),
            modified: meta.modified().ok(),
            note: note.to_string(),
        };
    }

    let Ok(mut file) = File::open(path) else {
        return PreviewData::Error {
            path: path.to_path_buf(),
            message: "无法打开文件".to_string(),
        };
    };
    let mut bytes = Vec::new();
    if file
        .by_ref()
        .take(MAX_RAW_PREVIEW_BYTES as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return PreviewData::Error {
            path: path.to_path_buf(),
            message: "读取文件失败".to_string(),
        };
    }

    match decode_text_bytes(&bytes, 60_000) {
        Ok(text) => slice_text_for_preview(&text, keyword),
        Err(_) => PreviewData::BinaryOrUnavailable {
            path: path.to_path_buf(),
            size: meta.len(),
            modified: meta.modified().ok(),
            note: "二进制或非文本文件，已跳过文本预览。".to_string(),
        },
    }
}

fn slice_text_for_preview(full_text: &str, keyword: &str) -> PreviewData {
    let tokens: Vec<String> = tokenize_content_query(keyword)
        .into_iter()
        .map(|t| t.to_lowercase())
        .filter(|t| t.chars().count() >= 2)
        .collect();
    let mut first_any = None;
    let mut target_idx = None;
    if !tokens.is_empty() {
        for (i, line) in full_text.lines().enumerate() {
            let low = line.to_lowercase();
            if tokens.iter().all(|t| low.contains(t)) {
                target_idx = Some(i);
                break;
            }
            if first_any.is_none() && tokens.iter().any(|t| low.contains(t)) {
                first_any = Some(i);
            }
        }
        target_idx = target_idx.or(first_any);
    }
    let start = target_idx.unwrap_or(0).saturating_sub(25);
    let end = target_idx.map_or(120, |i| i + 35);
    let mut truncated = start > 0;
    let mut lines = Vec::new();
    for (i, text) in full_text.lines().enumerate().skip(start) {
        if i == end {
            truncated = true;
            break;
        }
        // Bound layout and highlight work on minified files. Keep the hit in view.
        const MAX_LINE: usize = 1536;
        let text = if text.len() > MAX_LINE {
            truncated = true;
            let at = if Some(i) == target_idx {
                let low = text.to_lowercase();
                tokens.iter().filter_map(|t| low.find(t)).min().unwrap_or(0)
            } else {
                0
            };
            let left = text
                .floor_char_boundary(at.saturating_sub(MAX_LINE / 3).min(text.len() - MAX_LINE));
            let right = text.floor_char_boundary(left + MAX_LINE);
            format!(
                "{}{}{}",
                if left > 0 { "…" } else { "" },
                &text[left..right],
                if right < text.len() { "…" } else { "" }
            )
        } else {
            text.to_owned()
        };
        lines.push((i + 1, text));
    }
    PreviewData::Text {
        lines,
        target_line: target_idx.map(|i| i + 1),
        tokens,
        truncated,
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB ({} B)", b / GB, bytes)
    } else if b >= MB {
        format!("{:.2} MB ({} B)", b / MB, bytes)
    } else if b >= KB {
        format!("{:.1} KB ({} B)", b / KB, bytes)
    } else {
        format!("{bytes} B")
    }
}

fn format_system_time(st: SystemTime) -> String {
    match st.elapsed().map(|age| age.as_secs()) {
        Ok(0..=59) => "刚刚".into(),
        Ok(t @ 60..=3599) => format!("{} 分钟前", t / 60),
        Ok(t @ 3600..=86399) => format!("{} 小时前", t / 3600),
        Ok(t) => format!("{} 天前", t / 86400),
        Err(_) => "未知".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_preview_is_replaced_while_reader_is_busy() {
        let worker = PreviewWorker::start(egui::Context::default()).unwrap();
        let (started, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let timeout = std::time::Duration::from_secs(5);
        assert!(worker.request(
            1,
            Box::new(move || {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                slice_text_for_preview("first", "")
            })
        ));
        waiting.recv_timeout(timeout).unwrap();
        assert!(worker.request(2, Box::new(|| panic!("obsolete request"))));
        assert!(worker.request(3, Box::new(|| slice_text_for_preview("last", ""))));
        release.send(()).unwrap();
        assert_eq!(worker.ready.recv_timeout(timeout).unwrap().0, 1);
        assert_eq!(worker.ready.recv_timeout(timeout).unwrap().0, 3);
    }

    #[test]
    fn long_line_keeps_match_and_line_number() {
        let text = format!("第一行\n{}年度预算表", "测".repeat(20000));
        let PreviewData::Text {
            lines,
            target_line,
            truncated,
            ..
        } = slice_text_for_preview(&text, "预算")
        else {
            panic!()
        };
        assert!(truncated);
        assert_eq!(target_line, Some(2));
        assert!(lines[1].1.ends_with("年度预算表"));
        assert!(lines[1].1.len() < 1600);
    }

    #[test]
    fn preview_reuses_body_until_index_changes() {
        let ctx = egui::Context::default();
        crate::load_chinese_fonts(&ctx);
        let hit = UnifiedHit::Filename {
            name: "Cargo.toml".into(),
            path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
            ext: "toml".into(),
            is_dir: false,
            score: 1,
            content_snippet: None,
        };
        let mut cache = PreviewCache::default();
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reads = Arc::new(AtomicUsize::new(0));
        for revision in [1, 1, 2, 2] {
            let expected = format!("预算第{revision}版");
            let start = std::time::Instant::now();
            loop {
                let _ = ctx.run(Default::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let reads = Arc::clone(&reads);
                        cache.show(
                            ui,
                            Some(&hit),
                            "预算",
                            revision,
                            Palette::new(crate::config::default_glow_color()),
                            move |_| {
                                reads.fetch_add(1, Ordering::SeqCst);
                                (Some(format!("预算第{revision}版")), vec![])
                            },
                        );
                    });
                });
                if matches!(&cache.data,Some(PreviewData::Text{lines,..}) if lines[0].1 == expected)
                {
                    break;
                }
                assert!(start.elapsed().as_secs() < 5, "preview timeout");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        let Some(PreviewData::Text { lines, .. }) = cache.data else {
            panic!("expected preview text");
        };
        assert_eq!(lines[0].1, "预算第2版");
    }
}
