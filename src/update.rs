//! Opt-in updates from the stable Windows x64 release of this repository.
use anyhow::{ensure, Context, Result};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/wujing-ss/OmniSearch/releases/latest";
const DOWNLOAD: &str = "https://github.com/wujing-ss/OmniSearch/releases/download";
const MAX_SIZE: u64 = 64 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(24 * 3600);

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

struct Package {
    tag: String,
    exe: Vec<u8>,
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

fn fetch(current: &str, cancelled: &AtomicBool, percent: &AtomicU8) -> Result<Option<Package>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .user_agent(concat!("OmniSearch/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_per_read(Some(Duration::from_secs(45)))
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .into();
    let get = |url: &str, limit| -> Result<Vec<u8>> {
        ensure!(!cancelled.load(Ordering::Relaxed), "已取消");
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
            if url != LATEST {
                percent.store((100 * data.len() as u64 / limit) as u8, Ordering::Relaxed);
            }
        }
        anyhow::bail!("已取消")
    };
    let json = get(LATEST, 1024 * 1024).context("无法访问 GitHub，请检查网络或稍后重试")?;
    let release: Release = serde_json::from_slice(&json).context("无法解析版本信息")?;
    let Some(asset) = release.newer(current)? else {
        return Ok(None);
    };
    let url = format!("{DOWNLOAD}/{}/{}", release.tag_name, asset.name);
    percent.store(0, Ordering::Relaxed);
    let data = get(&url, asset.size).context("下载失败，请稍后重试")?;
    let exe = unpack(asset, &data)?;
    Ok(Some(Package {
        tag: release.tag_name,
        exe,
    }))
}

const PREFIX: &str = ".omnisearch-update-";

// Windows allows renaming a running executable on the same volume. Keep the
// original until the replacement has launched and painted its first frame.
fn replace(
    path: &Path,
    bytes: &[u8],
    launch: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let parent = path.parent().context("无法定位程序目录")?;
    let staging = tempfile::Builder::new()
        .prefix(PREFIX)
        .rand_bytes(6)
        .tempdir_in(parent)
        .context("程序目录不可写，请将软件放在可写目录")?;
    let new = staging.path().join("new.exe");
    let old = staging.path().join("previous.exe");
    let mut file = fs::File::create_new(&new)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(path, &old).context("无法替换程序，请检查文件权限")?;
    // Never let a temporary-directory destructor delete the only good copy.
    let dir = staging.keep();
    if let Err(e) = fs::rename(&new, path).and_then(|_| launch(path, &dir)) {
        fs::rename(&old, path).with_context(|| format!("请从 {} 恢复旧版", old.display()))?;
        let _ = fs::remove_file(&new);
        let _ = fs::remove_dir(&dir);
        return Err(e).context("安装失败，已恢复旧版");
    }
    Ok(())
}

pub fn finish_restart() {
    let mut args = std::env::args_os().skip(1);
    if !args.next().is_some_and(|s| s == "--restart-update") {
        return;
    }
    let Some(name) = args.next().and_then(|s| s.into_string().ok()) else {
        return;
    };
    if !name
        .strip_prefix(PREFIX)
        .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return;
    }
    if let Ok(path) = std::env::current_exe() {
        let dir = path.with_file_name(name);
        if dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && !m.is_symlink())
        {
            let _ = fs::remove_file(dir.join("previous.exe"));
            let _ = fs::remove_dir(dir);
        }
    }
}

struct Job {
    task: std::thread::JoinHandle<Result<Option<Package>>>,
    cancelled: Arc<AtomicBool>,
    percent: Arc<AtomicU8>,
}

#[derive(Default)]
pub struct Updater {
    job: Option<Job>,
    ready: Option<Package>,
    next: Option<Instant>,
    status: String,
}

impl Updater {
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub fn ready(&self) -> bool {
        self.ready.is_some()
    }

    pub fn status(&self) -> (&str, Option<u8>) {
        if let Some(job) = &self.job {
            match job.percent.load(Ordering::Relaxed) {
                n @ 0..=99 => return ("正在下载更新", Some(n)),
                100 => return ("正在校验更新…", None),
                _ => {}
            }
        }
        (&self.status, None)
    }

    pub fn reset(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        *self = Self::default();
    }

    pub fn check(&mut self) {
        if self.busy() || self.ready() {
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let percent = Arc::new(AtomicU8::new(u8::MAX));
        let progress = percent.clone();
        self.job = Some(Job {
            task: std::thread::spawn(move || fetch(VERSION, &stop, &progress)),
            percent,
            cancelled,
        });
        self.status = "正在检查新版本…".into();
        self.next = Some(Instant::now() + INTERVAL);
    }

    // Called by the native event loop even when Windows suppresses hidden paints.
    pub fn poll(&mut self, automatic: bool) -> Option<Instant> {
        let now = Instant::now();
        if self.job.as_ref().is_some_and(|j| j.task.is_finished()) {
            let result = self
                .job
                .take()
                .unwrap()
                .task
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("检查中断")));
            self.status = match result {
                Ok(Some(package)) => {
                    let text = format!("{} 已下载并校验", package.tag);
                    self.ready = Some(package);
                    text
                }
                Ok(None) => "已是最新正式版".into(),
                Err(e) => format!("更新失败：{e}"),
            };
        }
        if automatic && !self.ready() && self.next.is_none_or(|at| at <= now) {
            self.check();
        }
        if self.busy() {
            Some(now + Duration::from_millis(500))
        } else if automatic && !self.ready() {
            self.next
        } else {
            None
        }
    }

    pub fn install(&mut self, hidden: bool) -> bool {
        let Some(package) = self.ready.take() else {
            return false;
        };
        let result = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|path| {
                replace(&path, &package.exe, |exe, dir| {
                    let mut command = Command::new(exe);
                    command
                        .arg("--restart-update")
                        .arg(dir.file_name().unwrap());
                    if hidden {
                        command.arg("--background");
                    }
                    command.spawn().map(|_| ())
                })
            });
        if let Err(e) = result {
            self.status = format!("更新失败：{e}");
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn progress_bar_only_during_download() {
        let percent = Arc::new(AtomicU8::new(u8::MAX));
        let mut updater = Updater {
            job: Some(Job {
                task: std::thread::spawn(|| Ok(None)),
                cancelled: Default::default(),
                percent: percent.clone(),
            }),
            ..Default::default()
        };
        assert_eq!(updater.status().1, None);
        for n in [0, 47, 99] {
            percent.store(n, Ordering::Relaxed);
            assert_eq!(updater.status().1, Some(n));
        }
        percent.store(100, Ordering::Relaxed);
        assert_eq!(updater.status(), ("正在校验更新…", None));
        updater.reset();
        assert_eq!(updater.status(), ("", None));
    }

    #[test]
    fn disabling_discards_worker_and_stops_periodic_checks() {
        let mut updater = Updater::default();
        assert!(updater.poll(false).is_none());
        let cancelled = Arc::new(AtomicBool::new(false));
        updater.job = Some(Job {
            task: std::thread::spawn(|| {
                Ok(Some(Package {
                    tag: "v9.0.0".into(),
                    exe: vec![],
                }))
            }),
            cancelled: cancelled.clone(),
            percent: Default::default(),
        });
        updater.reset();
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(!updater.busy() && !updater.ready());
        updater.next = Some(Instant::now() + INTERVAL);
        assert_eq!(updater.poll(true), updater.next);
        assert!(!updater.busy());
    }

    #[test]
    fn failed_launch_restores_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.exe");
        fs::write(&path, b"original").unwrap();
        assert!(replace(&path, b"replacement", |exe, _| {
            assert_eq!(fs::read(exe)?, b"replacement");
            Err(std::io::Error::other("failed to start"))
        })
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
        replace(&path, &exe, |p, dir| {
            assert!(dir.join("previous.exe").is_file());
            let status = Command::new(p)
                .arg("--list")
                .stdout(std::process::Stdio::null())
                .status()?;
            assert!(status.success());
            fs::write("launched", b"ok")
        })
        .unwrap();
    }

    #[test]
    #[ignore = "downloads the public release from GitHub without installing"]
    fn github_download() {
        let package = fetch("0.0.0", &AtomicBool::new(false), &AtomicU8::new(255))
            .unwrap()
            .unwrap();
        println!(
            "{} verified, {} executable bytes",
            package.tag,
            package.exe.len()
        );
    }
}
