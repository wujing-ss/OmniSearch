//! Update settings view: displays explicit `UpdatePhase` state and forwards user actions.
use super::toggle;
use crate::ui::theme::{Palette, MUTED};
use crate::update::UpdatePhase;
use egui::{RichText, Ui};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpdateAction {
    ToggleAutoUpdate(bool),
    CheckNow,
    InstallNow,
}

pub(super) fn show(
    ui: &mut Ui,
    palette: Palette,
    auto_update: &mut bool,
    phase: &UpdatePhase,
    plugins_busy: bool,
    shutting_down: bool,
) -> Option<UpdateAction> {
    let mut action = None;
    if toggle(
        ui,
        palette,
        "自动更新",
        "启动时及每 24 小时检查，收起后安装",
        auto_update,
    ) {
        action = Some(UpdateAction::ToggleAutoUpdate(*auto_update));
    }

    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("当前版本 v{}", crate::update::VERSION))
                .size(12.5)
                .color(MUTED),
        );
        if phase.is_ready() {
            let enabled = !plugins_busy && !shutting_down;
            if ui
                .add_enabled(enabled, egui::Button::new("立即安装并重启"))
                .clicked()
            {
                action = Some(UpdateAction::InstallNow);
            }
            if plugins_busy {
                ui.label("请等待插件操作完成");
            }
        } else if phase.is_busy() {
            ui.spinner();
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if ui
            .add_enabled(!shutting_down, egui::Button::new("检查并下载更新"))
            .clicked()
        {
            action = Some(UpdateAction::CheckNow);
        }

        let status = phase.display_text();
        if !status.is_empty() {
            ui.label(RichText::new(status).size(12.5).color(palette.text));
        }
        if let Some(percent) = phase.download_percent() {
            ui.add(
                egui::ProgressBar::new(f32::from(percent) / 100.0)
                    .desired_width(150.0)
                    .text(format!("{percent}%")),
            );
        }
    });
    action
}
