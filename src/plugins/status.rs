use super::lifecycle::{LifecycleEvent, PluginState};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginId {
    RapidOcr,
    ChineseClip,
}

#[derive(Debug, Clone, Default)]
pub struct PluginStatus {
    pub state: PluginState,
    pub last_error: Option<String>,
}

impl PluginStatus {
    pub fn from_installed(installed: bool, enabled: bool) -> Self {
        let state = match (installed, enabled) {
            (false, _) => PluginState::NotInstalled,
            (true, true) => PluginState::Enabled,
            (true, false) => PluginState::Disabled,
        };
        Self {
            state,
            last_error: None,
        }
    }

    pub fn apply(&mut self, event: LifecycleEvent) {
        self.state = self.state.transition(event);
        self.last_error = self.state.error().map(str::to_owned);
    }
}

/// Thread-safe tracker shared between background worker threads and plugin UI.
#[derive(Clone, Default)]
pub struct StatusTracker(Arc<Mutex<PluginStatus>>);

impl StatusTracker {
    pub fn new(initial: PluginStatus) -> Self {
        Self(Arc::new(Mutex::new(initial)))
    }

    pub fn apply(&self, event: LifecycleEvent) {
        if let Ok(mut guard) = self.0.lock() {
            guard.apply(event);
        }
    }

    pub fn replace(&self, status: PluginStatus) {
        *self.0.lock().unwrap() = status;
    }

    pub fn snapshot(&self) -> PluginStatus {
        self.0.lock().map(|guard| guard.clone()).unwrap_or_default()
    }
}
