use crate::config::AppConfig;
use crate::engine::coordinator::Coordinator;
use crate::engine::query_parser::{
    deactivate_image_query, parse_mode, query_mode, should_suggest_apps,
};
use crate::engine::search_session::SearchSession;
use crate::lifecycle::{
    resolve_shutdown_outcome, spawn_shutdown_task, AppLifecycle, LifecycleResolution,
    ShutdownJobOutcome, ShutdownKind, ShutdownRejection, ShutdownRequest, SingleInstanceSlot,
};
use crate::model::{QueryIntent, SearchEvent, UnifiedHit};
use crate::platform::hotkey::HotkeyHandle;
use crate::platform::renderer::BackgroundTick;
use crate::platform::shell_icon::icon_key_for_hit;
use crate::platform::tray::{TrayCommand, TrayHandle};
use crate::platform::{actions, autostart, window as platform_window};
use crate::ui::icon_cache::IconTextureCache;
use crate::ui::preview::PreviewCache;
use crate::ui::theme::*;
use egui::{
    pos2, vec2, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Shadow, TextFormat, Vec2,
};
use std::collections::VecDeque;

mod events;
mod results;
mod search_bar;
mod settings;
mod shortcuts;
mod state;
mod window;

use search_bar::search_tabs;
use state::{
    SearchLatency, WindowState, CARD_ROUNDING, FOOTER_HEIGHT, HEADER_HEIGHT, RESULTS_BOTTOM,
    RESULTS_TOP, SEARCH_INPUT_ID, SEARCH_TOP, SHADOW_PAD,
};
pub use state::{BAR_WIDTH, COMPACT_HEIGHT, EXPANDED_HEIGHT, PREVIEW_BAR_WIDTH};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct OmniSearchApp {
    latency: SearchLatency,
    config: AppConfig,
    coordinator: Arc<Coordinator>,
    search_tx: Sender<SearchEvent>,
    search_rx: Receiver<SearchEvent>,
    hotkey_rx: Receiver<()>,
    tray_rx: Receiver<TrayCommand>,
    pending_tray: VecDeque<TrayCommand>,
    hotkey_handle: HotkeyHandle,
    tray_handle: TrayHandle,
    instance_slot: SingleInstanceSlot,
    app_hwnd: Arc<AtomicIsize>,
    is_visible_shared: Arc<AtomicBool>,
    ctx: egui::Context,
    lifecycle: AppLifecycle,
    shutdown_job: Option<std::thread::JoinHandle<ShutdownJobOutcome>>,
    autostart_enabled: bool,
    updater: crate::update::Updater,

    tools: shortcuts::Tools,
    filter_override: QueryIntent,
    apps: crate::engine::apps::Catalog,
    query_text: String,
    locked_scope: Option<PathBuf>,
    show_suggestions: bool,

    search: SearchSession,
    window: WindowState,

    show_preview: bool,
    preview_cache: PreviewCache,
    logo: egui::TextureHandle,
    palette: Palette,
    liquid: crate::ui::liquid::Liquid,
    appearance: settings::Appearance,
    settings_page: settings::Page,
    scroll_to_selection: bool,
    icon_cache: IconTextureCache,
    show_settings: bool,
    root_counts: settings::RootCountsState,
    new_root_input: String,
    image_search: settings::ImageSearchPlugin,
    new_exclude_input: String,
    toast: Option<(String, Instant)>,
}

impl OmniSearchApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: AppConfig,
        coordinator: Arc<Coordinator>,
        search_tx: Sender<SearchEvent>,
        search_rx: Receiver<SearchEvent>,
        hotkey_rx: Receiver<()>,
        tray_rx: Receiver<TrayCommand>,
        hotkey_handle: HotkeyHandle,
        tray_handle: TrayHandle,
        instance_slot: SingleInstanceSlot,
        app_hwnd: Arc<AtomicIsize>,
        is_visible_shared: Arc<AtomicBool>,
        start_hidden: bool,
        ctx: egui::Context,
    ) -> Self {
        let palette = Palette::new(config.glow_color);
        apply(&ctx, palette);
        let last_saved_pos = config.window_pos;
        let mut apps = crate::engine::apps::Catalog::default();
        apps.refresh(&ctx, &config);
        Self {
            latency: Default::default(),
            apps,
            appearance: settings::Appearance::new(config.glow_color),
            config,
            coordinator,
            search_tx,
            search_rx,
            hotkey_rx,
            tray_rx,
            pending_tray: VecDeque::new(),
            hotkey_handle,
            tray_handle,
            instance_slot,
            app_hwnd,
            is_visible_shared,
            ctx: ctx.clone(),
            lifecycle: AppLifecycle::default(),
            shutdown_job: None,
            updater: Default::default(),
            autostart_enabled: autostart::is_autostart_enabled(),
            tools: Default::default(),
            filter_override: QueryIntent::Blended,
            query_text: String::new(),
            locked_scope: None,
            show_suggestions: false,
            search: SearchSession::default(),
            window: WindowState::new(start_hidden, last_saved_pos),
            show_preview: false,
            preview_cache: PreviewCache::default(),
            settings_page: settings::Page::default(),
            scroll_to_selection: true,
            liquid: Default::default(),
            palette,
            logo: ctx.load_texture(
                "omnisearch_logo",
                palette.logo(),
                egui::TextureOptions::LINEAR,
            ),
            icon_cache: IconTextureCache::new(ctx),
            show_settings: false,
            root_counts: Default::default(),
            new_root_input: String::new(),
            image_search: Default::default(),
            new_exclude_input: String::new(),
            toast: None,
        }
    }

    pub(crate) fn on_first_frame_presented(&mut self) {
        crate::update::finish_restart();
    }

    pub(crate) fn is_window_visible(&self) -> bool {
        self.window.window_visible
    }

    pub(crate) fn is_pinned(&self) -> bool {
        self.config.pinned
    }

    pub(crate) fn begin_reveal(&mut self) {
        self.window.reveal = state::RevealAnimation::PendingShow;
    }

    pub(crate) fn on_native_window_shown(&mut self) {
        self.window.pending_focus = false;
        if self.window.reveal.is_pending_show() {
            self.window.reveal.start_now(Instant::now());
        }
    }

    pub(crate) fn take_focus_request(&mut self) -> bool {
        std::mem::take(&mut self.window.pending_focus)
    }

    pub(crate) fn present_alpha(&mut self) -> (u8, Option<Instant>) {
        self.window.reveal.present_alpha(Instant::now())
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.lifecycle.is_busy()
    }

    pub(crate) fn plugins_busy(&mut self) -> bool {
        self.image_search.installing()
    }

    pub(crate) fn request_shutdown(&mut self, request: ShutdownRequest) -> bool {
        let plugins_busy = self.plugins_busy();
        let kind = match self.lifecycle.begin(&request, plugins_busy) {
            Ok(kind) => kind,
            Err(ShutdownRejection::AlreadyInProgress(_)) => return false,
            Err(ShutdownRejection::PluginsBusyWait) => return false,
            Err(ShutdownRejection::PluginsBusyBlocked(msg)) => {
                self.set_toast(msg);
                if !self.window.window_visible {
                    crate::storage::notice(msg);
                }
                return false;
            }
        };

        let update_package = match &request {
            ShutdownRequest::RestartForUpdate { .. } => {
                let Some(pkg) = self.updater.take_ready_for_install() else {
                    self.lifecycle.abort_to_running();
                    return false;
                };
                Some(pkg)
            }
            _ => None,
        };

        if self.show_settings {
            self.save_glow_color();
        }
        self.updater.cancel_active_job();
        self.tools.health_job.take();
        self.root_counts.cancel();
        self.preview_cache.clear();
        self.set_toast(match kind {
            ShutdownKind::Exit => "正在安全保存索引并退出…",
            ShutdownKind::StorageMigration => "正在停止索引并准备迁移数据目录…",
            ShutdownKind::UpdateInstall => "正在停止索引并安装更新…",
        });

        let ctx = self.ctx.clone();
        self.shutdown_job = Some(spawn_shutdown_task(
            request,
            update_package,
            Arc::clone(&self.coordinator),
            self.hotkey_handle.clone(),
            self.tray_handle.clone(),
            self.instance_slot.clone(),
            move || ctx.request_repaint(),
        ));
        true
    }

    fn reopen_engines(&mut self) -> anyhow::Result<()> {
        let coordinator = crate::build_coordinator(
            &self.config,
            self.search_tx.clone(),
            &self.ctx,
            &self.is_visible_shared,
        )?;
        self.coordinator = coordinator;
        self.root_counts.invalidate();
        Ok(())
    }

    fn poll_tray_quit_in_background(&mut self) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            if cmd == TrayCommand::Quit {
                self.request_shutdown(ShutdownRequest::Exit);
            } else {
                self.pending_tray.push_back(cmd);
            }
        }
    }

    fn poll_shutdown_job(&mut self) -> BackgroundTick {
        let finished = self
            .shutdown_job
            .as_ref()
            .is_some_and(|handle| handle.is_finished());
        if !finished {
            return BackgroundTick {
                next_wake: self
                    .shutdown_job
                    .as_ref()
                    .map(|_| Instant::now() + Duration::from_millis(50)),
                exit_event_loop: self.lifecycle.is_exiting(),
            };
        }

        let outcome = self.shutdown_job.take().unwrap().join();
        let instance_slot = self.instance_slot.clone();
        let hotkey_handle = self.hotkey_handle.clone();
        let tray_handle = self.tray_handle.clone();
        match resolve_shutdown_outcome(
            outcome,
            &instance_slot,
            || {
                let _ = hotkey_handle.shutdown();
                let _ = tray_handle.shutdown();
            },
            || self.reopen_engines(),
        ) {
            LifecycleResolution::ExitEventLoop => {
                self.lifecycle.mark_ready_to_exit();
                BackgroundTick {
                    next_wake: None,
                    exit_event_loop: true,
                }
            }
            LifecycleResolution::Recovered { kind, message } => {
                self.lifecycle.abort_to_running();
                if kind == ShutdownKind::UpdateInstall {
                    self.updater.record_install_failure(&message);
                }
                self.set_toast(message.clone());
                if !self.window.window_visible {
                    crate::storage::notice(&message);
                }
                BackgroundTick {
                    next_wake: None,
                    exit_event_loop: false,
                }
            }
            LifecycleResolution::FatalExit { kind, message } => {
                if kind == ShutdownKind::UpdateInstall {
                    self.updater.record_install_failure(&message);
                }
                crate::storage::notice(&message);
                self.lifecycle.mark_ready_to_exit();
                BackgroundTick {
                    next_wake: None,
                    exit_event_loop: true,
                }
            }
        }
    }

    pub(crate) fn tick_background(&mut self) -> BackgroundTick {
        self.poll_tray_quit_in_background();
        if self.shutdown_job.is_some() || self.lifecycle.is_exiting() {
            return self.poll_shutdown_job();
        }
        let next_wake = self.poll_updates();
        if self.shutdown_job.is_some() {
            return self.poll_shutdown_job();
        }
        BackgroundTick {
            next_wake,
            exit_event_loop: self.lifecycle.is_exiting(),
        }
    }

    pub(crate) fn poll_updates(&mut self) -> Option<Instant> {
        let plugins_busy = self.image_search.installing();
        let output = self.updater.tick(crate::update::UpdateContext {
            now: Instant::now(),
            auto_update: self.config.auto_update,
            window_visible: self.window.window_visible,
            plugins_busy,
            lifecycle_busy: self.lifecycle.is_busy(),
        });
        if let Some(req) = output.install_request {
            self.request_shutdown(ShutdownRequest::RestartForUpdate {
                hidden: req.hidden,
                automatic: req.automatic,
            });
            return None;
        }
        output.next_wake
    }

    fn install_update_manual(&mut self) {
        self.request_shutdown(ShutdownRequest::RestartForUpdate {
            hidden: !self.window.window_visible,
            automatic: false,
        });
    }

    fn render(&mut self, ctx: &egui::Context) {
        let color = self.appearance.color();
        if self.palette.seed != color {
            self.palette = Palette::new(color);
            apply(ctx, self.palette);
            self.logo
                .set(self.palette.logo(), egui::TextureOptions::LINEAR);
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                if self.tools.popup.is_some() {
                    ui.disable();
                }
                let lift = self.window.reveal.lift_offset(Instant::now());
                let outer = ui.max_rect().shrink(SHADOW_PAD).translate(vec2(0., lift));
                let width = ui.max_rect().width();
                let inset = ((width - 632.) * 0.5).clamp(24., 49.);
                let tight = ui.max_rect().height() > COMPACT_HEIGHT + 1.
                    && ui.input(|i| i.viewport().monitor_size.is_some_and(|m| m.y < 558.));
                let (top, height, list_top, bottom) = if tight {
                    (30., 68., 110., 20.)
                } else {
                    (SEARCH_TOP, HEADER_HEIGHT, RESULTS_TOP, RESULTS_BOTTOM)
                };
                let header =
                    Rect::from_min_size(pos2(inset, top + lift), vec2(width - 2. * inset, height));
                let results = Rect::from_min_max(
                    pos2(inset, list_top + lift),
                    pos2(width - inset, ui.max_rect().bottom() - bottom + lift),
                );
                self.drag_area(
                    ui,
                    Rect::from_min_max(outer.min, pos2(outer.right(), top + lift)),
                    "drag_background",
                );
                let p = ui.painter();
                let shadow = Shadow {
                    offset: vec2(0., 4.),
                    blur: 16.,
                    spread: 0.,
                    color: self.palette.shadow_color(43),
                };
                let glow_active =
                    self.window.window_visible && !self.show_settings && ctx.input(|i| i.focused);
                self.liquid
                    .paint(p, ui.max_rect(), ui.max_rect().size(), color, glow_active);
                if self.show_settings {
                    let card = outer.shrink(18.);
                    if card.height() > HEADER_HEIGHT + 1. {
                        paint_card(p, card, CARD_ROUNDING, shadow);
                        self.settings(ui, card);
                    }
                    return;
                }
                paint_card(p, header, 30., shadow);
                self.search_bar(ui, header, self.current_mode().0);
                // Submit the size request in the same frame as the input change.
                self.resize(ctx);
                let visible = self.show_results();
                let reveal_time = if self.window.reveal.is_pending_show() {
                    0.0
                } else {
                    0.12
                };
                let reveal = ctx.animate_bool_with_time(
                    ui.id().with("results-reveal"),
                    visible,
                    reveal_time,
                );
                if !visible || results.height() < FOOTER_HEIGHT + 50. {
                    return;
                }
                let parsed = self.parsed_query();
                ui.set_opacity(0.82 + 0.18 * reveal);
                paint_card(ui.painter(), results, CARD_ROUNDING, shadow);
                let footer = Rect::from_min_size(
                    results.left_bottom() - vec2(0., FOOTER_HEIGHT),
                    vec2(results.width(), FOOTER_HEIGHT),
                );
                let body = Rect::from_min_max(results.min, footer.right_top());
                self.results_panel(ui, body, &parsed);
                self.footer(ui, footer);
                if self.search.is_settled() {
                    self.latency.finish();
                }
            });
    }

    pub(crate) fn update(&mut self, ctx: &egui::Context) {
        if self.window.window_visible && !self.window.positioned_once {
            self.position_initial_window(ctx);
        }

        self.persist_window_position_if_moved(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.lifecycle.is_exiting() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
        }

        self.poll_health(ctx);
        self.root_counts.poll();
        self.handle_tray_commands(ctx);
        self.handle_hotkey_toggle(ctx);
        self.drain_search_events();
        self.poll_background_updates(ctx);
        self.handle_keyboard_shortcuts(ctx);
        if !self.show_preview || self.search.results.hits.is_empty() {
            self.preview_cache.clear();
        }
        if !self.window.window_visible {
            return;
        }

        self.icon_cache.drain_ready(ctx);
        if self.handle_focus_loss(ctx) {
            return;
        }

        self.expire_toast(ctx);
        if self.show_settings {
            self.resize(ctx);
        }
        self.render(ctx);
        self.show_actions(ctx);
    }
}

#[cfg(test)]
mod tests;
