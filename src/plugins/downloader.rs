use anyhow::{Context, Result};
use std::fs::File;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Describes one Python bootstrap/download+verify step executed via `py.exe -3.12`.
pub struct DownloadStep<'a> {
    pub script: &'a str,
    pub destination: &'a Path,
    pub lockfile: &'a [u8],
    pub missing_python_msg: &'a str,
    pub failure_prefix: &'a str,
}

/// Runs a Python 3.12 isolated download and SHA-256 verification script, piping
/// the embedded lockfile to stdin and streaming logs to `log`.
pub fn run_python_download_step(
    step: &DownloadStep<'_>,
    log: &File,
    log_path: &Path,
) -> Result<()> {
    let mut child = Command::new("py.exe")
        .args(["-3.12", "-I", "-X", "utf8", "-c", step.script])
        .arg(step.destination)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log.try_clone()?))
        .spawn()
        .with_context(|| step.missing_python_msg.to_owned())?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(step.lockfile)?;
    }

    anyhow::ensure!(
        child.wait()?.success(),
        "{} {}",
        step.failure_prefix,
        log_path.display()
    );
    Ok(())
}
