pub mod apps;
pub mod coordinator;
pub mod fts_index;
pub mod local_index;
pub mod providers;
pub mod query_parser;
pub mod ranking;
pub mod result_merger;
pub mod search_session;
pub mod usage;

use std::path::Path;

/// UI notification only. Indexing and revision updates also run while hidden.
pub type IndexChanged = std::sync::Arc<dyn Fn() + Send + Sync>;

pub(super) fn normalize_extensions(extensions: &[String]) -> Vec<String> {
    extensions
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
        .filter(|e| !e.is_empty())
        .collect()
}

pub(super) fn path_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase()
}
