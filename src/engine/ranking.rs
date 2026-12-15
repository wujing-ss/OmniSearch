use crate::engine::usage::Ranking;
use crate::model::{UnifiedHit, UnifiedQuery};
use std::path::{Path, PathBuf};

/// Minimum cosine similarity threshold for Chinese-CLIP visual search hits.
pub const VISUAL_MIN_SCORE: f32 = 0.36;
/// Maximum allowed drop below the highest visual similarity score.
pub const VISUAL_TOP_DELTA: f32 = 0.04;

pub fn rank_content_hits(ranking: &Ranking, hits: &mut Vec<UnifiedHit>) {
    ranking.rank_content(hits);
}

pub fn filter_visual_hits(hits: Vec<(PathBuf, f32)>) -> Vec<UnifiedHit> {
    let cutoff = hits
        .first()
        .map_or(1., |(_, s)| (s - VISUAL_TOP_DELTA).max(VISUAL_MIN_SCORE));
    hits.into_iter()
        .filter(|(_, s)| *s >= cutoff)
        .filter_map(|(path, _)| {
            Some(UnifiedHit::Filename {
                name: path.file_name()?.to_string_lossy().into_owned(),
                ext: super::path_extension(&path),
                path,
                score: 0,
                is_dir: false,
                content_snippet: None,
            })
        })
        .collect()
}

// The active index lives in AppData, which the scanner and watcher normally skip.
// Offer only these two known paths for direct queries. Never feed the database
// or its temporary SQLite files back into the indexer.
pub fn include_index_location(
    hits: &mut Vec<UnifiedHit>,
    db: &Path,
    query: &UnifiedQuery,
    limit: usize,
) {
    let Some(dir) = db.parent() else { return };
    let keyword = query.keyword.trim();
    if limit == 0 || keyword.is_empty() || dir.as_os_str().is_empty() {
        return;
    }
    let matches_path = |path: &Path| {
        path.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(keyword))
            || path.as_os_str().eq_ignore_ascii_case(keyword)
    };
    let directory = matches_path(dir) || matches!(keyword, "索引位置" | "索引目录");
    if !directory && !matches_path(db) && keyword != "索引数据库" {
        return;
    }

    // Insert the folder first in the final list, ahead of project files whose
    // parent happens to have the same name. Keep other matching files intact.
    for (path, is_dir) in [(db, false), (dir, true)] {
        if (is_dir && !directory) || query.scope.as_ref().is_some_and(|s| !path.starts_with(s)) {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let ext = if is_dir {
            String::new()
        } else {
            super::path_extension(path)
        };
        if !query.extensions.is_empty() && (is_dir || !query.extensions.contains(&ext)) {
            continue;
        }
        hits.retain(|hit| {
            !hit.path()
                .as_os_str()
                .eq_ignore_ascii_case(path.as_os_str())
        });
        hits.insert(
            0,
            UnifiedHit::Filename {
                name: name.to_string_lossy().into_owned(),
                path: path.to_owned(),
                is_dir,
                ext,
                score: u32::MAX,
                content_snippet: None,
            },
        );
    }
    hits.truncate(limit);
}
