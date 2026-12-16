//! Storage directory settings view: displays active path and emits user intents only.
use crate::ui::theme::{bold, INK, MUTED};
use egui::{RichText, Ui};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StorageAction {
    RevealIndexDb,
    PickNewDirectory,
    ReturnToDefault,
}

pub(super) fn show(
    ui: &mut Ui,
    current_dir: &Path,
    default_dir: &Path,
    can_move: bool,
    plugins_busy: bool,
) -> Option<StorageAction> {
    let mut action = None;
    ui.label(RichText::new("数据目录").font(bold(14.)).color(INK));
    ui.add(egui::Label::new(current_dir.display().to_string()).truncate());
    ui.label(
        RichText::new("存放索引、配置、使用记录和图片向量库。更改后将重启并迁移现有数据。")
            .size(12.)
            .color(MUTED),
    );
    ui.horizontal_wrapped(|ui| {
        if ui.button("定位索引数据库").clicked() {
            action = Some(StorageAction::RevealIndexDb);
        }
        if ui
            .add_enabled(can_move, egui::Button::new("选择新目录…"))
            .clicked()
        {
            action = Some(StorageAction::PickNewDirectory);
        } else if !crate::storage::paths_equivalent(current_dir, default_dir)
            && ui
                .add_enabled(can_move, egui::Button::new("迁回默认目录"))
                .clicked()
        {
            action = Some(StorageAction::ReturnToDefault);
        }
        if plugins_busy {
            ui.label(
                RichText::new("请等待插件操作完成后再迁移")
                    .size(12.)
                    .color(MUTED),
            );
        }
    });
    action
}
