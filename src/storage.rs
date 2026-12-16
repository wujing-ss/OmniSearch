//! Data directory locator, transactional SQLite-backed migration, and one-way path resolution.
//! The locator stays in AppData. All data paths are fixed for the process lifetime.
pub mod paths;
pub mod presenter;

use anyhow::{ensure, Context, Result};
pub use paths::{
    is_data_file_in, paths_equivalent, resolve_vectors_path, StorageRoots,
    CLIP_PLUGIN_RELATIVE_DIR, LOCATOR_FILE, LOCATOR_TEMP_FILE, MANAGED_FILES, MOVE_REQUEST_FILE,
};
pub use presenter::{MigrationEvent, MigrationFile, MigrationPresenter, WindowsMigrationPresenter};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

#[cfg(test)]
mod test_override {
    use super::*;
    use std::sync::{Mutex, MutexGuard, RwLock};

    #[derive(Clone)]
    pub(crate) struct OverrideState {
        pub roots: StorageRoots,
        pub active_dir: Option<PathBuf>,
    }

    static OVERRIDE_LOCK: Mutex<()> = Mutex::new(());
    static OVERRIDE_STATE: RwLock<Option<OverrideState>> = RwLock::new(None);

    pub(crate) struct StorageTestGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl StorageTestGuard {
        pub(crate) fn install(roots: StorageRoots, active_dir: Option<PathBuf>) -> Self {
            let lock = OVERRIDE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            *OVERRIDE_STATE.write().unwrap() = Some(OverrideState { roots, active_dir });
            Self { _lock: lock }
        }
    }

    impl Drop for StorageTestGuard {
        fn drop(&mut self) {
            *OVERRIDE_STATE.write().unwrap() = None;
        }
    }

    pub(crate) fn current() -> Option<OverrideState> {
        OVERRIDE_STATE.read().ok().and_then(|g| g.clone())
    }
}

fn active_roots() -> StorageRoots {
    #[cfg(test)]
    if let Some(ov) = test_override::current() {
        return ov.roots;
    }
    StorageRoots::system()
}

pub fn default_dir() -> PathBuf {
    active_roots().default_data_dir
}

pub fn directory() -> PathBuf {
    #[cfg(test)]
    if let Some(ov) = test_override::current() {
        return ov.active_dir.unwrap_or(ov.roots.default_data_dir);
    }
    DIRECTORY.get().cloned().unwrap_or_else(default_dir)
}

// A custom data folder can itself be inside an indexed drive. Feeding our
// own WAL writes back into the watcher would keep generating index updates.
pub fn is_data_file(path: &Path) -> bool {
    #[cfg(test)]
    if let Some(ov) = test_override::current() {
        let Some(dir) = ov.active_dir else {
            return false;
        };
        return is_data_file_in(&dir, path);
    }
    let Some(dir) = DIRECTORY.get() else {
        return false;
    };
    is_data_file_in(dir, path)
}

#[cfg(test)]
pub fn vectors() -> PathBuf {
    let roots = active_roots();
    resolve_vectors_path(&directory(), &roots)
}

/// Resolves the `vectors.db` path corresponding to an `index.db` location using
/// the exact same production path-resolution rules.
pub fn vectors_for_db(db_path: &Path) -> PathBuf {
    let roots = active_roots();
    match db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(active_dir) => resolve_vectors_path(active_dir, &roots),
        None => resolve_vectors_path(&directory(), &roots),
    }
}

pub fn notice(text: &str) {
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            crate::platform::to_wide_null(text).as_ptr(),
            windows_sys::core::w!("OmniSearch"),
            MB_OK | MB_ICONWARNING,
        );
    }
}

pub fn read_directory_with(home: &Path) -> Result<PathBuf> {
    let locator = home.join(LOCATOR_FILE);
    if !locator.try_exists()? {
        return Ok(home.to_owned());
    }
    let dir: PathBuf = serde_json::from_slice(&fs::read(&locator)?)
        .with_context(|| locator.display().to_string())?;
    // Backward compatibility: v0.3.1 left a self-pointing data-dir.json when returning
    // to the default directory. Treat it as default (allowing fresh DB creation) and clean it.
    if paths_equivalent(&dir, home) {
        let _ = fs::remove_file(&locator);
        return Ok(home.to_owned());
    }
    ensure!(
        dir.is_absolute()
            && dir.is_dir()
            && dir.join("index.db").is_file()
            && (dir.join("config.json").is_file() || dir.join("config.json.bak").is_file()),
        "数据目录不可用：{}\n位置记录：{}",
        dir.display(),
        locator.display()
    );
    Ok(dir)
}

pub fn initialize(restarting: bool) -> Result<()> {
    let roots = active_roots();
    let current =
        initialize_with_roots(&roots, restarting, WindowsMigrationPresenter::open, notice)?;
    DIRECTORY
        .set(current)
        .map_err(|_| anyhow::anyhow!("重复初始化数据目录"))
}

fn initialize_with_roots<P, F, N>(
    roots: &StorageRoots,
    restarting: bool,
    make_presenter: F,
    mut warn: N,
) -> Result<PathBuf>
where
    P: MigrationPresenter,
    F: FnOnce(&Path) -> P,
    N: FnMut(&str),
{
    let home = &roots.default_data_dir;
    let mut current = read_directory_with(home)?;
    if restarting {
        let request = home.join(MOVE_REQUEST_FILE);
        let result = (|| -> Result<(Vec<PathBuf>, bool)> {
            let data = fs::read(&request)?;
            fs::remove_file(&request)?;
            let target: PathBuf = serde_json::from_slice(&data)?;
            let vectors = resolve_vectors_path(&current, roots);
            let mut presenter = make_presenter(&target);
            let leftovers = migrate_with(
                home,
                &current,
                &target,
                &vectors,
                &mut presenter,
                available_disk_bytes,
                |p| fs::remove_file(p),
            )?;
            let fallback = presenter.used_fallback();
            current = target;
            Ok((leftovers, fallback))
        })();
        match result {
            Err(e) => warn(&format!("迁移失败，继续使用原目录。\n{e:#}")),
            Ok((leftovers, _)) if !leftovers.is_empty() => {
                warn("迁移成功，部分旧文件未能清除，请检查原目录。")
            }
            Ok((_, true)) => {
                warn("数据目录迁移已完成（系统进度窗口不可用，已在后台完成迁移）。");
            }
            Ok(_) => {}
        }
    }
    Ok(current)
}

fn validate(source: &Path, target: &Path) -> Result<()> {
    ensure!(
        target.is_absolute() && target.is_dir(),
        "请选择已有的本地目录"
    );
    ensure!(!paths_equivalent(source, target), "已在使用该目录");
    for name in MANAGED_FILES.iter().copied().chain(["config.json.new"]) {
        let file = target.join(name);
        ensure!(
            !file.try_exists()?,
            "目标已包含 {}，请另选目录",
            file.display()
        );
        if name.ends_with(".db") {
            for suffix in ["-wal", "-shm", "-journal"] {
                ensure!(
                    !target.join(format!("{name}{suffix}")).try_exists()?,
                    "目标目录已有数据库日志"
                );
            }
        }
    }
    Ok(())
}

pub fn prepare_move_request(
    owner: isize,
    target: &Path,
    config: &crate::config::AppConfig,
) -> Result<bool> {
    let current = directory();
    validate(&current, target)?;
    let message = format!("将索引、配置、使用记录和图片向量库从\n{}\n迁移到\n{}\n\n校验成功后删除原文件。插件和模型保留原位。迁移较大索引可能需要几分钟，期间请勿拔出磁盘。现在重启并迁移？", current.display(), target.display());
    let answer = unsafe {
        MessageBoxW(
            owner as _,
            crate::platform::to_wide_null(message).as_ptr(),
            windows_sys::core::w!("迁移 OmniSearch 数据"),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        )
    };
    if answer != IDYES {
        return Ok(false);
    }
    // Keep the existing .bak intact unless a missing or damaged config needs recovery.
    if fs::read(current.join("config.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<crate::config::AppConfig>(&bytes).ok())
        .is_none()
    {
        config.save()?;
    }
    Ok(true)
}

pub fn launch_storage_migration_child(target: &Path) -> Result<()> {
    let exe = std::env::current_exe()?;
    launch_storage_migration_with(&default_dir(), target, &exe)
}

pub(crate) fn launch_storage_migration_with(home: &Path, target: &Path, exe: &Path) -> Result<()> {
    fs::create_dir_all(home)?;
    let request = home.join(MOVE_REQUEST_FILE);
    fs::write(&request, serde_json::to_vec(target)?)?;
    if let Err(err) = std::process::Command::new(exe)
        .arg("--restart-storage")
        .spawn()
    {
        let _ = fs::remove_file(&request);
        return Err(err.into());
    }
    Ok(())
}

fn available_disk_bytes(dir: &Path) -> Result<u64> {
    let wide = crate::platform::to_wide_null(dir);
    let mut free_for_caller: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_for_caller,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    ensure!(ok != 0, "无法读取目标磁盘可用空间：{}", dir.display());
    Ok(free_for_caller)
}

fn estimate_required_bytes(source: &Path, vectors: &Path) -> Result<u64> {
    let mut total: u64 = 0;
    for &name in MANAGED_FILES {
        let from = if name == "vectors.db" {
            vectors.to_owned()
        } else {
            source.join(name)
        };
        if let Ok(meta) = fs::metadata(&from) {
            total = total.saturating_add(meta.len());
        }
        if name.ends_with(".db") {
            let wal = from.with_extension("db-wal");
            if let Ok(meta) = fs::metadata(&wal) {
                total = total.saturating_add(meta.len());
            }
        }
    }
    // Add 10% headroom (capped at least 64 KiB) for SQLite page alignment and temp locator file.
    let headroom = (total / 10).max(64 * 1024);
    Ok(total.saturating_add(headroom))
}

// Run before starting workers, under the single-instance guard. SQLite backup
// includes committed WAL pages even when the previous process exited abruptly.
pub fn migrate_with<P, S, R>(
    home: &Path,
    source: &Path,
    target: &Path,
    vectors: &Path,
    presenter: &mut P,
    free_space: S,
    mut remove_original: R,
) -> Result<Vec<PathBuf>>
where
    P: MigrationPresenter,
    S: Fn(&Path) -> Result<u64>,
    R: FnMut(&Path) -> std::io::Result<()>,
{
    presenter.on_event(&MigrationEvent::Preparing);
    validate(source, target)?;
    ensure!(
        source.join("config.json").is_file() && source.join("index.db").is_file(),
        "缺少配置或主索引"
    );

    let required = estimate_required_bytes(source, vectors)?;
    let available = free_space(target)?;
    ensure!(
        available >= required,
        "目标磁盘可用空间不足（至少需要 {} 字节，当前可用 {} 字节）",
        required,
        available
    );

    let mut originals = Vec::new();
    let mut created = Vec::new();
    let result = (|| -> Result<()> {
        for &name in MANAGED_FILES {
            let file_kind = MigrationFile::from_name(name).expect("managed file kind");
            let from = if file_kind == MigrationFile::VectorsDb {
                vectors.to_owned()
            } else {
                source.join(name)
            };
            if !from.try_exists()? {
                continue;
            }
            let to = target.join(name);
            presenter.on_event(&MigrationEvent::Copying {
                file: file_kind,
                copied_pages: None,
                total_pages: None,
                percent: 0,
            });
            let mut out = File::create_new(&to).with_context(|| to.display().to_string())?;
            created.push(to.clone());
            if file_kind.is_database() {
                drop(out);
                let db = Connection::open_with_flags(&from, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                // Open WAL in normal mode first so SQLite recovers and removes the
                // previous process's shared-memory file when closing this connection.
                db.execute_batch("BEGIN EXCLUSIVE; COMMIT;")?;
                let mut copy = Connection::open(&to)?;
                {
                    let backup = Backup::new(&db, &mut copy)?;
                    let mut last = 0u8;
                    loop {
                        match backup.step(256).with_context(|| format!("复制 {name}"))? {
                            StepResult::Done => {
                                let p = backup.progress();
                                let total = u64::try_from(p.pagecount.max(0)).unwrap_or(0);
                                presenter.on_event(&MigrationEvent::Copying {
                                    file: file_kind,
                                    copied_pages: Some(total),
                                    total_pages: Some(total),
                                    percent: 100,
                                });
                                break;
                            }
                            StepResult::More => {
                                let p = backup.progress();
                                let total = i64::from(p.pagecount.max(1));
                                let copied = i64::from((p.pagecount - p.remaining).max(0));
                                let percent = ((100 * copied) / total).clamp(0, 100) as u8;
                                if percent > last {
                                    presenter.on_event(&MigrationEvent::Copying {
                                        file: file_kind,
                                        copied_pages: Some(copied as u64),
                                        total_pages: Some(total as u64),
                                        percent,
                                    });
                                    last = percent;
                                }
                            }
                            _ => anyhow::bail!("{name} 仍被占用，请关闭相关程序后重试"),
                        }
                    }
                }
                presenter.on_event(&MigrationEvent::Verifying { file: file_kind });
                let check: String =
                    copy.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
                ensure!(check == "ok", "{name} 校验失败：{check}");
                drop(db);
                for ext in ["db-wal", "db-shm", "db-journal"] {
                    ensure!(
                        !from.with_extension(ext).try_exists()?,
                        "{name} 仍被占用，请关闭相关程序后重试"
                    );
                }
            } else {
                let bytes = fs::read(&from)?;
                if file_kind == MigrationFile::Config {
                    serde_json::from_slice::<crate::config::AppConfig>(&bytes)?;
                }
                out.write_all(&bytes)?;
                out.sync_all()?;
                presenter.on_event(&MigrationEvent::Verifying { file: file_kind });
                ensure!(fs::read(&to)? == bytes, "{name} 校验失败");
            }
            originals.push(from);
        }

        presenter.on_event(&MigrationEvent::Switching);
        let locator = home.join(LOCATOR_FILE);
        if paths_equivalent(target, home) {
            // Returning to the default directory removes the locator file so it
            // behaves identically to a fresh installation.
            if locator.try_exists()? {
                fs::remove_file(&locator)?;
            }
        } else {
            let temp = home.join(LOCATOR_TEMP_FILE);
            let mut file = File::create_new(&temp)?;
            created.push(temp.clone());
            file.write_all(&serde_json::to_vec(target)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &locator)?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        for path in created {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }

    // The locator is committed. Cleanup failures must never switch us back.
    presenter.on_event(&MigrationEvent::CleaningUp);
    let mut leftovers = Vec::new();
    for path in originals {
        if remove_original(&path).is_err() {
            leftovers.push(path);
        }
    }
    presenter.on_event(&MigrationEvent::Completed {
        leftovers: leftovers.clone(),
    });
    Ok(leftovers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::presenter::ProgressDialogSink;

    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "omni-move-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = base.join("默认目录");
        let target = base.join("新 目录");
        let legacy_clip = base.join("legacy-clip");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&target).unwrap();
        fs::create_dir(&legacy_clip).unwrap();
        let cfg = serde_json::to_vec(&crate::config::AppConfig::default()).unwrap();
        fs::write(home.join("config.json"), &cfg).unwrap();
        fs::write(home.join("config.json.bak"), &cfg).unwrap();
        for path in [
            home.join("index.db"),
            home.join("usage.db"),
            legacy_clip.join("vectors.db"),
        ] {
            Connection::open(path)
                .unwrap()
                .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sample(x); INSERT INTO sample VALUES (17);")
                .unwrap();
        }
        (base, home, target, legacy_clip)
    }

    #[test]
    fn move_roundtrip_preserves_wal_backup_usage_vectors_and_clears_locator_on_return() {
        let (base, home, target, legacy_clip) = fixture("roundtrip");
        let roots = StorageRoots::new(home.clone(), Some(legacy_clip.clone()));
        let original = fs::read(home.join("config.json")).unwrap();

        // Inject temporary roots into production resolution logic.
        {
            let _guard =
                test_override::StorageTestGuard::install(roots.clone(), Some(home.clone()));
            assert_eq!(default_dir(), home);
            assert_eq!(directory(), home);
            assert_eq!(vectors(), legacy_clip.join("vectors.db"));
            assert_eq!(
                vectors_for_db(&home.join("index.db")),
                legacy_clip.join("vectors.db")
            );
            assert!(is_data_file(&home.join("index.db-wal")));
            assert!(is_data_file(&home.join("config.json.new")));
            assert!(!is_data_file(&target.join("index.db")));
        }

        let db = Connection::open(home.join("index.db")).unwrap();
        db.execute_batch("PRAGMA wal_autocheckpoint=0; UPDATE sample SET x=42;")
            .unwrap();
        // Simulate the state left by a process exit before WAL checkpointing.
        fs::copy(home.join("index.db"), base.join("old.db")).unwrap();
        fs::copy(home.join("index.db-wal"), base.join("old.wal")).unwrap();
        fs::copy(home.join("index.db-shm"), base.join("old.shm")).unwrap();
        drop(db);
        fs::copy(base.join("old.shm"), home.join("index.db-shm")).unwrap();
        fs::copy(base.join("old.db"), home.join("index.db")).unwrap();
        fs::copy(base.join("old.wal"), home.join("index.db-wal")).unwrap();

        let legacy_vectors = resolve_vectors_path(&home, &roots);
        assert_eq!(legacy_vectors, legacy_clip.join("vectors.db"));

        let mut events = Vec::new();
        let leftovers = migrate_with(
            &home,
            &home,
            &target,
            &legacy_vectors,
            &mut |e: &MigrationEvent| events.push(e.clone()),
            available_disk_bytes,
            |p| fs::remove_file(p),
        )
        .unwrap();
        assert!(leftovers.is_empty());
        assert_eq!(read_directory_with(&home).unwrap(), target);
        assert!(home.join(LOCATOR_FILE).is_file());
        assert!(!home.join("index.db").exists());
        assert!(!legacy_vectors.exists());

        for (name, n) in [("index.db", 42), ("usage.db", 17), ("vectors.db", 17)] {
            let conn = Connection::open(target.join(name)).unwrap();
            assert_eq!(
                conn.query_row("SELECT x FROM sample", [], |r| r.get::<_, i32>(0))
                    .unwrap(),
                n
            );
        }
        assert_eq!(fs::read(target.join("config.json.bak")).unwrap(), original);
        assert_eq!(
            resolve_vectors_path(&target, &roots),
            target.join("vectors.db")
        );

        // Migrate back to default directory -> locator MUST be removed!
        let mut back_events = Vec::new();
        let leftovers = migrate_with(
            &home,
            &target,
            &home,
            &resolve_vectors_path(&target, &roots),
            &mut |e: &MigrationEvent| back_events.push(e.clone()),
            available_disk_bytes,
            |p| fs::remove_file(p),
        )
        .unwrap();
        assert!(leftovers.is_empty());
        assert!(!home.join(LOCATOR_FILE).exists());
        assert_eq!(read_directory_with(&home).unwrap(), home);
        assert_eq!(fs::read(home.join("config.json")).unwrap(), original);
        assert_eq!(fs::read(home.join("config.json.bak")).unwrap(), original);
        assert_eq!(resolve_vectors_path(&home, &roots), home.join("vectors.db"));

        // After returning home, deleting index.db restores fresh-install rebuild behavior.
        fs::remove_file(home.join("index.db")).unwrap();
        assert_eq!(read_directory_with(&home).unwrap(), home);

        // Legacy self-pointing locator compatibility (v0.3.1): even with index.db missing,
        // read_directory_with recovers cleanly and removes the redundant locator.
        fs::write(home.join(LOCATOR_FILE), serde_json::to_vec(&home).unwrap()).unwrap();
        assert_eq!(read_directory_with(&home).unwrap(), home);
        assert!(!home.join(LOCATOR_FILE).exists());

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn custom_offline_drive_blocks_startup_without_silent_empty_db() {
        let (base, home, _, _) = fixture("offline");
        let missing_custom = base.join("offline-drive").join("OmniSearchData");
        fs::write(
            home.join(LOCATOR_FILE),
            serde_json::to_vec(&missing_custom).unwrap(),
        )
        .unwrap();
        let err = read_directory_with(&home).unwrap_err();
        assert!(err.to_string().contains("数据目录不可用"));
        assert!(!missing_custom.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn reports_structured_events_and_monotonic_page_progress_without_string_coupling() {
        let (base, home, target, legacy_clip) = fixture("progress");
        Connection::open(home.join("index.db"))
            .unwrap()
            .execute_batch("INSERT INTO sample VALUES (zeroblob(4194304));")
            .unwrap();
        let mut events = Vec::new();
        migrate_with(
            &home,
            &home,
            &target,
            &legacy_clip.join("vectors.db"),
            &mut |e: &MigrationEvent| events.push(e.clone()),
            available_disk_bytes,
            |p| fs::remove_file(p),
        )
        .unwrap();

        assert_eq!(events.first(), Some(&MigrationEvent::Preparing));
        let index_copy_percents: Vec<u8> = events
            .iter()
            .filter_map(|e| match e {
                MigrationEvent::Copying {
                    file: MigrationFile::IndexDb,
                    percent,
                    ..
                } => Some(*percent),
                _ => None,
            })
            .collect();
        assert_eq!(index_copy_percents.first(), Some(&0));
        assert!(index_copy_percents.iter().any(|p| (1..100).contains(p)));
        assert_eq!(index_copy_percents.last(), Some(&100));
        assert!(index_copy_percents.windows(2).all(|w| w[0] <= w[1]));

        assert!(events.contains(&MigrationEvent::Verifying {
            file: MigrationFile::IndexDb
        }));
        let switch_pos = events
            .iter()
            .position(|e| matches!(e, MigrationEvent::Switching))
            .unwrap();
        let clean_pos = events
            .iter()
            .position(|e| matches!(e, MigrationEvent::CleaningUp))
            .unwrap();
        assert!(switch_pos < clean_pos);
        assert_eq!(
            events.last(),
            Some(&MigrationEvent::Completed { leftovers: vec![] })
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn refuses_conflicts_low_disk_space_and_rolls_back_corrupt_db() {
        let (base, home, target, legacy_clip) = fixture("errors");
        let vectors = legacy_clip.join("vectors.db");

        // 1. Target conflict must refuse without overwriting.
        fs::write(target.join("usage.db"), b"keep").unwrap();
        assert!(migrate_with(
            &home,
            &home,
            &target,
            &vectors,
            &mut |_: &MigrationEvent| {},
            available_disk_bytes,
            |p| fs::remove_file(p),
        )
        .is_err());
        assert_eq!(fs::read(target.join("usage.db")).unwrap(), b"keep");
        fs::remove_file(target.join("usage.db")).unwrap();

        // 2. Insufficient disk space must abort before creating any target files.
        let err = migrate_with(
            &home,
            &home,
            &target,
            &vectors,
            &mut |_: &MigrationEvent| {},
            |_| Ok(128),
            |p| fs::remove_file(p),
        )
        .unwrap_err();
        assert!(err.to_string().contains("空间不足"));
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert!(!home.join(LOCATOR_FILE).exists());

        // 3. Corrupt database must roll back created target files and preserve source.
        fs::write(home.join("usage.db"), b"broken").unwrap();
        assert!(migrate_with(
            &home,
            &home,
            &target,
            &vectors,
            &mut |_: &MigrationEvent| {},
            available_disk_bytes,
            |p| fs::remove_file(p),
        )
        .is_err());
        assert_eq!(read_directory_with(&home).unwrap(), home);
        assert!(home.join("index.db").exists());
        assert!(home.join("config.json").exists());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn cleanup_failure_after_switch_never_reverts_locator_and_reports_leftovers() {
        let (base, home, target, legacy_clip) = fixture("cleanup-fail");
        let vectors = legacy_clip.join("vectors.db");
        let leftovers = migrate_with(
            &home,
            &home,
            &target,
            &vectors,
            &mut |_: &MigrationEvent| {},
            available_disk_bytes,
            |path| {
                if path.file_name().and_then(|n| n.to_str()) == Some("usage.db") {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "locked",
                    ))
                } else {
                    fs::remove_file(path)
                }
            },
        )
        .unwrap();

        assert_eq!(leftovers, vec![home.join("usage.db")]);
        assert_eq!(read_directory_with(&home).unwrap(), target);
        assert!(target.join("index.db").is_file());
        assert!(target.join("usage.db").is_file());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn unavailable_progress_dialog_uses_fallback_and_completes_migration() {
        struct DummyDialog;
        impl ProgressDialogSink for DummyDialog {
            fn update(&self, _: &str, _: u8) {}
        }

        let (base, home, target, legacy_clip) = fixture("fallback-ui");
        let roots = StorageRoots::new(home.clone(), Some(legacy_clip.clone()));
        fs::write(
            home.join(MOVE_REQUEST_FILE),
            serde_json::to_vec(&target).unwrap(),
        )
        .unwrap();

        let mut warnings = Vec::new();
        let mut used_fallback = false;
        let mut fallback_count = 0usize;
        let active = initialize_with_roots(
            &roots,
            true,
            |dest| {
                let p = WindowsMigrationPresenter::<DummyDialog>::with_dialog(None, dest);
                used_fallback = p.used_fallback();
                p
            },
            |msg| warnings.push(msg.to_owned()),
        )
        .unwrap();

        assert!(used_fallback);
        assert_eq!(warnings.len(), 1);
        assert_eq!(active, target);
        assert_eq!(read_directory_with(&home).unwrap(), target);

        // Also verify fallback presenter captures messages across events.
        let mut presenter = WindowsMigrationPresenter::<DummyDialog>::with_dialog(None, &target);
        presenter.on_event(&MigrationEvent::Preparing);
        presenter.on_event(&MigrationEvent::Switching);
        fallback_count += presenter.fallback_messages().len();
        assert!(fallback_count >= 3);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    #[ignore = "shows a native progress window on an interactive Windows desktop"]
    fn migration_dialog_smoke() {
        let mut presenter = WindowsMigrationPresenter::open(&std::env::temp_dir());
        presenter.on_event(&MigrationEvent::Copying {
            file: MigrationFile::IndexDb,
            copied_pages: Some(50),
            total_pages: Some(100),
            percent: 50,
        });
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}
