use super::lifecycle::{LifecycleEvent, PluginState};
use super::status::{PluginId, PluginStatus, StatusTracker};
use std::collections::HashMap;
use std::thread::JoinHandle;

enum PendingOp {
    Install(JoinHandle<anyhow::Result<()>>),
    Uninstall(JoinHandle<anyhow::Result<()>>),
}

struct ManagedPlugin {
    tracker: StatusTracker,
    pending: Option<PendingOp>,
    checked: Option<std::time::Instant>,
    operation_error: Option<String>,
}

/// Coordinates installation, uninstallation, retry, and lifecycle status
/// across managed optional plugins without duplicating thread-polling code.
#[derive(Default)]
pub struct PluginManager {
    entries: HashMap<PluginId, ManagedPlugin>,
}

impl PluginManager {
    fn entry_mut(&mut self, id: PluginId) -> &mut ManagedPlugin {
        self.entries.entry(id).or_insert_with(|| ManagedPlugin {
            tracker: StatusTracker::new(PluginStatus::default()),
            pending: None,
            checked: None,
            operation_error: None,
        })
    }

    // Poll before probing the filesystem. A failed uninstall usually leaves
    // every marker intact, so installation and operation errors are independent.
    pub fn refresh(
        &mut self,
        id: PluginId,
        enabled: bool,
        runtime: PluginState,
        probe: impl FnOnce() -> bool,
    ) {
        let finished = self.poll(id);
        let entry = self.entry_mut(id);
        if entry.pending.is_some() {
            return;
        }
        let current = entry.tracker.snapshot().state;
        let installed = if finished
            || entry
                .checked
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(2))
        {
            entry.checked = Some(std::time::Instant::now());
            probe()
        } else {
            current.is_installed()
        };
        if !installed && matches!(current, PluginState::InstallFailed(_)) {
            return;
        }
        let mut next = PluginStatus::from_installed(installed, enabled);
        if installed
            && enabled
            && matches!(
                runtime,
                PluginState::Running | PluginState::IdleReleased | PluginState::RuntimeError(_)
            )
        {
            next.last_error = runtime.error().map(str::to_owned);
            next.state = runtime;
        }
        if current != next.state {
            entry.tracker.replace(next);
        }
    }

    pub fn is_busy(&self, id: PluginId) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|e| e.pending.is_some() || e.tracker.snapshot().state.is_busy())
    }

    pub fn error(&self, id: PluginId) -> Option<String> {
        self.entries.get(&id).and_then(|e| {
            e.operation_error
                .clone()
                .or_else(|| e.tracker.snapshot().last_error)
        })
    }

    pub fn is_installed(&self, id: PluginId) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|e| e.tracker.snapshot().state.is_installed())
    }

    pub fn start_install<F>(&mut self, id: PluginId, task: F) -> bool
    where
        F: FnOnce(StatusTracker) -> anyhow::Result<()> + Send + 'static,
    {
        let entry = self.entry_mut(id);
        if entry.pending.is_some() {
            return false;
        }
        let event = if matches!(
            entry.tracker.snapshot().state,
            PluginState::InstallFailed(_)
        ) {
            LifecycleEvent::Retry
        } else {
            LifecycleEvent::StartDownload
        };
        entry.operation_error = None;
        entry.tracker.apply(event);
        let tracker = entry.tracker.clone();
        entry.pending = Some(PendingOp::Install(std::thread::spawn(move || {
            task(tracker)
        })));
        true
    }

    pub fn start_uninstall<F>(&mut self, id: PluginId, task: F) -> bool
    where
        F: FnOnce() -> anyhow::Result<()> + Send + 'static,
    {
        let entry = self.entry_mut(id);
        if entry.pending.is_some() {
            return false;
        }
        entry.operation_error = None;
        entry.pending = Some(PendingOp::Uninstall(std::thread::spawn(task)));
        true
    }

    /// Polls any finished background install/uninstall job and updates plugin
    /// lifecycle state. Returns `true` if a job completed during this call.
    pub fn poll(&mut self, id: PluginId) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let finished = match &entry.pending {
            Some(PendingOp::Install(h)) | Some(PendingOp::Uninstall(h)) => h.is_finished(),
            None => false,
        };
        if !finished {
            return false;
        }
        match entry.pending.take().unwrap() {
            PendingOp::Install(handle) => match handle.join() {
                Ok(Ok(())) => entry.tracker.apply(LifecycleEvent::InstallSucceeded),
                Ok(Err(e)) => entry
                    .tracker
                    .apply(LifecycleEvent::InstallFailed(e.to_string())),
                Err(_) => entry
                    .tracker
                    .apply(LifecycleEvent::InstallFailed("安装中断，请重试".into())),
            },
            PendingOp::Uninstall(handle) => match handle.join() {
                Ok(Ok(())) => entry.tracker.apply(LifecycleEvent::Uninstalled),
                Ok(Err(e)) => entry.operation_error = Some(e.to_string()),
                Err(_) => entry.operation_error = Some("卸载中断，请重试".into()),
            },
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_poll(manager: &mut PluginManager, id: PluginId) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !manager.poll(id) {
            assert!(
                Instant::now() < deadline,
                "plugin job did not finish in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn failed_uninstall_survives_refresh_and_allows_retry() {
        let mut m = PluginManager::default();
        let id = PluginId::RapidOcr;
        m.refresh(id, false, PluginState::Disabled, || true);
        assert!(m.start_uninstall(id, || anyhow::bail!("locked")));
        wait_poll(&mut m, id);
        m.entry_mut(id).checked = None;
        m.refresh(id, false, PluginState::Disabled, || true);
        m.refresh(id, true, PluginState::Running, || panic!("redundant probe"));
        assert_eq!(m.error(id).as_deref(), Some("locked"));
        assert!(m.is_installed(id));
        assert!(m.start_uninstall(id, || Ok(())));
        wait_poll(&mut m, id);
        assert!(m.error(id).is_none());
        assert!(!m.is_installed(id));
    }

    #[test]
    fn plugin_manager_handles_install_failure_retry_and_uninstall() {
        let mut manager = PluginManager::default();
        assert!(!manager.is_installed(PluginId::RapidOcr));

        // 1. Failing install records error and transitions to InstallFailed
        assert!(manager.start_install(PluginId::RapidOcr, |_| {
            Err(anyhow::anyhow!("checksum mismatch"))
        }));
        assert!(manager.is_busy(PluginId::RapidOcr));
        wait_poll(&mut manager, PluginId::RapidOcr);
        assert!(!manager.is_busy(PluginId::RapidOcr));
        assert!(!manager.is_installed(PluginId::RapidOcr));
        assert_eq!(
            manager.error(PluginId::RapidOcr).as_deref(),
            Some("checksum mismatch")
        );

        // 2. Retry succeeds (Driving DownloadVerified -> Installing -> Installed)
        assert!(manager.start_install(PluginId::RapidOcr, |tracker| {
            tracker.apply(LifecycleEvent::DownloadVerified);
            Ok(())
        }));
        wait_poll(&mut manager, PluginId::RapidOcr);
        assert!(manager.is_installed(PluginId::RapidOcr));
        assert!(manager.error(PluginId::RapidOcr).is_none());

        // 3. Uninstall resets state cleanly back to NotInstalled
        assert!(manager.start_uninstall(PluginId::RapidOcr, || Ok(())));
        wait_poll(&mut manager, PluginId::RapidOcr);
        assert!(!manager.is_installed(PluginId::RapidOcr));
    }
}
