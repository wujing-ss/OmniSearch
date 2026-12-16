//! Presentation layer for data-directory migration progress.
//! Translates structured `MigrationEvent` values into native Windows progress UI
//! with graceful fallback when the shell progress dialog is unavailable.
use std::path::{Path, PathBuf};
use windows::Win32::UI::Shell::{
    CLSID_ProgressDialog, IProgressDialog, PROGDLG_NOCANCEL, PROGDLG_NOTIME,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationFile {
    Config,
    ConfigBackup,
    ConfigInvalid,
    IndexDb,
    UsageDb,
    VectorsDb,
}

impl MigrationFile {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Config => "config.json",
            Self::ConfigBackup => "config.json.bak",
            Self::ConfigInvalid => "config.json.invalid",
            Self::IndexDb => "index.db",
            Self::UsageDb => "usage.db",
            Self::VectorsDb => "vectors.db",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "config.json" => Some(Self::Config),
            "config.json.bak" => Some(Self::ConfigBackup),
            "config.json.invalid" => Some(Self::ConfigInvalid),
            "index.db" => Some(Self::IndexDb),
            "usage.db" => Some(Self::UsageDb),
            "vectors.db" => Some(Self::VectorsDb),
            _ => None,
        }
    }

    pub fn is_database(self) -> bool {
        matches!(self, Self::IndexDb | Self::UsageDb | Self::VectorsDb)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationEvent {
    Preparing,
    Copying {
        file: MigrationFile,
        copied_pages: Option<u64>,
        total_pages: Option<u64>,
        percent: u8,
    },
    Verifying {
        file: MigrationFile,
    },
    Switching,
    CleaningUp,
    Completed {
        leftovers: Vec<PathBuf>,
    },
}

/// Sink for structured migration progress events.
pub trait MigrationPresenter {
    fn on_event(&mut self, event: &MigrationEvent);
    fn used_fallback(&self) -> bool {
        false
    }
}

impl<F: FnMut(&MigrationEvent)> MigrationPresenter for F {
    fn on_event(&mut self, event: &MigrationEvent) {
        self(event);
    }
}

/// Formats a structured event into display text and progress bar percentage (0..=100).
pub fn format_event(event: &MigrationEvent) -> (String, u8) {
    match event {
        MigrationEvent::Preparing => ("正在准备迁移，请勿拔出磁盘…".into(), 0),
        MigrationEvent::Copying {
            file,
            copied_pages,
            total_pages,
            percent,
        } => {
            let name = file.file_name();
            let text = match (copied_pages, total_pages) {
                (Some(done), Some(total)) if *total > 0 => {
                    format!("正在复制 {name}  {percent}%（{done}/{total} 页）")
                }
                _ => format!("正在复制 {name}"),
            };
            (text, *percent)
        }
        MigrationEvent::Verifying { file } => {
            (format!("{} 复制完成，正在校验…", file.file_name()), 100)
        }
        MigrationEvent::Switching => ("正在切换数据目录…".into(), 100),
        MigrationEvent::CleaningUp => ("正在清理旧文件…".into(), 100),
        MigrationEvent::Completed { leftovers } => {
            if leftovers.is_empty() {
                ("迁移完成".into(), 100)
            } else {
                (
                    format!("迁移完成，{} 个旧文件未能清除", leftovers.len()),
                    100,
                )
            }
        }
    }
}

pub(crate) trait ProgressDialogSink {
    fn update(&self, line: &str, percent: u8);
}

// The main window does not exist yet. The shell pumps its own dialog while
// SQLite is busy, including during quick_check where there is no page count.
pub(crate) struct NativeMigrationDialog(IProgressDialog);

impl NativeMigrationDialog {
    pub(crate) fn open(target: &Path) -> windows::core::Result<Self> {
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
}

impl ProgressDialogSink for NativeMigrationDialog {
    fn update(&self, line: &str, percent: u8) {
        unsafe {
            let _ = self
                .0
                .SetLine(1, &windows::core::HSTRING::from(line), false, None);
            let _ = self.0.SetProgress64(percent.into(), 100);
        }
    }
}

impl Drop for NativeMigrationDialog {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.StopProgressDialog();
        }
    }
}

/// Native Windows presenter with automatic fallback logging/summary when COM or
/// `IProgressDialog` cannot be initialized (e.g. headless/restricted desktop).
pub struct WindowsMigrationPresenter<D: ProgressDialogSink = NativeMigrationDialog> {
    _sta: Option<crate::platform::ComStaGuard>,
    dialog: Option<D>,
    fallback_messages: Vec<String>,
    dialog_failed: bool,
}

impl WindowsMigrationPresenter<NativeMigrationDialog> {
    pub fn open(target: &Path) -> Self {
        let sta = crate::platform::ComStaGuard::enter();
        let dialog = sta
            .as_ref()
            .and_then(|_| NativeMigrationDialog::open(target).ok());
        let dialog_failed = dialog.is_none();
        let mut fallback_messages = Vec::new();
        if dialog_failed {
            let msg = format!(
                "迁移进度窗口不可用，将在后台继续迁移至 {}",
                target.display()
            );
            eprintln!("[OmniSearch] {msg}");
            fallback_messages.push(msg);
        }
        Self {
            _sta: sta,
            dialog,
            fallback_messages,
            dialog_failed,
        }
    }
}

impl<D: ProgressDialogSink> WindowsMigrationPresenter<D> {
    #[cfg(test)]
    pub(crate) fn with_dialog(dialog: Option<D>, target: &Path) -> Self {
        let dialog_failed = dialog.is_none();
        let mut fallback_messages = Vec::new();
        if dialog_failed {
            fallback_messages.push(format!(
                "迁移进度窗口不可用，将在后台继续迁移至 {}",
                target.display()
            ));
        }
        Self {
            _sta: None,
            dialog,
            fallback_messages,
            dialog_failed,
        }
    }

    #[cfg(test)]
    pub fn fallback_messages(&self) -> &[String] {
        &self.fallback_messages
    }
}

impl<D: ProgressDialogSink> MigrationPresenter for WindowsMigrationPresenter<D> {
    fn on_event(&mut self, event: &MigrationEvent) {
        let (text, percent) = format_event(event);
        if let Some(dialog) = &self.dialog {
            dialog.update(&text, percent);
        } else {
            eprintln!("[OmniSearch] {text}");
            self.fallback_messages.push(text);
        }
    }

    fn used_fallback(&self) -> bool {
        self.dialog_failed
    }
}
