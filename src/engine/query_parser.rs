use crate::model::{QueryIntent, UnifiedQuery};
use std::path::{Path, PathBuf};

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

pub fn query_mode(raw: &str, filter_override: QueryIntent, images: bool) -> (QueryIntent, &str) {
    let filter_override = if !images && filter_override == QueryIntent::Images {
        QueryIntent::Blended
    } else {
        filter_override
    };
    let trimmed = raw.trim();
    if let Some(after) = trimmed.strip_prefix('/') {
        (QueryIntent::ContentOnly, after.trim_start())
    } else if let Some(after) = strip_ascii_prefix(trimmed, "img:").filter(|_| images) {
        (QueryIntent::Images, after.trim_start())
    } else if let Some(after) = strip_ascii_prefix(trimmed, "app:") {
        (QueryIntent::AppsOnly, after.trim_start())
    } else if let Some(after) = strip_ascii_prefix(trimmed, "f:") {
        (QueryIntent::FilenameOnly, after.trim_start())
    } else {
        (filter_override, trimmed)
    }
}

#[cfg(test)]
pub fn parse_query(
    raw: &str,
    filter_override: QueryIntent,
    locked_scope: Option<PathBuf>,
) -> UnifiedQuery {
    parse_mode(query_mode(raw, filter_override, true), locked_scope)
}

pub fn parse_mode(
    (intent, rest): (QueryIntent, &str),
    locked_scope: Option<PathBuf>,
) -> UnifiedQuery {
    let mut extensions = Vec::new();
    let mut keyword_parts = Vec::new();

    for token in rest.split_whitespace() {
        if let Some(exts) = strip_ascii_prefix(token, "ext:").filter(|s| !s.is_empty()) {
            for ext in exts.split(',') {
                let clean = ext.trim().trim_start_matches('.');
                if !clean.is_empty() {
                    extensions.push(clean.to_lowercase());
                }
            }
        } else {
            keyword_parts.push(token);
        }
    }

    if intent == QueryIntent::Images {
        if extensions.is_empty() {
            extensions = crate::ocr::FORMATS.iter().map(|s| s.to_string()).collect();
        } else {
            extensions.retain(|s| crate::ocr::FORMATS.contains(&s.as_str()));
            if extensions.is_empty() {
                keyword_parts.clear();
            }
        }
    }
    UnifiedQuery {
        intent,
        keyword: keyword_parts.join(" "),
        extensions,
        scope: locked_scope,
    }
}

pub fn deactivate_image_query(
    query_text: &str,
    filter_override: QueryIntent,
) -> (Option<String>, QueryIntent) {
    let (mode, rest) = query_mode(query_text, filter_override, true);
    let next_text = (mode == QueryIntent::Images).then(|| rest.to_owned());
    let next_override = if filter_override == QueryIntent::Images || mode == QueryIntent::Images {
        QueryIntent::Blended
    } else {
        filter_override
    };
    (next_text, next_override)
}

pub fn should_suggest_apps(
    suggest_apps: bool,
    query_text: &str,
    locked_scope: Option<&Path>,
    filter_override: QueryIntent,
) -> bool {
    suggest_apps
        && query_text.trim().is_empty()
        && locked_scope.is_none()
        && filter_override == QueryIntent::Blended
}
