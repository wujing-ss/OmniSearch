//! Optional local image retrieval. No model, process or vector data in the UI process.
use crate::config::AppConfig;
use crate::model::{QueryIntent, UnifiedHit, UnifiedQuery};
use crate::plugins::downloader::DownloadStep;
use crate::plugins::installer::{install_with_steps, is_installed, plugin_data_dir};
use crate::plugins::lifecycle::{LifecycleEvent, PluginState};
use crate::plugins::process::{JsonLineProcess, ProcessConfig, HIDDEN_BELOW_NORMAL_FLAGS};
use crate::plugins::status::StatusTracker;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

const RELATIVE_DIR: &str = "OmniSearch/clip/b16-v1";
const REQUIRED_FILES: &[&str] = &[
    "ready",
    "runtime/Scripts/python.exe",
    "text.onnx",
    "vision.onnx",
    "vocab.txt",
];

fn root() -> Result<PathBuf> {
    plugin_data_dir(RELATIVE_DIR, "无法定位本地目录")
}

pub fn ready() -> bool {
    root().is_ok_and(|d| is_installed(&d, REQUIRED_FILES))
}

fn python(dir: &Path) -> Command {
    let mut cmd = Command::new(dir.join("runtime/Scripts/python.exe"));
    cmd.args([
        "-I",
        "-X",
        "utf8",
        "-c",
        include_str!("../../clip_worker.py"),
    ])
    .arg(dir);
    cmd
}

pub fn install_with_tracker(tracker: Option<&StatusTracker>) -> Result<()> {
    let dir = root()?;
    let runtime = dir.join("runtime");
    let lock = include_bytes!("../../clip-lock.txt");
    let steps = [
        DownloadStep {
            script: include_str!("../../rapid_install.py"),
            destination: &runtime,
            lockfile: lock,
            missing_python_msg: "需要 Python 3.12 x64 和 py 启动器",
            failure_prefix: "下载或校验失败，可重试。日志",
        },
        DownloadStep {
            script: include_str!("../../clip_install.py"),
            destination: &dir,
            lockfile: lock,
            missing_python_msg: "需要 Python 3.12 x64 和 py 启动器",
            failure_prefix: "下载或校验失败，可重试。日志",
        },
    ];
    install_with_steps(
        &dir,
        &steps,
        "b16-v1",
        || {
            if let Some(t) = tracker {
                t.apply(LifecycleEvent::DownloadVerified);
            }
        },
        |install_dir, log| {
            use std::os::windows::process::CommandExt;
            let mut cmd = python(install_dir);
            cmd.creation_flags(HIDDEN_BELOW_NORMAL_FLAGS)
                .stdout(Stdio::from(log.try_clone()?))
                .stderr(Stdio::from(log.try_clone()?));
            Ok(cmd)
        },
        "Chinese-CLIP 模型验证失败",
    )
}

#[derive(Default, Clone, serde::Deserialize)]
pub struct Status {
    pub total: usize,
    pub pending: usize,
    pub failed: usize,
    #[serde(skip)]
    pub error: Option<String>,
    hits: Vec<(PathBuf, f32)>,
}

struct Session {
    proc: JsonLineProcess,
}

impl Session {
    fn start(cache: &Path) -> Result<Self> {
        let dir = root()?;
        let mut cmd = python(&dir);
        cmd.arg(cache);
        let stderr = Stdio::from(std::fs::File::create(dir.join("worker.log"))?);
        let proc = JsonLineProcess::spawn(
            cmd,
            ProcessConfig {
                creation_flags: HIDDEN_BELOW_NORMAL_FLAGS,
                max_line_bytes: None,
                bounded_queue: false,
                stderr,
            },
        )?;
        Ok(Self { proc })
    }

    fn send(&mut self, value: &Value) -> Result<Status> {
        let data = self.proc.request_line(
            &value.to_string(),
            Duration::from_secs(90),
            "画面识别进程未响应，请检查模型",
        )?;
        Ok(serde_json::from_str(&data)?)
    }
}

enum CommandMsg {
    Sync,
    Query(u64, Value),
}
type Reply = (u64, Vec<UnifiedHit>, Option<String>);

struct Handle {
    lifecycle: StatusTracker,
    tx: mpsc::Sender<CommandMsg>,
    rx: mpsc::Receiver<Reply>,
    status: Arc<Mutex<Status>>,
}

impl Handle {
    fn new(tx: mpsc::Sender<CommandMsg>, rx: mpsc::Receiver<Reply>) -> Self {
        let lifecycle = StatusTracker::default();
        lifecycle.apply(LifecycleEvent::InstallSucceeded);
        lifecycle.apply(LifecycleEvent::Enable);
        Self {
            lifecycle,
            tx,
            rx,
            status: Default::default(),
        }
    }
}

#[derive(Default)]
pub struct Service {
    handle: Mutex<Option<Handle>>,
    pub revision: Arc<AtomicUsize>,
}

impl Service {
    pub fn configure(&self, cfg: &AppConfig, db: &Path, ctx: &egui::Context) {
        let mut handle = self.handle.lock().unwrap();
        *handle = None;
        let t = &cfg.content_types;
        let installed = ready();
        let enabled = t.ocr && cfg.clip_enabled;
        if !enabled || t.ocr_dirs.is_empty() || !installed {
            return;
        }
        #[cfg(test)]
        let cache = db.with_extension("test-vectors.db");
        #[cfg(not(test))]
        let Ok(cache) = root().map(|d| d.join("vectors.db")) else {
            return;
        };
        let options =
            json!({"db":db,"roots":cfg.index_roots,"dirs":t.ocr_dirs,"exclude":cfg.exclude_dirs});
        let (tx, commands) = mpsc::channel();
        let (replies, rx) = mpsc::channel();
        // Retiring workers only update the tracker of their own handle.
        let next = Handle::new(tx, rx);
        let status = next.status.clone();
        let lifecycle = next.lifecycle.clone();
        *handle = Some(next);
        let ctx = ctx.clone();
        let revision = self.revision.clone();

        thread::spawn(move || {
            crate::platform::window::set_current_thread_below_normal_priority();
            let mut session: Option<Session> = None;
            let mut sync = true;
            let mut pending = false;
            let mut query = None;
            loop {
                let message = if sync || pending || query.is_some() {
                    match commands.try_recv() {
                        Ok(m) => Some(m),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            lifecycle.apply(LifecycleEvent::Disable);
                            return;
                        }
                        Err(mpsc::TryRecvError::Empty) => None,
                    }
                } else if session.is_some() {
                    match commands.recv_timeout(Duration::from_secs(30)) {
                        Ok(m) => Some(m),
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            lifecycle.apply(LifecycleEvent::Disable);
                            return;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            session = None;
                            lifecycle.apply(LifecycleEvent::IdleTimeout);
                            continue;
                        }
                    }
                } else {
                    let Ok(m) = commands.recv() else {
                        lifecycle.apply(LifecycleEvent::Disable);
                        return;
                    };
                    Some(m)
                };
                for m in message.into_iter().chain(commands.try_iter()) {
                    match m {
                        CommandMsg::Sync => sync = true,
                        CommandMsg::Query(id, v) => query = Some((id, v)),
                    }
                }
                // A cold query reopens the cache but must not trigger a second search.
                let indexing = sync || pending;
                let mut id = None;
                let result = (|| -> Result<Status> {
                    if session.is_none() {
                        session = Some(Session::start(&cache)?);
                        lifecycle.apply(LifecycleEvent::ProcessStarted);
                        sync = true;
                    }
                    let worker = session.as_mut().unwrap();
                    if sync {
                        sync = false;
                        return worker.send(&options);
                    }
                    if let Some((n, v)) = query.take() {
                        id = Some(n);
                        return worker.send(&v);
                    }
                    worker.send(&json!({}))
                })();
                let mut state = result.unwrap_or_else(|e| {
                    session = None;
                    sync = false;
                    if id.is_none() {
                        id = query.take().map(|q| q.0);
                    }
                    lifecycle.apply(LifecycleEvent::RuntimeFailed(e.to_string()));
                    Status {
                        error: Some(e.to_string()),
                        ..Default::default()
                    }
                });
                pending = state.pending > 0;
                if let Some(n) = id {
                    if replies
                        .send((
                            n,
                            visual_hits(std::mem::take(&mut state.hits)),
                            state.error.clone(),
                        ))
                        .is_err()
                    {
                        return;
                    }
                } else if indexing && !pending && state.error.is_none() {
                    revision.fetch_add(1, Ordering::Release);
                }
                *status.lock().unwrap() = state;
                ctx.request_repaint();
            }
        });
    }

    pub fn changed(&self) {
        if let Some(h) = self.handle.lock().unwrap().as_ref() {
            let _ = h.tx.send(CommandMsg::Sync);
        }
    }

    pub fn is_active(&self) -> bool {
        self.handle.lock().unwrap().is_some()
    }

    pub fn lifecycle_state(&self) -> PluginState {
        self.handle
            .lock()
            .unwrap()
            .as_ref()
            .map_or(PluginState::Disabled, |h| h.lifecycle.snapshot().state)
    }

    pub fn status(&self) -> Status {
        self.handle
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| h.status.lock().unwrap().clone())
            .unwrap_or_default()
    }

    pub fn query(&self, id: u64, q: &UnifiedQuery) -> bool {
        q.intent == QueryIntent::Images
            && !q.keyword.is_empty()
            && self.handle.lock().unwrap().as_ref().is_some_and(|h| {
                h.tx.send(CommandMsg::Query(
                    id,
                    json!({"query":q.keyword,"scope":q.scope,"exts":q.extensions}),
                ))
                .is_ok()
            })
    }

    pub fn poll(&self) -> Option<Reply> {
        self.handle.lock().unwrap().as_ref()?.rx.try_recv().ok()
    }
}

pub fn visual_hits(hits: Vec<(PathBuf, f32)>) -> Vec<UnifiedHit> {
    crate::engine::ranking::filter_visual_hits(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_error_belongs_to_the_reply_not_latest_status() {
        use crate::engine::providers::{image_visual::ImageVisualProvider, AsyncSearchProvider};
        let service = Service::default();
        let (tx, rx) = mpsc::channel();
        *service.handle.lock().unwrap() = Some(Handle::new(mpsc::channel().0, rx));
        tx.send((1, vec![], Some("first".into()))).unwrap();
        tx.send((2, vec![], None)).unwrap();
        let provider = ImageVisualProvider::new(&service);
        assert_eq!(provider.poll().unwrap().1.notice.as_deref(), Some("first"));
        assert!(provider.poll().unwrap().1.notice.is_none());
    }

    #[test]
    fn retired_worker_cannot_disable_replacement() {
        let service = Service::default();
        let replace = || {
            let handle = Handle::new(mpsc::channel().0, mpsc::channel().1);
            let tracker = handle.lifecycle.clone();
            tracker.apply(LifecycleEvent::ProcessStarted);
            *service.handle.lock().unwrap() = Some(handle);
            tracker
        };
        let old = replace();
        let current = replace();
        old.apply(LifecycleEvent::Disable);
        assert_eq!(service.lifecycle_state(), PluginState::Running);
        current.apply(LifecycleEvent::IdleTimeout);
        assert_eq!(service.lifecycle_state(), PluginState::IdleReleased);
    }
}
