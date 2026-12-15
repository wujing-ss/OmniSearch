use std::path::Path;
use std::process::Command;
use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

pub fn open_path(path: &Path) -> anyhow::Result<()> {
    // Record an open only when the Windows shell accepts the actual file, including
    // names containing shell metacharacters. Spawning cmd.exe can't report that.
    let wide = super::to_wide_null(path);
    let status = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if status <= 32 {
        anyhow::bail!("Windows 无法打开该项目（错误码 {status}）");
    }
    Ok(())
}

pub fn reveal_in_explorer(path: &Path) -> anyhow::Result<()> {
    let arg = format!("/select,{}", path.display());
    Command::new("explorer").arg(arg).spawn()?;
    Ok(())
}

pub fn copy_to_clipboard(text: &str) -> anyhow::Result<()> {
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_text(text.to_string())?;
    Ok(())
}

pub fn pick_directory(owner: isize) -> anyhow::Result<Option<std::path::PathBuf>> {
    pick(owner, true)
}

pub fn pick(owner: isize, directory: bool) -> anyhow::Result<Option<std::path::PathBuf>> {
    use windows::Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        UI::Shell::{
            FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
            SIGDN_FILESYSPATH,
        },
    };
    let _com =
        super::ComStaGuard::enter().ok_or_else(|| anyhow::anyhow!("无法初始化目录选择器"))?;
    // The dialog and all shell items stay on this STA. GetDisplayName
    // returns a task-allocator string which the caller owns.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options = dialog.GetOptions()? | FOS_FORCEFILESYSTEM;
        dialog.SetOptions(if directory {
            options | FOS_PICKFOLDERS
        } else {
            options
        })?;
        if let Err(e) = dialog.Show(HWND(owner as _)) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(e.into());
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = name.to_string();
        windows::Win32::System::Com::CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path?.into()))
    }
}
