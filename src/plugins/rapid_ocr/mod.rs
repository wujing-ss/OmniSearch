use crate::plugins::downloader::DownloadStep;
use crate::plugins::installer::{
    install_with_steps, is_installed, plugin_data_dir, recycle_isolated_dir,
};
use anyhow::Result;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const RELATIVE_DIR: &str = "OmniSearch/ocr/rapid-v1";
const REQUIRED_FILES: &[&str] = &["ready", "Scripts/python.exe"];
const UNINSTALL_REQUIRED_FILES: &[&str] = &["ready", "Scripts/python.exe", "pyvenv.cfg"];
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn root() -> Result<PathBuf> {
    plugin_data_dir(RELATIVE_DIR, "缺少本地应用目录")
}

pub fn ready() -> bool {
    root().is_ok_and(|p| is_installed(&p, REQUIRED_FILES))
}

pub fn worker_command(dir: &Path) -> Command {
    let mut cmd = Command::new(dir.join("Scripts/python.exe"));
    cmd.args([
        "-I",
        "-X",
        "utf8",
        "-c",
        include_str!("../../rapid_worker.py"),
    ]);
    cmd
}

pub fn command() -> Result<Command> {
    Ok(worker_command(&root()?))
}

#[cfg(test)]
pub fn install_in(dir: &Path) -> Result<()> {
    install_with_tracker(dir, None)
}

pub fn install_with_tracker(
    dir: &Path,
    tracker: Option<&crate::plugins::status::StatusTracker>,
) -> Result<()> {
    let steps = [DownloadStep {
        script: include_str!("../../rapid_install.py"),
        destination: dir,
        lockfile: include_bytes!("../../rapid-lock.txt"),
        missing_python_msg: "请先安装 Python 3.12 x64 和 py 启动器",
        failure_prefix: "安装失败，请检查网络和 Python 3.12，详见",
    }];
    install_with_steps(
        dir,
        &steps,
        "3.10.1",
        || {
            if let Some(t) = tracker {
                t.apply(crate::plugins::lifecycle::LifecycleEvent::DownloadVerified);
            }
        },
        |install_dir, _log| {
            let mut cmd = worker_command(install_dir);
            cmd.creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            Ok(cmd)
        },
        "RapidOCR 模型加载失败",
    )
}

pub fn uninstall() -> Result<()> {
    let dir = root()?;
    recycle_isolated_dir(&dir, RELATIVE_DIR, UNINSTALL_REQUIRED_FILES)
}
