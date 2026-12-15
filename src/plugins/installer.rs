use super::downloader::{run_python_download_step, DownloadStep};
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Resolves a plugin's isolated cache directory under `%LOCALAPPDATA%\OmniSearch\...`.
pub fn plugin_data_dir(relative: &str, missing_dir_msg: &str) -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context(missing_dir_msg.to_owned())?
        .join(relative))
}

/// Verifies that every required marker/runtime/model file exists inside `dir`.
pub fn is_installed(dir: &Path, required_files: &[&str]) -> bool {
    required_files.iter().all(|rel| dir.join(rel).is_file())
}

/// Executes one or more download/verify steps, runs a post-install smoke check,
/// and writes the `ready` stamp file on success.
pub fn install_with_steps(
    dir: &Path,
    steps: &[DownloadStep<'_>],
    ready_stamp: &str,
    on_verified: impl FnOnce(),
    verify_cmd: impl FnOnce(&Path, &File) -> Result<Command>,
    verify_fail_msg: &str,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    let log_path = dir.join("install.log");
    let log = File::create(&log_path)?;

    for step in steps {
        run_python_download_step(step, &log, &log_path)?;
    }

    on_verified();
    let mut verify = verify_cmd(dir, &log)?;
    let status = verify.status()?;
    anyhow::ensure!(status.success(), "{verify_fail_msg}");
    fs::write(dir.join("ready"), ready_stamp)?;
    Ok(())
}

/// Safely moves a verified isolated plugin directory to the Windows Recycle Bin.
pub fn recycle_isolated_dir(
    dir: &Path,
    expected_relative: &str,
    required_files: &[&str],
) -> Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::{
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        UI::Shell::{
            FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName,
            FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO,
        },
    };
    let base = fs::canonicalize(
        dirs::data_local_dir().ok_or_else(|| anyhow::anyhow!("无法定位数据目录"))?,
    )?;
    anyhow::ensure!(
        is_installed(dir, required_files) && fs::canonicalize(dir)? == base.join(expected_relative),
        "未找到可安全移除的独立环境"
    );
    let _com =
        crate::platform::ComStaGuard::enter().ok_or_else(|| anyhow::anyhow!("无法初始化回收站"))?;
    unsafe {
        let ops: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        ops.SetOperationFlags(FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO)?;
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(dir), None)?;
        ops.DeleteItem(&item, None)?;
        ops.PerformOperations()?;
        anyhow::ensure!(
            !ops.GetAnyOperationsAborted()?.as_bool() && !dir.exists(),
            "卸载未完成"
        );
    }
    Ok(())
}
