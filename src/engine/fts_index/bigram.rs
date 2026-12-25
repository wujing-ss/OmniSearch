use hashbrown::HashSet;
use rusqlite::{params, Connection};
use std::fmt::Write;

pub(super) fn write_gram_key(out: &mut String, a: char, b: char) {
    let _ = write!(out, "g{:x}{:06x}", a as u32, b as u32);
}

// Encode arbitrary punctuation, Unicode and whitespace as one FTS token.
pub(super) fn gram_key(s: &str) -> String {
    let mut chars = s.chars();
    let mut out = String::with_capacity(14);
    write_gram_key(
        &mut out,
        chars.next().unwrap_or_default(),
        chars.next().unwrap_or_default(),
    );
    out
}

fn collect_unique_bigrams(mut chars: impl Iterator<Item = char>, set: &mut HashSet<(char, char)>) {
    let Some(mut prev) = chars.next() else {
        return;
    };
    for cur in chars {
        if !(prev.is_whitespace() && cur.is_whitespace()) {
            set.insert((prev, cur));
        }
        prev = cur;
    }
}

pub(super) fn build_grams(body: &str) -> String {
    if body.len() < 2 {
        return String::new();
    }
    let estimated = (body.len() / 4).clamp(16, 16_384);
    let mut set = HashSet::with_capacity(estimated);
    // U+03A3 ('Σ') is the only character whose std `str::to_lowercase` mapping is context-sensitive.
    if body.contains('Σ') {
        let lower = body.to_lowercase();
        collect_unique_bigrams(lower.chars(), &mut set);
    } else if body.is_ascii() {
        collect_unique_bigrams(
            body.bytes().map(|b| b.to_ascii_lowercase() as char),
            &mut set,
        );
    } else {
        collect_unique_bigrams(body.chars().flat_map(char::to_lowercase), &mut set);
    }
    if set.is_empty() {
        return String::new();
    }
    let mut grams = String::with_capacity(set.len() * 12);
    for (a, b) in set {
        write_gram_key(&mut grams, a, b);
        grams.push(' ');
    }
    grams
}

pub(super) fn insert_precomputed_grams(
    conn: &Connection,
    id: i64,
    grams: &str,
) -> anyhow::Result<()> {
    conn.prepare_cached("INSERT INTO gram_fts(rowid,grams) VALUES(?1,?2)")?
        .execute(params![id, grams])?;
    Ok(())
}

pub(super) fn insert_grams(conn: &Connection, id: i64, body: &str) -> anyhow::Result<()> {
    let grams = build_grams(body);
    insert_precomputed_grams(conn, id, &grams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn legacy_gram_tokens(body: &str) -> BTreeSet<String> {
        let lower = body.to_lowercase();
        let mut slices = std::collections::HashSet::new();
        let mut chars = lower.char_indices();
        if let Some(mut prev) = chars.next() {
            for (idx, cur) in chars {
                if !(prev.1.is_whitespace() && cur.is_whitespace()) {
                    slices.insert(&lower[prev.0..idx + cur.len_utf8()]);
                }
                prev = (idx, cur);
            }
        }
        slices
            .into_iter()
            .map(|gram| {
                let mut c = gram.chars();
                format!(
                    "g{:x}{:06x}",
                    c.next().unwrap_or_default() as u32,
                    c.next().unwrap_or_default() as u32
                )
            })
            .collect()
    }

    #[test]
    fn build_grams_matches_legacy_gram_key_identically() {
        let cases = [
            "",
            "A",
            "中",
            "  \t\r\n  ",
            "OmniSearch 2026! 全文检索 :: Rust_SQLite",
            "项目  \t\n  aa 🦉木 🚀🔥 mixed\u{00a0}space",
            "İSTANBUL Straße ÜBER café",
            "ΟΣ ΣΟΣ κόσμος",
            "重复重复重复abababab121212",
        ];
        for sample in cases {
            let built = build_grams(sample);
            let actual: BTreeSet<String> = built.split_whitespace().map(str::to_owned).collect();
            let expected = legacy_gram_tokens(sample);
            assert_eq!(actual, expected, "mismatch on sample: {sample:?}");
            // Ensure no duplicate tokens are emitted in the serialized string.
            assert_eq!(built.split_whitespace().count(), actual.len());
        }
    }
}
