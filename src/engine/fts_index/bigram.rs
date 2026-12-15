use rusqlite::{params, Connection};
use std::collections::HashSet;

// Encode arbitrary punctuation, Unicode and whitespace as one FTS token.
pub(super) fn gram_key(s: &str) -> String {
    let mut chars = s.chars();
    format!(
        "g{:x}{:06x}",
        chars.next().unwrap_or_default() as u32,
        chars.next().unwrap_or_default() as u32
    )
}

// Borrow overlapping UTF-8 slices instead of allocating a String for every character pair.
pub(super) fn extract_unique_bigrams(lower: &str) -> HashSet<&str> {
    let mut set = HashSet::new();
    let mut chars = lower.char_indices();
    let Some(mut prev) = chars.next() else {
        return set;
    };
    for (idx, cur) in chars {
        if !(prev.1.is_whitespace() && cur.is_whitespace()) {
            set.insert(&lower[prev.0..idx + cur.len_utf8()]);
        }
        prev = (idx, cur);
    }
    set
}

pub(super) fn insert_grams(conn: &Connection, id: i64, body: &str) -> anyhow::Result<()> {
    let lower = body.to_lowercase();
    let mut grams = String::new();
    for gram in extract_unique_bigrams(&lower) {
        grams.push_str(&gram_key(gram));
        grams.push(' ');
    }
    conn.prepare_cached("INSERT INTO gram_fts(rowid,grams) VALUES(?1,?2)")?
        .execute(params![id, grams])?;
    Ok(())
}
