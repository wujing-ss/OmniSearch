//! Explicit update strategy state machine managing check intervals, downloads,
//! verification, cancellation, quiet-install countdown, and plugin-busy gating.
use super::{fetch_with_source, GitHubReleaseSource, Package, ReleaseSource, VERSION};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 3600);
pub const QUIET_INSTALL_DELAY: Duration = Duration::from_secs(5);
const BUSY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const PLUGIN_WAIT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerProgress {
    Checking,
    Downloading { percent: u8 },
    Verifying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTrigger {
    Automatic,
    Manual,
}

/// Explicit UI-facing phase of the updater (never relies on magic percentage values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking,
    Downloading { percent: u8 },
    Verifying,
    UpToDate,
    ReadyToInstall { tag: String },
    WaitingQuiet { tag: String },
    WaitingForPlugins { tag: String },
    Installing { tag: String },
    Failed { message: String },
}

impl UpdatePhase {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading { .. } | Self::Verifying | Self::Installing { .. }
        )
    }

    pub fn is_ready(&self) -> bool {
        matches!(
            self,
            Self::ReadyToInstall { .. }
                | Self::WaitingQuiet { .. }
                | Self::WaitingForPlugins { .. }
        )
    }

    pub fn display_text(&self) -> String {
        match self {
            Self::Idle => String::new(),
            Self::Checking => "正在检查新版本…".into(),
            Self::Downloading { .. } => "正在下载更新".into(),
            Self::Verifying => "正在校验更新…".into(),
            Self::UpToDate => "已是最新正式版".into(),
            Self::ReadyToInstall { tag } => format!("{tag} 已下载并校验"),
            Self::WaitingQuiet { tag } => format!("{tag} 已就绪，窗口收起后将自动安装"),
            Self::WaitingForPlugins { tag } => format!("{tag} 已就绪，等待插件操作完成…"),
            Self::Installing { tag } => format!("正在安装 {tag}…"),
            Self::Failed { message } => format!("更新失败：{message}"),
        }
    }

    pub fn download_percent(&self) -> Option<u8> {
        match self {
            Self::Downloading { percent } => Some(*percent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct UpdateContext {
    pub now: Instant,
    pub auto_update: bool,
    pub window_visible: bool,
    pub plugins_busy: bool,
    pub lifecycle_busy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallRequest {
    pub hidden: bool,
    pub automatic: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UpdateTickOutput {
    pub next_wake: Option<Instant>,
    pub install_request: Option<InstallRequest>,
}

struct ActiveJob {
    id: u64,
    trigger: CheckTrigger,
    task: std::thread::JoinHandle<Result<Option<Package>>>,
    cancelled: Arc<AtomicBool>,
    progress: Arc<Mutex<WorkerProgress>>,
}

struct StagedPackage {
    package: Package,
    trigger: CheckTrigger,
}

pub struct Updater {
    source: Arc<dyn ReleaseSource>,
    current_version: String,
    generation: u64,
    job: Option<ActiveJob>,
    ready: Option<StagedPackage>,
    installing_tag: Option<String>,
    last_terminal: Option<TerminalStatus>,
    next_check: Option<Instant>,
    quiet_deadline: Option<Instant>,
    waiting_for_plugins: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TerminalStatus {
    UpToDate,
    Failed(String),
}

impl Default for Updater {
    fn default() -> Self {
        Self::with_source(Arc::new(GitHubReleaseSource), VERSION)
    }
}

impl Updater {
    pub fn with_source(source: Arc<dyn ReleaseSource>, current_version: impl Into<String>) -> Self {
        Self {
            source,
            current_version: current_version.into(),
            generation: 0,
            job: None,
            ready: None,
            installing_tag: None,
            last_terminal: None,
            next_check: None,
            quiet_deadline: None,
            waiting_for_plugins: false,
        }
    }

    pub fn phase(&self) -> UpdatePhase {
        if let Some(tag) = &self.installing_tag {
            return UpdatePhase::Installing { tag: tag.clone() };
        }
        if let Some(job) = &self.job {
            let progress = *job.progress.lock().unwrap();
            return match progress {
                WorkerProgress::Checking => UpdatePhase::Checking,
                WorkerProgress::Downloading { percent } => UpdatePhase::Downloading { percent },
                WorkerProgress::Verifying => UpdatePhase::Verifying,
            };
        }
        if let Some(staged) = &self.ready {
            let tag = staged.package.tag.clone();
            if self.waiting_for_plugins {
                return UpdatePhase::WaitingForPlugins { tag };
            }
            if self.quiet_deadline.is_some() {
                return UpdatePhase::WaitingQuiet { tag };
            }
            return UpdatePhase::ReadyToInstall { tag };
        }
        match &self.last_terminal {
            Some(TerminalStatus::UpToDate) => UpdatePhase::UpToDate,
            Some(TerminalStatus::Failed(message)) => UpdatePhase::Failed {
                message: message.clone(),
            },
            None => UpdatePhase::Idle,
        }
    }

    pub fn cancel_active_job(&mut self) {
        self.generation += 1;
        if let Some(job) = self.job.take() {
            job.cancelled.store(true, Ordering::Relaxed);
        }
    }

    /// Handles toggling the user's auto-update preference with explicit cancellation
    /// and immediate check scheduling.
    pub fn set_auto_update(&mut self, enabled: bool, now: Instant) {
        if !enabled {
            self.next_check = None;
            self.quiet_deadline = None;
            self.waiting_for_plugins = false;
            if self
                .job
                .as_ref()
                .is_some_and(|j| j.trigger == CheckTrigger::Automatic)
            {
                self.cancel_active_job();
                self.last_terminal = None;
            }
            if self
                .ready
                .as_ref()
                .is_some_and(|r| r.trigger == CheckTrigger::Automatic)
            {
                self.ready = None;
                self.last_terminal = None;
            }
        } else if self.job.is_none() && self.ready.is_none() && self.installing_tag.is_none() {
            // Turning auto-update on triggers an immediate check when idle without
            // duplicating an already running check.
            self.start_check(CheckTrigger::Automatic, now);
        } else if self.next_check.is_none() {
            self.next_check = Some(now + CHECK_INTERVAL);
        }
    }

    pub fn check_manual(&mut self, now: Instant) {
        if self.job.is_some() || self.ready.is_some() || self.installing_tag.is_some() {
            return;
        }
        self.start_check(CheckTrigger::Manual, now);
    }

    fn start_check(&mut self, trigger: CheckTrigger, now: Instant) {
        if self.job.is_some() || self.ready.is_some() || self.installing_tag.is_some() {
            return;
        }
        self.generation += 1;
        let id = self.generation;
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let progress = Arc::new(Mutex::new(WorkerProgress::Checking));
        let worker_progress = Arc::clone(&progress);
        let source = Arc::clone(&self.source);
        let current = self.current_version.clone();

        let task = std::thread::spawn(move || {
            fetch_with_source(source.as_ref(), &current, &stop, &worker_progress)
        });
        self.last_terminal = None;
        self.quiet_deadline = None;
        self.waiting_for_plugins = false;
        self.job = Some(ActiveJob {
            id,
            trigger,
            task,
            cancelled,
            progress,
        });
        if trigger == CheckTrigger::Automatic {
            self.next_check = Some(now + CHECK_INTERVAL);
        }
    }

    /// Advances the update state machine using the caller-supplied clock and context.
    /// Does not perform process exit or EXE replacement directly; instead returns an
    /// `InstallRequest` for the unified application lifecycle entry point.
    pub fn tick(&mut self, ctx: UpdateContext) -> UpdateTickOutput {
        // 1. Collect finished background job if its generation is still current.
        if self.job.as_ref().is_some_and(|j| j.task.is_finished()) {
            let job = self.job.take().unwrap();
            let result = job
                .task
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("检查中断")));
            // Late results from cancelled or superseded jobs are strictly ignored.
            if job.id == self.generation && !job.cancelled.load(Ordering::Relaxed) {
                match result {
                    Ok(Some(package)) => {
                        if job.trigger == CheckTrigger::Automatic && !ctx.auto_update {
                            // Auto-update was disabled before completion; discard.
                            self.last_terminal = None;
                        } else {
                            self.ready = Some(StagedPackage {
                                package,
                                trigger: job.trigger,
                            });
                            self.last_terminal = None;
                        }
                    }
                    Ok(None) => {
                        self.last_terminal = Some(TerminalStatus::UpToDate);
                    }
                    Err(e) => {
                        self.last_terminal = Some(TerminalStatus::Failed(e.to_string()));
                    }
                }
            }
        }

        // 2. If auto-update was turned off outside `set_auto_update`, ensure auto artifacts stop.
        if !ctx.auto_update {
            self.next_check = None;
            self.quiet_deadline = None;
            self.waiting_for_plugins = false;
            if self
                .job
                .as_ref()
                .is_some_and(|j| j.trigger == CheckTrigger::Automatic)
            {
                self.cancel_active_job();
                self.last_terminal = None;
            }
            if self
                .ready
                .as_ref()
                .is_some_and(|r| r.trigger == CheckTrigger::Automatic)
            {
                self.ready = None;
                self.last_terminal = None;
            }
        }

        // 3. Periodic / startup auto-check scheduling (every 24h, never duplicates an active job).
        if ctx.auto_update
            && !ctx.lifecycle_busy
            && self.job.is_none()
            && self.ready.is_none()
            && self.installing_tag.is_none()
            && self.next_check.is_none_or(|at| ctx.now >= at)
        {
            self.start_check(CheckTrigger::Automatic, ctx.now);
        }

        // 4. Evaluate automatic quiet-install policy when a verified package is ready.
        if let Some(staged) = &self.ready {
            if ctx.auto_update && !ctx.lifecycle_busy {
                if ctx.window_visible {
                    // Opening the window aborts any pending countdown so the next hide
                    // starts a fresh full 5-second wait.
                    self.quiet_deadline = None;
                    self.waiting_for_plugins = false;
                    return UpdateTickOutput::default();
                }

                if self.waiting_for_plugins {
                    if ctx.plugins_busy {
                        return UpdateTickOutput {
                            next_wake: Some(ctx.now + PLUGIN_WAIT_POLL_INTERVAL),
                            install_request: None,
                        };
                    }
                    // Plugins finished: re-check all install conditions (still auto_update,
                    // still hidden, not busy) before requesting installation.
                    self.waiting_for_plugins = false;
                    self.quiet_deadline = None;
                    return UpdateTickOutput {
                        next_wake: None,
                        install_request: Some(InstallRequest {
                            hidden: true,
                            automatic: true,
                        }),
                    };
                }

                let deadline = *self
                    .quiet_deadline
                    .get_or_insert(ctx.now + QUIET_INSTALL_DELAY);
                if ctx.now < deadline {
                    return UpdateTickOutput {
                        next_wake: Some(deadline),
                        install_request: None,
                    };
                }

                if ctx.plugins_busy {
                    self.waiting_for_plugins = true;
                    return UpdateTickOutput {
                        next_wake: Some(ctx.now + PLUGIN_WAIT_POLL_INTERVAL),
                        install_request: None,
                    };
                }

                let _ = staged;
                self.quiet_deadline = None;
                return UpdateTickOutput {
                    next_wake: None,
                    install_request: Some(InstallRequest {
                        hidden: true,
                        automatic: true,
                    }),
                };
            } else {
                self.quiet_deadline = None;
                self.waiting_for_plugins = false;
            }
        }

        // 5. Compute next timer wakeup without busy-looping when hidden.
        let next_wake = if self.job.is_some() {
            Some(ctx.now + BUSY_POLL_INTERVAL)
        } else if ctx.auto_update && self.ready.is_none() && self.installing_tag.is_none() {
            self.next_check
        } else {
            None
        };
        UpdateTickOutput {
            next_wake,
            install_request: None,
        }
    }

    pub(crate) fn take_ready_for_install(&mut self) -> Option<Package> {
        let staged = self.ready.take()?;
        self.quiet_deadline = None;
        self.waiting_for_plugins = false;
        self.installing_tag = Some(staged.package.tag.clone());
        Some(staged.package)
    }

    pub(crate) fn record_install_failure(&mut self, error: &str) {
        self.installing_tag = None;
        self.quiet_deadline = None;
        self.waiting_for_plugins = false;
        self.last_terminal = Some(TerminalStatus::Failed(error.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::{Cursor, Write};
    use std::sync::atomic::AtomicUsize;

    fn make_valid_zip(exe_bytes: &[u8]) -> (Vec<u8>, String) {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("omnisearch.exe", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(exe_bytes).unwrap();
        let zip_bytes = writer.finish().unwrap().into_inner();
        let digest = format!("sha256:{:x}", Sha256::digest(&zip_bytes));
        (zip_bytes, digest)
    }

    fn valid_x64_pe() -> Vec<u8> {
        let mut exe = vec![0u8; 96];
        exe[..2].copy_from_slice(b"MZ");
        exe[60] = 64;
        exe[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        exe
    }

    struct MockReleaseSource {
        release_json: Mutex<Result<Vec<u8>, String>>,
        asset_bytes: Mutex<Result<Vec<u8>, String>>,
        fetch_count: AtomicUsize,
        delay: Duration,
    }

    impl MockReleaseSource {
        fn with_release(
            tag: &str,
            draft: bool,
            prerelease: bool,
            zip_bytes: Vec<u8>,
            digest: &str,
        ) -> Arc<Self> {
            let json = serde_json::json!({
                "tag_name": tag,
                "draft": draft,
                "prerelease": prerelease,
                "assets": [{
                    "name": format!("OmniSearch-{tag}-windows-x64.zip"),
                    "size": zip_bytes.len(),
                    "digest": digest,
                }]
            });
            Arc::new(Self {
                release_json: Mutex::new(Ok(serde_json::to_vec(&json).unwrap())),
                asset_bytes: Mutex::new(Ok(zip_bytes)),
                fetch_count: AtomicUsize::new(0),
                delay: Duration::ZERO,
            })
        }

        fn failing(message: &str) -> Arc<Self> {
            Arc::new(Self {
                release_json: Mutex::new(Err(message.to_owned())),
                asset_bytes: Mutex::new(Err(message.to_owned())),
                fetch_count: AtomicUsize::new(0),
                delay: Duration::ZERO,
            })
        }

        fn calls(&self) -> usize {
            self.fetch_count.load(Ordering::SeqCst)
        }
    }

    impl ReleaseSource for MockReleaseSource {
        fn fetch_latest_release_json(&self, cancelled: &AtomicBool) -> Result<Vec<u8>> {
            self.fetch_count.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                let start = Instant::now();
                while start.elapsed() < self.delay {
                    if cancelled.load(Ordering::Relaxed) {
                        anyhow::bail!("已取消");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            self.release_json
                .lock()
                .unwrap()
                .clone()
                .map_err(|e| anyhow::anyhow!("{e}"))
        }

        fn download_asset(
            &self,
            _tag: &str,
            _asset_name: &str,
            _expected_size: u64,
            cancelled: &AtomicBool,
            on_progress: &mut dyn FnMut(u8),
        ) -> Result<Vec<u8>> {
            on_progress(0);
            if !self.delay.is_zero() {
                let start = Instant::now();
                while start.elapsed() < self.delay {
                    if cancelled.load(Ordering::Relaxed) {
                        anyhow::bail!("已取消");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            on_progress(50);
            let data = self
                .asset_bytes
                .lock()
                .unwrap()
                .clone()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            on_progress(100);
            Ok(data)
        }
    }

    fn wait_until_settled(updater: &mut Updater, ctx: UpdateContext) -> UpdateTickOutput {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let out = updater.tick(ctx);
            if !updater.phase().is_busy() {
                return out;
            }
            assert!(
                Instant::now() < deadline,
                "updater stayed busy: {:?}",
                updater.phase()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn scenario_1_default_off_manual_check_and_install() {
        let (zip, digest) = make_valid_zip(&valid_x64_pe());
        let src = MockReleaseSource::with_release("v0.4.0", false, false, zip, &digest);
        let mut updater = Updater::with_source(src.clone(), "0.3.2");
        let t0 = Instant::now();

        let out = updater.tick(UpdateContext {
            now: t0,
            auto_update: false,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(src.calls(), 0);
        assert!(out.next_wake.is_none());
        assert!(out.install_request.is_none());
        assert_eq!(updater.phase(), UpdatePhase::Idle);

        // Manual check downloads and verifies, never auto-installs when auto_update is false.
        updater.check_manual(t0);
        let out = wait_until_settled(
            &mut updater,
            UpdateContext {
                now: t0 + Duration::from_secs(10),
                auto_update: false,
                window_visible: false,
                plugins_busy: false,
                lifecycle_busy: false,
            },
        );
        assert_eq!(src.calls(), 1);
        assert!(out.install_request.is_none());
        assert_eq!(
            updater.phase(),
            UpdatePhase::ReadyToInstall {
                tag: "v0.4.0".into()
            }
        );
        let pkg = updater.take_ready_for_install().unwrap();
        assert_eq!(pkg.tag, "v0.4.0");
    }

    #[test]
    fn scenario_2_auto_enable_startup_and_24h_interval_without_duplicates() {
        let (zip, digest) = make_valid_zip(&valid_x64_pe());
        let src = MockReleaseSource::with_release("v0.3.2", false, false, zip, &digest);
        let mut updater = Updater::with_source(src.clone(), "0.3.2");
        let t0 = Instant::now();

        // Startup with auto_update=true triggers first check and schedules +24h.
        let out = wait_until_settled(
            &mut updater,
            UpdateContext {
                now: t0,
                auto_update: true,
                window_visible: true,
                plugins_busy: false,
                lifecycle_busy: false,
            },
        );
        assert_eq!(src.calls(), 1);
        assert_eq!(updater.phase(), UpdatePhase::UpToDate);
        assert_eq!(out.next_wake, Some(t0 + CHECK_INTERVAL));

        // Before 24h passes, no new check is launched.
        let out = updater.tick(UpdateContext {
            now: t0 + CHECK_INTERVAL - Duration::from_secs(1),
            auto_update: true,
            window_visible: true,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(src.calls(), 1);
        assert_eq!(out.next_wake, Some(t0 + CHECK_INTERVAL));

        // At 24h, a second check runs. Calling set_auto_update(true) while busy does not duplicate.
        let t24 = t0 + CHECK_INTERVAL;
        updater.tick(UpdateContext {
            now: t24,
            auto_update: true,
            window_visible: true,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        updater.set_auto_update(true, t24);
        wait_until_settled(
            &mut updater,
            UpdateContext {
                now: t24,
                auto_update: true,
                window_visible: true,
                plugins_busy: false,
                lifecycle_busy: false,
            },
        );
        assert_eq!(src.calls(), 2);
    }

    #[test]
    fn scenario_3_disabling_cancels_in_flight_and_discards_late_or_staged_auto_update() {
        let (zip, digest) = make_valid_zip(&valid_x64_pe());
        let src = Arc::new(MockReleaseSource {
            release_json: Mutex::new(Ok(serde_json::to_vec(&serde_json::json!({
                "tag_name": "v0.4.0",
                "draft": false,
                "prerelease": false,
                "assets": [{
                    "name": "OmniSearch-v0.4.0-windows-x64.zip",
                    "size": zip.len(),
                    "digest": digest,
                }]
            }))
            .unwrap())),
            asset_bytes: Mutex::new(Ok(zip)),
            fetch_count: AtomicUsize::new(0),
            delay: Duration::from_millis(120),
        });
        let mut updater = Updater::with_source(src, "0.3.2");
        let t0 = Instant::now();

        // Start automatic download, then disable mid-flight.
        updater.set_auto_update(true, t0);
        assert!(updater.phase().is_busy());
        updater.set_auto_update(false, t0 + Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(180));
        let out = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(10),
            auto_update: false,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(updater.phase(), UpdatePhase::Idle);
        assert!(out.install_request.is_none());

        // Also test disabling while already ReadyToInstall.
        let (zip2, digest2) = make_valid_zip(&valid_x64_pe());
        let fast = MockReleaseSource::with_release("v0.4.1", false, false, zip2, &digest2);
        let mut updater2 = Updater::with_source(fast, "0.3.2");
        updater2.set_auto_update(true, t0);
        wait_until_settled(
            &mut updater2,
            UpdateContext {
                now: t0,
                auto_update: true,
                window_visible: true,
                plugins_busy: false,
                lifecycle_busy: false,
            },
        );
        assert!(updater2.phase().is_ready());
        updater2.set_auto_update(false, t0 + Duration::from_secs(1));
        assert_eq!(updater2.phase(), UpdatePhase::Idle);
        assert!(updater2.take_ready_for_install().is_none());
    }

    #[test]
    fn scenario_4_reopening_window_aborts_countdown_and_restarts_full_5s_wait() {
        let (zip, digest) = make_valid_zip(&valid_x64_pe());
        let src = MockReleaseSource::with_release("v0.4.0", false, false, zip, &digest);
        let mut updater = Updater::with_source(src, "0.3.2");
        let t0 = Instant::now();
        updater.set_auto_update(true, t0);
        wait_until_settled(
            &mut updater,
            UpdateContext {
                now: t0,
                auto_update: true,
                window_visible: true,
                plugins_busy: false,
                lifecycle_busy: false,
            },
        );

        // Hide at t0+1s -> starts 5s countdown (deadline t0+6s).
        let out = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(1),
            auto_update: true,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(out.next_wake, Some(t0 + Duration::from_secs(6)));
        assert!(out.install_request.is_none());
        assert!(matches!(updater.phase(), UpdatePhase::WaitingQuiet { .. }));

        // Reopen window at t0+4s -> countdown aborted.
        let out = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(4),
            auto_update: true,
            window_visible: true,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert!(out.install_request.is_none());
        assert!(matches!(
            updater.phase(),
            UpdatePhase::ReadyToInstall { .. }
        ));

        // Hide again at t0+5s -> must wait full 5s (until t0+10s), NOT fire at t0+6s!
        let out = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(5),
            auto_update: true,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(out.next_wake, Some(t0 + Duration::from_secs(10)));
        let out_early = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(9),
            auto_update: true,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert!(out_early.install_request.is_none());

        // At t0+10s -> requests automatic hidden install.
        let out_ready = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(10),
            auto_update: true,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(
            out_ready.install_request,
            Some(InstallRequest {
                hidden: true,
                automatic: true
            })
        );
    }

    #[test]
    fn scenario_5_plugins_busy_waits_then_rechecks_conditions_before_install() {
        let (zip, digest) = make_valid_zip(&valid_x64_pe());
        let src = MockReleaseSource::with_release("v0.4.0", false, false, zip, &digest);
        let mut updater = Updater::with_source(src, "0.3.2");
        let t0 = Instant::now();
        updater.set_auto_update(true, t0);
        wait_until_settled(
            &mut updater,
            UpdateContext {
                now: t0,
                auto_update: true,
                window_visible: false,
                plugins_busy: true,
                lifecycle_busy: false,
            },
        );

        // Start 5s wait at t0, expire at t0+5s while plugin install/uninstall is busy.
        let _ = updater.tick(UpdateContext {
            now: t0,
            auto_update: true,
            window_visible: false,
            plugins_busy: true,
            lifecycle_busy: false,
        });
        let out = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(5),
            auto_update: true,
            window_visible: false,
            plugins_busy: true,
            lifecycle_busy: false,
        });
        assert!(out.install_request.is_none());
        assert!(matches!(
            updater.phase(),
            UpdatePhase::WaitingForPlugins { .. }
        ));

        // If user opens window while waiting for plugins, waiting state resets!
        let _ = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(6),
            auto_update: true,
            window_visible: true,
            plugins_busy: true,
            lifecycle_busy: false,
        });
        // Even if plugins finish while window is visible, do NOT install.
        let out_vis = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(7),
            auto_update: true,
            window_visible: true,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert!(out_vis.install_request.is_none());

        // Hide again -> waits 5s; during expiry plugins busy -> waits -> plugins finish while hidden -> installs!
        let _ = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(10),
            auto_update: true,
            window_visible: false,
            plugins_busy: true,
            lifecycle_busy: false,
        });
        let _ = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(15),
            auto_update: true,
            window_visible: false,
            plugins_busy: true,
            lifecycle_busy: false,
        });
        assert!(matches!(
            updater.phase(),
            UpdatePhase::WaitingForPlugins { .. }
        ));
        let out_go = updater.tick(UpdateContext {
            now: t0 + Duration::from_secs(16),
            auto_update: true,
            window_visible: false,
            plugins_busy: false,
            lifecycle_busy: false,
        });
        assert_eq!(
            out_go.install_request,
            Some(InstallRequest {
                hidden: true,
                automatic: true
            })
        );
    }

    #[test]
    fn scenario_6_and_7_network_corrupt_arch_draft_prerelease_same_or_older_versions() {
        let t0 = Instant::now();
        let ctx_manual = UpdateContext {
            now: t0,
            auto_update: false,
            window_visible: true,
            plugins_busy: false,
            lifecycle_busy: false,
        };

        // Network failure -> Failed phase, allows retry.
        let fail_src = MockReleaseSource::failing("无法访问 GitHub，请检查网络或稍后重试");
        let mut updater = Updater::with_source(fail_src.clone(), "0.3.2");
        updater.check_manual(t0);
        wait_until_settled(&mut updater, ctx_manual);
        assert!(matches!(updater.phase(), UpdatePhase::Failed { .. }));
        updater.check_manual(t0 + Duration::from_secs(1));
        wait_until_settled(&mut updater, ctx_manual);
        assert_eq!(fail_src.calls(), 2);

        // Wrong digest -> Failed.
        let (zip, _) = make_valid_zip(&valid_x64_pe());
        let bad_digest_src = MockReleaseSource::with_release(
            "v0.4.0",
            false,
            false,
            zip,
            &format!("sha256:{}", "a".repeat(64)),
        );
        let mut updater = Updater::with_source(bad_digest_src, "0.3.2");
        updater.check_manual(t0);
        wait_until_settled(&mut updater, ctx_manual);
        assert!(matches!(
            updater.phase(),
            UpdatePhase::Failed { ref message } if message.contains("SHA-256")
        ));

        // Non-x64 PE architecture (x86 0x014c) -> Failed.
        let mut x86_exe = valid_x64_pe();
        x86_exe[68..70].copy_from_slice(b"\x4c\x01");
        let (x86_zip, x86_digest) = make_valid_zip(&x86_exe);
        let arch_src =
            MockReleaseSource::with_release("v0.4.0", false, false, x86_zip, &x86_digest);
        let mut updater = Updater::with_source(arch_src, "0.3.2");
        updater.check_manual(t0);
        wait_until_settled(&mut updater, ctx_manual);
        assert!(matches!(
            updater.phase(),
            UpdatePhase::Failed { ref message } if message.contains("x64")
        ));

        // Draft, prerelease, same version, older version -> UpToDate (never install).
        let (valid_zip, valid_digest) = make_valid_zip(&valid_x64_pe());
        for (tag, draft, pre) in [
            ("v0.4.0", true, false),
            ("v0.4.0", false, true),
            ("v0.4.0-rc.1", false, false),
            ("v0.3.2", false, false),
            ("v0.3.1", false, false),
        ] {
            let src =
                MockReleaseSource::with_release(tag, draft, pre, valid_zip.clone(), &valid_digest);
            let mut updater = Updater::with_source(src, "0.3.2");
            updater.check_manual(t0);
            wait_until_settled(&mut updater, ctx_manual);
            assert_eq!(
                updater.phase(),
                UpdatePhase::UpToDate,
                "expected UpToDate for tag={tag} draft={draft} pre={pre}"
            );
            assert!(updater.take_ready_for_install().is_none());
        }
    }
}
