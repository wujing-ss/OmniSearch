use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, Write},
    path::Path,
};
use windows::{
    core::HSTRING,
    Graphics::Imaging::*,
    Media::Ocr::OcrEngine,
    Storage::{FileAccessMode, StorageFile},
};

pub const FORMATS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Line {
    pub text: String,
    pub bounds: [f32; 4],
}

fn decode(path: &Path, limit: u32) -> anyhow::Result<(BitmapDecoder, BitmapTransform)> {
    anyhow::ensure!(
        std::fs::metadata(path)?.len() <= 40 * 1024 * 1024,
        "图片超过 40 MB"
    );
    // WinRT rejects forward slashes accepted by Windows file APIs.
    let native = path.to_string_lossy().replace('/', r"\");
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(native.as_str()))?.get()?;
    let stream = file.OpenAsync(FileAccessMode::Read)?.get()?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?.get()?;
    let (w, h) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
    anyhow::ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 64_000_000,
        "图片尺寸过大"
    );
    let scale = (limit as f32 / w.max(h) as f32).min(1.);
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(((w as f32 * scale).round() as u32).max(1))?;
    transform.SetScaledHeight(((h as f32 * scale).round() as u32).max(1))?;
    Ok((decoder, transform))
}

pub fn pixels(path: &Path, limit: u32) -> anyhow::Result<crate::platform::shell_icon::RawRgbaIcon> {
    let (d, t) = decode(path, limit)?;
    let mut size = [t.ScaledWidth()? as usize, t.ScaledHeight()? as usize];
    if d.OrientedPixelWidth()? != d.PixelWidth()? {
        size.swap(0, 1);
    }
    let data = d
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &t,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .get()?
        .DetachPixelData()?;
    anyhow::ensure!(data.len() == size[0] * size[1] * 4, "无效图片");
    Ok(crate::platform::shell_icon::RawRgbaIcon {
        width: size[0],
        height: size[1],
        rgba: data.to_vec(),
    })
}

fn recognize(engine: &OcrEngine, path: &Path) -> anyhow::Result<Vec<Line>> {
    let (d, t) = decode(path, OcrEngine::MaxImageDimension()?.min(3000))?;
    let bitmap = d
        .GetSoftwareBitmapTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Ignore,
            &t,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .get()?;
    let (w, h) = (bitmap.PixelWidth()? as f32, bitmap.PixelHeight()? as f32);
    let result = engine.RecognizeAsync(&bitmap)?.get()?;
    let mut lines = Vec::new();
    for line in result.Lines()? {
        let mut bounds = [1f32, 1., 0., 0.];
        let mut text = String::new();
        for word in line.Words()? {
            let r = word.BoundingRect()?;
            bounds[0] = bounds[0].min(r.X / w);
            bounds[1] = bounds[1].min(r.Y / h);
            bounds[2] = bounds[2].max((r.X + r.Width) / w);
            bounds[3] = bounds[3].max((r.Y + r.Height) / h);
            let next = word.Text()?.to_string();
            if text.ends_with(|c: char| c.is_ascii_alphanumeric())
                && next.starts_with(|c: char| c.is_ascii_alphanumeric())
            {
                text.push(' ');
            }
            text.push_str(&next);
        }
        if !text.is_empty() {
            lines.push(Line { text, bounds });
        }
    }
    Ok(lines)
}

pub fn initialize() -> windows::core::Result<()> {
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum RecognitionError {
    EngineUnavailable,
    Image(String),
}

pub fn worker() {
    let engine = initialize().and_then(|_| OcrEngine::TryCreateFromUserProfileLanguages());
    let mut out = std::io::stdout().lock();
    for req in std::io::stdin().lock().lines().map_while(Result::ok) {
        let result: Result<Vec<Line>, RecognitionError> = (|| {
            let path = serde_json::from_str::<std::path::PathBuf>(&req)
                .map_err(|e| RecognitionError::Image(e.to_string()))?;
            let engine = engine
                .as_ref()
                .map_err(|_| RecognitionError::EngineUnavailable)?;
            recognize(engine, &path).map_err(|e| RecognitionError::Image(e.to_string()))
        })();
        if writeln!(out, "{}", serde_json::to_string(&result).unwrap())
            .and_then(|_| out.flush())
            .is_err()
        {
            break;
        }
    }
}

pub fn idle() -> bool {
    use windows_sys::Win32::{
        System::SystemInformation::GetTickCount,
        UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    };
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe { GetLastInputInfo(&mut info) != 0 && GetTickCount().wrapping_sub(info.dwTime) >= 15000 }
}

// Each parallel worker owns a disposable model process. A stuck
// image codec cannot block the document workers or the UI.
pub struct Session {
    proc: crate::plugins::process::JsonLineProcess,
}

impl Session {
    pub fn start(backend: &Backend) -> anyhow::Result<Self> {
        let cmd = backend.command()?;
        let proc = crate::plugins::process::JsonLineProcess::spawn(
            cmd,
            crate::plugins::process::ProcessConfig {
                creation_flags: crate::plugins::process::HIDDEN_BELOW_NORMAL_FLAGS,
                max_line_bytes: Some(4 * 1024 * 1024),
                bounded_queue: true,
                stderr: std::process::Stdio::null(),
            },
        )?;
        Ok(Self { proc })
    }

    pub fn kill_handle(&self) -> crate::plugins::process::ProcessKillHandle {
        self.proc.kill_handle()
    }

    pub fn read(&mut self, path: &Path) -> anyhow::Result<Result<Vec<Line>, RecognitionError>> {
        let payload = serde_json::to_string(path)?;
        let response = self.proc.request_line(
            &payload,
            std::time::Duration::from_secs(45),
            "OCR 识别进程超时未响应",
        )?;
        let reply: Result<Vec<Line>, RecognitionError> = serde_json::from_str(&response)?;
        if let Ok(lines) = &reply {
            anyhow::ensure!(
                lines.len() <= 10000 && lines.iter().map(|l| l.text.len()).sum::<usize>() <= 800000,
                "插件输出过长"
            );
            for line in lines {
                let [x, y, r, b] = line.bounds;
                anyhow::ensure!(
                    x >= 0. && y >= 0. && r <= 1. && b <= 1. && x <= r && y <= b,
                    "无效的识别区域"
                );
            }
        }
        Ok(reply)
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Backend {
    #[default]
    Windows,
    Rapid,
    External(std::path::PathBuf),
}

#[test]
#[ignore = "requires a standalone JSON-lines plugin fixture"]
fn plugin_pipe() {
    let exe = std::env::var_os("OMNI_TEST_PLUGIN").unwrap();
    let mut worker = Session::start(&Backend::External(exe.into())).unwrap();
    let reply = worker.read(Path::new("测试.png")).unwrap().unwrap();
    assert_eq!(reply[0].text, "奥创");
    assert!(worker.read(Path::new("bad.png")).is_err());
}

#[test]
#[ignore = "downloads and checks an isolated RapidOCR installation"]
fn rapid_install_smoke() {
    let dir = std::env::temp_dir().join(format!("omni-rapid-test-{}", std::process::id()));
    crate::plugins::rapid_ocr::install_in(&dir).unwrap();
    assert!(dir.join("ready").is_file());
}

pub fn rapid_ready() -> bool {
    crate::plugins::rapid_ocr::ready()
}

impl Backend {
    fn command(&self) -> anyhow::Result<std::process::Command> {
        use std::process::Command;
        match self {
            Self::Windows => {
                #[cfg(not(test))]
                let exe = std::env::current_exe()?;
                #[cfg(test)]
                let exe = std::env::var_os("OMNI_OCR_TEST_EXE")
                    .ok_or_else(|| anyhow::anyhow!("Missing OMNI_OCR_TEST_EXE"))?;
                let mut cmd = Command::new(exe);
                cmd.arg("--ocr-worker");
                Ok(cmd)
            }
            Self::Rapid => crate::plugins::rapid_ocr::command(),
            Self::External(path) => {
                anyhow::ensure!(
                    path.is_absolute()
                        && path.is_file()
                        && path
                            .extension()
                            .is_some_and(|x| x.eq_ignore_ascii_case("exe")),
                    "无效的插件路径"
                );
                let mut command = Command::new(path);
                command.arg("--omnisearch-ocr-v1");
                Ok(command)
            }
        }
    }
}

pub fn uninstall_rapid() -> anyhow::Result<()> {
    crate::plugins::rapid_ocr::uninstall()
}
