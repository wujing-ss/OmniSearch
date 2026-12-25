//! Single-window egui integration for the Windows launcher.
//! GL renders into the back buffer. Only UpdateLayeredWindow presents it:
//! swapping the GL buffers afterwards can cover the transparent pixels with black.
use super::window::LayeredSurface;
use crate::ui::app::OmniSearchApp;
use egui_glow::{glow, EguiGlow};
use egui_winit::{accesskit_winit, winit};
use glow::HasContext;
use glutin::context::{ContextAttributesBuilder, PossiblyCurrentContext};
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::{Surface, WindowSurface};
use glutin_winit::GlWindow;
use std::error::Error;
use std::sync::Arc;
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Exact result of a single draw attempt. Only `Presented` confirms a real frame commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    Presented,
    SkippedResize,
    SkippedZeroSize,
    SkippedHidden,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundTick {
    pub next_wake: Option<Instant>,
    pub exit_event_loop: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupStage {
    ProcessCreated,
    Initialized,
    FramePresented,
    Confirmed,
}

/// Tracks startup progress from process creation -> initialization -> first real frame commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupReadinessTracker {
    stage: StartupStage,
    hidden_retry_count: u8,
}

impl Default for StartupReadinessTracker {
    fn default() -> Self {
        Self {
            stage: StartupStage::ProcessCreated,
            hidden_retry_count: 0,
        }
    }
}

impl StartupReadinessTracker {
    #[cfg(test)]
    pub fn stage(&self) -> StartupStage {
        self.stage
    }

    pub fn is_confirmed(&self) -> bool {
        self.stage == StartupStage::Confirmed
    }

    pub fn mark_initialized(&mut self) {
        if self.stage == StartupStage::ProcessCreated {
            self.stage = StartupStage::Initialized;
        }
    }

    /// Records the outcome of a `draw()` call. Returns `true` strictly once when
    /// the first real frame (`FrameOutcome::Presented`) transitions startup to `Confirmed`.
    pub fn record_draw(&mut self, outcome: FrameOutcome) -> bool {
        if self.stage != StartupStage::Initialized {
            return false;
        }
        match outcome {
            FrameOutcome::Presented => {
                self.stage = StartupStage::FramePresented;
                self.stage = StartupStage::Confirmed;
                true
            }
            FrameOutcome::SkippedResize
            | FrameOutcome::SkippedZeroSize
            | FrameOutcome::SkippedHidden => false,
        }
    }

    pub fn allow_hidden_retry(&mut self) -> bool {
        if self.is_confirmed() || self.hidden_retry_count >= 5 {
            return false;
        }
        self.hidden_retry_count += 1;
        true
    }
}

enum UserEvent {
    Repaint(Instant),
    AccessKit(accesskit_winit::Event),
}

impl From<accesskit_winit::Event> for UserEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

pub(crate) fn run_with_hooks(
    viewport: egui::ViewportBuilder,
    show: bool,
    create: impl FnOnce(egui::Context, isize) -> OmniSearchApp,
    on_presented: impl FnMut(&mut Desktop) + 'static,
) -> Result<()> {
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(test)]
    {
        use winit::platform::windows::EventLoopBuilderExtWindows;
        builder.with_any_thread(true);
    }
    let events = builder.build()?;
    let proxy = events.create_proxy();
    let mut on_presented = on_presented;
    let mut runner = Runner {
        init: Some(
            move |events: &ActiveEventLoop, startup: &mut StartupReadinessTracker| {
                let mut desktop = Desktop::new(events, viewport, proxy, create)?;
                startup.mark_initialized();
                if show {
                    desktop.app.begin_reveal();
                }
                for _ in 0..3 {
                    match desktop.draw_with_options(false)? {
                        FrameOutcome::Presented => {
                            if startup.record_draw(FrameOutcome::Presented) {
                                desktop.app.on_first_frame_presented();
                                on_presented(&mut desktop);
                            }
                            break;
                        }
                        FrameOutcome::SkippedResize => {
                            desktop.sync_surface_size();
                        }
                        FrameOutcome::SkippedZeroSize | FrameOutcome::SkippedHidden => break,
                    }
                }
                Ok(desktop)
            },
        ),
        desktop: None,
        startup: StartupReadinessTracker::default(),
        show_on_start: show,
        next: None,
        error: None,
    };
    events.run_app(&mut runner)?;
    runner.error.map_or(Ok(()), Err)
}

pub fn run(
    viewport: egui::ViewportBuilder,
    show: bool,
    create: impl FnOnce(egui::Context, isize) -> OmniSearchApp,
) -> Result<()> {
    run_with_hooks(viewport, show, create, |_| {})
}

pub(crate) struct Desktop {
    app: OmniSearchApp,
    egui: EguiGlow,
    layered: LayeredSurface,
    hwnd: isize,
    surface_size: (u32, u32),
    next_animation_at: Option<Instant>,
    context: PossiblyCurrentContext,
    surface: Surface<WindowSurface>,
    window: Window,
}

impl Desktop {
    fn new(
        events: &ActiveEventLoop,
        viewport: egui::ViewportBuilder,
        proxy: EventLoopProxy<UserEvent>,
        create: impl FnOnce(egui::Context, isize) -> OmniSearchApp,
    ) -> Result<Self> {
        let attrs =
            egui_winit::create_winit_window_attributes(&egui::Context::default(), events, viewport);
        let (window, config) = glutin_winit::DisplayBuilder::new()
            .with_window_attributes(Some(attrs))
            .build(
                events,
                glutin::config::ConfigTemplateBuilder::new().with_alpha_size(8),
                |mut configs| configs.next().expect("no RGBA OpenGL pixel format"),
            )?;
        let window = window.ok_or("missing launcher window")?;
        let handle = window.window_handle()?.as_raw();
        let RawWindowHandle::Win32(win32) = handle else {
            return Err("expected a Windows HWND".into());
        };
        let hwnd = win32.hwnd.get();
        super::window::configure_layered_window(hwnd);
        let initial_size = window.inner_size();
        let display = config.display();
        let attrs = window.build_surface_attributes(Default::default())?;
        // The window outlives both the surface and its current context on this thread.
        let (surface, context, gl) = unsafe {
            let surface = display.create_window_surface(&config, &attrs)?;
            let context = display
                .create_context(
                    &config,
                    &ContextAttributesBuilder::new().build(Some(handle)),
                )?
                .make_current(&surface)?;
            let gl =
                glow::Context::from_loader_function_cstr(|name| display.get_proc_address(name));
            (surface, context, gl)
        };
        let mut egui = EguiGlow::new(
            events,
            Arc::new(gl),
            None,
            Some(window.scale_factor() as f32),
            true,
        );
        egui.egui_winit.init_accesskit(&window, proxy.clone());
        egui.egui_ctx.set_request_repaint_callback(move |request| {
            if let Some(at) = Instant::now().checked_add(request.delay) {
                let _ = proxy.send_event(UserEvent::Repaint(at));
            }
        });
        let app = create(egui.egui_ctx.clone(), hwnd);
        Ok(Self {
            app,
            egui,
            layered: LayeredSurface::default(),
            hwnd,
            surface_size: (initial_size.width, initial_size.height),
            next_animation_at: None,
            context,
            surface,
            window,
        })
    }

    fn take_next_animation_at(&mut self) -> Option<Instant> {
        self.next_animation_at.take()
    }

    fn sync_surface_size(&mut self) {
        let size = self.window.inner_size();
        let next = (size.width, size.height);
        if next.0 > 0 && next.1 > 0 && self.surface_size != next {
            self.window.resize_surface(&self.surface, &self.context);
            self.surface_size = next;
        }
    }

    fn sync_native_visibility(&mut self) {
        let want_visible = self.app.is_window_visible();
        let native_visible = super::window::is_window_visible(self.hwnd);
        if want_visible && !native_visible {
            super::window::show_and_focus_window(self.hwnd, self.app.is_pinned());
            self.app.on_native_window_shown();
            // Kick off the first visible reveal frame immediately so the window
            // eases in smoothly without sitting transparent for an extra tick.
            self.window.request_redraw();
        } else if want_visible && self.app.take_focus_request() {
            super::window::show_and_focus_window(self.hwnd, self.app.is_pinned());
        }
    }

    #[allow(dead_code)]
    fn draw(&mut self) -> Result<FrameOutcome> {
        self.draw_with_options(false)
    }

    fn draw_with_options(&mut self, skip_when_hidden: bool) -> Result<FrameOutcome> {
        let window = &self.window;
        let size = window.inner_size();
        let info = self
            .egui
            .egui_winit
            .egui_input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default();
        egui_winit::update_viewport_info(info, &self.egui.egui_ctx, window, false);
        self.egui.run(window, |ctx| self.app.update(ctx));

        let native_visible = super::window::is_window_visible(self.hwnd);
        if skip_when_hidden && !self.app.is_window_visible() && !native_visible {
            self.sync_surface_size();
            return Ok(FrameOutcome::SkippedHidden);
        }

        // Viewport commands may resize the HWND during run. Never publish the old
        // frame at that point: UpdateLayeredWindow would resize the window back.
        if self.window.inner_size() != size {
            self.window.request_redraw();
            return Ok(FrameOutcome::SkippedResize);
        }
        let (w, h) = (size.width, size.height);
        if w == 0 || h == 0 {
            return Ok(FrameOutcome::SkippedZeroSize);
        }
        self.sync_surface_size();
        let (alpha, next_at) = self.app.present_alpha();
        self.next_animation_at = next_at;
        self.egui.painter.clear([w, h], [0.; 4]);
        self.egui.paint(&self.window);
        let gl = self.egui.painter.gl();
        if !self
            .layered
            .present_bgra(self.hwnd, w, h, alpha, |pixels| unsafe {
                gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
                gl.read_pixels(
                    0,
                    0,
                    w as i32,
                    h as i32,
                    glow::BGRA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(pixels),
                );
            })
        {
            return Err(std::io::Error::last_os_error().into());
        }
        self.sync_native_visibility();
        Ok(FrameOutcome::Presented)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.egui.destroy();
    }
}

struct Runner<F> {
    init: Option<F>,
    desktop: Option<Desktop>,
    startup: StartupReadinessTracker,
    show_on_start: bool,
    next: Option<Instant>,
    error: Option<Box<dyn Error>>,
}

impl<F: FnOnce(&ActiveEventLoop, &mut StartupReadinessTracker) -> Result<Desktop>>
    ApplicationHandler<UserEvent> for Runner<F>
{
    fn resumed(&mut self, events: &ActiveEventLoop) {
        let Some(init) = self.init.take() else { return };
        match init(events, &mut self.startup) {
            Ok(desktop) => self.desktop = Some(desktop),
            Err(err) => {
                self.error = Some(err);
                events.exit();
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(d) = &mut self.desktop else { return };
        match event {
            WindowEvent::Destroyed => return events.exit(),
            WindowEvent::RedrawRequested => {
                match d.draw_with_options(self.startup.is_confirmed()) {
                    Ok(outcome) => {
                        if self.startup.record_draw(outcome) {
                            d.app.on_first_frame_presented();
                        }
                        if let Some(at) = d.take_next_animation_at() {
                            self.next = Some(self.next.map_or(at, |next| next.min(at)));
                        }
                    }
                    Err(err) => {
                        self.error = Some(err);
                        events.exit();
                    }
                }
                return;
            }
            WindowEvent::CloseRequested => {
                d.egui
                    .egui_winit
                    .egui_input_mut()
                    .viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .events
                    .push(egui::ViewportEvent::Close);
            }
            WindowEvent::Resized(_) => d.sync_surface_size(),
            _ => {}
        }
        if d.egui.on_window_event(&d.window, &event).repaint {
            d.window.request_redraw();
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: UserEvent) {
        let at = match event {
            UserEvent::Repaint(at) => at,
            UserEvent::AccessKit(event) => {
                use accesskit_winit::WindowEvent::*;
                let Some(d) = &mut self.desktop else { return };
                match event.window_event {
                    InitialTreeRequested => d.egui.egui_ctx.enable_accesskit(),
                    ActionRequested(action) => {
                        d.egui.egui_winit.on_accesskit_action_request(action)
                    }
                    AccessibilityDeactivated => d.egui.egui_ctx.disable_accesskit(),
                }
                Instant::now()
            }
        };
        self.next = Some(self.next.map_or(at, |next| next.min(at)));
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        if let Some(d) = &mut self.desktop {
            // In background mode, a hidden HWND won't receive WM_PAINT after a SkippedResize.
            // Retry presenting offscreen without forcing the search window visible.
            if !self.show_on_start
                && !self.startup.is_confirmed()
                && self.startup.allow_hidden_retry()
            {
                d.sync_surface_size();
                match d.draw_with_options(false) {
                    Ok(outcome) => {
                        if self.startup.record_draw(outcome) {
                            d.app.on_first_frame_presented();
                        }
                    }
                    Err(err) => {
                        self.error = Some(err);
                        events.exit();
                        return;
                    }
                }
            }

            let tick = d.app.tick_background();
            if tick.exit_event_loop {
                events.exit();
                return;
            }
            // A hidden HWND never receives WM_PAINT. Drive offscreen draws directly
            // until the resized first frame is committed to UpdateLayeredWindow, then
            // sync_native_visibility() shows and focuses the HWND with zero flicker.
            if let Some(next) = self.next {
                if next <= Instant::now() {
                    self.next = None;
                    if super::window::is_window_visible(d.hwnd) {
                        d.window.request_redraw();
                    } else {
                        for _ in 0..3 {
                            match d.draw_with_options(self.startup.is_confirmed()) {
                                Ok(FrameOutcome::Presented) => {
                                    if self.startup.record_draw(FrameOutcome::Presented) {
                                        d.app.on_first_frame_presented();
                                    }
                                    break;
                                }
                                Ok(FrameOutcome::SkippedResize) => {
                                    d.sync_surface_size();
                                }
                                Ok(FrameOutcome::SkippedZeroSize | FrameOutcome::SkippedHidden) => {
                                    break
                                }
                                Err(err) => {
                                    self.error = Some(err);
                                    events.exit();
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(at) = d.take_next_animation_at() {
                self.next = Some(self.next.map_or(at, |cur| cur.min(at)));
            }
            let next = self.next.into_iter().chain(tick.next_wake).min();
            events.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
            return;
        }
        events.set_control_flow(ControlFlow::Wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_tracker_requires_real_frame_presentation_and_confirms_once() {
        let mut tracker = StartupReadinessTracker::default();
        assert_eq!(tracker.stage(), StartupStage::ProcessCreated);
        assert!(!tracker.record_draw(FrameOutcome::Presented));

        tracker.mark_initialized();
        assert_eq!(tracker.stage(), StartupStage::Initialized);
        assert!(!tracker.record_draw(FrameOutcome::SkippedResize));
        assert_eq!(tracker.stage(), StartupStage::Initialized);
        assert!(!tracker.record_draw(FrameOutcome::SkippedZeroSize));
        assert_eq!(tracker.stage(), StartupStage::Initialized);
        assert!(!tracker.record_draw(FrameOutcome::SkippedHidden));
        assert_eq!(tracker.stage(), StartupStage::Initialized);

        assert!(tracker.record_draw(FrameOutcome::Presented));
        assert_eq!(tracker.stage(), StartupStage::Confirmed);
        assert!(tracker.is_confirmed());
        // Duplicate presentation never re-triggers cleanup.
        assert!(!tracker.record_draw(FrameOutcome::Presented));
    }

    #[test]
    fn real_window_first_frame_hidden_wake_and_update_handoff() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("omnisearch-real-handoff.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();

        let status = Command::new(&copy)
            .env("OMNI_REAL_HANDOFF_COPY", &copy)
            .env("OMNI_REAL_HANDOFF_ROLE", "parent")
            .args([
                "--ignored",
                "--exact",
                "platform::renderer::tests::real_window_handoff_driver",
                "--test-threads=1",
            ])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "real window handoff driver failed: {status}"
        );
        assert!(dir.path().join("parent_confirmed.ok").is_file());

        // Parent exited as soon as it observed `ready.signal` (releasing its OS file mapping
        // on `previous.exe` so child cleanup never deadlocks). Wait with a bounded timeout for
        // the child's independent completion signal instead of racing with it.
        let child_done = dir.path().join("child_done.txt");
        let wait = Instant::now();
        while !child_done.is_file() && wait.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let report = std::fs::read_to_string(&child_done).unwrap_or_else(|_| {
            panic!(
                "child did not publish completion signal within 10s (real_frame={}, wake={})",
                dir.path().join("real_frame_presented.ok").is_file(),
                dir.path().join("hidden_wake_cycle.ok").is_file()
            )
        });
        assert_eq!(
            report.trim(),
            "ok",
            "child reported failure stage: {report}"
        );
        assert!(dir.path().join("real_frame_presented.ok").is_file());
        assert!(dir.path().join("hidden_wake_cycle.ok").is_file());

        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(crate::update::installer::STAGING_PREFIX)
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "staging dir should be cleaned after real-window handoff: {leftover:?}"
        );
    }

    #[test]
    #[ignore = "invoked only inside a temporary copy on the main thread for real Win32/OpenGL handoff"]
    fn real_window_handoff_driver() {
        use crate::config::AppConfig;
        use crate::engine::coordinator::Coordinator;
        use crate::engine::fts_index::{FtsIndexEngine, TwoCharStrategy};
        use crate::engine::local_index::LocalIndexEngine;
        use crate::lifecycle::{ShutdownRequest, SingleInstanceGuard, SingleInstanceSlot};
        use crate::platform::hotkey::HotkeyHandle;
        use crate::platform::tray::TrayHandle;
        use crate::ui::app::{BAR_WIDTH, COMPACT_HEIGHT};
        use crate::update::installer::{
            confirm_update_ready_for, replace_with_hooks, supervise_launched_child, HandoffOutcome,
            ReplaceHooks, RestartUpdateArgs,
        };
        use std::path::PathBuf;
        use std::process::Command;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc::channel;
        use std::time::Duration;
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;

        let exe_path = std::env::current_exe().unwrap();
        if std::env::var_os("OMNI_REAL_HANDOFF_COPY").as_deref() != Some(exe_path.as_os_str()) {
            return;
        }
        let role = std::env::var("OMNI_REAL_HANDOFF_ROLE").unwrap_or_default();

        if role == "child" {
            let mutex_name = std::env::var("OMNI_REAL_HANDOFF_MUTEX").unwrap();
            let stage_name = std::env::var("OMNI_REAL_HANDOFF_STAGE").unwrap();
            let signal_path = PathBuf::from(std::env::var("OMNI_REAL_HANDOFF_SIGNAL").unwrap());
            let token = std::env::var("OMNI_REAL_HANDOFF_TOKEN").unwrap();
            let work_dir = exe_path.parent().unwrap().to_path_buf();
            let stage_dir = exe_path.with_file_name(&stage_name);

            struct ChildCompletionGuard {
                work_dir: PathBuf,
                stage: std::sync::Arc<std::sync::Mutex<String>>,
                done: bool,
            }
            impl ChildCompletionGuard {
                fn set_stage(&self, s: &str) {
                    if let Ok(mut g) = self.stage.lock() {
                        *g = s.to_owned();
                    }
                }
                fn finish_ok(mut self) {
                    self.done = true;
                    let tmp = self.work_dir.join("child_done.txt.tmp");
                    let _ = std::fs::write(&tmp, b"ok");
                    let _ = std::fs::rename(&tmp, self.work_dir.join("child_done.txt"));
                }
            }
            impl Drop for ChildCompletionGuard {
                fn drop(&mut self) {
                    if !self.done {
                        let stage = self
                            .stage
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_else(|_| "unknown".into());
                        let tmp = self.work_dir.join("child_done.txt.tmp");
                        let _ = std::fs::write(&tmp, format!("failed_at:{stage}"));
                        let _ = std::fs::rename(&tmp, self.work_dir.join("child_done.txt"));
                    }
                }
            }

            let stage_tracker = Arc::new(std::sync::Mutex::new("acquire_lock".to_owned()));
            let completion = ChildCompletionGuard {
                work_dir: work_dir.clone(),
                stage: Arc::clone(&stage_tracker),
                done: false,
            };

            let guard = SingleInstanceGuard::acquire_named_with_timeout(
                &mutex_name,
                Duration::from_secs(5),
                Duration::from_millis(20),
            )
            .expect("child must acquire handed-off single-instance lock");
            let slot = SingleInstanceSlot::with_name(guard, mutex_name);

            completion.set_stage("run_event_loop");
            let db_path = work_dir.join("child-real-window.db");
            let viewport = egui::ViewportBuilder::default()
                .with_decorations(false)
                .with_resizable(false)
                .with_taskbar(false)
                .with_visible(false)
                .with_inner_size([BAR_WIDTH, COMPACT_HEIGHT])
                .with_title("OmniSearch-RealFrameTest");

            let exe_for_hook = exe_path.clone();
            let work_for_hook = work_dir.clone();
            let stage_for_hook = Arc::clone(&stage_tracker);
            let args_for_hook = RestartUpdateArgs {
                staging_name: stage_name,
                ready_signal: Some(signal_path),
                ready_token: Some(token),
            };
            let confirmed_real_frame = Arc::new(AtomicBool::new(false));
            let confirmed_flag = Arc::clone(&confirmed_real_frame);

            run_with_hooks(
                viewport,
                false,
                move |ctx, hwnd| {
                    let (search_tx, search_rx) = channel();
                    let fts =
                        FtsIndexEngine::open(&db_path, TwoCharStrategy::BigramIndex, None, false)
                            .unwrap();
                    let index = LocalIndexEngine::new_empty();
                    let coordinator =
                        Arc::new(Coordinator::new(index, fts, search_tx.clone(), ctx.clone()));
                    OmniSearchApp::new(
                        AppConfig::default(),
                        coordinator,
                        search_tx,
                        search_rx,
                        channel().1,
                        channel().1,
                        HotkeyHandle::default(),
                        TrayHandle::default(),
                        slot,
                        Arc::new(std::sync::atomic::AtomicIsize::new(hwnd)),
                        Arc::new(AtomicBool::new(false)),
                        true,
                        ctx,
                    )
                },
                move |desktop| {
                    *stage_for_hook.lock().unwrap() = "verify_hidden_first_frame".into();
                    let visible_before = unsafe { IsWindowVisible(desktop.hwnd as HWND) != 0 };
                    assert!(
                        !visible_before,
                        "background startup must stay hidden during first frame commit"
                    );
                    *stage_for_hook.lock().unwrap() = "confirm_update_ready".into();
                    confirm_update_ready_for(&exe_for_hook, &args_for_hook).unwrap();
                    std::fs::write(work_for_hook.join("real_frame_presented.ok"), b"ok").unwrap();
                    confirmed_flag.store(true, std::sync::atomic::Ordering::SeqCst);

                    *stage_for_hook.lock().unwrap() = "verify_hidden_wake_cycle".into();
                    crate::platform::window::wake_and_focus_window(desktop.hwnd);
                    let visible_after_wake = unsafe { IsWindowVisible(desktop.hwnd as HWND) != 0 };
                    assert!(
                        visible_after_wake,
                        "wake must show the hidden native window"
                    );
                    assert_eq!(desktop.draw().unwrap(), FrameOutcome::Presented);
                    crate::platform::window::hide_native_window(desktop.hwnd);
                    let visible_after_hide = unsafe { IsWindowVisible(desktop.hwnd as HWND) != 0 };
                    assert!(
                        !visible_after_hide,
                        "hide must hide the native window again"
                    );
                    std::fs::write(work_for_hook.join("hidden_wake_cycle.ok"), b"ok").unwrap();

                    *stage_for_hook.lock().unwrap() = "request_shutdown".into();
                    desktop.app.request_shutdown(ShutdownRequest::Exit);
                },
            )
            .unwrap();
            assert!(confirmed_real_frame.load(std::sync::atomic::Ordering::SeqCst));

            // Wait deterministically for the background cleanup thread to finish removing
            // `previous.exe` and the staging directory after the parent exits.
            completion.set_stage("wait_staging_cleanup");
            let cleanup_wait = Instant::now();
            while stage_dir.exists() && cleanup_wait.elapsed() < Duration::from_secs(6) {
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(
                !stage_dir.exists(),
                "staging dir still exists after parent exit: {}",
                stage_dir.display()
            );
            let _ = std::fs::remove_file(work_dir.join("child-real-window.db"));
            completion.finish_ok();
            return;
        }

        // Parent role: replace our own running EXE (OS maps previous.exe while we stay alive)
        // and supervise the real-window replacement child.
        let mutex_name = format!(
            "Local\\OmniSearch_RealHandoff_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let guard = SingleInstanceGuard::acquire_named(&mutex_name).unwrap();
        let slot = SingleInstanceSlot::with_name(guard, mutex_name.clone());
        let exe_bytes = std::fs::read(&exe_path).unwrap();
        let mut hooks = ReplaceHooks::default();
        let (swap, mut child) =
            replace_with_hooks(&exe_path, &exe_bytes, "v0.3.2", &mut hooks, |exe, swap| {
                Command::new(exe)
                    .env("OMNI_REAL_HANDOFF_COPY", exe)
                    .env("OMNI_REAL_HANDOFF_ROLE", "child")
                    .env("OMNI_REAL_HANDOFF_MUTEX", &mutex_name)
                    .env(
                        "OMNI_REAL_HANDOFF_STAGE",
                        swap.staging_dir.file_name().unwrap().to_str().unwrap(),
                    )
                    .env("OMNI_REAL_HANDOFF_SIGNAL", &swap.ready_signal)
                    .env("OMNI_REAL_HANDOFF_TOKEN", &swap.ready_token)
                    .args([
                        "--ignored",
                        "--exact",
                        "platform::renderer::tests::real_window_handoff_driver",
                        "--test-threads=1",
                    ])
                    .spawn()
                    .map_err(anyhow::Error::from)
            })
            .unwrap();

        let outcome =
            supervise_launched_child(&exe_path, &swap, &mut child, &slot, Duration::from_secs(12))
                .unwrap();
        assert_eq!(outcome, HandoffOutcome::Confirmed);
        std::fs::write("parent_confirmed.ok", b"ok").unwrap();
    }
}
