//! The locator stays in AppData. All data paths are fixed for the process lifetime.
use anyhow::{ensure, Context, Result};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows::Win32::UI::Shell::{
    CLSID_ProgressDialog, IProgressDialog, PROGDLG_NOCANCEL, PROGDLG_NOTIME,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
const LOCATOR: &str = "data-dir.json";
const REQUEST: &str = "move-data.json";
const FILES: &[&str] = &[
    "config.json",
    "config.json.bak",
    "config.json.invalid",
    "index.db",
    "usage.db",
    "vectors.db",
];

pub fn default_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("OmniSearch")
}

pub fn directory() -> PathBuf {
    DIRECTORY.get().cloned().unwrap_or_else(default_dir)
}

// A custom data folder can itself be inside an indexed drive. Feeding our
// own WAL writes back into the watcher would keep generating index updates.
pub fn is_data_file(path: &Path) -> bool {
    let Some(dir) = DIRECTORY.get() else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = match name.rsplit_once('-') {
        Some((base, "wal" | "shm" | "journal")) if base.ends_with(".db") => base,
        _ => name,
    };
    (FILES.contains(&name) || matches!(name, "config.json.new" | LOCATOR | REQUEST))
        && path
            .parent()
            .is_some_and(|parent| parent.as_os_str().eq_ignore_ascii_case(dir.as_os_str()))
}

fn vector_path(dir: &Path, home: &Path) -> PathBuf {
    let local = dir.join("vectors.db");
    if dir == home && !local.exists() {
        if let Ok(root) = crate::plugins::chinese_clip::root() {
            return root.join("vectors.db");
        }
    }
    local
}

#[cfg(not(test))]
pub fn vectors() -> PathBuf {
    vector_path(&directory(), &default_dir())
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

fn read_directory(home: &Path) -> Result<PathBuf> {
    let locator = home.join(LOCATOR);
    if !locator.try_exists()? {
        return Ok(home.to_owned());
    }
    let dir: PathBuf = serde_json::from_slice(&fs::read(&locator)?)
        .with_context(|| locator.display().to_string())?;
    ensure!(
        dir.is_absolute()
            && dir.join("index.db").is_file()
            && (dir.join("config.json").is_file() || dir.join("config.json.bak").is_file()),
        "数据目录不可用：{}\n位置记录：{}",
        dir.display(),
        locator.display()
    );
    Ok(dir)
}

pub fn initialize(restarting: bool) -> Result<()> {
    let home = default_dir();
    let mut current = read_directory(&home)?;
    if restarting {
        let request = home.join(REQUEST);
        let result = (|| -> Result<_> {
            let data = fs::read(&request)?;
            fs::remove_file(request)?;
            let target: PathBuf = serde_json::from_slice(&data)?;
            let vectors = vector_path(&current, &home);
            let _sta = crate::platform::ComStaGuard::enter();
            let dialog = _sta
                .as_ref()
                .and_then(|_| MigrationDialog::open(&target).ok());
            let leftovers = migrate(&home, &current, &target, &vectors, |stage, percent| {
                if let Some(dialog) = &dialog {
                    dialog.show(stage, percent);
                }
            })?;
            current = target;
            Ok(leftovers)
        })();
        match result {
            Err(e) => notice(&format!("迁移失败，继续使用原目录。\n{e:#}")),
            Ok(true) => notice("迁移成功，部分旧文件未能清除，请检查原目录。"),
            Ok(false) => {}
        }
    }
    DIRECTORY
        .set(current)
        .map_err(|_| anyhow::anyhow!("重复初始化数据目录"))
}

fn validate(source: &Path, target: &Path) -> Result<()> {
    ensure!(
        target.is_absolute() && target.is_dir(),
        "请选择已有的本地目录"
    );
    ensure!(
        fs::canonicalize(source)? != fs::canonicalize(target)?,
        "已在使用该目录"
    );
    for name in FILES.iter().copied().chain(["config.json.new"]) {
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

pub fn restart_to_move(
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
    let exe = std::env::current_exe()?;
    let request = default_dir().join(REQUEST);
    fs::write(&request, serde_json::to_vec(target)?)?;
    if let Err(err) = std::process::Command::new(exe)
        .arg("--restart-storage")
        .spawn()
    {
        let _ = fs::remove_file(request);
        return Err(err.into());
    }
    Ok(true)
}

// The main window does not exist yet. The shell pumps its own dialog while
// SQLite is busy, including during quick_check where there is no page count.
struct MigrationDialog(IProgressDialog);

impl MigrationDialog {
    fn open(target: &Path) -> windows::core::Result<Self> {
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        unsafe {
            let dialog: IProgressDialog =
                CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(windows::core::w!("OmniSearch 数据迁移"))?;
            dialog.SetLine(
                1,
                windows::core::w!("正在准备迁移，请勿拔出磁盘…"),
                false,
                None,
            )?;
            dialog.SetLine(
                2,
                &windows::core::HSTRING::from(target.as_os_str()),
                true,
                None,
            )?;
            dialog.StartProgressDialog(None, None, PROGDLG_NOCANCEL | PROGDLG_NOTIME, None)?;
            Ok(Self(dialog))
        }
    }

    fn show(&self, stage: &str, percent: u8) {
        unsafe {
            let _ = self
                .0
                .SetLine(1, &windows::core::HSTRING::from(stage), false, None);
            let _ = self.0.SetProgress64(percent.into(), 100);
        }
    }
}

impl Drop for MigrationDialog {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.StopProgressDialog();
        }
    }
}

// Run before starting workers, under the single-instance guard. SQLite backup
// includes committed WAL pages even when the previous process exited abruptly.
fn migrate(
    home: &Path,
    source: &Path,
    target: &Path,
    vectors: &Path,
    mut report: impl FnMut(&str, u8),
) -> Result<bool> {
    validate(source, target)?;
    ensure!(
        source.join("config.json").is_file() && source.join("index.db").is_file(),
        "缺少配置或主索引"
    );
    let mut originals = Vec::new();
    let mut created = Vec::new();
    let result = (|| -> Result<()> {
        for &name in FILES {
            let from = if name == "vectors.db" {
                vectors.to_owned()
            } else {
                source.join(name)
            };
            if !from.try_exists()? {
                continue;
            }
            let to = target.join(name);
            report(&format!("正在复制 {name}"), 0);
            let mut out = File::create_new(&to).with_context(|| to.display().to_string())?;
            created.push(to.clone());
            if name.ends_with(".db") {
                drop(out);
                let db = Connection::open_with_flags(&from, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                // Open WAL in normal mode first so SQLite recovers and removes the
                // previous process's shared-memory file when closing this connection.
                db.execute_batch("BEGIN EXCLUSIVE; COMMIT;")?;
                let mut copy = Connection::open(&to)?;
                {
                    let backup = Backup::new(&db, &mut copy)?;
                    let mut last = 0;
                    loop {
                        match backup.step(256).with_context(|| format!("复制 {name}"))? {
                            StepResult::Done => break,
                            StepResult::More => {
                                let p = backup.progress();
                                let percent = (100 * i64::from(p.pagecount - p.remaining)
                                    / i64::from(p.pagecount.max(1)))
                                    as u8;
                                if percent > last {
                                    report(&format!("正在复制 {name}  {percent}%"), percent);
                                    last = percent;
                                }
                            }
                            _ => anyhow::bail!("{name} 仍被占用，请关闭相关程序后重试"),
                        }
                    }
                }
                report(&format!("{name} 复制完成，正在校验…"), 100);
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
                if name == "config.json" {
                    serde_json::from_slice::<crate::config::AppConfig>(&bytes)?;
                }
                out.write_all(&bytes)?;
                out.sync_all()?;
                ensure!(fs::read(&to)? == bytes, "{name} 校验失败");
            }
            originals.push(from);
        }
        report("正在切换数据目录…", 100);
        let temp = home.join("data-dir.json.new");
        let mut file = File::create_new(&temp)?;
        created.push(temp.clone());
        file.write_all(&serde_json::to_vec(target)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, home.join(LOCATOR))?;
        Ok(())
    })();
    if let Err(error) = result {
        for path in created {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }
    // The locator is committed. Cleanup failures must never switch us back.
    report("正在清理旧文件…", 100);
    let mut leftovers = false;
    for path in originals {
        if fs::remove_file(path).is_err() {
            leftovers = true;
        }
    }
    Ok(leftovers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "omni-move-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = base.join("home");
        let target = base.join("新 目录");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&target).unwrap();
        let cfg = serde_json::to_vec(&crate::config::AppConfig::default()).unwrap();
        fs::write(home.join("config.json"), &cfg).unwrap();
        fs::write(home.join("config.json.bak"), &cfg).unwrap();
        for path in [
            home.join("index.db"),
            home.join("usage.db"),
            base.join("legacy.db"),
        ] {
            Connection::open(path).unwrap().execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sample(x); INSERT INTO sample VALUES (17);").unwrap();
        }
        (base, home, target)
    }

    #[test]
    fn move_preserves_wal_configuration_and_usage_and_can_return_home() {
        let (base, home, target) = fixture("roundtrip");
        let original = fs::read(home.join("config.json")).unwrap();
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
        assert!(!migrate(&home, &home, &target, &base.join("legacy.db"), |_, _| {}).unwrap());
        assert_eq!(read_directory(&home).unwrap(), target);
        assert!(!home.join("index.db").exists());
        for (name, n) in [("index.db", 42), ("usage.db", 17), ("vectors.db", 17)] {
            let conn = Connection::open(target.join(name)).unwrap();
            assert_eq!(
                conn.query_row("SELECT x FROM sample", [], |r| r.get::<_, i32>(0))
                    .unwrap(),
                n
            );
        }
        assert_eq!(fs::read(target.join("config.json.bak")).unwrap(), original);
        assert!(!migrate(&home, &target, &home, &target.join("vectors.db"), |_, _| {}).unwrap());
        assert_eq!(read_directory(&home).unwrap(), home);
        assert_eq!(fs::read(home.join("config.json")).unwrap(), original);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    #[ignore = "shows a native progress window on an interactive Windows desktop"]
    fn migration_dialog_smoke() {
        let _sta = crate::platform::ComStaGuard::enter().unwrap();
        let dialog = MigrationDialog::open(&std::env::temp_dir()).unwrap();
        dialog.show("进度窗口测试 · index.db  50%", 50);
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    #[test]
    fn reports_partial_copy_before_check_and_cleanup() {
        let (base, home, target) = fixture("progress");
        Connection::open(home.join("index.db"))
            .unwrap()
            .execute_batch("INSERT INTO sample VALUES (zeroblob(4194304));")
            .unwrap();
        let mut stages = Vec::new();
        migrate(
            &home,
            &home,
            &target,
            &base.join("legacy.db"),
            |stage, n| {
                stages.push((stage.to_owned(), n));
            },
        )
        .unwrap();
        let index: Vec<_> = stages
            .iter()
            .filter(|(s, _)| s.contains("index.db"))
            .collect();
        assert_eq!(index.first().unwrap().1, 0);
        assert!(index.iter().any(|(_, n)| (1..100).contains(n)));
        assert!(index.windows(2).all(|w| w[0].1 <= w[1].1));
        assert!(index.last().unwrap().0.contains("校验"));
        assert_eq!(index.last().unwrap().1, 100);
        assert!(stages.last().unwrap().0.contains("清理"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn migration_refuses_conflicts_and_rolls_back_invalid_database() {
        let (base, home, target) = fixture("conflict");
        let run = || migrate(&home, &home, &target, &base.join("legacy.db"), |_, _| {});
        fs::write(target.join("usage.db"), b"keep").unwrap();
        assert!(run().is_err());
        assert_eq!(fs::read(target.join("usage.db")).unwrap(), b"keep");
        fs::remove_file(target.join("usage.db")).unwrap();
        fs::write(home.join("usage.db"), b"broken").unwrap();
        assert!(run().is_err());
        assert_eq!(read_directory(&home).unwrap(), home);
        assert!(home.join("index.db").exists());
        assert!(home.join("config.json").exists());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        fs::write(home.join(LOCATOR), serde_json::to_vec(&target).unwrap()).unwrap();
        assert!(read_directory(&home).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
