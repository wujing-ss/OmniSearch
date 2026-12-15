/// Unified lifecycle state for managed optional plugins (RapidOCR, Chinese-CLIP).
///
/// Main lifecycle flow:
/// `NotInstalled -> Downloading -> Installing -> Installed -> Enabled -> Running -> IdleReleased`
/// with explicit support for `Disabled`, `InstallFailed`, `RuntimeError`, and retry transitions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PluginState {
    #[default]
    NotInstalled,
    Downloading,
    Installing,
    Installed,
    Enabled,
    Running,
    IdleReleased,
    Disabled,
    InstallFailed(String),
    RuntimeError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleEvent {
    StartDownload,
    DownloadVerified,
    InstallSucceeded,
    InstallFailed(String),
    Enable,
    Disable,
    ProcessStarted,
    IdleTimeout,
    RuntimeFailed(String),
    Retry,
    Uninstalled,
}

impl PluginState {
    pub fn transition(&self, event: LifecycleEvent) -> Self {
        match event {
            LifecycleEvent::StartDownload => Self::Downloading,
            LifecycleEvent::DownloadVerified => Self::Installing,
            LifecycleEvent::InstallSucceeded => Self::Installed,
            LifecycleEvent::InstallFailed(err) => Self::InstallFailed(err),
            LifecycleEvent::Enable => match self {
                Self::Installed | Self::Disabled | Self::IdleReleased | Self::RuntimeError(_) => {
                    Self::Enabled
                }
                Self::Running => Self::Running,
                other => other.clone(),
            },
            LifecycleEvent::Disable => match self {
                Self::NotInstalled | Self::InstallFailed(_) => self.clone(),
                _ => Self::Disabled,
            },
            LifecycleEvent::ProcessStarted => Self::Running,
            LifecycleEvent::IdleTimeout => match self {
                Self::Running | Self::Enabled => Self::IdleReleased,
                other => other.clone(),
            },
            LifecycleEvent::RuntimeFailed(err) => Self::RuntimeError(err),
            LifecycleEvent::Retry => match self {
                Self::InstallFailed(_) | Self::NotInstalled => Self::Downloading,
                Self::RuntimeError(_) => Self::Enabled,
                other => other.clone(),
            },
            LifecycleEvent::Uninstalled => Self::NotInstalled,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Downloading | Self::Installing)
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::InstallFailed(e) | Self::RuntimeError(e) => Some(e.as_str()),
            _ => None,
        }
    }

    pub fn is_installed(&self) -> bool {
        matches!(
            self,
            Self::Installed
                | Self::Enabled
                | Self::Running
                | Self::IdleReleased
                | Self::Disabled
                | Self::RuntimeError(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_transitions_cover_install_run_idle_failure_and_retry() {
        let s = PluginState::NotInstalled;
        let s = s.transition(LifecycleEvent::StartDownload);
        assert_eq!(s, PluginState::Downloading);
        assert!(s.is_busy());

        let s = s.transition(LifecycleEvent::DownloadVerified);
        assert_eq!(s, PluginState::Installing);
        assert!(s.is_busy());

        let s = s.transition(LifecycleEvent::InstallSucceeded);
        assert_eq!(s, PluginState::Installed);
        assert!(s.is_installed());

        let s = s.transition(LifecycleEvent::Enable);
        assert_eq!(s, PluginState::Enabled);

        let s = s.transition(LifecycleEvent::ProcessStarted);
        assert_eq!(s, PluginState::Running);

        let s = s.transition(LifecycleEvent::IdleTimeout);
        assert_eq!(s, PluginState::IdleReleased);

        let s = s.transition(LifecycleEvent::RuntimeFailed("worker crashed".into()));
        assert_eq!(s, PluginState::RuntimeError("worker crashed".into()));
        assert_eq!(s.error(), Some("worker crashed"));

        let s = s.transition(LifecycleEvent::Retry);
        assert_eq!(s, PluginState::Enabled);
        assert!(s.error().is_none());

        let s = s.transition(LifecycleEvent::Disable);
        assert_eq!(s, PluginState::Disabled);

        let s = s.transition(LifecycleEvent::Uninstalled);
        assert_eq!(s, PluginState::NotInstalled);
        assert!(!s.is_installed());

        // Install failure -> retry returns to Downloading
        let failed = PluginState::Downloading
            .transition(LifecycleEvent::InstallFailed("network error".into()));
        assert_eq!(failed.error(), Some("network error"));
        assert_eq!(
            failed.transition(LifecycleEvent::Retry),
            PluginState::Downloading
        );
    }
}
