use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

const DRIVE_FIXED: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ContentFileTypes {
    pub office: bool,
    pub pdf: bool,
    pub markdown: bool,
    pub plain_text: bool,
    pub html: bool,
    pub code_and_config: bool,
    pub ocr: bool,
    pub ocr_backend: crate::ocr::Backend,
    pub ocr_dirs: Vec<PathBuf>,
    pub ocr_idle: bool,
}

impl Default for ContentFileTypes {
    fn default() -> Self {
        Self::with_code(false)
    }
}

impl ContentFileTypes {
    pub const ALL: Self = Self::with_code(true);

    const fn with_code(code_and_config: bool) -> Self {
        Self {
            office: true,
            pdf: true,
            markdown: true,
            plain_text: true,
            html: true,
            code_and_config,
            ocr: false,
            ocr_backend: crate::ocr::Backend::Windows,
            ocr_dirs: Vec::new(),
            ocr_idle: true,
        }
    }

    pub fn allows_path(&self, path: &Path) -> bool {
        let ext = crate::engine::path_extension(path);
        self.allows_ext(&ext)
            || (self.ocr
                && crate::ocr::FORMATS.contains(&ext.as_str())
                && self
                    .ocr_dirs
                    .iter()
                    .any(|d| !d.as_os_str().is_empty() && path.starts_with(d)))
    }
    pub fn allows_ext(&self, ext_lower: &str) -> bool {
        match ext_lower {
            "docx" | "xlsx" | "xlsm" | "pptx" => self.office,
            "pdf" => self.pdf,
            "md" | "markdown" => self.markdown,
            "txt" | "csv" => self.plain_text,
            "html" | "htm" => self.html,
            "log" | "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "json" | "toml" | "yaml"
            | "yml" | "xml" | "css" | "sql" | "c" | "cpp" | "h" | "hpp" | "go" | "java" | "cs"
            | "sh" | "ps1" | "ini" | "conf" => self.code_and_config,
            _ => false,
        }
    }
}

pub type AppAliases = std::collections::BTreeMap<String, Vec<String>>;

pub fn default_app_aliases() -> AppAliases {
    [
        (
            "Armoury Crate",
            &[
                "奥创",
                "华硕奥创",
                "奥创中心",
                "ar",
                "armory",
                "ASUS Armoury Crate",
            ][..],
        ),
        ("华硕管家（MyASUS）", &["MyASUS"]),
        ("微信", &["WeChat", "Weixin"]),
        ("Google Chrome", &["谷歌浏览器", "Chrome"]),
        ("Microsoft Edge", &["Edge"]),
        ("Visual Studio Code", &["VSCode"]),
        ("记事本", &["notepad"]),
        ("计算器", &["calc", "calculator"]),
    ]
    .into_iter()
    .map(|(name, aliases)| {
        (
            name.to_owned(),
            aliases.iter().map(|s| s.to_string()).collect(),
        )
    })
    .collect()
}

const fn default_suggestions() -> bool {
    true
}

pub const fn default_glow_color() -> [u8; 3] {
    [185, 221, 255]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexSpeed {
    Eco,
    Balanced,
    Fast,
    Turbo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPolicy {
    pub speed: IndexSpeed,
    pub adaptive: bool,
}
impl Default for IndexPolicy {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        Self {
            speed: if cores >= 12 {
                IndexSpeed::Fast
            } else {
                IndexSpeed::Balanced
            },
            adaptive: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub clip_enabled: bool,
    #[serde(default)]
    pub indexing: IndexPolicy,
    #[serde(default = "default_suggestions")]
    pub suggest_apps: bool,
    #[serde(default = "default_glow_color")]
    pub glow_color: [u8; 3],
    #[serde(default = "default_app_aliases")]
    pub app_aliases: AppAliases,
    #[serde(default)]
    pub favorites: Vec<PathBuf>,
    #[serde(default)]
    pub portable_apps: Vec<PathBuf>,
    #[serde(default)]
    pub ocr_plugins: Vec<PathBuf>,
    pub index_roots: Vec<PathBuf>,
    pub exclude_dirs: Vec<String>,
    pub default_content_scope: Option<PathBuf>,
    pub max_file_results: usize,
    pub max_content_results: usize,
    #[serde(default)]
    pub auto_discovered_drives: bool,
    #[serde(default)]
    pub all_drives_migrated: bool,
    #[serde(default)]
    pub content_types: ContentFileTypes,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default)]
    pub window_pos: Option<[f32; 2]>,
}

fn discover_all_fixed_drives() -> Vec<PathBuf> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();

    for idx in 0..26u32 {
        if (mask & (1 << idx)) == 0 {
            continue;
        }
        let letter = b'A' + idx as u8;
        let wide = [letter as u16, b':' as u16, b'\\' as u16, 0];
        let dtype = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if dtype == DRIVE_FIXED {
            let path = PathBuf::from(format!("{}:\\", letter as char));
            if path.exists() {
                drives.push(path);
            }
        }
    }

    drives
}

pub fn dedupe_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort_by(|a, b| {
        a.as_os_str().len().cmp(&b.as_os_str().len()).then_with(|| {
            a.to_string_lossy()
                .to_lowercase()
                .cmp(&b.to_string_lossy().to_lowercase())
        })
    });
    let mut kept: Vec<PathBuf> = Vec::new();
    for root in roots {
        let root_lower = root.to_string_lossy().to_lowercase();
        let covered = kept.iter().any(|parent| {
            let parent_lower = parent.to_string_lossy().to_lowercase();
            let prefix = if parent_lower.ends_with('\\') || parent_lower.ends_with('/') {
                parent_lower.clone()
            } else {
                format!("{parent_lower}\\")
            };
            root_lower == parent_lower || root_lower.starts_with(&prefix)
        });
        if !covered {
            kept.push(root);
        }
    }
    kept
}

const DEFAULT_EXCLUDE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "$RECYCLE.BIN",
    "$WinREAgent",
    "System Volume Information",
    "Windows",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "PerfLogs",
    "Recovery",
    "MSOCache",
    "Intel",
    "AMD",
    "NVIDIA",
    "All Users",
    "Documents and Settings",
    "OneDriveTemp",
    "AppData",
    ".cargo",
    ".rustup",
    ".vscode",
    ".npm",
    ".pnpm-store",
    ".yarn",
    ".nuget",
    ".m2",
    ".gradle",
    "venv",
    ".venv",
    "site-packages",
    "Tencent Files",
    "WeChat Files",
    "WXWork",
    "Windows Kits",
    "WindowsApps",
    "WpSystem",
    "WUDownloadCache",
    "DevCache",
    "iCloudDriveCache",
    "Temp",
    "VirtualStore",
    "wsl",
    "hype_v",
    "Scoop",
    "Cache",
    "Code Cache",
    "GPUCache",
    "Service Worker",
    "__pycache__",
    ".vs",
    ".idea",
];

impl Default for AppConfig {
    fn default() -> Self {
        let index_roots = dedupe_roots(discover_all_fixed_drives());
        let default_content_scope = index_roots
            .first()
            .cloned()
            .or_else(|| std::env::current_dir().ok());

        Self {
            index_roots,
            glow_color: default_glow_color(),
            exclude_dirs: DEFAULT_EXCLUDE_DIRS
                .iter()
                .map(|&s| s.to_string())
                .collect(),
            default_content_scope,
            app_aliases: default_app_aliases(),
            clip_enabled: false,
            indexing: IndexPolicy::default(),
            suggest_apps: default_suggestions(),
            favorites: vec![],
            portable_apps: vec![],
            ocr_plugins: vec![],
            max_file_results: 100,
            max_content_results: 200,
            auto_discovered_drives: true,
            all_drives_migrated: true,
            content_types: ContentFileTypes::default(),
            pinned: false,
            auto_update: false,
            window_pos: None,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        crate::storage::directory().join("config.json")
    }

    fn migrate_legacy_defaults_with_drives(
        &mut self,
        home_dir: Option<&PathBuf>,
        all_fixed_drives: Vec<PathBuf>,
    ) -> bool {
        let mut changed = false;

        for &exc in DEFAULT_EXCLUDE_DIRS {
            if !self
                .exclude_dirs
                .iter()
                .any(|e| e.eq_ignore_ascii_case(exc))
            {
                self.exclude_dirs.push(exc.to_string());
                changed = true;
            }
        }

        if let Some(home) = home_dir {
            let has_other_roots = self.index_roots.iter().any(|r| r != home);
            if has_other_roots {
                let before = self.index_roots.len();
                self.index_roots.retain(|r| r != home);
                if self.index_roots.len() != before {
                    changed = true;
                }
            }
        }

        if !self.all_drives_migrated {
            self.index_roots.extend(all_fixed_drives);
            self.index_roots = dedupe_roots(std::mem::take(&mut self.index_roots));
            self.auto_discovered_drives = true;
            self.all_drives_migrated = true;
            changed = true;
        }

        changed
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&content) {
                let home = dirs::home_dir();
                let drives = if !cfg.all_drives_migrated {
                    discover_all_fixed_drives()
                } else {
                    Vec::new()
                };
                if cfg.migrate_legacy_defaults_with_drives(home.as_ref(), drives) {
                    let _ = cfg.save();
                }
                return cfg;
            }
        }
        if let Ok(data) = fs::read(path.with_extension("json.bak")) {
            if let Ok(cfg) = serde_json::from_slice(&data) {
                return cfg;
            }
        }
        let cfg = Self::default();
        if !path.exists() {
            let _ = cfg.save();
        }
        cfg
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        Self::write_config(&path, &json)
    }

    fn write_config(path: &std::path::Path, json: &str) -> anyhow::Result<()> {
        use std::io::Write;
        if path.exists() {
            let old = fs::read(path)?;
            let suffix = if serde_json::from_slice::<Self>(&old).is_ok() {
                "json.bak"
            } else {
                "json.invalid"
            };
            fs::write(path.with_extension(suffix), old)?;
        }
        let tmp = path.with_extension("json.new");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_config_keeps_the_last_valid_copy() {
        let path = std::env::temp_dir().join(format!("config-{}.json", std::process::id()));
        let json = serde_json::to_string(&AppConfig::default()).unwrap();
        AppConfig::write_config(&path, &json).unwrap();
        AppConfig::write_config(&path, &json).unwrap();
        fs::write(&path, b"{").unwrap();
        AppConfig::write_config(&path, &json).unwrap();
        assert_eq!(
            fs::read_to_string(path.with_extension("json.invalid")).unwrap(),
            "{"
        );
        assert_eq!(
            fs::read_to_string(path.with_extension("json.bak")).unwrap(),
            json
        );
        for suffix in ["json", "json.bak", "json.invalid"] {
            let _ = fs::remove_file(path.with_extension(suffix));
        }
    }

    #[test]
    fn test_content_file_types_defaults_like_gety() {
        let types = ContentFileTypes::default();
        assert!(types.allows_ext("docx"));
        assert!(types.allows_ext("xlsx"));
        assert!(types.allows_ext("pptx"));
        assert!(types.allows_ext("pdf"));
        assert!(types.allows_ext("md"));
        assert!(types.allows_ext("txt"));
        assert!(types.allows_ext("csv"));
        assert!(types.allows_ext("html"));
        assert!(types.allows_ext("htm"));
        // Code/config disabled by default (matching Gety document-focused indexing)
        assert!(!types.allows_ext("rs"));
        assert!(!types.allows_ext("c"));
        assert!(!types.allows_ext("json"));

        let mut with_code = types;
        with_code.code_and_config = true;
        assert!(with_code.allows_ext("rs"));
        assert!(with_code.allows_ext("json"));
    }

    #[test]
    fn test_migrate_legacy_config_folds_into_all_fixed_drives_once() {
        let home = PathBuf::from(r"C:\Users\Example");
        let mut cfg = AppConfig {
            glow_color: default_glow_color(),
            index_roots: vec![
                PathBuf::from(r"C:\Users\Example\Desktop"),
                PathBuf::from(r"D:\Documents"),
                home.clone(),
            ],
            exclude_dirs: vec![".git".to_string()],
            default_content_scope: None,
            app_aliases: default_app_aliases(),
            clip_enabled: false,
            indexing: IndexPolicy::default(),
            suggest_apps: default_suggestions(),
            favorites: vec![],
            portable_apps: vec![],
            ocr_plugins: vec![],
            max_file_results: 100,
            max_content_results: 200,
            auto_discovered_drives: true,
            all_drives_migrated: false,
            content_types: ContentFileTypes::default(),
            pinned: false,
            auto_update: false,
            window_pos: None,
        };

        let drives = vec![
            PathBuf::from(r"C:\"),
            PathBuf::from(r"D:\"),
            PathBuf::from(r"G:\"),
        ];
        assert!(cfg.migrate_legacy_defaults_with_drives(Some(&home), drives.clone()));
        assert_eq!(cfg.index_roots, drives);
        assert!(cfg.all_drives_migrated);

        // User removes G:\ manually -> next startup must NOT re-add G:\
        cfg.index_roots.retain(|p| p != &PathBuf::from(r"G:\"));
        assert!(!cfg.migrate_legacy_defaults_with_drives(Some(&home), drives));
        assert!(!cfg.index_roots.contains(&PathBuf::from(r"G:\")));
    }

    #[test]
    fn test_dedupe_roots_folds_subdirectories() {
        let res = dedupe_roots(vec![
            PathBuf::from(r"D:\个人资料"),
            PathBuf::from(r"D:\"),
            PathBuf::from(r"C:\Users\Example\Desktop"),
            PathBuf::from(r"C:\"),
        ]);
        assert_eq!(res, vec![PathBuf::from(r"C:\"), PathBuf::from(r"D:\")]);
    }

    #[test]
    fn test_config_pinned_and_window_pos_backward_compat() {
        let legacy_json = r#"{
            "index_roots": ["C:\\"],
            "exclude_dirs": [".git"],
            "default_content_scope": null,
            "max_file_results": 100,
            "max_content_results": 200
        }"#;
        let parsed: AppConfig = serde_json::from_str(legacy_json).expect("legacy json parses");
        assert_eq!(parsed.indexing, IndexPolicy::default());
        assert!(!parsed.pinned);
        assert!(!parsed.auto_update);
        assert_eq!(parsed.glow_color, default_glow_color());
        assert_eq!(parsed.window_pos, None);

        let mut updated = parsed;
        updated.glow_color = [215, 177, 252];
        updated.pinned = true;
        updated.auto_update = true;
        updated.indexing = IndexPolicy {
            speed: IndexSpeed::Turbo,
            adaptive: false,
        };
        updated.window_pos = Some([320.0, 140.0]);
        let round_trip: AppConfig =
            serde_json::from_str(&serde_json::to_string(&updated).unwrap()).unwrap();
        assert!(round_trip.pinned);
        assert!(round_trip.auto_update);
        assert_eq!(round_trip.indexing, updated.indexing);
        assert_eq!(round_trip.glow_color, [215, 177, 252]);
        assert_eq!(round_trip.window_pos, Some([320.0, 140.0]));
    }

    #[test]
    fn legacy_minimal_config_loads_defaults_and_recovers_from_bak() {
        let legacy_json = r#"{
            "index_roots": ["D:\\Work"],
            "exclude_dirs": ["target"],
            "default_content_scope": null,
            "max_file_results": 50,
            "max_content_results": 100
        }"#;
        let parsed: AppConfig = serde_json::from_str(legacy_json).expect("minimal legacy json");
        assert!(!parsed.clip_enabled);
        assert!(parsed.suggest_apps);
        assert_eq!(parsed.glow_color, default_glow_color());
        assert!(!parsed.app_aliases.is_empty());
        assert!(!parsed.content_types.ocr);
        assert_eq!(
            parsed.content_types.ocr_backend,
            crate::ocr::Backend::Windows
        );
        assert_eq!(parsed.max_file_results, 50);
        assert_eq!(parsed.max_content_results, 100);

        // Verify corrupt primary file leaves valid .json.bak parseable
        let path = std::env::temp_dir().join(format!("legacy-bak-{}.json", std::process::id()));
        AppConfig::write_config(&path, legacy_json).unwrap();
        AppConfig::write_config(&path, legacy_json).unwrap();
        fs::write(&path, b"{corrupt").unwrap();
        let recovered: AppConfig =
            serde_json::from_slice(&fs::read(path.with_extension("json.bak")).unwrap()).unwrap();
        assert_eq!(recovered.index_roots, vec![PathBuf::from(r"D:\Work")]);
        for suffix in ["json", "json.bak", "json.invalid"] {
            let _ = fs::remove_file(path.with_extension(suffix));
        }
    }
}
