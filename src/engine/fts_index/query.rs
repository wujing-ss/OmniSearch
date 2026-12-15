use super::bigram::gram_key;
use super::{FtsIndexEngine, TwoCharStrategy};
use crate::engine::normalize_extensions;
use crate::model::UnifiedHit;
use rusqlite::{params, OptionalExtension};
use std::path::{Path, PathBuf};

pub fn tokenize_content_query(raw: &str) -> Vec<String> {
    const SEP_CHARS: &[char] = &[
        '(', ')', '（', '）', '[', ']', '{', '}', ',', '，', '。', ';', ':', '：', '；', '!', '?',
        '！', '？', '"', '\'', '“', '”', '‘', '’', '、', '`', '—', '→', '|', '/', '\\',
    ];
    raw.split(|c: char| c.is_whitespace() || SEP_CHARS.contains(&c))
        .map(|tok| tok.trim_matches('.').to_string())
        .filter(|tok| !tok.is_empty())
        .collect()
}

/// Extract a clean context window (~30 chars before, ~110 chars after the earliest match)
/// and highlight all query tokens (including 2-char tokens alongside >=3-char tokens).
pub(super) fn build_multi_token_snippet(
    body: &str,
    body_lower: &str,
    hl_tokens: &[String],
) -> Option<String> {
    let best_byte = hl_tokens
        .iter()
        .filter_map(|t| body_lower.find(t.as_str()))
        .min()?;

    // For literal text walk back at most 30 characters, even on a very late hit.
    let byte_start = if std::ptr::eq(body, body_lower) || body.is_ascii() {
        body[..best_byte]
            .char_indices()
            .rev()
            .nth(29)
            .map_or(0, |(idx, _)| idx)
    } else {
        let offset = body_lower[..best_byte].chars().count().saturating_sub(30);
        body.char_indices().nth(offset).map_or(0, |(idx, _)| idx)
    };

    let mut window = String::with_capacity(256);
    let mut last_was_space = true;
    let mut norm_chars = 0usize;
    let mut has_more = false;
    const MAX_WINDOW_CHARS: usize = 155;

    for ch in body[byte_start..].chars() {
        if ch.is_whitespace() {
            if !last_was_space && norm_chars < MAX_WINDOW_CHARS {
                window.push(' ');
                norm_chars += 1;
                last_was_space = true;
            }
        } else {
            if norm_chars >= MAX_WINDOW_CHARS {
                has_more = true;
                break;
            }
            window.push(ch);
            norm_chars += 1;
            last_was_space = false;
        }
    }
    let window = window.trim_end().to_string();
    if window.is_empty() {
        return None;
    }

    let window_lower = window.to_lowercase();
    let same_bytes = window.len() == window_lower.len();
    let orig_char_bytes: Vec<usize> = if same_bytes {
        Vec::new()
    } else {
        window
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(window.len()))
            .collect()
    };

    let mut spans: Vec<(usize, usize)> = Vec::new();
    for tok in hl_tokens {
        let mut search_from = 0usize;
        while search_from < window_lower.len() {
            let Some(rel_idx) = window_lower[search_from..].find(tok.as_str()) else {
                break;
            };
            let low_start = search_from + rel_idx;
            let low_end = low_start + tok.len();

            let span = if same_bytes
                && window.is_char_boundary(low_start)
                && window.is_char_boundary(low_end)
            {
                Some((low_start, low_end))
            } else {
                let c_start = window_lower[..low_start].chars().count();
                let c_end = c_start + tok.chars().count();
                if c_end < orig_char_bytes.len() {
                    Some((orig_char_bytes[c_start], orig_char_bytes[c_end]))
                } else {
                    None
                }
            };

            if let Some((s, e)) = span {
                if s < e {
                    spans.push((s, e));
                }
            }
            if let Some(ch) = window_lower[low_start..].chars().next() {
                search_from = low_start + ch.len_utf8();
            } else {
                break;
            }
        }
    }

    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut out = String::with_capacity(window.len() + merged.len() * 2 + 4);
    if byte_start > 0 {
        out.push('…');
    }
    let mut cursor = 0usize;
    for (s, e) in merged {
        if s > cursor {
            out.push_str(&window[cursor..s]);
        }
        out.push('\x01');
        out.push_str(&window[s..e]);
        out.push('\x02');
        cursor = e;
    }
    if cursor < window.len() {
        out.push_str(&window[cursor..]);
    }
    if has_more {
        out.push('…');
    }
    Some(out)
}

impl FtsIndexEngine {
    #[cfg(test)]
    pub(super) fn search_content(
        &self,
        keyword: &str,
        scope: Option<&Path>,
        extensions: &[String],
        limit: usize,
    ) -> Vec<UnifiedHit> {
        self.search_cancellable(keyword, scope, extensions, limit, || false)
            .unwrap()
    }

    pub fn search_cancellable(
        &self,
        keyword: &str,
        scope: Option<&Path>,
        extensions: &[String],
        limit: usize,
        cancelled: impl Fn() -> bool,
    ) -> anyhow::Result<Vec<UnifiedHit>> {
        let tokens = tokenize_content_query(keyword);
        if limit == 0 || cancelled() || !tokens.iter().any(|t| t.chars().nth(1).is_some()) {
            return Ok(Vec::new());
        }

        let fts_tokens: Vec<_> = tokens
            .iter()
            .filter(|t| t.chars().nth(2).is_some())
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        let lower_tokens: Vec<_> = tokens
            .iter()
            .filter(|t| t.chars().nth(1).is_some())
            .map(|t| t.to_lowercase())
            .collect();
        // A Chinese-only query can search the original UTF-8 directly.
        let literal = tokens
            .iter()
            .all(|t| t.chars().all(|c| matches!(c, '\u{4e00}'..='\u{9fff}')));
        let required: Vec<_> = tokens
            .iter()
            .filter(|t| fts_tokens.is_empty() || t.chars().count() == 2)
            .map(|t| t.to_lowercase())
            .collect();
        let scope = scope.map(|path| {
            let root = path
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_lowercase();
            let prefix = format!("{root}\\");
            (root, prefix)
        });
        let extensions = normalize_extensions(extensions);

        // Rank metadata only. A fixed over-fetch factor loses matches when many
        // higher-ranked documents fail a directory, extension or short-word filter.
        let (sql, needle, needs_body_check) = if !fts_tokens.is_empty() {
            (
                "SELECT f.id, f.name, f.path, f.ext
                 FROM doc_fts JOIN files f ON f.id = doc_fts.rowid
                 WHERE doc_fts MATCH ?1 AND f.content_ok = 1
                   AND (?3 OR f.id NOT IN (SELECT file_id FROM image_lines))
                 ORDER BY doc_fts.rank LIMIT ?2",
                fts_tokens.join(" AND "),
                !required.is_empty(),
            )
        } else if self.strategy == TwoCharStrategy::BigramIndex
            && scope.is_none()
            && extensions.is_empty()
            && required.len() == 1
        {
            // Rank in the small covering index, then fetch names and paths only
            // for the requested page. Scoped queries must filter before limiting.
            (
                "SELECT d.id,d.name,d.path,d.ext FROM (
                SELECT f.id,f.mtime_ns FROM gram_fts CROSS JOIN files f INDEXED BY idx_ready_order ON f.id=gram_fts.rowid
                WHERE gram_fts MATCH ?1 AND f.content_ok=1
                  AND (?3 OR f.id NOT IN (SELECT file_id FROM image_lines))
                ORDER BY f.mtime_ns DESC,f.id LIMIT ?2
              ) x CROSS JOIN files d ON d.id=x.id ORDER BY x.mtime_ns DESC,x.id",
                gram_key(&lower_tokens[0]),
                false,
            )
        } else if self.strategy == TwoCharStrategy::BigramIndex {
            (
                "SELECT f.id, f.name, f.path, f.ext
                 FROM gram_fts JOIN files f ON f.id = gram_fts.rowid
                 WHERE gram_fts MATCH ?1 AND f.content_ok = 1
                   AND (?3 OR f.id NOT IN (SELECT file_id FROM image_lines))
                 ORDER BY f.mtime_ns DESC, f.id LIMIT ?2",
                gram_key(&lower_tokens[0]),
                required.len() > 1,
            )
        } else {
            (
                "SELECT id, name, path, ext FROM files
                 WHERE content_ok = 1 AND (?3 OR id NOT IN (SELECT file_id FROM image_lines)) ORDER BY mtime_ns DESC, id LIMIT ?2",
                String::new(),
                true,
            )
        };

        // A settings change can precede the scanner's cleanup of old image text.
        let images_enabled = !self.ocr.0.lock().unwrap().dirs.is_empty();
        let fetch_limit = if scope.is_some() || !extensions.is_empty() || needs_body_check {
            -1
        } else {
            i64::try_from(limit).unwrap_or(-1)
        };
        let conn = self.db.lock_search()?;
        if cancelled() {
            return Ok(Vec::new());
        }
        let mut candidates = conn.prepare_cached(sql)?;
        let mut bodies = conn.prepare_cached("SELECT body FROM doc_fts WHERE rowid = ?1")?;
        let mut rows = candidates.query(params![needle, fetch_limit, images_enabled])?;
        let mut hits = Vec::new();
        while hits.len() < limit && !cancelled() {
            let Some(row) = rows.next()? else { break };
            let ext = row.get_ref(3)?.as_str()?;
            if !extensions.is_empty() && !extensions.iter().any(|e| e == ext) {
                continue;
            }
            let path = row.get_ref(2)?.as_str()?;
            if let Some((root, prefix)) = &scope {
                let lower = path.to_lowercase();
                if lower != *root && !lower.starts_with(prefix) {
                    continue;
                }
            }
            let file_id: i64 = row.get(0)?;
            let mut body_rows = bodies.query([file_id])?;
            let Some(body_row) = body_rows.next()? else {
                continue;
            };
            let body = body_row.get_ref(0)?.as_str()?;
            let folded;
            let searchable = if literal {
                body
            } else {
                folded = body.to_lowercase();
                &folded
            };
            if needs_body_check && !required.iter().all(|t| searchable.contains(t)) {
                continue;
            }
            let snippet = match build_multi_token_snippet(body, searchable, &lower_tokens) {
                Some(text) => text,
                // SQLite and Rust differ on some Unicode case folds (e.g. final sigma).
                None if !fts_tokens.is_empty() => conn
                    .query_row(
                        "SELECT snippet(doc_fts, 0, '\x01', '\x02', '…', 20)
                     FROM doc_fts WHERE rowid = ?1 AND doc_fts MATCH ?2",
                        params![file_id, needle],
                        |r| r.get::<_, String>(0),
                    )?
                    .replace(['\r', '\n'], " "),
                None => continue,
            };
            hits.push(UnifiedHit::Content {
                name: row.get(1)?,
                path: PathBuf::from(path),
                ext: ext.to_owned(),
                snippet,
            });
        }
        Ok(hits)
    }

    pub fn get_cached_body(&self, path: &Path) -> Option<String> {
        let path_str = path.to_string_lossy().into_owned();
        let conn = self.db.read_conn.lock().ok()?;
        conn.query_row(
            "SELECT d.body
             FROM files f
             JOIN doc_fts d ON d.rowid = f.id
             WHERE f.path = ?1 AND f.content_ok = 1",
            params![path_str],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn image_lines(&self, path: &Path) -> Vec<crate::ocr::Line> {
        if !self
            .ocr
            .0
            .lock()
            .unwrap()
            .dirs
            .iter()
            .any(|dir| path.starts_with(dir))
        {
            return Vec::new();
        }
        let Ok(conn) = self.db.read_conn.lock() else {
            return vec![];
        };
        conn.query_row(
            "SELECT lines FROM image_lines i JOIN files f ON f.id=i.file_id WHERE f.path=?1 AND f.content_ok=1",
            [path.to_string_lossy().as_ref()],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
    }
}
