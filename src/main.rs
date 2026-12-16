#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clip;
mod config;
mod engine;
mod extract;
mod model;
mod ocr;
mod platform;
mod plugins;
mod storage;
mod ui;
mod update;

use crate::config::AppConfig;
use crate::engine::coordinator::Coordinator;
use crate::engine::fts_index::{FtsIndexEngine, TwoCharStrategy};
use crate::engine::local_index::LocalIndexEngine;
use crate::model::SearchEvent;
use crate::platform::tray::{self, TrayCommand};
use crate::platform::{hotkey, icon, window};
use crate::ui::app::{OmniSearchApp, BAR_WIDTH, COMPACT_HEIGHT};
use std::sync::atomic::{AtomicBool, AtomicIsize};
use std::sync::mpsc;
use std::sync::Arc;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        unsafe {
            let handle = CreateMutexW(
                std::ptr::null(),
                1,
                w!("Local\\OmniSearch_SingleInstance_Mutex"),
            );
            if handle.is_null() {
                return Some(Self(std::ptr::null_mut()));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn load_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    if let Some(font) = platform::fonts::chinese(false) {
        fonts.font_data.insert("cjk".to_owned(), font);
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "cjk".to_owned());
        }
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.push("cjk".to_owned());
        }
    }

    // Seed "bold" family with Proportional fallbacks so bold_font() never panics even on minimal OS setups.
    let mut bold_family = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if let Some(font) = platform::fonts::chinese(true) {
        fonts.font_data.insert("cjk_bold".to_owned(), font);
        bold_family.insert(0, "cjk_bold".to_owned());
    }
    fonts
        .families
        .insert(egui::FontFamily::Name("bold".into()), bold_family);

    ctx.set_fonts(fonts);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arg = std::env::args_os().nth(1);
    let mode = arg.as_deref().and_then(|s| s.to_str());
    if mode == Some("--ocr-worker") {
        ocr::worker();
        return Ok(());
    }
    let restarting = mode == Some("--restart-storage");
    let mut guard = SingleInstanceGuard::acquire();
    if restarting || mode == Some("--restart-update") {
        for _ in 0..200 {
            if guard.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            guard = SingleInstanceGuard::acquire();
        }
    }
    let Some(_instance_guard) = guard else {
        return Ok(());
    };
    if let Err(err) = storage::initialize(restarting) {
        storage::notice(&format!(
            "无法打开数据目录。请检查磁盘和目录设置后重试。\n{err:#}"
        ));
        return Ok(());
    }

    let config = AppConfig::load();
    let start_hidden =
        std::env::args_os().any(|a| a == "--background" || a == "--minimized") && !config.pinned;

    let viewport = egui::ViewportBuilder::default()
        .with_decorations(false)
        .with_window_level(window::window_level(config.pinned))
        .with_resizable(false)
        .with_taskbar(false)
        .with_visible(false)
        .with_icon(icon::create_egui_icon())
        .with_inner_size([BAR_WIDTH, COMPACT_HEIGHT])
        .with_title("OmniSearch");
    platform::renderer::run(viewport, !start_hidden, move |ctx, hwnd| {
        create_app(config, start_hidden, ctx, hwnd)
    })
}

fn create_app(
    config: AppConfig,
    start_hidden: bool,
    ctx: egui::Context,
    hwnd: isize,
) -> OmniSearchApp {
    load_chinese_fonts(&ctx);
    let (search_tx, search_rx) = mpsc::channel::<SearchEvent>();
    let (hotkey_tx, hotkey_rx) = mpsc::channel::<()>();
    let (tray_tx, tray_rx) = mpsc::channel::<TrayCommand>();

    let app_hwnd = Arc::new(AtomicIsize::new(hwnd));
    let is_visible = Arc::new(AtomicBool::new(!start_hidden));

    let on_index_change: engine::IndexChanged = {
        let ctx = ctx.clone();
        let visible = Arc::clone(&is_visible);
        Arc::new(move || {
            if visible.load(std::sync::atomic::Ordering::Relaxed) {
                ctx.request_repaint();
            }
        })
    };

    let db_path = FtsIndexEngine::default_db_path();
    let fts_index = FtsIndexEngine::open(
        &db_path,
        TwoCharStrategy::BigramIndex,
        Some(Arc::clone(&on_index_change)),
        true,
    )
    .expect("failed to open index.db");

    fts_index.set_index_policy(config.indexing);
    let local_index = LocalIndexEngine::new(
        config.index_roots.clone(),
        config.exclude_dirs.clone(),
        config.content_types.clone(),
        Some(Arc::clone(&fts_index)),
        Some(on_index_change),
        Arc::new(
            engine::usage::Usage::open(&db_path.with_file_name("usage.db"))
                .or_else(|_| engine::usage::Usage::open(std::path::Path::new(":memory:")))
                .expect("usage database"),
        ),
    );
    let coordinator = Coordinator::new(local_index, fts_index, search_tx, ctx.clone());

    hotkey::start_double_ctrl_hook(
        hotkey_tx,
        ctx.clone(),
        Arc::clone(&app_hwnd),
        Arc::clone(&is_visible),
    );
    let tray_handle = tray::start_system_tray(
        tray_tx,
        ctx.clone(),
        Arc::clone(&app_hwnd),
        Arc::clone(&is_visible),
    );

    OmniSearchApp::new(
        config,
        coordinator,
        search_rx,
        hotkey_rx,
        tray_rx,
        tray_handle,
        app_hwnd,
        is_visible,
        start_hidden,
        ctx,
    )
}
