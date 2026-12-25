use super::window::{clamp_window_pos_to_monitor, window_size};
use super::*;

pub(super) fn test_app(name: &str) -> (OmniSearchApp, egui::Context, PathBuf) {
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

fn press(app: &mut OmniSearchApp, ctx: &egui::Context, modifiers: egui::Modifiers, key: egui::Key) {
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
    let next = |app: &mut OmniSearchApp| press(app, &ctx, egui::Modifiers::CTRL, egui::Key::Tab);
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
    assert!(app.can_suggest());
    assert!(!app.suggesting());
    app.config.suggest_apps = false;
    assert!(!app.can_suggest());
    assert!(!app.suggesting());
    app.config.suggest_apps = true;
    app.locked_scope = Some("private".into());
    assert!(!app.can_suggest());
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
        assert_eq!(app.can_suggest(), expected == QueryIntent::Blended);
        assert!(!app.suggesting());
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
fn empty_query_hides_frequent_apps_until_arrow_down() {
    let (mut app, ctx, db) = test_app("empty-suggest-toggle");
    crate::load_chinese_fonts(&ctx);
    app.apps = crate::engine::apps::Catalog::with_test_favorites(&[
        ("Google Chrome", r"shell:AppsFolder\Chrome"),
        ("WeChat", r"shell:AppsFolder\WeChat"),
    ]);
    let render_frame = |app: &mut OmniSearchApp| {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, app.window.current_size)),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.render(ctx));
    };

    // 1. Default wake with empty query stays compact and hides suggestions.
    app.show_window(&ctx);
    render_frame(&mut app);
    assert!(!app.show_suggestions);
    assert!(!app.suggesting());
    assert!(!app.show_results());
    assert!(app.search.results.hits.is_empty());
    assert_eq!(app.window.current_size.y, COMPACT_HEIGHT);

    // 2. First ArrowDown expands suggestions and selects index 0.
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowDown);
    render_frame(&mut app);
    assert!(app.show_suggestions);
    assert!(app.suggesting());
    assert!(app.show_results());
    assert_eq!(app.search.results.hits.len(), 2);
    assert_eq!(app.search.results.selected_idx, 0);
    assert!(app.window.current_size.y > COMPACT_HEIGHT);

    // 3. Second ArrowDown moves selection to index 1.
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowDown);
    assert_eq!(app.search.results.selected_idx, 1);

    // 4. ArrowUp from index 1 navigates up instead of recalling history.
    app.tools.remember("budget");
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowUp);
    assert_eq!(app.search.results.selected_idx, 0);
    assert!(app.query_text.is_empty());
    assert!(app.suggesting());

    // 5. ArrowUp at index 0 collapses back to compact bar.
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowUp);
    render_frame(&mut app);
    assert!(!app.show_suggestions);
    assert!(!app.suggesting());
    assert!(!app.show_results());
    assert!(app.search.results.hits.is_empty());
    assert_eq!(app.window.current_size.y, COMPACT_HEIGHT);

    // 6. ArrowUp while collapsed recalls search history.
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowUp);
    assert_eq!(app.query_text, "budget");
    assert!(!app.show_suggestions);

    // 7. ArrowDown does nothing when suggest_apps is disabled.
    app.clear_search_state();
    app.config.suggest_apps = false;
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowDown);
    assert!(!app.show_suggestions);
    assert!(!app.suggesting());
    assert!(app.search.results.hits.is_empty());

    // 8. Hiding and re-showing resets show_suggestions to false.
    app.config.suggest_apps = true;
    press(&mut app, &ctx, egui::Modifiers::NONE, egui::Key::ArrowDown);
    assert!(app.show_suggestions);
    app.hide_window(&ctx);
    app.show_window(&ctx);
    assert!(!app.show_suggestions);
    assert!(app.search.results.hits.is_empty());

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
        CreateWindowExW, DestroyWindow, GetWindowLongW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_TOPMOST,
        WS_POPUP,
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
        crate::storage::launch_storage_migration_with(dir.path(), &target, &missing_exe).is_err()
    );
    assert!(!dir.path().join("move-data.json").exists());
}
