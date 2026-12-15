use super::schema::init_schema;
use rusqlite::{params, Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

pub(super) struct FtsDatabases {
    pub(super) write_conn: Arc<Mutex<Connection>>,
    pub(super) read_conn: Arc<Mutex<Connection>>,
    pub(super) search_conn: Mutex<Connection>,
}

impl FtsDatabases {
    pub(super) fn lock_write(&self) -> anyhow::Result<MutexGuard<'_, Connection>> {
        self.write_conn
            .lock()
            .map_err(|_| anyhow::anyhow!("索引写入锁异常"))
    }

    pub(super) fn lock_search(&self) -> anyhow::Result<MutexGuard<'_, Connection>> {
        self.search_conn
            .lock()
            .map_err(|_| anyhow::anyhow!("索引读取锁异常"))
    }
    pub(super) fn open(db_path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let write_conn = Connection::open(db_path)?;
        write_conn.busy_timeout(Duration::from_millis(2000))?;
        init_schema(&write_conn)?;

        let read_conn = Connection::open(db_path)?;
        read_conn.busy_timeout(Duration::from_millis(2000))?;
        // Budget the three connections separately. Preview and status reads
        // are small, while batch writes and ranked queries need more pages.
        read_conn.execute_batch("PRAGMA cache_size = -1024; PRAGMA mmap_size = 0;")?;

        // Long ranked searches must not hold the preview and status connection.
        let search_conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        search_conn.busy_timeout(Duration::from_millis(2000))?;
        search_conn.execute_batch("PRAGMA cache_size = -4096; PRAGMA mmap_size = 4194304;")?;

        Ok(Self {
            write_conn: Arc::new(Mutex::new(write_conn)),
            read_conn: Arc::new(Mutex::new(read_conn)),
            search_conn: Mutex::new(search_conn),
        })
    }

    pub(super) fn open_read_only(db_path: &Path, timeout: Duration) -> anyhow::Result<Connection> {
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(timeout)?;
        Ok(conn)
    }

    pub(super) fn release_idle_pages(&self) {
        // This is best effort. Never block the UI on an active query or writer.
        for connection in [&self.read_conn, &self.write_conn, &self.search_conn] {
            if let Ok(conn) = connection.try_lock() {
                let _ = conn.execute_batch("PRAGMA shrink_memory");
            }
        }
    }

    pub(super) fn count_by_root(&self, roots: &[PathBuf]) -> Vec<(PathBuf, usize)> {
        let Ok(conn) = self.read_conn.lock() else {
            return roots.iter().map(|r| (r.clone(), 0)).collect();
        };
        let mut results = Vec::with_capacity(roots.len());
        for root in roots {
            let raw = root.to_string_lossy();
            let clean = raw.trim_end_matches(['\\', '/']);
            let prefix = descendant_pattern(clean);
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM files WHERE content_ok = 1 AND (path = ?1 OR path LIKE ?2 ESCAPE '!')",
                    params![clean, prefix],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            results.push((root.clone(), count.max(0) as usize));
        }
        results
    }
}

pub(super) fn default_db_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("OmniSearch")
        .join("index.db")
}

pub(super) fn query_counts(conn: &Connection) -> (usize, usize) {
    let indexed: i64 = conn
        .query_row("SELECT COUNT(*) FROM files WHERE content_ok = 1", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE content_ok = 0 AND is_dir = 0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    (indexed.max(0) as usize, pending.max(0) as usize)
}

// Escape SQL wildcards before appending the one wildcard for descendants.
pub(super) fn descendant_pattern(path: &str) -> String {
    let escaped = path
        .trim_end_matches(['\\', '/'])
        .replace('!', "!!")
        .replace('%', "!%")
        .replace('_', "!_");
    format!("{escaped}\\%")
}

pub(in crate::engine) fn metadata_mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
