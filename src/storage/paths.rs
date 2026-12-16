//! Centralized, one-way path resolution for default/custom data directories and
//! legacy Chinese-CLIP vector storage. Plugins depend on this module—never vice versa.
use std::path::{Path, PathBuf};

pub const CLIP_PLUGIN_RELATIVE_DIR: &str = "OmniSearch/clip/b16-v1";
pub const LOCATOR_FILE: &str = "data-dir.json";
pub const LOCATOR_TEMP_FILE: &str = "data-dir.json.new";
pub const MOVE_REQUEST_FILE: &str = "move-data.json";

pub const MANAGED_FILES: &[&str] = &[
    "config.json",
    "config.json.bak",
    "config.json.invalid",
    "index.db",
    "usage.db",
    "vectors.db",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageRoots {
    pub default_data_dir: PathBuf,
    pub legacy_clip_dir: Option<PathBuf>,
}

impl StorageRoots {
    pub fn system() -> Self {
        Self {
            default_data_dir: dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("OmniSearch"),
            legacy_clip_dir: dirs::data_local_dir().map(|d| d.join(CLIP_PLUGIN_RELATIVE_DIR)),
        }
    }

    #[cfg(test)]
    pub fn new(default_data_dir: PathBuf, legacy_clip_dir: Option<PathBuf>) -> Self {
        Self {
            default_data_dir,
            legacy_clip_dir,
        }
    }
}

/// Normalizes a path for case-insensitive Windows equality without requiring
/// both paths to exist on disk (important when a custom drive is offline).
pub fn normalize_for_compare(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = canonical.to_string_lossy();
    let stripped = text
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| text.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| text.into_owned());
    let unified = stripped.replace('/', "\\");
    let trimmed = if unified.len() > 3 {
        unified.trim_end_matches('\\')
    } else {
        unified.as_str()
    };
    trimmed.to_ascii_lowercase()
}

pub fn paths_equivalent(a: &Path, b: &Path) -> bool {
    normalize_for_compare(a) == normalize_for_compare(b)
}

/// Resolves the active `vectors.db` path.
/// - In a custom directory (or once `vectors.db` exists inside `active_dir`), uses `active_dir/vectors.db`.
/// - In the default data directory when `active_dir/vectors.db` does not exist yet,
///   falls back to the legacy Chinese-CLIP location `%LOCALAPPDATA%\OmniSearch\clip\b16-v1\vectors.db`.
pub fn resolve_vectors_path(active_dir: &Path, roots: &StorageRoots) -> PathBuf {
    let local = active_dir.join("vectors.db");
    if paths_equivalent(active_dir, &roots.default_data_dir) && !local.exists() {
        if let Some(clip_dir) = &roots.legacy_clip_dir {
            return clip_dir.join("vectors.db");
        }
    }
    local
}

/// Returns `true` if `path` is one of OmniSearch's own live data/journal/locator files
/// inside `active_dir`, so filesystem scanning and watching skip self-generated writes.
pub fn is_data_file_in(active_dir: &Path, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let base_name = match name.rsplit_once('-') {
        Some((base, "wal" | "shm" | "journal")) if base.ends_with(".db") => base,
        _ => name,
    };
    let managed = MANAGED_FILES.contains(&base_name)
        || matches!(
            base_name,
            "config.json.new" | LOCATOR_FILE | LOCATOR_TEMP_FILE | MOVE_REQUEST_FILE
        );
    managed
        && path
            .parent()
            .is_some_and(|parent| paths_equivalent(parent, active_dir))
}
