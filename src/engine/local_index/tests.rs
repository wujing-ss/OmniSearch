use super::*;

#[test]
fn watcher_loss_recovers_and_manual_reload_cancels_stale_retry() {
    let root = std::env::temp_dir().join(format!("omni-watcher-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let files = LocalIndexEngine::new_empty();
    files.reload_roots(vec![root.clone()], vec![], Default::default());
    let wait = |f: &dyn Fn() -> bool| {
        let now = Instant::now();
        while !f() {
            assert!(now.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&|| !files.counts().1);
    let signal = || {
        files
            .watcher
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .0
            .send(WatchMessage::Lost)
            .unwrap()
    };
    signal();
    let path = root.join("sample.txt");
    std::fs::write(&path, "ok").unwrap();
    wait(&|| files.generation.load(Ordering::Acquire) > 1 && !files.counts().1);
    assert_eq!(files.search("sample", None, &[], 10).len(), 1);
    signal();
    wait(&|| files.watch_error.lock().unwrap().is_some());
    files.reload_roots(vec![], vec![], Default::default());
    thread::sleep(Duration::from_millis(170));
    assert_eq!(files.generation.load(Ordering::Acquire), 3);
    assert!(files.search("sample", None, &[], 10).is_empty());
    std::fs::remove_file(path).unwrap();
    let _ = std::fs::remove_dir(root);
}

fn test_cache(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "omnisearch-{tag}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    FtsIndexEngine::open(
        &path,
        crate::engine::fts_index::TwoCharStrategy::BigramIndex,
        None,
        false,
    )
    .unwrap();
    path
}

#[test]
#[ignore = "one million synthetic files, run alone in release mode"]
fn benchmark_million_names() {
    fn memory_mib() -> f64 {
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(Get-Process -Id {}).PrivateMemorySize64",
                    std::process::id()
                ),
            ])
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse::<f64>()
            .unwrap()
            / 1048576.
    }
    let before = memory_mib();
    let engine = LocalIndexEngine::new_empty();
    let start = Instant::now();
    for i in 0..1_000_000 {
        let path = PathBuf::from(format!(
            r"D:\Projects\archive\project-{:05}\source\report_{i:06}.txt",
            i / 100
        ));
        engine.insert_entry_for_test(path, false);
    }
    let elapsed = start.elapsed();
    let mem = memory_mib() - before;
    assert_eq!(engine.counts().0, 1_000_000);
    println!("1M private_delta={mem:.1} MiB build={elapsed:?}");
    for q in ["r", "report", "999", "source"] {
        let mut times = Vec::new();
        for _ in 0..7 {
            let t = Instant::now();
            let hits = engine.search(q, None, &[], 100);
            times.push(t.elapsed());
            assert_eq!(hits.len(), 100);
        }
        times.sort_unstable();
        println!("query={q} median={:?}", times[3]);
    }
    let db = test_cache("million");
    let start = Instant::now();
    assert_eq!(store::persist(&db, &engine.store, || true).unwrap(), 10_000);
    println!("cache write={:?}", start.elapsed());
    let restored = RwLock::new(IndexStore::default());
    let mut first = None;
    let start = Instant::now();
    store::restore(
        &db,
        &[PathBuf::from(r"D:\Projects")],
        &HashSet::new(),
        &restored,
        |_| {
            first.get_or_insert_with(|| start.elapsed());
        },
        || true,
    )
    .unwrap();
    println!(
        "first directory={:?} all={:?}",
        first.unwrap(),
        start.elapsed()
    );
    assert_eq!(restored.read().unwrap().len, 1_000_000);
    std::fs::remove_file(db).unwrap();
}

#[test]
#[ignore = "synthetic filename search benchmark, run with --release --ignored --nocapture"]
fn benchmark_filename_search() {
    let engine = LocalIndexEngine::new_empty();
    for i in 0..100_000 {
        let id = (i * 7919) % 100_000;
        engine.insert_entry_for_test(
            PathBuf::from(format!(r"D:\Docs\Group{}\report_{id:05}.txt", id % 100)),
            false,
        );
    }
    for q in ["r", "report", "999"] {
        let mut times = Vec::new();
        for _ in 0..21 {
            let start = Instant::now();
            let hits = engine.search(q, None, &[], 100);
            times.push(start.elapsed());
            assert_eq!(hits.len(), 100);
        }
        times.sort_unstable();
        println!("query={q} median={:?} p95={:?}", times[10], times[19]);
    }
}

#[test]
fn packed_directory_survives_compaction_reinsertion_and_restart() {
    let db = test_cache("packed");
    let engine = LocalIndexEngine::new_empty();
    let root = PathBuf::from(r"D:\资料");
    let file = |i: usize| root.join(format!("项目计划-{i:03}-{}.pdf", "测".repeat(i % 21)));
    let verify = |index: &LocalIndexEngine, expected: std::ops::Range<usize>| {
        let hits = index.search("xmjh", None, &["pdf".into()], 500);
        let paths: HashSet<_> = hits.iter().map(|hit| hit.path().clone()).collect();
        assert_eq!(hits.len(), expected.len());
        assert_eq!(paths, expected.map(file).collect());
    };
    for i in 0..160 {
        engine.insert_entry_for_test(file(i), false);
    }
    for i in 0..117 {
        engine.remove_entry_for_test(&file(i));
    }
    verify(&engine, 117..160);
    for i in 0..200 {
        engine.insert_entry_for_test(file(i), false);
    }
    verify(&engine, 0..200);
    {
        let mut guard = engine.store.write().unwrap();
        guard.begin_scan();
        for i in 25..185 {
            guard.upsert(&file(i), false);
        }
        guard.finish_scan();
        assert_eq!(guard.len, 160);
        assert!(guard.contains_file(&file(25)));
        assert!(!guard.contains_file(&file(24)));
    }
    store::persist(&db, &engine.store, || true).unwrap();
    let copy = LocalIndexEngine::new_empty();
    store::restore(
        &db,
        std::slice::from_ref(&root),
        &HashSet::new(),
        &copy.store,
        |_| {},
        || true,
    )
    .unwrap();
    copy.store.write().unwrap().release_scan_cache();
    verify(&copy, 25..185);
    copy.insert_entry_for_test(file(25), true);
    verify(&copy, 26..185);
    copy.store.write().unwrap().release_scan_cache();
    copy.remove_entry_for_test(&file(26));
    verify(&copy, 27..185);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn packed_directory_preserves_native_names() {
    use std::os::windows::ffi::OsStringExt;
    let engine = LocalIndexEngine::new_empty();
    let native = std::ffi::OsString::from_wide(&[0xd800, 0x61, 0x62, 0x63]);
    let path = PathBuf::from(r"D:\native").join(native);
    let long = PathBuf::from(r"D:\native").join("项".repeat(250));
    engine.insert_entry_for_test(path.clone(), false);
    engine.insert_entry_for_test(long.clone(), false);
    assert_eq!(engine.search("项", None, &[], 1)[0].path(), &long);
    engine.remove_entry_for_test(&long);
    assert_eq!(engine.search("abc", None, &[], 1)[0].path(), &path);
    assert!(engine.store.read().unwrap().contains_file(&path));
}

#[test]
fn cache_restores_names_and_rewrites_only_changed_directories() {
    let db = test_cache("cache");
    let engine = LocalIndexEngine::new_empty();
    let dir = PathBuf::from(r"D:\Temp\Docs");
    let sub = dir.join("drafts");
    let file = dir.join("周报.pdf");
    engine.insert_entry_for_test(sub.clone(), true);
    engine.insert_entry_for_test(sub.join("a.bin"), false);
    engine.insert_entry_for_test(file.clone(), false);
    engine.insert_entry_for_test(PathBuf::from(r"D:\Other\outside.txt"), false);
    assert_eq!(store::persist(&db, &engine.store, || true).unwrap(), 3);
    engine.insert_entry_for_test(file.clone(), false);
    assert_eq!(store::persist(&db, &engine.store, || true).unwrap(), 0);
    let load = |excluded: &[&str]| {
        let copy = LocalIndexEngine::new_empty();
        store::restore(
            &db,
            std::slice::from_ref(&dir),
            &excluded.iter().map(|s| s.to_string()).collect(),
            &copy.store,
            |n| copy.indexed_count.store(n, Ordering::Relaxed),
            || true,
        )
        .unwrap();
        copy
    };
    let copy = load(&["temp", "drafts"]);
    assert_eq!(copy.counts().0, 1);
    assert_eq!(copy.search("zb", None, &["pdf".into()], 1)[0].path(), &file);
    let copy = load(&[]);
    assert_eq!(copy.counts().0, 3);
    copy.remove_entry_for_test(&sub);
    store::persist(&db, &copy.store, || true).unwrap();
    assert_eq!(load(&[]).counts().0, 1);
    std::fs::remove_file(db).unwrap();
}

#[test]
#[ignore = "needs a built worker and an OCR test image"]
fn image_scope_scan_update_and_removal() {
    let source = PathBuf::from(std::env::var_os("OMNI_OCR_TEST_IMAGE").unwrap());
    let db = test_cache("ocr-scan");
    let root = db.with_extension("folder");
    let shots = root.join("shots");
    let other = root.join("shots-other.png");
    let image = shots.join("001.png");
    std::fs::create_dir_all(&shots).unwrap();
    std::fs::copy(&source, &image).unwrap();
    std::fs::copy(&source, &other).unwrap();
    let fts = FtsIndexEngine::open(
        &db,
        crate::engine::fts_index::TwoCharStrategy::BigramIndex,
        None,
        true,
    )
    .unwrap();
    let types = ContentFileTypes {
        ocr: true,
        ocr_dirs: vec![shots.clone()],
        ocr_idle: false,
        ..Default::default()
    };
    let files = LocalIndexEngine::new(
        vec![root.clone()],
        vec![],
        types.clone(),
        Some(fts.clone()),
        None,
        Arc::new(Usage::open(Path::new(":memory:")).unwrap()),
    );
    let wait = |path: &Path, ready: bool| {
        let until = Instant::now() + Duration::from_secs(12);
        while files.counts().1 || fts.get_cached_body(path).is_some() != ready {
            assert!(Instant::now() < until, "{:?}", fts.ocr_status());
            thread::sleep(Duration::from_millis(50));
        }
    };
    wait(&image, true);
    assert!(fts.get_cached_body(&other).is_none());
    files.reload_roots(vec![root.clone()], vec![], types);
    wait(&image, true);
    assert_eq!(fts.ocr_status().0, 0);
    let new = shots.join("002.png");
    std::fs::copy(&source, &new).unwrap();
    wait(&new, true);
    std::fs::remove_file(&new).unwrap();
    wait(&new, false);
    files.reload_roots(vec![root.clone()], vec![], ContentFileTypes::default());
    wait(&image, false);
    assert!(fts.image_lines(&image).is_empty());
    std::fs::remove_file(image).unwrap();
    std::fs::remove_file(other).unwrap();
    std::fs::remove_dir(shots).unwrap();
    drop(files);
    let _ = std::fs::remove_dir(root);
}

#[test]
fn scan_reconciles_offline_changes_and_watches_directory_moves() {
    use std::fs;
    fn wait_until(check: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(8);
        while !check() {
            assert!(Instant::now() < until, "index did not converge");
            thread::sleep(Duration::from_millis(50));
        }
    }
    let db = test_cache("scan");
    let root = db.with_extension("folder");
    fs::create_dir(&root).unwrap();
    let old = root.join("offline.txt");
    let new = root.join("new.txt");
    fs::write(&old, "before").unwrap();
    let open = || {
        let fts = FtsIndexEngine::open(
            &db,
            crate::engine::fts_index::TwoCharStrategy::BigramIndex,
            None,
            false,
        )
        .unwrap();
        let engine = LocalIndexEngine::new(
            vec![root.clone()],
            vec!["temp".into()],
            ContentFileTypes::default(),
            Some(fts),
            None,
            Arc::new(Usage::open(Path::new(":memory:")).unwrap()),
        );
        wait_until(|| !engine.counts().1);
        engine
    };
    let has =
        |engine: &LocalIndexEngine, path: &Path| engine.store.read().unwrap().contains_file(path);
    let engine = open();
    assert!(has(&engine, &old));
    drop(engine);
    fs::rename(&old, &new).unwrap();
    let engine = open();
    assert!(has(&engine, &new) && !has(&engine, &old));
    let moved = root.join("moved");
    let staging = db.with_extension("staging");
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join("child.bin"), "watch").unwrap();
    fs::rename(&staging, &moved).unwrap();
    wait_until(|| has(&engine, &moved.join("child.bin")));
    fs::rename(&moved, &staging).unwrap();
    wait_until(|| !has(&engine, &moved.join("child.bin")));
    drop(engine);
    fs::remove_file(staging.join("child.bin")).unwrap();
    fs::remove_dir(staging).unwrap();
    fs::remove_file(new).unwrap();
    wait_until(|| fs::remove_dir(&root).is_ok() || !root.exists());
    wait_until(|| fs::remove_file(&db).is_ok() || !db.exists());
}

#[test]
fn path_only_ties_keep_the_shortest_and_lexically_first_hits() {
    let engine = LocalIndexEngine::new_empty();
    for dir in ["z", "a", "archive"] {
        for i in (0..60).rev() {
            engine.insert_entry_for_test(
                PathBuf::from(format!(r"D:\{dir}\Source\file{i}.txt")),
                false,
            );
        }
    }
    for q in [
        "source", "Source", "soUrce", "src", "f1", "e2", "file", "12",
    ] {
        let all = engine.search(q, None, &[], 500);
        let top = engine.search(q, None, &[], 7);
        assert_eq!(top.len(), all.len().min(7));
        for (actual, expected) in top.iter().zip(&all) {
            assert_eq!(actual.path(), expected.path(), "{q}");
        }
    }
}

#[test]
fn pruning_preserves_path_matches_and_top_results() {
    let engine = LocalIndexEngine::new_empty();
    for path in [
        r"D:\re\Port.TXT",
        r"D:\report\Data.md",
        r"D:\repo\Notes.rst",
        r"D:\Doc\report-3.txt",
        r"D:\Doc\REPORT.rs",
        r"D:\毕设\预算.txt",
        r"D:\预算\plan.txt",
        r"D:\报告\Résumé.md",
        r"D:\foo\alpha99.txt",
    ] {
        engine.insert_entry_for_test(path.into(), false);
    }
    let paths = |hits: Vec<UnifiedHit>| {
        hits.into_iter()
            .map(|h| h.path().clone())
            .collect::<Vec<_>>()
    };
    for q in [
        "report", "Port", "r", "99", "ys", "预算", "resume", "^alpha", "!txt", "re port",
    ] {
        let all = paths(engine.search(q, None, &[], 100));
        assert!(!all.is_empty(), "{q}");
        for limit in 1..=all.len() {
            assert_eq!(
                paths(engine.search(q, None, &[], limit)),
                all[..limit],
                "{q}"
            );
        }
    }
    let found = paths(engine.search("report", None, &[".TXT".into()], 100));
    assert!(found.contains(&PathBuf::from(r"D:\re\Port.TXT")));
    assert!(
        paths(engine.search("预算", None, &[], 10)).contains(&PathBuf::from(r"D:\预算\plan.txt"))
    );
}

#[test]
fn ascii_prefix_optimization_preserves_matcher_scores() {
    let engine = LocalIndexEngine::new_empty();
    for name in [
        "report",
        "report_report.md",
        "reporting.txt",
        "report22.exe",
        "r.Report",
    ] {
        engine.insert_entry_for_test(PathBuf::from(r"D:\docs").join(name), false);
    }
    for q in ["r", "re", "report"] {
        let pattern = Pattern::parse(q, CaseMatching::Smart, Normalization::Smart);
        let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
        for hit in engine.search(q, None, &[], 10) {
            if let UnifiedHit::Filename { name, score, .. } = hit {
                let ns = pattern
                    .score(Utf32Str::Ascii(name.as_bytes()), &mut matcher)
                    .unwrap();
                assert_eq!(score, ns * 2 + name_prefix_bonus(&name, q), "{q} in {name}");
            }
        }
    }
}

#[test]
fn recent_opens_affect_top_one_but_do_not_override_exact_match() {
    let engine = LocalIndexEngine::new_empty();
    let first = PathBuf::from(r"D:\a\report.txt");
    let frequent = PathBuf::from(r"D:\z\report.txt");
    for path in [&first, &frequent] {
        engine.insert_entry_for_test(path.clone(), false);
    }
    let top = || engine.search("report", None, &[], 1)[0].path().to_owned();
    assert_eq!(top(), first);
    engine.usage.record(&frequent).unwrap();
    assert_eq!(top(), frequent);
    engine.usage.set_enabled(false).unwrap();
    assert_eq!(top(), first);
    engine.usage.set_enabled(true).unwrap();
    let exact = PathBuf::from(r"D:\z\report");
    engine.insert_entry_for_test(exact.clone(), false);
    assert_eq!(top(), exact);
    engine.usage.clear().unwrap();
    engine.remove_entry_for_test(&exact);
    assert_eq!(top(), first);
}

#[test]
fn limited_results_match_full_ranking_and_break_ties_by_path() {
    let engine = LocalIndexEngine::new_empty();
    for dir in ('a'..='z').rev() {
        for name in ["报告.txt", "report.txt", "report", "my_report.pdf"] {
            engine.insert_entry_for_test(PathBuf::from(format!(r"D:\{dir}\{name}")), false);
        }
    }
    for query in ["report", "bg", "报告", "txt"] {
        let all = engine.search(query, None, &[], usize::MAX);
        let top = engine.search(query, None, &[], 5);
        assert_eq!(top.len(), 5);
        assert_eq!(top[0].path().parent().unwrap(), Path::new(r"D:\a"));
        for (a, b) in top.iter().zip(&all) {
            assert_eq!(a.path(), b.path());
        }
        assert!(engine.search(query, None, &[], 0).is_empty());
    }
}

#[test]
fn cancelled_filename_scan_stops_before_ranking_all_entries() {
    let engine = LocalIndexEngine::new_empty();
    for i in 0..1024 {
        engine.insert_entry_for_test(PathBuf::from(format!(r"D:\test_{i}.txt")), false);
    }
    let checks = std::cell::Cell::new(0);
    let hits = engine.search_cancellable("test", None, &[], 10, || {
        checks.set(checks.get() + 1);
        checks.get() == 2
    });
    assert!(hits.is_empty());
    assert_eq!(checks.get(), 2);
}

#[test]
fn test_local_index_pinyin_and_scope() {
    let engine = LocalIndexEngine::new_empty();
    engine.insert_entry_for_test(PathBuf::from(r"D:\Docs\周报-项目进展.pdf"), false);
    engine.insert_entry_for_test(PathBuf::from(r"D:\Projects\OmniSearch\src\main.rs"), false);
    engine.insert_entry_for_test(PathBuf::from(r"D:\Projects\OmniSearch"), true);

    let py_hits = engine.search("zb", None, &[], 20);
    assert!(!py_hits.is_empty());
    assert_eq!(py_hits[0].name(), "周报-项目进展.pdf");

    let scope = PathBuf::from(r"D:\Projects\OmniSearch");
    let scoped = engine.search("main", Some(&scope), &[], 20);
    assert_eq!(scoped.len(), 1);
}

#[test]
fn test_local_index_remove_directory_removes_children() {
    let engine = LocalIndexEngine::new_empty();
    engine.insert_entry_for_test(PathBuf::from(r"D:\Temp\foo"), true);
    engine.insert_entry_for_test(PathBuf::from(r"D:\Temp\foo\a.txt"), false);
    engine.insert_entry_for_test(PathBuf::from(r"D:\Temp\bar\b.txt"), false);

    assert_eq!(engine.counts().0, 3);
    engine.remove_entry_for_test(Path::new(r"D:\Temp\foo"));
    assert_eq!(engine.counts().0, 1);

    let hits = engine.search("txt", None, &[], 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path(), &PathBuf::from(r"D:\Temp\bar\b.txt"));
}

#[test]
fn test_dedupe_roots() {
    let deduped = dedupe_roots(vec![
        PathBuf::from(r"D:\Documents"),
        PathBuf::from(r"D:\"),
        PathBuf::from(r"D:\个人资料"),
        PathBuf::from(r"C:\Users\Example\Desktop"),
    ]);
    assert_eq!(
        deduped,
        vec![
            PathBuf::from(r"D:\"),
            PathBuf::from(r"C:\Users\Example\Desktop"),
        ]
    );
}

#[test]
fn test_prioritize_root_subdirs() {
    let sorted = prioritize_subdir_list(vec![
        PathBuf::from(r"D:\app"),
        PathBuf::from(r"D:\.cache"),
        PathBuf::from(r"D:\code"),
        PathBuf::from(r"D:\个人资料"),
        PathBuf::from(r"D:\Documents"),
        PathBuf::from(r"D:\CloudMusic"),
    ]);
    let names: Vec<String> = sorted
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    // Tier 0 (Documents, code, 个人资料) must all precede Tier 1 (CloudMusic) & Tier 2 (.cache, app)
    assert!(
        names.iter().position(|n| n == "code").unwrap()
            < names.iter().position(|n| n == "app").unwrap()
    );
    assert!(
        names.iter().position(|n| n == "个人资料").unwrap()
            < names.iter().position(|n| n == "app").unwrap()
    );
    assert!(
        names.iter().position(|n| n == "Documents").unwrap()
            < names.iter().position(|n| n == "CloudMusic").unwrap()
    );
}
