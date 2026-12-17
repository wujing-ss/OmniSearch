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
    root_counts: Vec<(PathBuf, usize)>,
    root_counts_revision: Option<usize>,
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
            root_counts: Vec::new(),
            root_counts_revision: None,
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
        self.root_counts_revision = None;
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
                let header = Rect::from_min_size(
                    pos2(inset, top + lift),
                    vec2(width - 2. * inset, height),
                );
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
                self.liquid.paint(
                    p,
                    ui.max_rect(),
                    ui.max_rect().size(),
                    color,
                    self.window.window_visible && !self.show_settings,
                );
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
                let reveal =
                    ctx.animate_bool_with_time(ui.id().with("results-reveal"), visible, reveal_time);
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
mod tests {
    use super::window::{clamp_window_pos_to_monitor, window_size};
    use super::*;

    fn test_app(name: &str) -> (OmniSearchApp, egui::Context, PathBuf) {
        test_app_with_index(
            name,
            crate::engine::local_index::LocalIndexEngine::new_empty(),
        )
    }

    fn test_app_with_index(
        name: &str,
        index: Arc<crate::engine::local_index::LocalIndexEngine>,
    ) -> (OmniSearchApp, egui::Context, PathBuf) {
        use crate::engine::fts_index::{FtsIndexEngine, TwoCharStrategy};
        use std::sync::mpsc::channel;
        let db = std::env::temp_dir().join(format!("omnisearch-{name}-{}.db", std::process::id()));
        let ctx = egui::Context::default();
        let (tx, rx) = channel();
        let fts = FtsIndexEngine::open(&db, TwoCharStrategy::BigramIndex, None, false).unwrap();
        let coordinator = Arc::new(Coordinator::new(index, fts, tx.clone(), ctx.clone()));
        let config = AppConfig {
            pinned: true,
            ..Default::default()
        };
        let app = OmniSearchApp::new(
            config,
            coordinator,
            tx,
            rx,
            channel().1,
            channel().1,
            HotkeyHandle::default(),
            TrayHandle::default(),
            SingleInstanceSlot::default(),
            Arc::default(),
            Arc::new(AtomicBool::new(true)),
            false,
            ctx.clone(),
        );
        (app, ctx, db)
    }

    fn press(
        app: &mut OmniSearchApp,
        ctx: &egui::Context,
        modifiers: egui::Modifiers,
        key: egui::Key,
    ) {
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.handle_keyboard_shortcuts(ctx));
    }

    #[test]
    fn switching_modes_preserves_keywords_and_only_apps_clear_scope() {
        let (mut app, ctx, db) = test_app("mode-switch");
        app.config.content_types.ocr = true;
        app.locked_scope = Some("docs".into());
        app.query_text = "/ 预算".into();
        app.select_mode(QueryIntent::ContentOnly);
        assert_eq!(app.query_text, "/ 预算");
        let next =
            |app: &mut OmniSearchApp| press(app, &ctx, egui::Modifiers::CTRL, egui::Key::Tab);
        next(&mut app);
        assert_eq!(app.current_mode(), (QueryIntent::Images, "预算"));
        assert!(app.locked_scope.is_some());
        next(&mut app);
        assert_eq!(app.current_mode(), (QueryIntent::Blended, "预算"));
        assert!(app.locked_scope.is_some());
        app.query_text = "f: 预算".into();
        app.select_mode(QueryIntent::AppsOnly);
        assert_eq!(app.current_mode(), (QueryIntent::AppsOnly, "预算"));
        assert!(app.locked_scope.is_none());
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn suggestion_scope_shortcuts_and_latency() {
        let (mut app, ctx, db) = test_app("recommend");
        assert!(app.suggesting());
        app.config.suggest_apps = false;
        assert!(!app.suggesting());
        app.config.suggest_apps = true;
        app.locked_scope = Some("private".into());
        assert!(!app.suggesting());
        app.locked_scope = None;
        app.config.content_types.ocr = false;
        for expected in [
            QueryIntent::AppsOnly,
            QueryIntent::FilenameOnly,
            QueryIntent::ContentOnly,
            QueryIntent::Blended,
        ] {
            press(&mut app, &ctx, egui::Modifiers::CTRL, egui::Key::Tab);
            assert_eq!(app.filter_override, expected);
            assert_eq!(app.suggesting(), expected == QueryIntent::Blended);
        }
        app.latency
            .recent
            .extend((1..=100).map(Duration::from_millis));
        assert_eq!(app.latency.summary(), Some((100, 95)));
        app.latency.pending = Some(Instant::now());
        app.clear_search_state();
        app.latency.finish();
        assert!(app.latency.pending.is_none());
        assert_eq!(app.latency.recent.front(), Some(&Duration::from_millis(1)));
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    #[ignore = "release synthetic input-to-layout benchmark"]
    fn benchmark_first_screen() {
        let index = crate::engine::local_index::LocalIndexEngine::new_empty();
        for i in 0..1_000_000 {
            index.insert_entry_for_test(
                format!(
                    r"D:\Projects\archive\project-{:05}\source\report_{i:06}.txt",
                    i / 100
                )
                .into(),
                false,
            );
        }
        let (mut app, ctx, db) = test_app_with_index("first-screen", index);
        crate::load_chinese_fonts(&ctx);
        let frame = |app: &mut OmniSearchApp, events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, app.window.current_size)),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.drain_search_events();
                app.render(ctx);
            });
        };
        for q in ["f:r", "f:report", "f:999", "f:source", "/预算"] {
            app.latency.recent.clear();
            for _ in 0..20 {
                app.clear_search_state();
                app.window.focus_search_box = true;
                frame(&mut app, vec![]);
                frame(&mut app, vec![egui::Event::Text(q.into())]);
                assert_eq!(app.query_text, q);
                let start = Instant::now();
                while app.latency.pending.is_some() {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    std::thread::sleep(Duration::from_millis(1));
                    frame(&mut app, vec![]);
                }
                assert_eq!(app.search.results.hits.is_empty(), q.starts_with('/'));
            }
            let (n, ms) = app.latency.summary().unwrap();
            assert_eq!(n, 20);
            println!("{q} n={n} input-to-layout p95={ms}ms");
        }
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn search_bar_drag_respects_text_and_buttons() {
        use egui::{Event, PointerButton, ViewportCommand};
        let (mut app, ctx, db) = test_app("drag-window");
        crate::load_chinese_fonts(&ctx);
        let mut drag = |query: &str, x: f32| {
            app.query_text = query.into();
            let start = pos2(x, 105.);
            let end = start + vec2(26., 12.);
            let button = |pressed| Event::PointerButton {
                pos: if pressed { start } else { end },
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            let mut moved = false;
            for events in [
                vec![],
                vec![Event::PointerMoved(start)],
                vec![button(true)],
                vec![Event::PointerMoved(end)],
                vec![button(false)],
            ] {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        vec2(BAR_WIDTH, COMPACT_HEIGHT),
                    )),
                    events,
                    ..Default::default()
                };
                let out = ctx.run(raw, |ctx| app.render(ctx));
                moved |= out.viewport_output[&egui::ViewportId::ROOT]
                    .commands
                    .iter()
                    .any(|cmd| matches!(cmd, ViewportCommand::StartDrag));
            }
            moved
        };
        assert!(drag("", 200.), "placeholder");
        assert!(drag("ar", 300.), "trailing space");
        assert!(!drag("searchable text", 134.), "text selection");
        assert!(drag("", 85.), "logo");
        assert!(!drag("", 731.), "settings");
        assert!(!drag("", 694.), "pin");
        assert!(!drag("", 520.), "tabs");
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn launcher_actions_and_settings_render_with_both_plugin_states() {
        let (mut app, ctx, db) = test_app("launcher-actions");
        crate::load_chinese_fonts(&ctx);
        let frame = |app: &mut OmniSearchApp| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(BAR_WIDTH, 520.))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.render(ctx);
                app.show_actions(ctx);
            });
        };
        app.query_text = "ar".into();
        app.search.results.set_filename_hits(vec![UnifiedHit::App {
            name: "Armoury Crate".into(),
            path: "test.exe".into(),
            alias: None,
        }]);
        app.open_actions();
        assert!(app.tools.popup.is_some());
        frame(&mut app);
        frame(&mut app);
        app.tools.popup = None;
        app.show_settings = true;
        for page in [
            settings::Page::Roots,
            settings::Page::General,
            settings::Page::Formats,
            settings::Page::Launchers,
            settings::Page::Health,
            settings::Page::Plugins,
        ] {
            app.settings_page = page;
            frame(&mut app);
            frame(&mut app);
            if page == settings::Page::Health {
                assert!(app.tools.health_job.is_some());
            }
        }
        app.config.content_types.ocr = true;
        frame(&mut app);
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn switching_image_plugin_updates_rendered_tabs_and_preserves_keyword() {
        let (mut app, ctx, db) = test_app("plugin");
        crate::load_chinese_fonts(&ctx);
        let render = |app: &mut OmniSearchApp| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    vec2(BAR_WIDTH, COMPACT_HEIGHT),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| app.render(ctx));
            output
                .shapes
                .iter()
                .any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text()=="图片"))
        };
        assert!(!render(&mut app));
        app.config.content_types.ocr = true;
        assert!(render(&mut app));
        app.filter_override = QueryIntent::Images;
        app.query_text = "img: 奥创".into();
        app.config.content_types.ocr = false;
        app.deactivate_image_search();
        assert_eq!(app.query_text, "奥创");
        assert_eq!(app.parsed_query().intent, QueryIntent::Blended);
        assert!(!render(&mut app));
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn escape_hides_pinned_search_and_wake_restores_topmost() {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetWindowLongW, GWL_EXSTYLE, WS_EX_LAYERED,
            WS_EX_TOPMOST, WS_POPUP,
        };

        let (mut app, ctx, db) = test_app("pin");
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                8,
                8,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null());
        platform_window::configure_layered_window(hwnd as isize);
        app.app_hwnd.store(hwnd as isize, Ordering::SeqCst);

        app.show_settings = true;
        app.query_text = "report".into();
        let escape =
            |app: &mut OmniSearchApp| press(app, &ctx, egui::Modifiers::NONE, egui::Key::Escape);
        escape(&mut app);
        assert!(app.window.window_visible && !app.show_settings);
        escape(&mut app);
        assert!(!app.window.window_visible && app.config.pinned && app.query_text.is_empty());
        assert!(!app.is_visible_shared.load(Ordering::SeqCst));

        // Simulate topmost being cleared externally before wake.
        platform_window::set_window_topmost(hwnd as isize, false);
        let output = ctx.run(Default::default(), |ctx| app.show_window(ctx));
        assert!(app.window.window_visible && app.config.pinned);
        assert!(app.window.reveal.is_pending_show());
        assert_eq!(app.present_alpha(), (0, None));
        // Must not emit winit commands that overwrite GWL_EXSTYLE and strip WS_EX_LAYERED.
        assert!(!output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .iter()
            .any(|cmd| matches!(
                cmd,
                egui::ViewportCommand::Visible(_)
                    | egui::ViewportCommand::WindowLevel(_)
                    | egui::ViewportCommand::Minimized(_)
            )));
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 };
        assert_ne!(ex & WS_EX_TOPMOST, 0, "pinned wake must restore topmost");
        assert_ne!(
            ex & WS_EX_LAYERED,
            0,
            "pinned wake must preserve WS_EX_LAYERED"
        );

        app.on_native_window_shown();
        let (first_visible_alpha, next_frame) = app.present_alpha();
        assert!(
            (1..255).contains(&first_visible_alpha) && next_frame.is_some(),
            "first visible frame should ease in smoothly, got alpha={first_visible_alpha}"
        );
        // Re-focusing an already visible window must not restart the reveal animation.
        app.window.reveal = state::RevealAnimation::Idle;
        app.show_window(&ctx);
        assert_eq!(app.present_alpha(), (255, None));
        assert!(app.take_focus_request());

        unsafe { DestroyWindow(hwnd) };
        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn reveal_animation_eases_monotonically_to_full_opacity() {
        let mut reveal = state::RevealAnimation::PendingShow;
        let t0 = Instant::now();
        assert_eq!(reveal.present_alpha(t0), (0, None));
        assert_eq!(reveal.lift_offset(t0), state::REVEAL_LIFT_PX);

        reveal.start_now(t0);
        let (a0, next0) = reveal.present_alpha(t0);
        let (a_mid, next_mid) = reveal.present_alpha(t0 + Duration::from_millis(50));
        let (a_end, next_end) = reveal.present_alpha(t0 + state::REVEAL_DURATION);
        assert!(a0 > 0 && a0 < a_mid && a_mid < 255);
        assert_eq!(next0, Some(t0 + state::REVEAL_FRAME_INTERVAL));
        assert_eq!(
            next_mid,
            Some(t0 + Duration::from_millis(50) + state::REVEAL_FRAME_INTERVAL)
        );
        assert_eq!((a_end, next_end), (255, None));
        assert_eq!(reveal, state::RevealAnimation::Idle);
        assert_eq!(reveal.lift_offset(t0 + state::REVEAL_DURATION), 0.0);
    }

    #[test]
    #[ignore = "requires installed Chinese-CLIP and an uncaptioned cat PNG"]
    fn clip_search_from_input_to_results() {
        use rusqlite::{params, Connection};
        let (mut app, ctx, db) = test_app("clip-query");
        crate::load_chinese_fonts(&ctx);
        let image = PathBuf::from(std::env::var_os("OMNI_CLIP_CAT").unwrap());
        let meta = image.metadata().unwrap();
        let parent = image.parent().unwrap().to_path_buf();
        app.config.index_roots = vec![parent.clone()];
        app.config.content_types.ocr = true;
        app.config.clip_enabled = true;
        app.config.content_types.ocr_dirs = vec![parent.clone()];
        let c = Connection::open(&db).unwrap();
        app.coordinator.clip().configure(&app.config, &db, &ctx);
        let wait = |app: &mut OmniSearchApp, expected: usize| {
            let until = Instant::now() + Duration::from_secs(20);
            loop {
                let s = app.coordinator.clip().status();
                assert!(s.error.is_none() && Instant::now() < until, "{:?}", s.error);
                if s.total == expected && s.pending == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        let modified = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        c.execute(
            "INSERT INTO files(path,name,parent_dir,ext,category,is_dir,size,mtime_ns,content_ok)
             VALUES(?1,'example.png',?2,'png',3,0,?3,?4,2)",
            params![image.to_str(), parent.to_str(), meta.len(), modified],
        )
        .unwrap();
        app.coordinator.clip().changed();
        wait(&mut app, 1);
        let search = |app: &mut OmniSearchApp, q: &str| {
            app.query_text = q.into();
            app.refresh_search();
            let until = Instant::now() + Duration::from_secs(20);
            while app.search.is_searching() {
                assert!(Instant::now() < until);
                app.drain_search_events();
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        for q in ["img: 猫咪", "img: 猫", "img: 橘猫", "img: 一只橘白色的猫"] {
            search(&mut app, q);
            assert_eq!(
                app.search.visual_start,
                Some(0),
                "{:?}",
                app.search.content_notice
            );
            assert_eq!(app.search.results.selected_hit().unwrap().path(), &image);
        }
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    vec2(BAR_WIDTH, EXPANDED_HEIGHT),
                )),
                ..Default::default()
            },
            |ctx| app.render(ctx),
        );
        for q in ["img: ext:jpg 猫咪", "img: 汽车", "猫咪"] {
            search(&mut app, q);
            assert!(app.search.results.hits.is_empty());
        }
        app.locked_scope = Some(parent.join("other"));
        search(&mut app, "img: 猫咪");
        assert!(app.search.results.hits.is_empty());
        c.execute("DELETE FROM files", []).unwrap();
        app.coordinator.clip().changed();
        wait(&mut app, 0);
        app.locked_scope = None;
        search(&mut app, "img: 猫咪");
        assert!(app.search.results.hits.is_empty());
        app.config.clip_enabled = false;
        app.coordinator.clip().configure(&app.config, &db, &ctx);
        assert!(!app.coordinator.clip().query(0, &app.parsed_query()));
        drop(c);
        drop(app);
        let _ = std::fs::remove_file(db.with_file_name("vectors.db"));
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn image_plugin_controls_tabs_and_prefix() {
        let labels = |on| search_tabs(47., on).map(|t| t.1).collect::<Vec<_>>();
        assert_eq!(
            labels(AppConfig::default().content_types.ocr),
            ["全部", "应用", "文件名", "正文"]
        );
        assert_eq!(labels(true).last(), Some(&"图片"));
        let mode = |enabled| query_mode("IMG: 奥创", QueryIntent::Images, enabled);
        assert_eq!(mode(false), (QueryIntent::Blended, "IMG: 奥创"));
        assert_eq!(mode(true), (QueryIntent::Images, "奥创"));
        assert!(parse_mode(mode(false), None).extensions.is_empty());
        assert_eq!(
            query_mode("f: abc.png", QueryIntent::Blended, false),
            (QueryIntent::FilenameOnly, "abc.png")
        );
    }

    #[test]
    fn preview_fits_scaled_displays() {
        for monitor in [vec2(1280., 720.), vec2(960., 540.), vec2(768., 480.)] {
            let size = window_size(true, true, Some(monitor));
            assert!(size.x <= monitor.x && size.y <= monitor.y - 48.);
            assert_eq!(
                window_size(false, false, Some(monitor)),
                vec2(BAR_WIDTH.min(monitor.x), COMPACT_HEIGHT)
            );
        }
    }

    #[test]
    fn test_clamp_window_pos_to_monitor() {
        let mon = egui::vec2(1920.0, 1080.0);
        assert_eq!(
            clamp_window_pos_to_monitor([400.0, 200.0], mon, 700.0, 84.0),
            [400.0, 200.0]
        );
        assert_eq!(
            clamp_window_pos_to_monitor([-50.0, -20.0], mon, 700.0, 84.0),
            [0.0, 0.0]
        );
        assert_eq!(
            clamp_window_pos_to_monitor([2500.0, 1500.0], mon, 700.0, 84.0),
            [1220.0, 996.0]
        );
    }

    #[test]
    fn pinned_window_survives_focus_loss_and_drag_grace_prevents_hide() {
        let (mut app, ctx, db) = test_app("pin-focus-drag");
        app.window.window_visible = true;
        app.window.was_focused = true;
        app.window.last_shown_at = Instant::now() - Duration::from_secs(2);
        app.window.last_drag_at = Instant::now() - Duration::from_secs(2);

        // 1. Pinned window ignores focus loss and keeps visibility
        app.config.pinned = true;
        let unfocused = egui::RawInput {
            focused: false,
            ..Default::default()
        };
        let mut hid = false;
        let _ = ctx.run(unfocused.clone(), |ctx| {
            hid = app.handle_focus_loss(ctx);
        });
        assert!(!hid && app.window.window_visible);

        // 2. Unpinned window does NOT hide during active drag grace period
        app.config.pinned = false;
        app.window.compact_position = Some(pos2(100., 100.));
        app.window.pending_pos_save = Some(([100., 100.], Instant::now()));
        let out = ctx.run(Default::default(), |ctx| app.begin_window_drag(ctx));
        assert!(app.window.compact_position.is_none());
        assert!(app.window.pending_pos_save.is_none());
        assert!(out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::StartDrag)));

        let _ = ctx.run(unfocused.clone(), |ctx| {
            hid = app.handle_focus_loss(ctx);
        });
        assert!(!hid && app.window.window_visible);

        // 3. Unpinned window hides once drag & show grace periods expire
        app.window.last_drag_at = Instant::now() - Duration::from_secs(2);
        let _ = ctx.run(unfocused, |ctx| {
            hid = app.handle_focus_loss(ctx);
        });
        assert!(hid && !app.window.window_visible);

        drop(app);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn hidden_tray_quit_exits_cleanly_deduplicates_and_releases_lock() {
        use std::sync::mpsc::channel;
        let dir = std::env::temp_dir().join(format!(
            "omni-app-quit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("index.db");
        let mutex_name = format!(
            "Local\\OmniSearch_AppQuit_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let guard = crate::lifecycle::SingleInstanceGuard::acquire_named(&mutex_name).unwrap();
        let slot = SingleInstanceSlot::with_name(guard, mutex_name.clone());

        let ctx = egui::Context::default();
        let (search_tx, search_rx) = channel();
        let (tray_tx, tray_rx) = channel();
        let fts = crate::engine::fts_index::FtsIndexEngine::open(
            &db,
            crate::engine::fts_index::TwoCharStrategy::BigramIndex,
            None,
            true,
        )
        .unwrap();
        let index = crate::engine::local_index::LocalIndexEngine::new_empty();
        let coordinator = Arc::new(Coordinator::new(index, fts, search_tx.clone(), ctx.clone()));

        let mut app = OmniSearchApp::new(
            AppConfig::default(),
            coordinator,
            search_tx,
            search_rx,
            channel().1,
            tray_rx,
            HotkeyHandle::default(),
            TrayHandle::default(),
            slot.clone(),
            Arc::default(),
            Arc::new(AtomicBool::new(false)),
            true,
            ctx.clone(),
        );

        // CloseRequested while running hides to tray instead of exiting.
        app.window.window_visible = true;
        let close_input = egui::RawInput {
            viewports: [(
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    events: vec![egui::ViewportEvent::Close],
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let out = ctx.run(close_input, |ctx| app.update(ctx));
        assert!(!app.window.window_visible);
        assert!(!app.lifecycle.is_busy());
        assert!(out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::CancelClose)));

        // Send duplicate TrayCommand::Quit while hidden -> only one shutdown runs.
        tray_tx.send(TrayCommand::Quit).unwrap();
        tray_tx.send(TrayCommand::Quit).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut exited = false;
        while Instant::now() < deadline {
            let tick = app.tick_background();
            if tick.exit_event_loop {
                exited = true;
                break;
            }
            // Concurrent migration request while shutting down is rejected.
            assert!(!app.request_shutdown(ShutdownRequest::RestartForStorage {
                target: dir.join("other"),
            }));
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            exited,
            "background tray quit must complete and exit event loop"
        );
        assert!(
            !slot.is_held(),
            "single-instance lock must be released after clean shutdown"
        );
        // Verify another instance can acquire the mutex immediately.
        let next = crate::lifecycle::SingleInstanceGuard::acquire_named(&mutex_name);
        assert!(next.is_some());
        drop(next);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_child_spawn_failure_removes_request_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let missing_exe = dir.path().join("missing-omnisearch.exe");
        assert!(
            crate::storage::launch_storage_migration_with(dir.path(), &target, &missing_exe)
                .is_err()
        );
        assert!(!dir.path().join("move-data.json").exists());
    }
}
