//! Transactional Windows running-EXE replacement, independent recovery,
//! and supervised startup readiness confirmation.
use crate::lifecycle::SingleInstanceSlot;
use crate::storage::paths_equivalent;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const STAGING_PREFIX: &str = ".omnisearch-update-";
pub const READY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(25);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);

const FILE_NEW_EXE: &str = "new.exe";
const FILE_PREVIOUS_EXE: &str = "previous.exe";
const FILE_FAILED_NEW_EXE: &str = "failed-new.exe";
const FILE_STATE: &str = "state.json";
const FILE_STATE_TMP: &str = "state.json.tmp";
const FILE_READY_SIGNAL: &str = "ready.signal";
const FILE_READY_SIGNAL_TMP: &str = "ready.signal.tmp";
const FILE_RECOVER_SCRIPT: &str = "recover.cmd";

/// Strict allowlist of files owned by a single update staging directory.
/// Cleanup never removes unknown files placed in or alongside the staging directory.
const OWNED_STAGING_FILES: &[&str] = &[
    FILE_NEW_EXE,
    FILE_PREVIOUS_EXE,
    FILE_FAILED_NEW_EXE,
    FILE_STATE,
    FILE_STATE_TMP,
    FILE_READY_SIGNAL,
    FILE_READY_SIGNAL_TMP,
    FILE_RECOVER_SCRIPT,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateInstallPhase {
    Prepared,
    Swapping,
    Swapped,
    Launched,
    Confirmed,
    RolledBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRecoveryRecord {
    pub version: u32,
    pub phase: UpdateInstallPhase,
    pub target_exe: PathBuf,
    pub previous_exe: PathBuf,
    pub new_exe: PathBuf,
    pub staging_dir: PathBuf,
    pub target_tag: String,
    pub ready_token: String,
    pub created_by_pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    RestoredMissingTarget,
    RolledBackTarget,
    CleanedUnusedStaging,
    AlreadyRecovered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffOutcome {
    Confirmed,
    RolledBack { reason: String },
}

/// Optional restart arguments passed to the replacement process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartUpdateArgs {
    pub staging_name: String,
    pub ready_signal: Option<PathBuf>,
    pub ready_token: Option<String>,
}

impl RestartUpdateArgs {
    /// Parses `--restart-update <staging_name> [--ready-signal <path>] [--ready-token <token>]`.
    /// Remains backward-compatible with v0.3.1 which only passed `--restart-update <staging_name>`.
    pub fn parse_from<I, T>(iter: I) -> Option<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let mut args = iter.into_iter().map(Into::into).skip(1);
        let first = args.next()?;
        if first != "--restart-update" {
            return None;
        }
        let staging_name = args.next()?.into_string().ok()?;
        if !is_valid_staging_name(&staging_name) {
            return None;
        }
        let mut ready_signal = None;
        let mut ready_token = None;
        while let Some(arg) = args.next() {
            if arg == "--ready-signal" {
                ready_signal = args.next().map(PathBuf::from);
            } else if arg == "--ready-token" {
                ready_token = args.next().and_then(|s| s.into_string().ok());
            }
        }
        Some(Self {
            staging_name,
            ready_signal,
            ready_token,
        })
    }

    pub fn from_env() -> Option<Self> {
        Self::parse_from(std::env::args_os())
    }
}

pub fn is_valid_staging_name(name: &str) -> bool {
    name.strip_prefix(STAGING_PREFIX)
        .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn verify_staging_dir_identity(staging_dir: &Path) -> Result<()> {
    let name = staging_dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("无效的暂存目录路径")?;
    ensure!(
        is_valid_staging_name(name),
        "不是有效的 OmniSearch 更新暂存目录，已拒绝操作：{}",
        staging_dir.display()
    );
    let meta = staging_dir
        .symlink_metadata()
        .with_context(|| format!("无法访问暂存目录：{}", staging_dir.display()))?;
    ensure!(
        meta.is_dir() && !meta.is_symlink(),
        "暂存目录无效或为符号链接，已拒绝操作：{}",
        staging_dir.display()
    );
    Ok(())
}

fn verify_record_ownership(staging_dir: &Path, record: &UpdateRecoveryRecord) -> Result<()> {
    ensure!(
        record.version == 1,
        "不支持的恢复记录版本：{}",
        record.version
    );
    ensure!(
        paths_equivalent(&record.staging_dir, staging_dir),
        "恢复记录中的暂存目录与当前目录不匹配，已拒绝操作"
    );
    ensure!(
        paths_equivalent(&record.previous_exe, &staging_dir.join(FILE_PREVIOUS_EXE)),
        "恢复记录中的旧版备份路径不匹配，已拒绝操作"
    );
    ensure!(
        paths_equivalent(&record.new_exe, &staging_dir.join(FILE_NEW_EXE)),
        "恢复记录中的新版路径不匹配，已拒绝操作"
    );
    let stage_parent = staging_dir.parent().context("暂存目录缺少上级目录")?;
    let target_parent = record
        .target_exe
        .parent()
        .context("恢复记录中的目标程序缺少目录")?;
    ensure!(
        record.target_exe.is_absolute() && paths_equivalent(target_parent, stage_parent),
        "恢复记录中的目标程序路径与当前安装目录不匹配，已拒绝操作"
    );
    Ok(())
}

fn atomic_write_bytes(path: &Path, tmp_path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::File::create(tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp_path, path)?;
    Ok(())
}

fn write_state(record: &UpdateRecoveryRecord) -> Result<()> {
    let data = serde_json::to_vec_pretty(record)?;
    atomic_write_bytes(
        &record.staging_dir.join(FILE_STATE),
        &record.staging_dir.join(FILE_STATE_TMP),
        &data,
    )
}

fn generate_ready_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos:x}", std::process::id())
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Generates a 100% pure-ASCII standalone recovery batch script inside the staging
/// directory that losslessly handles arbitrary Unicode / Chinese / space paths under
/// any Windows console code page (including CP 936) by passing UTF-8 Base64 paths
/// to Windows PowerShell (with a pure-ASCII relative-path fallback if PowerShell is absent).
/// Running it multiple times is idempotent and does not depend on `state.json`.
fn write_recovery_script(staging_dir: &Path, target_exe: &Path) -> Result<()> {
    let target_str = target_exe.to_str().context("程序路径包含非 UTF-8 字符")?;
    let stage_str = staging_dir.to_str().context("暂存目录包含非 UTF-8 字符")?;
    let target_b64 = encode_base64(target_str.as_bytes());
    let stage_b64 = encode_base64(stage_str.as_bytes());
    let ascii_name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| {
            n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        })
        .unwrap_or("omnisearch.exe");

    // Every single character in this batch file is pure ASCII so cmd.exe code pages
    // (such as CP 936 on Simplified Chinese Windows) can never corrupt paths.
    let script = format!(
        "@echo off\r\n\
setlocal\r\n\
set \"OMNI_TARGET_B64={target_b64}\"\r\n\
set \"OMNI_STAGE_B64={stage_b64}\"\r\n\
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command \"$ErrorActionPreference='Stop'; $enc=[System.Text.Encoding]::UTF8; $target=$enc.GetString([System.Convert]::FromBase64String($env:OMNI_TARGET_B64)); $stage=$enc.GetString([System.Convert]::FromBase64String($env:OMNI_STAGE_B64)); if (-not (Test-Path -LiteralPath $stage -PathType Container)) {{ $stage=(Get-Location).Path }}; $prev=Join-Path $stage '{FILE_PREVIOUS_EXE}'; $failed=Join-Path $stage '{FILE_FAILED_NEW_EXE}'; if (-not (Test-Path -LiteralPath $prev -PathType Leaf)) {{ if (Test-Path -LiteralPath $target -PathType Leaf) {{ exit 0 }}; exit 1 }}; if (Test-Path -LiteralPath $target -PathType Leaf) {{ if (Test-Path -LiteralPath $failed -PathType Leaf) {{ [System.IO.File]::Delete($failed) }}; [System.IO.File]::Move($target, $failed) }}; [System.IO.File]::Move($prev, $target); foreach ($f in @('{FILE_NEW_EXE}','{FILE_FAILED_NEW_EXE}','{FILE_READY_SIGNAL}','{FILE_READY_SIGNAL_TMP}','{FILE_STATE}','{FILE_STATE_TMP}')) {{ $p=Join-Path $stage $f; if (Test-Path -LiteralPath $p -PathType Leaf) {{ try {{ [System.IO.File]::Delete($p) }} catch {{}} }} }}; exit 0\"\r\n\
if not errorlevel 9009 exit /b %errorlevel%\r\n\
set \"STAGE=%~dp0\"\r\n\
set \"PREV=%STAGE%{FILE_PREVIOUS_EXE}\"\r\n\
for %%I in (\"%STAGE%..\") do set \"TARGET=%%~fI\\{ascii_name}\"\r\n\
if not exist \"%PREV%\" (\r\n\
  if exist \"%TARGET%\" exit /b 0\r\n\
  exit /b 1\r\n\
)\r\n\
if exist \"%TARGET%\" (\r\n\
  move /Y \"%TARGET%\" \"%STAGE%{FILE_FAILED_NEW_EXE}\" >nul 2>&1\r\n\
  if errorlevel 1 exit /b 2\r\n\
)\r\n\
move /Y \"%PREV%\" \"%TARGET%\" >nul 2>&1\r\n\
if errorlevel 1 exit /b 3\r\n\
del /F /Q \"%STAGE%{FILE_NEW_EXE}\" \"%STAGE%{FILE_FAILED_NEW_EXE}\" \"%STAGE%{FILE_READY_SIGNAL}\" \"%STAGE%{FILE_READY_SIGNAL_TMP}\" \"%STAGE%{FILE_STATE}\" \"%STAGE%{FILE_STATE_TMP}\" >nul 2>&1\r\n\
exit /b 0\r\n"
    );
    let mut file = fs::File::create_new(staging_dir.join(FILE_RECOVER_SCRIPT))?;
    file.write_all(script.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Removes ONLY files created by this update round inside a verified update staging
/// directory, then removes the staging directory if and only if it is empty.
/// Idempotent across repeated calls and refuses to touch unowned directories.
pub fn cleanup_staging_dir(staging_dir: &Path) {
    if verify_staging_dir_identity(staging_dir).is_err() {
        return;
    }
    for name in OWNED_STAGING_FILES {
        let _ = fs::remove_file(staging_dir.join(name));
    }
    let _ = fs::remove_dir(staging_dir);
}

/// Restores `previous.exe` back to `target_exe`, moving any broken replacement out of the way.
/// On rollback failure, preserves `previous.exe`, `recover.cmd`, and `state.json` and returns
/// an error explicitly pointing to the backup location.
pub fn rollback_replacement(target_exe: &Path, staging_dir: &Path) -> Result<()> {
    verify_staging_dir_identity(staging_dir)?;
    let previous = staging_dir.join(FILE_PREVIOUS_EXE);
    let failed_new = staging_dir.join(FILE_FAILED_NEW_EXE);
    let recover_cmd = staging_dir.join(FILE_RECOVER_SCRIPT);

    ensure!(
        previous.is_file(),
        "未找到旧版备份：{}，请检查目录 {}",
        previous.display(),
        staging_dir.display()
    );

    if target_exe.exists() {
        let _ = fs::remove_file(&failed_new);
        if let Err(err) = fs::rename(target_exe, &failed_new) {
            bail!(
                "无法移走异常的新版程序（{err}）。旧版备份保留在 {}，可运行 {} 手动恢复",
                previous.display(),
                recover_cmd.display()
            );
        }
    }

    if let Err(err) = fs::rename(&previous, target_exe) {
        bail!(
            "无法恢复旧版程序（{err}）。旧版备份保留在 {}，可运行 {} 手动恢复",
            previous.display(),
            recover_cmd.display()
        );
    }

    if let Ok(mut record) = read_recovery_record(staging_dir) {
        if verify_record_ownership(staging_dir, &record).is_ok() {
            record.phase = UpdateInstallPhase::RolledBack;
            let _ = write_state(&record);
        }
    }
    cleanup_staging_dir(staging_dir);
    Ok(())
}

pub fn read_recovery_record(staging_dir: &Path) -> Result<UpdateRecoveryRecord> {
    let bytes = fs::read(staging_dir.join(FILE_STATE))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Independent recovery entry point that works even when `target_exe` is missing.
/// Verifies staging directory identity and record ownership before mutating or cleaning
/// any file; refuses to touch unrelated directories or corrupted/unowned records.
pub fn recover_from_staging(staging_dir: &Path, force_rollback: bool) -> Result<RecoveryOutcome> {
    let name = staging_dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("无效的暂存目录路径")?;
    ensure!(
        is_valid_staging_name(name),
        "不是有效的 OmniSearch 更新暂存目录，已拒绝操作：{}",
        staging_dir.display()
    );
    if !staging_dir.exists() {
        return Ok(RecoveryOutcome::AlreadyRecovered);
    }
    verify_staging_dir_identity(staging_dir)?;

    let record = match read_recovery_record(staging_dir) {
        Ok(r) => r,
        Err(err) => {
            if staging_dir.join(FILE_PREVIOUS_EXE).is_file() {
                bail!(
                    "恢复记录已损坏（{err}），旧版备份保留在 {}，可运行 {} 手动恢复",
                    staging_dir.join(FILE_PREVIOUS_EXE).display(),
                    staging_dir.join(FILE_RECOVER_SCRIPT).display()
                );
            }
            bail!(
                "恢复记录缺失或已损坏（{err}），无法确认所有权，已保留现场未清理：{}",
                staging_dir.display()
            );
        }
    };
    verify_record_ownership(staging_dir, &record)?;

    let target_exists = record.target_exe.is_file();
    let prev_exists = record.previous_exe.is_file();

    if !target_exists && prev_exists {
        rollback_replacement(&record.target_exe, staging_dir)?;
        return Ok(RecoveryOutcome::RestoredMissingTarget);
    }
    if target_exists && prev_exists {
        if force_rollback {
            rollback_replacement(&record.target_exe, staging_dir)?;
            return Ok(RecoveryOutcome::RolledBackTarget);
        }
        return Ok(RecoveryOutcome::AlreadyRecovered);
    }
    if target_exists && !prev_exists {
        if record.phase == UpdateInstallPhase::Prepared {
            cleanup_staging_dir(staging_dir);
            return Ok(RecoveryOutcome::CleanedUnusedStaging);
        }
        cleanup_staging_dir(staging_dir);
        return Ok(RecoveryOutcome::AlreadyRecovered);
    }

    bail!("原程序与旧版备份均不存在：{}", record.target_exe.display());
}

pub(crate) type ReplaceHook<'a> = &'a mut dyn FnMut(&Path) -> Result<()>;

#[derive(Default)]
pub(crate) struct ReplaceHooks<'a> {
    pub after_prepare: Option<ReplaceHook<'a>>,
    pub after_move_old: Option<ReplaceHook<'a>>,
    pub after_move_new: Option<ReplaceHook<'a>>,
}

pub(crate) struct PreparedSwap {
    pub staging_dir: PathBuf,
    pub ready_signal: PathBuf,
    pub ready_token: String,
    pub record: UpdateRecoveryRecord,
}

/// Replaces a running Windows executable with minimal missing-target window:
/// 1. Stage `new.exe`, independent `recover.cmd`, and `state.json (Prepared)` to disk.
/// 2. Persist `state.json (Swapping)`.
/// 3. Immediately rename `target -> previous` followed directly by `new -> target`.
/// 4. Persist `state.json (Swapped)` and invoke `launch`.
///
/// If step 3 or `launch` fails, automatically rolls back to `previous.exe`.
pub(crate) fn replace_with_hooks<T>(
    target_exe: &Path,
    new_bytes: &[u8],
    target_tag: &str,
    hooks: &mut ReplaceHooks<'_>,
    launch: impl FnOnce(&Path, &PreparedSwap) -> Result<T>,
) -> Result<(PreparedSwap, T)> {
    let parent = target_exe.parent().context("无法定位程序目录")?;
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .rand_bytes(6)
        .tempdir_in(parent)
        .context("程序目录不可写，请将软件放在可写目录")?;
    let staging_dir = staging.path().to_path_buf();
    let new_exe = staging_dir.join(FILE_NEW_EXE);
    let previous_exe = staging_dir.join(FILE_PREVIOUS_EXE);
    let ready_signal = staging_dir.join(FILE_READY_SIGNAL);
    let ready_token = generate_ready_token();

    {
        let mut file = fs::File::create_new(&new_exe)?;
        file.write_all(new_bytes)?;
        file.sync_all()?;
    }
    write_recovery_script(&staging_dir, target_exe)?;

    let mut record = UpdateRecoveryRecord {
        version: 1,
        phase: UpdateInstallPhase::Prepared,
        target_exe: target_exe.to_path_buf(),
        previous_exe: previous_exe.clone(),
        new_exe: new_exe.clone(),
        staging_dir: staging_dir.clone(),
        target_tag: target_tag.to_owned(),
        ready_token: ready_token.clone(),
        created_by_pid: std::process::id(),
    };
    write_state(&record)?;

    if let Some(hook) = hooks.after_prepare.as_deref_mut() {
        hook(&staging_dir)?;
    }

    record.phase = UpdateInstallPhase::Swapping;
    write_state(&record)?;

    // Keep the temporary directory permanently once we touch target_exe so
    // TempDir::drop can never delete the only good copy on an early return.
    fs::rename(target_exe, &previous_exe).context("无法替换程序，请检查文件权限")?;
    let staging_dir = staging.keep();

    if let Some(hook) = hooks.after_move_old.as_deref_mut() {
        // Simulate abrupt interruption when hook fails: leave recovery artifacts intact
        // so callers can verify independent recovery.
        hook(&staging_dir)?;
    }

    // Perform the second rename immediately with zero disk I/O in between.
    if let Err(rename_err) = fs::rename(&new_exe, target_exe) {
        rollback_replacement(target_exe, &staging_dir)?;
        return Err(rename_err).context("替换新程序失败，已自动恢复旧版");
    }

    record.phase = UpdateInstallPhase::Swapped;
    let _ = write_state(&record);

    if let Some(hook) = hooks.after_move_new.as_deref_mut() {
        if let Err(err) = hook(&staging_dir) {
            rollback_replacement(target_exe, &staging_dir)?;
            return Err(err).context("替换后校验失败，已自动恢复旧版");
        }
    }

    let swap = PreparedSwap {
        staging_dir: staging_dir.clone(),
        ready_signal,
        ready_token,
        record,
    };

    match launch(target_exe, &swap) {
        Ok(launched) => {
            let mut launched_record = swap.record.clone();
            launched_record.phase = UpdateInstallPhase::Launched;
            let _ = write_state(&launched_record);
            Ok((swap, launched))
        }
        Err(launch_err) => {
            rollback_replacement(target_exe, &staging_dir)?;
            Err(launch_err).context("启动新版本失败，已自动恢复旧版")
        }
    }
}

/// Checks if the ready signal file written by the replacement process matches `expected_token`.
fn is_ready_signal_confirmed(signal_path: &Path, expected_token: &str) -> bool {
    fs::read_to_string(signal_path)
        .ok()
        .is_some_and(|s| s.trim() == expected_token)
}

/// Monitors the launched replacement child after releasing the single-instance lock:
/// - Confirmed: child wrote matching ready signal after its first real frame commit.
/// - Crash or timeout before ready: rolls back immediately and MUST re-acquire the
///   single-instance lock; if the lock is lost to another instance, returns `Err` so
///   this process exits instead of becoming a second concurrent DB writer.
pub(crate) fn supervise_launched_child(
    target_exe: &Path,
    swap: &PreparedSwap,
    child: &mut Child,
    instance_slot: &SingleInstanceSlot,
    timeout: Duration,
) -> Result<HandoffOutcome> {
    // Release the single-instance lock only after the replacement process exists and
    // this process has already closed all databases.
    instance_slot.release();

    let deadline = Instant::now() + timeout;
    loop {
        if is_ready_signal_confirmed(&swap.ready_signal, &swap.ready_token) {
            return Ok(HandoffOutcome::Confirmed);
        }

        if let Ok(Some(status)) = child.try_wait() {
            // Re-check ready signal once in case the child wrote it right before exiting.
            if is_ready_signal_confirmed(&swap.ready_signal, &swap.ready_token) {
                return Ok(HandoffOutcome::Confirmed);
            }
            rollback_replacement(target_exe, &swap.staging_dir)?;
            ensure!(
                instance_slot.reacquire(Duration::from_secs(3)),
                "新版本启动后异常退出（状态：{status}），已恢复旧版程序，但无法重新获取单实例锁（另一个实例正在运行），当前进程将退出"
            );
            return Ok(HandoffOutcome::RolledBack {
                reason: format!("新版本启动后异常退出（状态：{status}），已自动恢复旧版"),
            });
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            rollback_replacement(target_exe, &swap.staging_dir)?;
            ensure!(
                instance_slot.reacquire(Duration::from_secs(3)),
                "新版本启动确认超时，已恢复旧版程序，但无法重新获取单实例锁（另一个实例正在运行），当前进程将退出"
            );
            return Ok(HandoffOutcome::RolledBack {
                reason: "新版本启动确认超时，已自动恢复旧版".into(),
            });
        }

        std::thread::sleep(READY_POLL_INTERVAL);
    }
}

/// Production entry: replaces current EXE, spawns the replacement with ready-signal args,
/// releases the single-instance lock, and waits until the new version confirms real frame
/// presentation (or rolls back automatically on failure/crash/timeout).
pub(crate) fn install_and_supervise(
    target_exe: &Path,
    new_bytes: &[u8],
    target_tag: &str,
    hidden: bool,
    instance_slot: &SingleInstanceSlot,
    confirm_timeout: Duration,
) -> Result<HandoffOutcome> {
    let mut hooks = ReplaceHooks::default();
    let (swap, mut child) = replace_with_hooks(
        target_exe,
        new_bytes,
        target_tag,
        &mut hooks,
        |exe, swap| {
            let staging_name = swap.staging_dir.file_name().context("无效的临时更新目录")?;
            let mut command = Command::new(exe);
            command
                .arg("--restart-update")
                .arg(staging_name)
                .arg("--ready-signal")
                .arg(&swap.ready_signal)
                .arg("--ready-token")
                .arg(&swap.ready_token);
            if hidden {
                command.arg("--background");
            }
            command.spawn().map_err(anyhow::Error::from)
        },
    )?;

    supervise_launched_child(
        target_exe,
        &swap,
        &mut child,
        instance_slot,
        confirm_timeout,
    )
}

static RESTART_CONFIRMED: AtomicBool = AtomicBool::new(false);

/// Called strictly once after the replacement process has initialized AND committed
/// its first real frame (`FrameOutcome::Presented`).
/// Writes the ready signal (if supervised) and cleans up ONLY this round's backup files.
pub fn confirm_update_ready() {
    if RESTART_CONFIRMED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(args) = RestartUpdateArgs::from_env() else {
        return;
    };
    if let Ok(exe_path) = std::env::current_exe() {
        if let Err(err) = confirm_update_ready_for(&exe_path, &args) {
            eprintln!("[OmniSearch] update ready confirmation failed, preserving backup: {err:#}");
        }
    }
}

/// Pure, testable confirmation implementation that distinguishes:
/// 1. Supervised new protocol (`args.ready_signal.is_some()`): MUST verify staging
///    identity, intact `state.json` ownership, exact `target_exe`, exact `ready_token`,
///    and fixed signal path `<staging_dir>/ready.signal` BEFORE writing the signal or
///    cleaning any backup. Any failure returns `Err` and preserves all files intact.
/// 2. Legacy v0.3.1 handoff (`args.ready_signal.is_none()`): if `state.json` exists,
///    still verifies record ownership and `target_exe`; if no `state.json` exists
///    (v0.3.1 created only `previous.exe`), cleans up allowlisted files for compatibility.
pub fn confirm_update_ready_for(exe_path: &Path, args: &RestartUpdateArgs) -> Result<()> {
    ensure!(
        is_valid_staging_name(&args.staging_name),
        "无效的更新暂存目录名：{}",
        args.staging_name
    );
    let staging_dir = exe_path.with_file_name(&args.staging_name);
    verify_staging_dir_identity(&staging_dir)?;

    if let Some(signal_path) = &args.ready_signal {
        let mut record =
            read_recovery_record(&staging_dir).context("更新恢复记录缺失或已损坏，保留旧版备份")?;
        verify_record_ownership(&staging_dir, &record)?;
        ensure!(
            paths_equivalent(&record.target_exe, exe_path),
            "恢复记录中的目标程序与当前进程不匹配，保留旧版备份"
        );
        let expected_signal = staging_dir.join(FILE_READY_SIGNAL);
        ensure!(
            paths_equivalent(signal_path, &expected_signal),
            "确认信号路径与本轮固定路径不匹配，保留旧版备份"
        );
        let token = args
            .ready_token
            .as_deref()
            .filter(|t| !t.is_empty())
            .context("缺少启动确认令牌，保留旧版备份")?;
        ensure!(
            token == record.ready_token,
            "启动确认令牌与恢复记录不匹配，保留旧版备份"
        );

        let tmp = staging_dir.join(FILE_READY_SIGNAL_TMP);
        atomic_write_bytes(&expected_signal, &tmp, token.as_bytes())
            .context("无法写入启动确认信号，保留旧版备份")?;
        ensure!(
            is_ready_signal_confirmed(&expected_signal, token),
            "启动确认信号校验失败，保留旧版备份"
        );

        record.phase = UpdateInstallPhase::Confirmed;
        let _ = write_state(&record);

        // Wait briefly for the supervising old process to observe `ready.signal` and exit
        // (releasing its OS file mapping on `previous.exe`). Do NOT remove `ready.signal`
        // until `previous.exe` can be removed cleanly.
        let dir = staging_dir.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            std::thread::sleep(Duration::from_millis(150));
            while Instant::now() < deadline {
                let prev = dir.join(FILE_PREVIOUS_EXE);
                if !prev.exists() || fs::remove_file(&prev).is_ok() {
                    cleanup_staging_dir(&dir);
                    if !dir.exists() {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        return Ok(());
    }

    // Legacy v0.3.1 handoff without ready_signal.
    // If a state.json is present, still require valid ownership before cleaning.
    let state_path = staging_dir.join(FILE_STATE);
    if state_path.exists() {
        let mut record =
            read_recovery_record(&staging_dir).context("更新恢复记录已损坏，拒绝清理旧版备份")?;
        verify_record_ownership(&staging_dir, &record)?;
        ensure!(
            paths_equivalent(&record.target_exe, exe_path),
            "恢复记录中的目标程序与当前进程不匹配，拒绝清理旧版备份"
        );
        record.phase = UpdateInstallPhase::Confirmed;
        let _ = write_state(&record);
    }
    for _ in 0..10 {
        cleanup_staging_dir(&staging_dir);
        if !staging_dir.exists() || !staging_dir.join(FILE_PREVIOUS_EXE).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Cleans up any leftover staging directories whose verified `state.json` is already
/// `Confirmed`, `Prepared`, or `RolledBack`, without touching in-progress or unrelated directories.
pub fn cleanup_safe_leftover_stagings(exe_dir: &Path) {
    let Ok(entries) = fs::read_dir(exe_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if verify_staging_dir_identity(&path).is_err() {
            continue;
        }
        if let Ok(record) = read_recovery_record(&path) {
            if verify_record_ownership(&path, &record).is_ok()
                && matches!(
                    record.phase,
                    UpdateInstallPhase::Confirmed
                        | UpdateInstallPhase::Prepared
                        | UpdateInstallPhase::RolledBack
                )
            {
                cleanup_staging_dir(&path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::SingleInstanceGuard;

    fn unique_mutex(tag: &str) -> String {
        format!(
            "Local\\OmniSearch_UpdateTest_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn restart_args_parse_supports_legacy_v031_and_supervised_protocol() {
        let legacy = RestartUpdateArgs::parse_from([
            "omnisearch.exe",
            "--restart-update",
            ".omnisearch-update-Ab12Cd",
        ])
        .unwrap();
        assert_eq!(legacy.staging_name, ".omnisearch-update-Ab12Cd");
        assert!(legacy.ready_signal.is_none());
        assert!(legacy.ready_token.is_none());

        let supervised = RestartUpdateArgs::parse_from([
            "omnisearch.exe",
            "--restart-update",
            ".omnisearch-update-Ab12Cd",
            "--ready-signal",
            r"D:\app\.omnisearch-update-Ab12Cd\ready.signal",
            "--ready-token",
            "tok-99",
            "--background",
        ])
        .unwrap();
        assert_eq!(supervised.ready_token.as_deref(), Some("tok-99"));
        assert_eq!(
            supervised.ready_signal.as_deref(),
            Some(Path::new(r"D:\app\.omnisearch-update-Ab12Cd\ready.signal"))
        );

        // Reject path traversal or malformed staging names.
        assert!(RestartUpdateArgs::parse_from([
            "omnisearch.exe",
            "--restart-update",
            "../.omnisearch-update-Ab12Cd",
        ])
        .is_none());
    }

    #[test]
    fn interruption_between_renames_is_recoverable_via_independent_cmd_and_api() {
        // Case 1: recover via independent recover.cmd when target.exe is missing.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("omnisearch.exe");
            fs::write(&target, b"old-binary-v1").unwrap();

            let mut captured_stage = None;
            let mut abort_after_old = |stage: &Path| {
                captured_stage = Some(stage.to_path_buf());
                bail!("simulated crash right after moving target to previous");
            };
            let mut hooks = ReplaceHooks {
                after_move_old: Some(&mut abort_after_old),
                ..Default::default()
            };
            assert!(replace_with_hooks(
                &target,
                b"new-binary-v2",
                "v0.3.2",
                &mut hooks,
                |_, _| Ok(())
            )
            .is_err());

            // Target is missing at the original path; target cannot self-recover!
            assert!(!target.exists());
            let stage = captured_stage.unwrap();
            assert!(stage.join(FILE_PREVIOUS_EXE).is_file());
            assert!(stage.join(FILE_RECOVER_SCRIPT).is_file());
            assert_eq!(
                read_recovery_record(&stage).unwrap().phase,
                UpdateInstallPhase::Swapping
            );

            // Execute the independent recover.cmd script.
            let status = Command::new("cmd.exe")
                .args(["/C", stage.join(FILE_RECOVER_SCRIPT).to_str().unwrap()])
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(fs::read(&target).unwrap(), b"old-binary-v1");

            // Re-running recover.cmd is idempotent.
            let status2 = Command::new("cmd.exe")
                .args(["/C", stage.join(FILE_RECOVER_SCRIPT).to_str().unwrap()])
                .status()
                .unwrap();
            assert!(status2.success());
            assert_eq!(fs::read(&target).unwrap(), b"old-binary-v1");
        }

        // Case 2: recover via recover_from_staging API and verify idempotency.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("omnisearch.exe");
            fs::write(&target, b"old-binary-api").unwrap();

            let mut captured_stage = None;
            let mut abort_after_old = |stage: &Path| {
                captured_stage = Some(stage.to_path_buf());
                bail!("simulated crash");
            };
            let mut hooks = ReplaceHooks {
                after_move_old: Some(&mut abort_after_old),
                ..Default::default()
            };
            assert!(replace_with_hooks(
                &target,
                b"new-binary-v2",
                "v0.3.2",
                &mut hooks,
                |_, _| Ok(())
            )
            .is_err());
            let stage = captured_stage.unwrap();
            assert!(!target.exists());

            assert_eq!(
                recover_from_staging(&stage, false).unwrap(),
                RecoveryOutcome::RestoredMissingTarget
            );
            assert_eq!(fs::read(&target).unwrap(), b"old-binary-api");
            assert!(!stage.exists());
            assert_eq!(
                recover_from_staging(&stage, false).unwrap(),
                RecoveryOutcome::AlreadyRecovered
            );
        }
    }

    #[test]
    fn cleanup_only_deletes_owned_files_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("omnisearch.exe");
        let stage = dir.path().join(".omnisearch-update-Ab12Cd");
        fs::create_dir(&stage).unwrap();
        fs::write(&target, b"current").unwrap();
        fs::write(stage.join(FILE_PREVIOUS_EXE), b"old").unwrap();
        fs::write(stage.join("user-note.txt"), b"do not delete").unwrap();

        let args = RestartUpdateArgs {
            staging_name: ".omnisearch-update-Ab12Cd".into(),
            ready_signal: None,
            ready_token: None,
        };
        confirm_update_ready_for(&target, &args).unwrap();
        // Repeated cleanup must be safe and preserve unrelated user files.
        confirm_update_ready_for(&target, &args).unwrap();
        assert!(!stage.join(FILE_PREVIOUS_EXE).exists());
        assert_eq!(
            fs::read(stage.join("user-note.txt")).unwrap(),
            b"do not delete"
        );
        assert_eq!(fs::read(&target).unwrap(), b"current");
    }

    #[test]
    fn supervised_handoff_rolls_back_on_immediate_crash_and_on_timeout() {
        // 1. Immediate crash before ready signal -> rolls back & reacquires lock.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("app.exe");
            fs::write(&target, b"original-v1").unwrap();
            let mutex = unique_mutex("crash");
            let slot = SingleInstanceSlot::with_name(
                SingleInstanceGuard::acquire_named(&mutex).unwrap(),
                mutex,
            );
            let mut hooks = ReplaceHooks::default();
            let (swap, mut child) =
                replace_with_hooks(&target, b"broken-v2", "v0.3.2", &mut hooks, |_, _| {
                    Command::new("cmd.exe")
                        .args(["/C", "exit", "42"])
                        .spawn()
                        .map_err(anyhow::Error::from)
                })
                .unwrap();

            let outcome =
                supervise_launched_child(&target, &swap, &mut child, &slot, Duration::from_secs(3))
                    .unwrap();
            assert!(matches!(outcome, HandoffOutcome::RolledBack { .. }));
            assert_eq!(fs::read(&target).unwrap(), b"original-v1");
            assert!(
                slot.is_held(),
                "must reacquire single-instance lock after rollback"
            );
            assert!(!swap.staging_dir.exists());
            slot.release();
        }

        // 2. Hung child never writes ready signal -> killed, rolled back & lock reacquired.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("app.exe");
            fs::write(&target, b"original-v1").unwrap();
            let mutex = unique_mutex("timeout");
            let slot = SingleInstanceSlot::with_name(
                SingleInstanceGuard::acquire_named(&mutex).unwrap(),
                mutex,
            );
            let mut hooks = ReplaceHooks::default();
            let (swap, mut child) =
                replace_with_hooks(&target, b"hung-v2", "v0.3.2", &mut hooks, |_, _| {
                    Command::new("cmd.exe")
                        .args(["/C", "ping -n 30 127.0.0.1 >nul"])
                        .spawn()
                        .map_err(anyhow::Error::from)
                })
                .unwrap();

            let outcome = supervise_launched_child(
                &target,
                &swap,
                &mut child,
                &slot,
                Duration::from_millis(250),
            )
            .unwrap();
            assert!(matches!(outcome, HandoffOutcome::RolledBack { .. }));
            assert_eq!(fs::read(&target).unwrap(), b"original-v1");
            assert!(slot.is_held());
            assert!(!swap.staging_dir.exists());
            slot.release();
        }

        // 3. Replacement writes ready signal -> confirmed & staging cleaned up.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("app.exe");
            fs::write(&target, b"original-v1").unwrap();
            let mutex = unique_mutex("confirm");
            let slot = SingleInstanceSlot::with_name(
                SingleInstanceGuard::acquire_named(&mutex).unwrap(),
                mutex,
            );
            let mut hooks = ReplaceHooks::default();
            let (swap, mut child) =
                replace_with_hooks(&target, b"good-v2", "v0.3.2", &mut hooks, |_, swap| {
                    let signal = swap.ready_signal.clone();
                    let token = swap.ready_token.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(60));
                        let _ = fs::write(signal, token);
                    });
                    Command::new("cmd.exe")
                        .args(["/C", "ping -n 3 127.0.0.1 >nul"])
                        .spawn()
                        .map_err(anyhow::Error::from)
                })
                .unwrap();

            let outcome =
                supervise_launched_child(&target, &swap, &mut child, &slot, Duration::from_secs(3))
                    .unwrap();
            assert_eq!(outcome, HandoffOutcome::Confirmed);
            assert_eq!(fs::read(&target).unwrap(), b"good-v2");
            assert!(!slot.is_held());
            cleanup_staging_dir(&swap.staging_dir);
            assert!(!swap.staging_dir.exists());
        }
    }

    #[test]
    fn rollback_failure_preserves_backup_and_reports_recovery_location() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("app.exe");
        let stage = dir.path().join(".omnisearch-update-Ab12Cd");
        fs::create_dir(&stage).unwrap();
        let prev = stage.join(FILE_PREVIOUS_EXE);
        fs::write(&prev, b"precious-v1").unwrap();
        write_recovery_script(&stage, &target).unwrap();

        // Create a non-empty directory at target path so moving target or previous fails.
        fs::create_dir(&target).unwrap();
        fs::write(target.join("lock"), b"x").unwrap();
        // Also occupy failed_new with a directory so renaming target onto failed_new fails.
        let failed = stage.join(FILE_FAILED_NEW_EXE);
        fs::create_dir(&failed).unwrap();
        fs::write(failed.join("keep"), b"y").unwrap();

        let err = rollback_replacement(&target, &stage).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("previous.exe"),
            "missing backup path in: {msg}"
        );
        assert!(
            msg.contains("recover.cmd"),
            "missing recovery script in: {msg}"
        );
        assert_eq!(fs::read(&prev).unwrap(), b"precious-v1");
    }

    #[test]
    fn running_temp_exe_supervised_replace_confirm_and_crash_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("omnisearch-sim.exe");
        fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();

        // 1. Confirmed replacement cleans up staging dir after old process exits.
        let status = Command::new(&copy)
            .env("OMNI_P2_COPY", &copy)
            .env("OMNI_P2_MODE", "confirm")
            .args([
                "--ignored",
                "--exact",
                "update::installer::tests::p2_running_child_driver",
            ])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(dir.path().join("confirmed.ok").is_file());
        // Wait briefly for the replacement's cleanup thread to finish removing previous.exe.
        let wait = Instant::now();
        while wait.elapsed() < Duration::from_secs(3) {
            let has_stage = fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(STAGING_PREFIX));
            if !has_stage {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let leftover_stages: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(STAGING_PREFIX))
            .collect();
        assert!(
            leftover_stages.is_empty(),
            "staging dir should be cleaned up after confirm: {leftover_stages:?}"
        );

        // 2. Crashing replacement triggers automatic rollback to previous binary.
        let status = Command::new(&copy)
            .env("OMNI_P2_COPY", &copy)
            .env("OMNI_P2_MODE", "crash")
            .args([
                "--ignored",
                "--exact",
                "update::installer::tests::p2_running_child_driver",
            ])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(dir.path().join("rolledback.ok").is_file());
        assert!(copy.is_file());
    }

    #[test]
    #[ignore = "invoked only inside a temporary copy of the test binary"]
    fn p2_running_child_driver() {
        let path = std::env::current_exe().unwrap();
        if std::env::var_os("OMNI_P2_COPY").as_deref() != Some(path.as_os_str()) {
            return;
        }
        let mode = std::env::var("OMNI_P2_MODE").unwrap_or_default();
        if mode == "replacement-confirm" {
            // Simulate first draw skipped due to resize -> backup MUST still exist.
            let stage_name = std::env::var("OMNI_P2_STAGE").unwrap();
            let signal = PathBuf::from(std::env::var("OMNI_P2_SIGNAL").unwrap());
            let token = std::env::var("OMNI_P2_TOKEN").unwrap();
            let stage_dir = path.with_file_name(&stage_name);
            let mut tracker = crate::platform::renderer::StartupReadinessTracker::default();
            tracker.mark_initialized();
            assert!(!tracker.record_draw(crate::platform::renderer::FrameOutcome::SkippedResize));
            assert!(stage_dir.join(FILE_PREVIOUS_EXE).is_file());
            assert!(!signal.exists());

            // Now real frame presentation succeeds -> confirm ready and clean up!
            assert!(tracker.record_draw(crate::platform::renderer::FrameOutcome::Presented));
            let args = RestartUpdateArgs {
                staging_name: stage_name,
                ready_signal: Some(signal),
                ready_token: Some(token),
            };
            confirm_update_ready_for(&path, &args).unwrap();
            // Allow background cleanup thread to run after old process exits.
            std::thread::sleep(Duration::from_millis(600));
            return;
        }
        if mode == "replacement-crash" {
            std::process::exit(9);
        }

        let exe_bytes = fs::read(&path).unwrap();
        let mutex = unique_mutex(&mode);
        let slot = SingleInstanceSlot::with_name(
            SingleInstanceGuard::acquire_named(&mutex).unwrap(),
            mutex,
        );
        let mut hooks = ReplaceHooks::default();
        let child_mode = if mode == "confirm" {
            "replacement-confirm"
        } else {
            "replacement-crash"
        };
        let (swap, mut child) =
            replace_with_hooks(&path, &exe_bytes, "v0.3.2", &mut hooks, |exe, swap| {
                Command::new(exe)
                    .env("OMNI_P2_COPY", exe)
                    .env("OMNI_P2_MODE", child_mode)
                    .env(
                        "OMNI_P2_STAGE",
                        swap.staging_dir.file_name().unwrap().to_str().unwrap(),
                    )
                    .env("OMNI_P2_SIGNAL", &swap.ready_signal)
                    .env("OMNI_P2_TOKEN", &swap.ready_token)
                    .args([
                        "--ignored",
                        "--exact",
                        "update::installer::tests::p2_running_child_driver",
                    ])
                    .spawn()
                    .map_err(anyhow::Error::from)
            })
            .unwrap();

        let outcome =
            supervise_launched_child(&path, &swap, &mut child, &slot, Duration::from_secs(5))
                .unwrap();
        if mode == "confirm" {
            assert_eq!(outcome, HandoffOutcome::Confirmed);
            fs::write("confirmed.ok", b"ok").unwrap();
        } else {
            assert!(matches!(outcome, HandoffOutcome::RolledBack { .. }));
            assert!(slot.is_held());
            fs::write("rolledback.ok", b"ok").unwrap();
            slot.release();
        }
    }
}

#[cfg(test)]
mod audit_cases {
    use super::*;
    use crate::lifecycle::SingleInstanceGuard;

    #[test]
    fn unrelated_directory_is_untouched() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("state.json");
        fs::write(&file, b"unrelated data").unwrap();
        let res = recover_from_staging(d.path(), false);
        assert!(res.is_err());
        assert!(file.exists());
        assert_eq!(fs::read(&file).unwrap(), b"unrelated data");

        // Also test corrupted state.json inside a staging-named directory: must NOT delete it.
        let stage = d.path().join(".omnisearch-update-112233");
        fs::create_dir(&stage).unwrap();
        let bad_state = stage.join(FILE_STATE);
        fs::write(&bad_state, b"{corrupt").unwrap();
        assert!(recover_from_staging(&stage, false).is_err());
        assert!(bad_state.exists());

        // Also test mismatched staging_dir/target_exe ownership: must refuse and leave intact.
        let other_dir = tempfile::tempdir().unwrap();
        let mismatched = UpdateRecoveryRecord {
            version: 1,
            phase: UpdateInstallPhase::Prepared,
            target_exe: other_dir.path().join("app.exe"),
            previous_exe: other_dir
                .path()
                .join(".omnisearch-update-112233")
                .join(FILE_PREVIOUS_EXE),
            new_exe: other_dir
                .path()
                .join(".omnisearch-update-112233")
                .join(FILE_NEW_EXE),
            staging_dir: other_dir.path().join(".omnisearch-update-112233"),
            target_tag: "v0.3.2".into(),
            ready_token: "tok".into(),
            created_by_pid: 1,
        };
        fs::write(&bad_state, serde_json::to_vec(&mismatched).unwrap()).unwrap();
        assert!(recover_from_staging(&stage, false).is_err());
        assert!(bad_state.exists());
    }

    #[test]
    fn failed_signal_preserves_backup() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("app.exe");
        fs::write(&exe, b"old").unwrap();
        let (swap, _) = replace_with_hooks(
            &exe,
            b"new",
            "v0.3.2",
            &mut ReplaceHooks::default(),
            |_, _| Ok(()),
        )
        .unwrap();
        let dir = swap.staging_dir;
        fs::create_dir(dir.join(FILE_READY_SIGNAL_TMP)).unwrap();
        let res = confirm_update_ready_for(
            &exe,
            &RestartUpdateArgs {
                staging_name: dir.file_name().unwrap().to_str().unwrap().to_owned(),
                ready_signal: Some(swap.ready_signal.clone()),
                ready_token: Some(swap.ready_token),
            },
        );
        assert!(res.is_err());
        std::thread::sleep(Duration::from_millis(550));
        assert!(!swap.ready_signal.exists());
        assert!(dir.join(FILE_PREVIOUS_EXE).exists());
        assert!(dir.join(FILE_STATE).exists());
        assert_ne!(
            read_recovery_record(&dir).unwrap().phase,
            UpdateInstallPhase::Confirmed
        );
    }

    #[test]
    fn lost_lock_is_detected() {
        // 1. Crash rollback when another instance took the lock -> Err & !slot.is_held().
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("app.exe");
        fs::write(&exe, b"old").unwrap();
        let name = format!(
            "Local\\audit_crash_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let slot = SingleInstanceSlot::with_name(
            SingleInstanceGuard::acquire_named(&name).unwrap(),
            name.clone(),
        );
        let (swap, mut child) = replace_with_hooks(
            &exe,
            b"new",
            "v0.3.2",
            &mut ReplaceHooks::default(),
            |_, _| Ok(Command::new("cmd.exe").args(["/C", "exit", "42"]).spawn()?),
        )
        .unwrap();
        slot.release();
        let _other = SingleInstanceGuard::acquire_named(&name).unwrap();
        let res = supervise_launched_child(&exe, &swap, &mut child, &slot, Duration::from_secs(2));
        assert!(res.is_err());
        assert!(!slot.is_held());
        assert_eq!(fs::read(&exe).unwrap(), b"old");

        // 2. Timeout rollback when another instance holds the lock -> Err & !slot.is_held().
        let (swap2, mut child2) = replace_with_hooks(
            &exe,
            b"hung",
            "v0.3.2",
            &mut ReplaceHooks::default(),
            |_, _| {
                Ok(Command::new("cmd.exe")
                    .args(["/C", "ping -n 30 127.0.0.1 >nul"])
                    .spawn()?)
            },
        )
        .unwrap();
        let res2 =
            supervise_launched_child(&exe, &swap2, &mut child2, &slot, Duration::from_millis(200));
        assert!(res2.is_err());
        assert!(!slot.is_held());
        assert_eq!(fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn chinese_recovery() {
        // Covers Chinese characters, spaces, corrupted state.json, and repeated execution under CP 936.
        let d = tempfile::tempdir().unwrap();
        let parent = d.path().join("中文测试 目录");
        fs::create_dir(&parent).unwrap();
        let target = parent.join("app.exe");
        let stage = parent.join(".omnisearch-update-aabbcc");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join(FILE_PREVIOUS_EXE), b"old-chinese-v1").unwrap();
        fs::write(stage.join(FILE_STATE), b"{corrupted json").unwrap();
        write_recovery_script(&stage, &target).unwrap();

        let status = Command::new("cmd.exe")
            .current_dir(&stage)
            .args(["/D", "/C", "chcp 936 >nul && recover.cmd"])
            .status()
            .unwrap();
        assert!(status.success(), "status={status}");
        assert!(target.is_file());
        assert_eq!(fs::read(&target).unwrap(), b"old-chinese-v1");

        // Re-running recover.cmd is idempotent and preserves the restored target.
        let status2 = Command::new("cmd.exe")
            .current_dir(&stage)
            .args(["/D", "/C", "chcp 936 >nul && recover.cmd"])
            .status()
            .unwrap();
        assert!(status2.success(), "repeat status={status2}");
        assert_eq!(fs::read(&target).unwrap(), b"old-chinese-v1");
    }
}

#[cfg(test)]
#[test]
fn audit2_corrupt_supervised_stage() {
    let d = tempfile::tempdir().unwrap();
    let target = d.path().join("app.exe");
    fs::write(&target, b"old").unwrap();
    let (swap, _) = replace_with_hooks(
        &target,
        b"new",
        "v0.3.2",
        &mut ReplaceHooks::default(),
        |_, _| Ok(()),
    )
    .unwrap();
    let stage = swap.staging_dir.clone();
    let stage_name = stage.file_name().unwrap().to_str().unwrap().to_owned();

    // 1. Mismatched token / non-canonical signal path / wrong target_exe must all be rejected.
    assert!(confirm_update_ready_for(
        &target,
        &RestartUpdateArgs {
            staging_name: stage_name.clone(),
            ready_signal: Some(swap.ready_signal.clone()),
            ready_token: Some("wrong-token".into()),
        },
    )
    .is_err());
    assert!(confirm_update_ready_for(
        &target,
        &RestartUpdateArgs {
            staging_name: stage_name.clone(),
            ready_signal: Some(stage.join("other.signal")),
            ready_token: Some(swap.ready_token.clone()),
        },
    )
    .is_err());
    assert!(confirm_update_ready_for(
        &d.path().join("other.exe"),
        &RestartUpdateArgs {
            staging_name: stage_name.clone(),
            ready_signal: Some(swap.ready_signal.clone()),
            ready_token: Some(swap.ready_token.clone()),
        },
    )
    .is_err());
    assert!(stage.join(FILE_PREVIOUS_EXE).exists());
    assert!(!swap.ready_signal.exists());

    // 2. Corrupted state.json in supervised mode must fail and preserve backup + record.
    fs::write(stage.join(FILE_STATE), b"corrupt").unwrap();
    let r = confirm_update_ready_for(
        &target,
        &RestartUpdateArgs {
            staging_name: stage_name,
            ready_signal: Some(swap.ready_signal),
            ready_token: Some(swap.ready_token),
        },
    );
    std::thread::sleep(Duration::from_millis(600));
    assert!(r.is_err());
    assert!(stage.join(FILE_PREVIOUS_EXE).exists());
    assert!(stage.join(FILE_STATE).exists());
}
