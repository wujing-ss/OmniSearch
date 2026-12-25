use super::schema::init_schema;
use crate::lifecycle::try_lock_until;
use rusqlite::{Connection, OpenFlags};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub(super) struct ConnGuard<'a>(MutexGuard<'a, Option<Connection>>);

impl Deref for ConnGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("connection verified open")
    }
}

impl DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("connection verified open")
    }
}

pub(super) struct FtsDatabases {
    pub(super) write_conn: Arc<Mutex<Option<Connection>>>,
    pub(super) read_conn: Arc<Mutex<Option<Connection>>>,
    pub(super) search_conn: Mutex<Option<Connection>>,
}

impl FtsDatabases {
    fn lock_conn<'a>(
        mutex: &'a Mutex<Option<Connection>>,
        lock_err: &'static str,
    ) -> anyhow::Result<ConnGuard<'a>> {
        let guard = mutex.lock().map_err(|_| anyhow::anyhow!("{lock_err}"))?;
        anyhow::ensure!(guard.is_some(), "索引数据库已关闭");
        Ok(ConnGuard(guard))
    }

    pub(super) fn lock_write(&self) -> anyhow::Result<ConnGuard<'_>> {
        Self::lock_conn(&self.write_conn, "索引写入锁异常")
    }

    pub(super) fn lock_read(&self) -> anyhow::Result<ConnGuard<'_>> {
        Self::lock_conn(&self.read_conn, "索引读取锁异常")
    }

    pub(super) fn lock_search(&self) -> anyhow::Result<ConnGuard<'_>> {
        Self::lock_conn(&self.search_conn, "索引读取锁异常")
    }

    pub(super) fn close_until(&self, deadline: Instant) -> bool {
        let mut readers_closed = true;
        if let Some(mut guard) = try_lock_until(&self.read_conn, deadline) {
            guard.take();
        } else {
            readers_closed = false;
        }
        if let Some(mut guard) = try_lock_until(&self.search_conn, deadline) {
            guard.take();
        } else {
            readers_closed = false;
        }
        let writer_closed = if let Some(mut guard) = try_lock_until(&self.write_conn, deadline) {
            if let Some(conn) = guard.take() {
                // WAL commits are already durable in the -wal file. Truncation is an
                // optional cleanup and must stay strictly within remaining shutdown budget.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if readers_closed && remaining >= Duration::from_millis(40) {
                    let cp_timeout = (remaining / 4).min(Duration::from_millis(100));
                    let _ = conn.busy_timeout(cp_timeout);
                    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                }
                drop(conn);
            }
            true
        } else {
            false
        };
        readers_closed && writer_closed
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
            write_conn: Arc::new(Mutex::new(Some(write_conn))),
            read_conn: Arc::new(Mutex::new(Some(read_conn))),
            search_conn: Mutex::new(Some(search_conn)),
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
            if let Ok(guard) = connection.try_lock() {
                if let Some(conn) = guard.as_ref() {
                    let _ = conn.execute_batch("PRAGMA shrink_memory");
                }
            }
        }
    }

    pub(super) fn count_by_root(&self, roots: &[PathBuf]) -> Vec<(PathBuf, usize)> {
        if roots.is_empty() {
            return Vec::new();
        }
        let Ok(conn) = self.lock_read() else {
            return roots.iter().map(|r| (r.clone(), 0)).collect();
        };
        let mut results = Vec::with_capacity(roots.len());
        for chunk in roots.chunks(64) {
            let mut sql = String::from("SELECT ");
            let mut bind_values = Vec::with_capacity(chunk.len() * 2);
            for (i, root) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                let p_exact = i * 2 + 1;
                let p_like = i * 2 + 2;
                let _ = std::fmt::Write::write_fmt(
                    &mut sql,
                    format_args!(
                        "COALESCE(SUM(CASE WHEN path = ?{p_exact} OR path LIKE ?{p_like} ESCAPE '!' THEN 1 ELSE 0 END), 0)"
                    ),
                );
                let raw = root.to_string_lossy();
                let clean = raw.trim_end_matches(['\\', '/']).to_owned();
                let prefix = descendant_pattern(&clean);
                bind_values.push(clean);
                bind_values.push(prefix);
            }
            sql.push_str(" FROM files WHERE content_ok = 1");
            let counts = conn
                .query_row(
                    &sql,
                    rusqlite::params_from_iter(bind_values.iter()),
                    |row| {
                        let mut out = Vec::with_capacity(chunk.len());
                        for i in 0..chunk.len() {
                            out.push(row.get::<_, i64>(i)?.max(0) as usize);
                        }
                        Ok(out)
                    },
                )
                .unwrap_or_else(|_| vec![0; chunk.len()]);
            for (root, count) in chunk.iter().zip(counts) {
                results.push((root.clone(), count));
            }
        }
        results
    }
}

pub(super) fn default_db_path() -> PathBuf {
    crate::storage::directory().join("index.db")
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
