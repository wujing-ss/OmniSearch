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

enum UserEvent {
    Repaint(Instant),
    AccessKit(accesskit_winit::Event),
}

impl From<accesskit_winit::Event> for UserEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

pub fn run(
    viewport: egui::ViewportBuilder,
    show: bool,
    create: impl FnOnce(egui::Context, isize) -> OmniSearchApp,
) -> Result<()> {
    let events = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = events.create_proxy();
    let mut runner = Runner {
        init: Some(move |events: &ActiveEventLoop| {
            let mut desktop = Desktop::new(events, viewport, proxy, create)?;
            desktop.draw()?;
            crate::update::finish_restart();
            if show {
                desktop.window.set_visible(true);
                desktop.window.focus_window();
            }
            Ok(desktop)
        }),
        desktop: None,
        next: None,
        error: None,
    };
    events.run_app(&mut runner)?;
    runner.error.map_or(Ok(()), Err)
}

struct Desktop {
    app: OmniSearchApp,
    egui: EguiGlow,
    layered: LayeredSurface,
    hwnd: isize,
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
            context,
            surface,
            window,
        })
    }

    fn draw(&mut self) -> Result<()> {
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

        // Viewport commands may resize the HWND during run. Never publish the old
        // frame at that point: UpdateLayeredWindow would resize the window back.
        if window.inner_size() != size {
            window.request_redraw();
            return Ok(());
        }
        let (w, h) = (size.width, size.height);
        if w == 0 || h == 0 {
            return Ok(());
        }
        self.egui.painter.clear([w, h], [0.; 4]);
        self.egui.paint(window);
        let gl = self.egui.painter.gl();
        if !self.layered.present_bgra(self.hwnd, w, h, |pixels| unsafe {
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
        }) {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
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
    next: Option<Instant>,
    error: Option<Box<dyn Error>>,
}

impl<F: FnOnce(&ActiveEventLoop) -> Result<Desktop>> ApplicationHandler<UserEvent> for Runner<F> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        let Some(init) = self.init.take() else { return };
        match init(events) {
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
                if let Err(err) = d.draw() {
                    self.error = Some(err);
                    events.exit();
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
            WindowEvent::Resized(_) => d.window.resize_surface(&d.surface, &d.context),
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
        let update_at = self.desktop.as_mut().and_then(|d| d.app.poll_updates());
        // A hidden HWND won't get WM_PAINT. Always let the loop sleep after
        // requesting a redraw, until a timer or a hotkey/tray event wakes it.
        if let Some(next) = self.next {
            if next <= Instant::now() {
                self.next = None;
                if let Some(d) = &self.desktop {
                    d.window.request_redraw();
                }
            }
        }
        let next = self.next.into_iter().chain(update_at).min();
        events.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}
