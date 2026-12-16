#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clip;
mod config;
mod engine;
mod extract;
mod lifecycle;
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
use crate::lifecycle::{
    LockAcquireError, SingleInstanceGuard, SingleInstanceSlot, DEFAULT_INSTANCE_MUTEX,
    RESTART_LOCK_POLL_INTERVAL, RESTART_LOCK_WAIT_TIMEOUT,
};
use crate::model::SearchEvent;
use crate::platform::tray::{self, TrayCommand};
use crate::platform::{hotkey, icon, window};
use crate::ui::app::{OmniSearchApp, BAR_WIDTH, COMPACT_HEIGHT};
use std::sync::atomic::{AtomicBool, AtomicIsize};
use std::sync::mpsc;
use std::sync::Arc;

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
    if mode == Some("--recover-update") {
        if let Some(stage_dir) = std::env::args_os().nth(2) {
            let outcome = update::installer::recover_from_staging(
                std::path::Path::new(&stage_dir),
                std::env::args_os().any(|a| a == "--force"),
            )?;
            eprintln!("[OmniSearch] update recovery outcome: {outcome:?}");
        }
        return Ok(());
    }
    let restarting_storage = mode == Some("--restart-storage");
    let restarting_update = mode == Some("--restart-update");
    let guard_result = if restarting_storage || restarting_update {
        SingleInstanceGuard::try_acquire_named_with_timeout(
            DEFAULT_INSTANCE_MUTEX,
            RESTART_LOCK_WAIT_TIMEOUT,
            RESTART_LOCK_POLL_INTERVAL,
        )
    } else {
        SingleInstanceGuard::try_acquire()
    };
    let instance_guard = match guard_result {
        Ok(guard) => guard,
        Err(LockAcquireError::OsError(code)) => {
            storage::notice(&format!(
                "无法创建单实例互斥锁（系统错误码：{code}），为避免并发写库已阻止启动。"
            ));
            return Err(format!("CreateMutexW failed with Win32 error {code}").into());
        }
        Err(LockAcquireError::AlreadyRunning) => {
            if restarting_storage {
                storage::notice(
                    "等待旧的 OmniSearch 进程退出超时，未能开始迁移数据目录。请手动退出旧进程后重试。",
                );
                return Err("waiting for previous instance lock timed out".into());
            }
            if restarting_update {
                storage::notice(
                    "等待旧的 OmniSearch 进程退出超时，未能完成更新启动。请手动退出旧进程后重试。",
                );
                return Err("waiting for previous instance lock timed out".into());
            }
            return Ok(());
        }
    };
    let instance_slot = SingleInstanceSlot::new(instance_guard);
    if !restarting_update {
        if let Ok(exe_dir) = std::env::current_exe().and_then(|p| {
            p.parent()
                .map(std::path::Path::to_path_buf)
                .ok_or_else(|| std::io::Error::other("missing exe parent"))
        }) {
            update::cleanup_safe_leftover_stagings(&exe_dir);
        }
    }
    if let Err(err) = storage::initialize(restarting_storage) {
        storage::notice(&format!(
            "无法打开数据目录。请检查磁盘和目录设置后重试。\n{err:#}"
        ));
        return Err(err.into());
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
        create_app(config, start_hidden, ctx, hwnd, instance_slot)
    })
}

pub(crate) fn build_coordinator(
    config: &AppConfig,
    search_tx: mpsc::Sender<SearchEvent>,
    ctx: &egui::Context,
    is_visible: &Arc<AtomicBool>,
) -> anyhow::Result<Arc<Coordinator>> {
    let on_index_change: engine::IndexChanged = {
        let ctx = ctx.clone();
        let visible = Arc::clone(is_visible);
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
    )?;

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
    let coordinator = Arc::new(Coordinator::new(
        local_index,
        fts_index,
        search_tx,
        ctx.clone(),
    ));
    coordinator
        .clip()
        .configure(config, coordinator.index_db_path(), ctx);
    Ok(coordinator)
}

fn create_app(
    config: AppConfig,
    start_hidden: bool,
    ctx: egui::Context,
    hwnd: isize,
    instance_slot: SingleInstanceSlot,
) -> OmniSearchApp {
    load_chinese_fonts(&ctx);
    let (search_tx, search_rx) = mpsc::channel::<SearchEvent>();
    let (hotkey_tx, hotkey_rx) = mpsc::channel::<()>();
    let (tray_tx, tray_rx) = mpsc::channel::<TrayCommand>();

    let app_hwnd = Arc::new(AtomicIsize::new(hwnd));
    let is_visible = Arc::new(AtomicBool::new(!start_hidden));

    let coordinator = build_coordinator(&config, search_tx.clone(), &ctx, &is_visible)
        .expect("failed to open index.db");

    let hotkey_handle = hotkey::start_double_ctrl_hook(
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
        search_tx,
        search_rx,
        hotkey_rx,
        tray_rx,
        hotkey_handle,
        tray_handle,
        instance_slot,
        app_hwnd,
        is_visible,
        start_hidden,
        ctx,
    )
}
