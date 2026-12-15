use super::bigram::insert_grams;
use rusqlite::{params, Connection};
use std::borrow::Cow;

pub(super) fn normalize_body(body: &str) -> Cow<'_, str> {
    if body.as_bytes().contains(&0) {
        Cow::Owned(body.replace(char::from(0), " "))
    } else {
        Cow::Borrowed(body)
    }
}

// Trigram tokenization of embedded NUL bytes differs between SQLite versions.
// Only update the local search copy, never the document.
pub(super) fn normalize_legacy_bodies(conn: &Connection) -> anyhow::Result<()> {
    let tx = conn.unchecked_transaction()?;
    let ids = tx
        .prepare("SELECT rowid FROM doc_fts WHERE instr(body,char(0))>0")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        let body: String = tx.query_row("SELECT body FROM doc_fts WHERE rowid=?1", [id], |r| {
            r.get(0)
        })?;
        let clean = normalize_body(&body);
        tx.execute(
            "UPDATE doc_fts SET body=?1 WHERE rowid=?2",
            params![clean.as_ref(), id],
        )?;
        tx.execute("DELETE FROM gram_fts WHERE rowid=?1", [id])?;
        insert_grams(&tx, id, &clean)?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS index_migrations(name TEXT PRIMARY KEY);\
         INSERT OR IGNORE INTO index_migrations VALUES('normalize-nul-v1')",
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn init_schema(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA cache_size = -8192;
        PRAGMA temp_store = MEMORY;
        PRAGMA mmap_size = 0;

        CREATE TABLE IF NOT EXISTS files (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            path            TEXT NOT NULL UNIQUE,
            name            TEXT NOT NULL,
            parent_dir      TEXT NOT NULL,
            ext             TEXT NOT NULL,
            category        INTEGER NOT NULL,
            is_dir          INTEGER NOT NULL,
            size            INTEGER NOT NULL,
            mtime_ns        INTEGER NOT NULL,
            content_version INTEGER NOT NULL DEFAULT 0,
            content_ok      INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS ocr_setting(id INTEGER PRIMARY KEY CHECK(id=1), backend TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS image_lines(file_id INTEGER PRIMARY KEY, lines TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS remove_image_lines AFTER DELETE ON files
        BEGIN DELETE FROM image_lines WHERE file_id=old.id; END;
        CREATE TABLE IF NOT EXISTS name_cache (
            parent TEXT PRIMARY KEY,
            children BLOB NOT NULL,
            priority INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_name_cache_priority ON name_cache(priority,parent);
        CREATE INDEX IF NOT EXISTS idx_files_ready ON files(content_ok) WHERE content_ok=1;
        CREATE INDEX IF NOT EXISTS idx_ready_order ON files(id,mtime_ns) WHERE content_ok=1;
        CREATE INDEX IF NOT EXISTS idx_files_ext ON files(ext);
        CREATE INDEX IF NOT EXISTS idx_files_category ON files(category);
        CREATE INDEX IF NOT EXISTS idx_files_pending ON files(content_ok, mtime_ns DESC) WHERE content_ok = 0;

        CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(
            body,
            tokenize='trigram'
        );

        CREATE TABLE IF NOT EXISTS extraction_errors(file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE, reason TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS remove_errors AFTER DELETE ON files BEGIN DELETE FROM extraction_errors WHERE file_id=old.id; END;
        PRAGMA journal_size_limit=16777216;
        ",
    )?;
    // Upgrade from the old pair of B-trees in one transaction. Never
    // discard the source before the complete replacement can be read.
    let exists = |name: &str| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?1)",
            [name],
            |r| r.get::<_, bool>(0),
        )
    };
    if !exists("gram_fts")? {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE VIRTUAL TABLE gram_fts USING fts5(grams,tokenize='ascii',content='',contentless_delete=1,detail=none);",
        )?;
        let legacy = exists("doc_bigrams")?;
        if legacy {
            {
                let mut docs = tx.prepare("SELECT rowid,body FROM doc_fts")?;
                let mut rows = docs.query([])?;
                while let Some(row) = rows.next()? {
                    insert_grams(&tx, row.get(0)?, row.get_ref(1)?.as_str()?)?;
                }
            }
            tx.execute_batch(
                "INSERT INTO gram_fts(gram_fts) VALUES('optimize'); DROP TABLE doc_bigrams;",
            )?;
        }
        tx.commit()?;
        if legacy {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            // Compaction is optional when disk space is constrained.
            if conn
                .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
                .is_err()
            {
                eprintln!("Index upgraded, deferred compaction");
            }
        }
    }
    if !exists("index_migrations")?
        || !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM index_migrations WHERE name='normalize-nul-v1')",
            [],
            |r| r.get::<_, bool>(0),
        )?
    {
        normalize_legacy_bodies(conn)?;
    }
    Ok(())
}
