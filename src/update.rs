//! Opt-in updates from the stable Windows x64 release of this repository.
pub mod installer;
pub mod strategy;

use crate::lifecycle::SingleInstanceSlot;
use anyhow::{ensure, Context, Result};
pub use installer::{
    cleanup_safe_leftover_stagings, confirm_update_ready, HandoffOutcome, READY_CONFIRM_TIMEOUT,
};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
pub use strategy::{UpdateContext, UpdatePhase, Updater, WorkerProgress};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/wujing-ss/OmniSearch/releases/latest";
const DOWNLOAD: &str = "https://github.com/wujing-ss/OmniSearch/releases/download";
const MAX_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

impl Release {
    fn newer(&self, current: &str) -> Result<Option<&Asset>> {
        if self.draft || self.prerelease {
            return Ok(None);
        }
        let raw = self.tag_name.strip_prefix('v').context("版本标签无效")?;
        let version = Version::parse(raw).context("版本号无效")?;
        if !version.pre.is_empty()
            || !version.build.is_empty()
            || version <= Version::parse(current)?
        {
            return Ok(None);
        }
        let name = format!("OmniSearch-{}-windows-x64.zip", self.tag_name);
        let asset = self
            .assets
            .iter()
            .find(|a| a.name == name)
            .context("尚无 Windows x64 安装包")?;
        ensure!((1..=MAX_SIZE).contains(&asset.size), "更新包大小异常");
        ensure!(
            asset
                .digest
                .as_deref()
                .and_then(|s| s.strip_prefix("sha256:"))
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "缺少有效的 SHA-256 校验值"
        );
        Ok(Some(asset))
    }
}

pub(crate) struct Package {
    pub(crate) tag: String,
    pub(crate) exe: Vec<u8>,
}

fn unpack(asset: &Asset, bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(bytes.len() as u64 == asset.size, "下载不完整");
    let actual = format!("sha256:{:x}", Sha256::digest(bytes));
    ensure!(
        asset.digest.as_deref() == Some(&actual),
        "更新包 SHA-256 校验失败"
    );
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    // Never unpack paths from the archive into the user's directory.
    let file = zip.by_name("omnisearch.exe").context("更新包缺少主程序")?;
    ensure!(file.is_file() && file.size() <= MAX_SIZE, "主程序大小异常");
    let mut exe = Vec::new();
    file.take(MAX_SIZE + 1).read_to_end(&mut exe)?;
    ensure!(
        exe.len() as u64 <= MAX_SIZE && exe.starts_with(b"MZ") && exe.len() >= 64,
        "主程序格式错误"
    );
    let pe = u32::from_le_bytes(exe[60..64].try_into().unwrap()) as usize;
    ensure!(
        exe.get(pe..)
            .is_some_and(|s| s.starts_with(b"PE\0\0\x64\x86")),
        "需要 Windows x64 程序"
    );
    Ok(exe)
}

/// Injectable release feed abstraction enabling deterministic offline testing
/// while keeping the production GitHub HTTPS transport fixed and verified.
pub trait ReleaseSource: Send + Sync + 'static {
    fn fetch_latest_release_json(&self, cancelled: &AtomicBool) -> Result<Vec<u8>>;
    fn download_asset(
        &self,
        tag: &str,
        asset_name: &str,
        expected_size: u64,
        cancelled: &AtomicBool,
        on_progress: &mut dyn FnMut(u8),
    ) -> Result<Vec<u8>>;
}

pub struct GitHubReleaseSource;

impl GitHubReleaseSource {
    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .https_only(true)
            .user_agent(concat!("OmniSearch/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_per_read(Some(Duration::from_secs(45)))
            .timeout_global(Some(Duration::from_secs(600)))
            .build()
            .into()
    }

    fn get_bytes(
        url: &str,
        limit: u64,
        cancelled: &AtomicBool,
        mut on_progress: Option<&mut dyn FnMut(u8)>,
    ) -> Result<Vec<u8>> {
        ensure!(!cancelled.load(Ordering::Relaxed), "已取消");
        let agent = Self::agent();
        let mut response = agent.get(url).call()?;
        ensure!(response.status().is_success(), "GitHub 请求失败");
        let mut data = Vec::new();
        let mut chunk = [0u8; 32768];
        let mut reader = response.body_mut().with_config().limit(limit).reader();
        while !cancelled.load(Ordering::Relaxed) {
            let n = reader.read(&mut chunk)?;
            if n == 0 {
                return Ok(data);
            }
            data.extend_from_slice(&chunk[..n]);
            if let Some(cb) = on_progress.as_deref_mut() {
                let pct = ((100 * data.len() as u64) / limit.max(1)).min(100) as u8;
                cb(pct);
            }
        }
        anyhow::bail!("已取消")
    }
}

impl ReleaseSource for GitHubReleaseSource {
    fn fetch_latest_release_json(&self, cancelled: &AtomicBool) -> Result<Vec<u8>> {
        Self::get_bytes(LATEST, 1024 * 1024, cancelled, None)
            .context("无法访问 GitHub，请检查网络或稍后重试")
    }

    fn download_asset(
        &self,
        tag: &str,
        asset_name: &str,
        expected_size: u64,
        cancelled: &AtomicBool,
        on_progress: &mut dyn FnMut(u8),
    ) -> Result<Vec<u8>> {
        let url = format!("{DOWNLOAD}/{tag}/{asset_name}");
        on_progress(0);
        Self::get_bytes(&url, expected_size, cancelled, Some(on_progress))
            .context("下载失败，请稍后重试")
    }
}

pub(crate) fn fetch_with_source(
    source: &dyn ReleaseSource,
    current: &str,
    cancelled: &AtomicBool,
    progress: &Mutex<WorkerProgress>,
) -> Result<Option<Package>> {
    *progress.lock().unwrap() = WorkerProgress::Checking;
    let json = source.fetch_latest_release_json(cancelled)?;
    let release: Release = serde_json::from_slice(&json).context("无法解析版本信息")?;
    let Some(asset) = release.newer(current)? else {
        return Ok(None);
    };
    *progress.lock().unwrap() = WorkerProgress::Downloading { percent: 0 };
    let mut report = |pct: u8| {
        *progress.lock().unwrap() = WorkerProgress::Downloading {
            percent: pct.min(100),
        };
    };
    let data = source.download_asset(
        &release.tag_name,
        &asset.name,
        asset.size,
        cancelled,
        &mut report,
    )?;
    ensure!(!cancelled.load(Ordering::Relaxed), "已取消");
    *progress.lock().unwrap() = WorkerProgress::Verifying;
    let exe = unpack(asset, &data)?;
    Ok(Some(Package {
        tag: release.tag_name,
        exe,
    }))
}

pub fn finish_restart() {
    confirm_update_ready();
}

pub(crate) fn install_prepared_supervised(
    package: &Package,
    hidden: bool,
    instance_slot: &SingleInstanceSlot,
) -> Result<HandoffOutcome> {
    let path = std::env::current_exe()?;
    installer::install_and_supervise(
        &path,
        &package.exe,
        &package.tag,
        hidden,
        instance_slot,
        READY_CONFIRM_TIMEOUT,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::process::Command;

    fn release() -> Release {
        Release {
            tag_name: "v0.10.0".into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: "OmniSearch-v0.10.0-windows-x64.zip".into(),
                size: 10,
                digest: Some(format!("sha256:{}", "0".repeat(64))),
            }],
        }
    }

    #[test]
    fn only_newer_stable_matching_assets() {
        let mut r = release();
        assert!(r.newer("0.9.9").unwrap().is_some());
        assert!(r.newer("0.10.0").unwrap().is_none());
        assert!(r.newer("1.0.0").unwrap().is_none());
        r.draft = true;
        assert!(r.newer("0.9.0").unwrap().is_none());
        r.draft = false;
        r.prerelease = true;
        assert!(r.newer("0.9.0").unwrap().is_none());
        r.prerelease = false;
        r.assets[0].digest = None;
        assert!(r.newer("0.9.0").is_err());
        r.assets.clear();
        assert!(r.newer("0.9.0").is_err());
    }

    #[test]
    fn archive_checks_digest_size_and_exact_executable() {
        for name in ["omnisearch.exe", "../omnisearch.exe", "README.md"] {
            let mut exe = vec![0u8; 96];
            exe[..2].copy_from_slice(b"MZ");
            exe[60] = 64;
            exe[64..70].copy_from_slice(b"PE\0\0\x64\x86");
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&exe).unwrap();
            let mut bytes = writer.finish().unwrap().into_inner();
            let asset = Asset {
                name: name.into(),
                size: bytes.len() as u64,
                digest: Some(format!("sha256:{:x}", Sha256::digest(&bytes))),
            };
            if name == "omnisearch.exe" {
                assert_eq!(unpack(&asset, &bytes).unwrap(), exe);
            } else {
                assert!(unpack(&asset, &bytes).is_err());
            }
            bytes[0] ^= 1;
            assert!(unpack(&asset, &bytes)
                .unwrap_err()
                .to_string()
                .contains("SHA-256"));
            assert!(unpack(&asset, &bytes[1..]).is_err());
        }
    }

    #[test]
    fn failed_launch_restores_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.exe");
        fs::write(&path, b"original").unwrap();
        let mut hooks = installer::ReplaceHooks::default();
        assert!(installer::replace_with_hooks(
            &path,
            b"replacement",
            "v0.3.2",
            &mut hooks,
            |exe, _| -> Result<()> {
                assert_eq!(fs::read(exe)?, b"replacement");
                anyhow::bail!("failed to start")
            }
        )
        .is_err());
        assert_eq!(fs::read(path).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_running_copy() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("test.exe");
        fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        let status = Command::new(&copy)
            .env("OMNI_UPDATE_TEST_COPY", &copy)
            .args(["--ignored", "--exact", "update::tests::running_child"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(dir.path().join("launched").exists());
    }

    #[test]
    #[ignore = "only run in a temporary copy of the test binary"]
    fn running_child() {
        let path = std::env::current_exe().unwrap();
        if std::env::var_os("OMNI_UPDATE_TEST_COPY").as_deref() != Some(path.as_os_str()) {
            return;
        }
        assert_eq!(path.file_name().unwrap(), "test.exe");
        assert_eq!(path.parent().unwrap(), std::env::current_dir().unwrap());
        let exe = fs::read(&path).unwrap();
        let mut hooks = installer::ReplaceHooks::default();
        installer::replace_with_hooks(&path, &exe, "v0.3.2", &mut hooks, |p, swap| {
            assert!(swap.staging_dir.join("previous.exe").is_file());
            assert!(swap.staging_dir.join("recover.cmd").is_file());
            assert!(swap.staging_dir.join("state.json").is_file());
            let status = Command::new(p)
                .arg("--list")
                .stdout(std::process::Stdio::null())
                .status()?;
            assert!(status.success());
            fs::write("launched", b"ok")?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[ignore = "downloads the public release from GitHub without installing"]
    fn github_download() {
        let progress = Mutex::new(WorkerProgress::Checking);
        let package = fetch_with_source(
            &GitHubReleaseSource,
            "0.0.0",
            &AtomicBool::new(false),
            &progress,
        )
        .unwrap()
        .unwrap();
        println!(
            "{} verified, {} executable bytes",
            package.tag,
            package.exe.len()
        );
    }
}
