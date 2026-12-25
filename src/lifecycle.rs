//! Unified application lifecycle, single-instance locking, shutdown orchestration,
//! safety-gated migration/update handoff, and lock-verified recovery.
use crate::engine::coordinator::Coordinator;
use crate::platform::hotkey::HotkeyHandle;
use crate::platform::tray::TrayHandle;
use crate::update::{HandoffOutcome, Package};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

pub const DEFAULT_INSTANCE_MUTEX: &str = "Local\\OmniSearch_SingleInstance_Mutex";
pub const RESTART_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
pub const RESTART_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(6);

pub fn try_lock_until<T>(
    mutex: &Mutex<T>,
    deadline: Instant,
) -> Option<std::sync::MutexGuard<'_, T>> {
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(10)),
                );
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
        }
    }
}

pub fn try_join_until<T>(
    handle: std::thread::JoinHandle<T>,
    deadline: Instant,
) -> Option<std::thread::Result<T>> {
    while !handle.is_finished() {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
    Some(handle.join())
}

pub fn join_until<T>(handle: std::thread::JoinHandle<T>, deadline: Instant) -> bool {
    matches!(try_join_until(handle, deadline), Some(Ok(_)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockAcquireError {
    AlreadyRunning,
    OsError(u32),
}

/// OS-level named mutex guard ensuring only one OmniSearch instance accesses data files.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

// SAFETY: A Win32 named mutex handle can be released/closed cleanly across thread handoff
// as long as exclusive ownership is maintained via SingleInstanceGuard / Mutex.
unsafe impl Send for SingleInstanceGuard {}

impl SingleInstanceGuard {
    pub fn try_acquire() -> std::result::Result<Self, LockAcquireError> {
        Self::try_acquire_named(DEFAULT_INSTANCE_MUTEX)
    }

    pub fn try_acquire_named(name: &str) -> std::result::Result<Self, LockAcquireError> {
        let wide = crate::platform::to_wide_null(name);
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 1, wide.as_ptr());
            if handle.is_null() {
                return Err(LockAcquireError::OsError(GetLastError()));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return Err(LockAcquireError::AlreadyRunning);
            }
            Ok(Self { handle })
        }
    }

    #[cfg(test)]
    pub fn acquire_named(name: &str) -> Option<Self> {
        Self::try_acquire_named(name).ok()
    }

    pub fn try_acquire_named_with_timeout(
        name: &str,
        timeout: Duration,
        poll_interval: Duration,
    ) -> std::result::Result<Self, LockAcquireError> {
        match Self::try_acquire_named(name) {
            Ok(guard) => return Ok(guard),
            Err(LockAcquireError::OsError(code)) => return Err(LockAcquireError::OsError(code)),
            Err(LockAcquireError::AlreadyRunning) => {}
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(poll_interval.min(remaining));
            match Self::try_acquire_named(name) {
                Ok(guard) => return Ok(guard),
                Err(LockAcquireError::OsError(code)) => {
                    return Err(LockAcquireError::OsError(code));
                }
                Err(LockAcquireError::AlreadyRunning) => {}
            }
        }
        Err(LockAcquireError::AlreadyRunning)
    }

    pub fn acquire_named_with_timeout(
        name: &str,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Option<Self> {
        Self::try_acquire_named_with_timeout(name, timeout, poll_interval).ok()
    }

    /// Explicitly closes the mutex handle so a restarting child process can acquire it.
    pub fn release(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Shared holder allowing the shutdown coordinator to release the single-instance lock
/// at the exact handoff point (after stopping all DB writers and before/after spawning child).
#[derive(Clone, Default)]
pub struct SingleInstanceSlot {
    inner: Arc<Mutex<Option<SingleInstanceGuard>>>,
    mutex_name: Arc<String>,
}

impl SingleInstanceSlot {
    pub fn new(guard: SingleInstanceGuard) -> Self {
        Self::with_name(guard, DEFAULT_INSTANCE_MUTEX)
    }

    pub fn with_name(guard: SingleInstanceGuard, name: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(guard))),
            mutex_name: Arc::new(name.into()),
        }
    }

    pub fn release(&self) {
        if let Ok(mut slot) = self.inner.lock() {
            if let Some(mut guard) = slot.take() {
                guard.release();
            }
        }
    }

    /// Attempts to re-acquire the lock if a restart handoff failed and the current process stays alive.
    pub fn reacquire(&self, timeout: Duration) -> bool {
        if self.is_held() {
            return true;
        }
        if self.mutex_name.is_empty() {
            return false;
        }
        let Some(guard) = SingleInstanceGuard::acquire_named_with_timeout(
            &self.mutex_name,
            timeout,
            RESTART_LOCK_POLL_INTERVAL,
        ) else {
            return false;
        };
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(guard);
            return true;
        }
        false
    }

    pub fn is_held(&self) -> bool {
        self.inner.lock().is_ok_and(|g| g.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownRequest {
    Exit,
    RestartForStorage { target: PathBuf },
    RestartForUpdate { hidden: bool, automatic: bool },
}

impl ShutdownRequest {
    pub fn kind(&self) -> ShutdownKind {
        match self {
            Self::Exit => ShutdownKind::Exit,
            Self::RestartForStorage { .. } => ShutdownKind::StorageMigration,
            Self::RestartForUpdate { .. } => ShutdownKind::UpdateInstall,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownKind {
    Exit,
    StorageMigration,
    UpdateInstall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownRejection {
    AlreadyInProgress(ShutdownKind),
    PluginsBusyWait,
    PluginsBusyBlocked(&'static str),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    pub local_index_stopped: bool,
    pub fts_workers_stopped: bool,
    pub fts_writer_flushed: bool,
    pub fts_write_error: Option<String>,
    pub fts_db_closed: bool,
    pub clip_stopped: bool,
    pub usage_closed: bool,
    pub search_workers_stopped: bool,
    pub hotkey_stopped: bool,
    pub tray_stopped: bool,
}

impl ShutdownReport {
    /// Safety gate required before launching a storage migration or update replacement.
    /// Rejects handoff if any engine thread, subprocess, writer flush, write error, or DB close failed.
    pub fn is_engine_clean(&self) -> bool {
        self.local_index_stopped
            && self.fts_workers_stopped
            && self.fts_writer_flushed
            && self.fts_write_error.is_none()
            && self.fts_db_closed
            && self.clip_stopped
            && self.usage_closed
            && self.search_workers_stopped
    }

    /// Full shutdown cleanliness including platform hooks and tray teardown.
    pub fn is_fully_clean(&self) -> bool {
        self.is_engine_clean() && self.hotkey_stopped && self.tray_stopped
    }

    pub fn blocking_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if !self.search_workers_stopped {
            reasons.push("搜索线程未在时限内停止".into());
        }
        if !self.local_index_stopped {
            reasons.push("文件扫描或监听线程未停止".into());
        }
        if !self.fts_workers_stopped {
            reasons.push("正文/OCR 提取线程未停止".into());
        }
        if !self.fts_writer_flushed {
            reasons.push("索引写入队列未完成刷盘".into());
        }
        if let Some(err) = &self.fts_write_error {
            reasons.push(format!("索引写入报错（{err}）"));
        }
        if !self.fts_db_closed {
            reasons.push("主索引数据库仍被占用未关闭".into());
        }
        if !self.clip_stopped {
            reasons.push("Chinese-CLIP 进程未停止".into());
        }
        if !self.usage_closed {
            reasons.push("使用记录数据库未关闭".into());
        }
        if !self.hotkey_stopped {
            reasons.push("全局热键钩子未完全退出".into());
        }
        if !self.tray_stopped {
            reasons.push("系统托盘线程未完全退出".into());
        }
        reasons
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownCompletion {
    ExitEventLoop,
    AttemptRecover(String),
    LostLockMustExit(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownJobOutcome {
    pub kind: ShutdownKind,
    pub completion: ShutdownCompletion,
    pub report: ShutdownReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleResolution {
    ExitEventLoop,
    Recovered { kind: ShutdownKind, message: String },
    FatalExit { kind: ShutdownKind, message: String },
}

/// Application-level lifecycle gate preventing duplicate shutdowns, concurrent
/// migration/update execution, and unsafe restarts while plugins are installing/uninstalling.
#[derive(Debug, Default)]
pub struct AppLifecycle {
    active: Option<ShutdownKind>,
    exiting: bool,
}

impl AppLifecycle {
    pub fn is_busy(&self) -> bool {
        self.active.is_some() || self.exiting
    }

    pub fn is_exiting(&self) -> bool {
        self.exiting
    }

    /// Validates and admits a shutdown/restart request.
    /// Guarantees single admission (deduplication + mutual exclusion between migration & update)
    /// and enforces plugin busy checks before stopping any service.
    pub fn begin(
        &mut self,
        request: &ShutdownRequest,
        plugins_busy: bool,
    ) -> Result<ShutdownKind, ShutdownRejection> {
        if let Some(kind) = self.active {
            return Err(ShutdownRejection::AlreadyInProgress(kind));
        }
        if self.exiting {
            return Err(ShutdownRejection::AlreadyInProgress(ShutdownKind::Exit));
        }
        if plugins_busy {
            match request {
                ShutdownRequest::RestartForUpdate {
                    automatic: true, ..
                } => return Err(ShutdownRejection::PluginsBusyWait),
                ShutdownRequest::RestartForUpdate {
                    automatic: false, ..
                } => {
                    return Err(ShutdownRejection::PluginsBusyBlocked(
                        "插件正在安装或卸载，请等待完成后再安装更新",
                    ));
                }
                ShutdownRequest::RestartForStorage { .. } => {
                    return Err(ShutdownRejection::PluginsBusyBlocked(
                        "插件正在安装或卸载，请等待完成后再迁移数据目录",
                    ));
                }
                ShutdownRequest::Exit => {
                    return Err(ShutdownRejection::PluginsBusyBlocked(
                        "插件正在安装或卸载，请等待完成后再退出",
                    ));
                }
            }
        }
        let kind = request.kind();
        self.active = Some(kind);
        Ok(kind)
    }

    /// Marks the shutdown/restart handoff complete so the event loop can exit cleanly.
    pub fn mark_ready_to_exit(&mut self) {
        self.exiting = true;
    }

    /// Cancels an active transition ONLY after lock ownership and engine rebuild are verified.
    pub fn abort_to_running(&mut self) {
        self.active = None;
        self.exiting = false;
    }
}

/// Pure, testable handoff orchestrator enforcing `ShutdownReport::is_engine_clean()`
/// as a hard safety gate before storage migration or update replacement.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_shutdown_handoff(
    request: ShutdownRequest,
    mut report: ShutdownReport,
    update_package: Option<Package>,
    instance_slot: &SingleInstanceSlot,
    stop_platform: impl FnOnce(&mut ShutdownReport),
    launch_storage: impl FnOnce(&Path) -> Result<()>,
    install_update: impl FnOnce(&Package, bool, &SingleInstanceSlot) -> Result<HandoffOutcome>,
) -> ShutdownJobOutcome {
    let kind = request.kind();
    let completion = match request {
        ShutdownRequest::Exit => {
            stop_platform(&mut report);
            instance_slot.release();
            ShutdownCompletion::ExitEventLoop
        }
        ShutdownRequest::RestartForStorage { target } => {
            if !report.is_engine_clean() {
                let mut engine_report = report.clone();
                engine_report.hotkey_stopped = true;
                engine_report.tray_stopped = true;
                let reasons = engine_report.blocking_reasons().join("；");
                ShutdownCompletion::AttemptRecover(format!(
                    "未能安全关闭后台索引（{reasons}），已中止迁移并恢复当前实例"
                ))
            } else {
                match launch_storage(&target) {
                    Ok(()) => {
                        stop_platform(&mut report);
                        instance_slot.release();
                        ShutdownCompletion::ExitEventLoop
                    }
                    Err(err) => ShutdownCompletion::AttemptRecover(format!(
                        "无法启动迁移进程，已恢复当前实例：{err}"
                    )),
                }
            }
        }
        ShutdownRequest::RestartForUpdate { hidden, .. } => {
            if !report.is_engine_clean() {
                let mut engine_report = report.clone();
                engine_report.hotkey_stopped = true;
                engine_report.tray_stopped = true;
                let reasons = engine_report.blocking_reasons().join("；");
                ShutdownCompletion::AttemptRecover(format!(
                    "未能安全关闭后台索引（{reasons}），已中止更新并恢复当前实例"
                ))
            } else {
                let pkg = update_package.expect("update package checked before shutdown");
                match install_update(&pkg, hidden, instance_slot) {
                    Ok(HandoffOutcome::Confirmed) => {
                        stop_platform(&mut report);
                        ShutdownCompletion::ExitEventLoop
                    }
                    Ok(HandoffOutcome::RolledBack { reason }) => {
                        if instance_slot.is_held() {
                            ShutdownCompletion::AttemptRecover(reason)
                        } else {
                            stop_platform(&mut report);
                            ShutdownCompletion::LostLockMustExit(format!(
                                "{reason}，但单实例锁已被其他实例占用，当前进程将退出"
                            ))
                        }
                    }
                    Err(err) => {
                        let msg = format!("更新安装失败：{err}");
                        if instance_slot.is_held() {
                            ShutdownCompletion::AttemptRecover(msg)
                        } else {
                            stop_platform(&mut report);
                            ShutdownCompletion::LostLockMustExit(msg)
                        }
                    }
                }
            }
        }
    };
    ShutdownJobOutcome {
        kind,
        completion,
        report,
    }
}

/// Spawns the asynchronous shutdown/handoff worker thread off the UI thread.
pub(crate) fn spawn_shutdown_task(
    request: ShutdownRequest,
    update_package: Option<Package>,
    coordinator: Arc<Coordinator>,
    hotkey_handle: HotkeyHandle,
    tray_handle: TrayHandle,
    instance_slot: SingleInstanceSlot,
    on_done: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<ShutdownJobOutcome> {
    std::thread::spawn(move || {
        let deadline = Instant::now() + SHUTDOWN_BUDGET;
        let report = coordinator.shutdown_until(deadline);
        let outcome = execute_shutdown_handoff(
            request,
            report,
            update_package,
            &instance_slot,
            |r| {
                r.hotkey_stopped = hotkey_handle.shutdown();
                r.tray_stopped = tray_handle.shutdown();
            },
            crate::storage::launch_storage_migration_child,
            crate::update::install_prepared_supervised,
        );
        on_done();
        outcome
    })
}

/// Unified recovery admission check run on the main thread when the shutdown worker ends.
/// Never enters the running state unless the single-instance lock is STILL held AND
/// rebuilding the engines succeeds.
pub(crate) fn resolve_shutdown_outcome(
    outcome: std::thread::Result<ShutdownJobOutcome>,
    instance_slot: &SingleInstanceSlot,
    stop_platform: impl FnOnce(),
    reopen_engines: impl FnOnce() -> Result<()>,
) -> LifecycleResolution {
    match outcome {
        Ok(ShutdownJobOutcome {
            completion: ShutdownCompletion::ExitEventLoop,
            report,
            ..
        }) => {
            if !report.is_fully_clean() {
                eprintln!(
                    "[OmniSearch] shutdown completed with warnings: {:?}",
                    report.blocking_reasons()
                );
            }
            LifecycleResolution::ExitEventLoop
        }
        Ok(ShutdownJobOutcome {
            kind,
            completion: ShutdownCompletion::LostLockMustExit(message),
            ..
        }) => {
            // Never reopen engines without the single-instance lock (prevents dual DB writers).
            stop_platform();
            LifecycleResolution::FatalExit { kind, message }
        }
        Ok(ShutdownJobOutcome {
            kind,
            completion: ShutdownCompletion::AttemptRecover(message),
            ..
        }) => {
            if !instance_slot.is_held() && !instance_slot.reacquire(Duration::from_millis(500)) {
                stop_platform();
                return LifecycleResolution::FatalExit {
                    kind,
                    message: format!(
                        "{message}（未重新取得单实例锁，当前进程将退出以避免并发写库）"
                    ),
                };
            }
            match reopen_engines() {
                Ok(()) => LifecycleResolution::Recovered { kind, message },
                Err(err) => {
                    stop_platform();
                    instance_slot.release();
                    LifecycleResolution::FatalExit {
                        kind,
                        message: format!("{message}；恢复索引服务失败（{err}），请重新启动程序"),
                    }
                }
            }
        }
        Err(_) => {
            let base = "后台关闭任务异常中断";
            if !instance_slot.is_held() && !instance_slot.reacquire(Duration::from_millis(500)) {
                stop_platform();
                return LifecycleResolution::FatalExit {
                    kind: ShutdownKind::Exit,
                    message: format!("{base}且已失去单实例锁，当前进程将退出"),
                };
            }
            match reopen_engines() {
                Ok(()) => LifecycleResolution::Recovered {
                    kind: ShutdownKind::Exit,
                    message: format!("{base}，已恢复当前实例"),
                },
                Err(err) => {
                    stop_platform();
                    instance_slot.release();
                    LifecycleResolution::FatalExit {
                        kind: ShutdownKind::Exit,
                        message: format!("{base}且恢复索引服务失败（{err}），程序将退出"),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn unique_mutex(tag: &str) -> String {
        format!(
            "Local\\OmniSearch_Test_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    fn clean_engine_report() -> ShutdownReport {
        ShutdownReport {
            local_index_stopped: true,
            fts_workers_stopped: true,
            fts_writer_flushed: true,
            fts_write_error: None,
            fts_db_closed: true,
            clip_stopped: true,
            usage_closed: true,
            search_workers_stopped: true,
            hotkey_stopped: false,
            tray_stopped: false,
        }
    }

    #[test]
    fn lifecycle_deduplicates_requests_and_blocks_concurrent_migration_and_update() {
        let mut lc = AppLifecycle::default();
        let move_req = ShutdownRequest::RestartForStorage {
            target: PathBuf::from(r"D:\OmniData"),
        };
        let update_req = ShutdownRequest::RestartForUpdate {
            hidden: false,
            automatic: false,
        };

        assert_eq!(
            lc.begin(&move_req, false),
            Ok(ShutdownKind::StorageMigration)
        );
        assert_eq!(
            lc.begin(&move_req, false),
            Err(ShutdownRejection::AlreadyInProgress(
                ShutdownKind::StorageMigration
            ))
        );
        assert_eq!(
            lc.begin(&update_req, false),
            Err(ShutdownRejection::AlreadyInProgress(
                ShutdownKind::StorageMigration
            ))
        );
        assert_eq!(
            lc.begin(&ShutdownRequest::Exit, false),
            Err(ShutdownRejection::AlreadyInProgress(
                ShutdownKind::StorageMigration
            ))
        );

        lc.abort_to_running();
        assert!(!lc.is_busy());
        assert_eq!(
            lc.begin(&update_req, false),
            Ok(ShutdownKind::UpdateInstall)
        );
        lc.mark_ready_to_exit();
        assert!(lc.is_exiting());
    }

    #[test]
    fn lifecycle_gates_requests_while_plugins_are_busy() {
        let mut lc = AppLifecycle::default();
        assert_eq!(
            lc.begin(
                &ShutdownRequest::RestartForUpdate {
                    hidden: true,
                    automatic: true,
                },
                true
            ),
            Err(ShutdownRejection::PluginsBusyWait)
        );
        assert!(!lc.is_busy());

        assert!(matches!(
            lc.begin(
                &ShutdownRequest::RestartForUpdate {
                    hidden: false,
                    automatic: false,
                },
                true
            ),
            Err(ShutdownRejection::PluginsBusyBlocked(_))
        ));
        assert!(matches!(
            lc.begin(
                &ShutdownRequest::RestartForStorage {
                    target: PathBuf::from(r"D:\Data"),
                },
                true
            ),
            Err(ShutdownRejection::PluginsBusyBlocked(_))
        ));
        assert!(matches!(
            lc.begin(&ShutdownRequest::Exit, true),
            Err(ShutdownRejection::PluginsBusyBlocked(_))
        ));
        assert!(!lc.is_busy());
    }

    #[test]
    fn single_instance_lock_blocks_second_holder_until_released_and_times_out_cleanly() {
        let name = unique_mutex("handoff");
        let guard = SingleInstanceGuard::acquire_named(&name).expect("first lock succeeds");
        let slot = SingleInstanceSlot::with_name(guard, name.clone());
        assert!(slot.is_held());

        let started = Instant::now();
        assert!(SingleInstanceGuard::acquire_named_with_timeout(
            &name,
            Duration::from_millis(120),
            Duration::from_millis(20),
        )
        .is_none());
        assert!(started.elapsed() >= Duration::from_millis(100));

        let slot_bg = slot.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            slot_bg.release();
        });
        let acquired = SingleInstanceGuard::acquire_named_with_timeout(
            &name,
            Duration::from_secs(2),
            Duration::from_millis(15),
        );
        releaser.join().unwrap();
        assert!(acquired.is_some());
        assert!(!slot.is_held());

        assert!(!slot.reacquire(Duration::from_millis(60)));
        drop(acquired);
        assert!(slot.reacquire(Duration::from_millis(500)));
        assert!(slot.is_held());
        slot.release();
    }

    #[test]
    fn shutdown_report_covers_write_errors_and_platform_teardown_and_gates_handoffs() {
        let mut r = clean_engine_report();
        assert!(r.is_engine_clean());
        assert!(!r.is_fully_clean(), "must require hotkey & tray stopped");
        r.hotkey_stopped = true;
        r.tray_stopped = true;
        assert!(r.is_fully_clean());

        r.fts_write_error = Some("disk full".into());
        assert!(!r.is_engine_clean());
        assert!(!r.is_fully_clean());
        assert!(r.blocking_reasons().iter().any(|s| s.contains("disk full")));

        // Verify dirty shutdown report blocks both storage migration and update install.
        let mutex = unique_mutex("dirty-gate");
        let slot = SingleInstanceSlot::with_name(
            SingleInstanceGuard::acquire_named(&mutex).unwrap(),
            mutex,
        );
        let mut dirty_db = clean_engine_report();
        dirty_db.fts_db_closed = false;

        let launched = AtomicBool::new(false);
        let out_move = execute_shutdown_handoff(
            ShutdownRequest::RestartForStorage {
                target: PathBuf::from(r"D:\Target"),
            },
            dirty_db.clone(),
            None,
            &slot,
            |_| panic!("platform must not stop when handoff is rejected"),
            |_| {
                launched.store(true, Ordering::SeqCst);
                Ok(())
            },
            |_, _, _| unreachable!(),
        );
        assert!(!launched.load(Ordering::SeqCst));
        assert!(slot.is_held());
        assert!(matches!(
            out_move.completion,
            ShutdownCompletion::AttemptRecover(_)
        ));

        let mut dirty_write = clean_engine_report();
        dirty_write.fts_write_error = Some("io error".into());
        let out_update = execute_shutdown_handoff(
            ShutdownRequest::RestartForUpdate {
                hidden: true,
                automatic: false,
            },
            dirty_write,
            Some(Package {
                tag: "v0.3.2".into(),
                exe: vec![],
            }),
            &slot,
            |_| panic!("platform must not stop when update handoff is rejected"),
            |_| unreachable!(),
            |_, _, _| {
                launched.store(true, Ordering::SeqCst);
                Ok(HandoffOutcome::Confirmed)
            },
        );
        assert!(!launched.load(Ordering::SeqCst));
        assert!(slot.is_held());
        assert!(matches!(
            out_update.completion,
            ShutdownCompletion::AttemptRecover(_)
        ));
        slot.release();
    }

    #[test]
    fn recovery_refuses_to_reopen_engines_without_lock_or_when_rebuild_fails() {
        let name = unique_mutex("no-second-writer");
        let slot = SingleInstanceSlot::with_name(
            SingleInstanceGuard::acquire_named(&name).unwrap(),
            name.clone(),
        );
        slot.release();
        let _other_writer = SingleInstanceGuard::acquire_named(&name).unwrap();

        let reopened = AtomicBool::new(false);
        let res = resolve_shutdown_outcome(
            Ok(ShutdownJobOutcome {
                kind: ShutdownKind::UpdateInstall,
                completion: ShutdownCompletion::AttemptRecover("rolled back".into()),
                report: clean_engine_report(),
            }),
            &slot,
            || {},
            || {
                reopened.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(
            !reopened.load(Ordering::SeqCst),
            "must NOT reopen DB engines when lock is held by another instance"
        );
        assert!(matches!(res, LifecycleResolution::FatalExit { .. }));

        // Also test engine rebuild failure while holding lock -> releases lock and exits.
        drop(_other_writer);
        assert!(slot.reacquire(Duration::from_millis(500)));
        let res2 = resolve_shutdown_outcome(
            Ok(ShutdownJobOutcome {
                kind: ShutdownKind::StorageMigration,
                completion: ShutdownCompletion::AttemptRecover("spawn failed".into()),
                report: clean_engine_report(),
            }),
            &slot,
            || {},
            || anyhow::bail!("cannot open db"),
        );
        assert!(matches!(res2, LifecycleResolution::FatalExit { .. }));
        assert!(!slot.is_held());
    }

    #[test]
    fn writer_panic_report_blocks_migration_and_update_handoff() {
        let name = unique_mutex("writer-panic-gate");
        let slot =
            SingleInstanceSlot::with_name(SingleInstanceGuard::acquire_named(&name).unwrap(), name);
        let mut panicked_report = clean_engine_report();
        panicked_report.fts_writer_flushed = false;
        panicked_report.fts_write_error = Some("索引写入线程异常中止".into());
        assert!(!panicked_report.is_engine_clean());

        let called = AtomicBool::new(false);
        let out_move = execute_shutdown_handoff(
            ShutdownRequest::RestartForStorage {
                target: PathBuf::from(r"D:\Target"),
            },
            panicked_report.clone(),
            None,
            &slot,
            |_| panic!("must not stop platform when writer panicked"),
            |_| {
                called.store(true, Ordering::SeqCst);
                Ok(())
            },
            |_, _, _| unreachable!(),
        );
        assert!(!called.load(Ordering::SeqCst));
        assert!(matches!(
            out_move.completion,
            ShutdownCompletion::AttemptRecover(_)
        ));
        assert!(slot.is_held());

        let out_update = execute_shutdown_handoff(
            ShutdownRequest::RestartForUpdate {
                hidden: true,
                automatic: false,
            },
            panicked_report,
            Some(Package {
                tag: "v0.3.2".into(),
                exe: vec![],
            }),
            &slot,
            |_| panic!("must not stop platform when writer panicked"),
            |_| unreachable!(),
            |_, _, _| {
                called.store(true, Ordering::SeqCst);
                Ok(HandoffOutcome::Confirmed)
            },
        );
        assert!(!called.load(Ordering::SeqCst));
        assert!(matches!(
            out_update.completion,
            ShutdownCompletion::AttemptRecover(_)
        ));
        assert!(slot.is_held());
        slot.release();
    }
}

#[cfg(test)]
#[test]
fn audit2_mutex_os_error() {
    let name = "Local\\OmniSearch_test\\invalid";
    let res = SingleInstanceGuard::try_acquire_named(name);
    assert!(matches!(res, Err(LockAcquireError::OsError(_))));
    let guard = SingleInstanceGuard::acquire_named(name);
    assert!(guard.is_none());

    // Timeout acquisition must fail fast on OS error instead of waiting the full timeout.
    let started = Instant::now();
    let res_timeout = SingleInstanceGuard::try_acquire_named_with_timeout(
        name,
        Duration::from_secs(2),
        Duration::from_millis(20),
    );
    assert!(matches!(res_timeout, Err(LockAcquireError::OsError(_))));
    assert!(started.elapsed() < Duration::from_millis(500));

    // Reacquiring with an invalid OS mutex name must also return false (never holds null handle).
    let slot = SingleInstanceSlot {
        inner: Arc::new(Mutex::new(None)),
        mutex_name: Arc::new(name.to_owned()),
    };
    assert!(!slot.reacquire(Duration::from_millis(500)));
    assert!(!slot.is_held());
}
