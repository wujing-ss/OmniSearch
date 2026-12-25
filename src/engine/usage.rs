use crate::model::UnifiedHit;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CAPACITY: usize = 2000;
const DAY: u64 = 86_400;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Default, Clone, Copy)]
struct Stat {
    opens: u32,
    last: u64,
}

impl Stat {
    fn bonus(self, at: u64) -> u32 {
        // The bonus halves every two weeks. Even a frequent path cannot buy a prefix match.
        let days = at.saturating_sub(self.last) as f64 / DAY as f64;
        let weight = (24. + 14. * (1. + self.opens as f64).log2()).min(96.);
        (weight * 2f64.powf(-days / 14.)).round() as u32
    }
}

#[derive(Default, Clone)]
pub struct Ranking {
    paths: HashMap<PathBuf, Stat>,
    choices: HashMap<String, HashMap<PathBuf, Stat>>,
}

#[test]
fn learned_terms_fade_independently_of_global_usage() {
    let mut ranking = Ranking::default();
    let p = Path::new("Arrow");
    ranking.choices.entry("ar".into()).or_default().insert(
        p.into(),
        Stat {
            opens: 4,
            last: now() - 30 * DAY,
        },
    );
    assert_eq!(ranking.keyword_bonus("ar", p), 44);
    assert_eq!(ranking.keyword_bonus("a", p), 0);
}

impl Ranking {
    pub fn keyword_bonus(&self, q: &str, path: &Path) -> u32 {
        self.choices
            .get(q)
            .and_then(|v| v.get(path))
            .map_or(0, |s| {
                let age = now().saturating_sub(s.last) as f64 / DAY as f64;
                (s.opens.min(5) as f64 * 22. * 2f64.powf(-age / 30.)).round() as u32
            })
    }

    pub fn bonus(&self, path: &Path) -> u32 {
        self.paths.get(path).map_or(0, |s| s.bonus(now()))
    }

    pub fn by_directory(&self) -> HashMap<&Path, HashMap<&OsStr, u32>> {
        let at = now();
        let mut result = HashMap::new();
        for (path, stat) in &self.paths {
            if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                result
                    .entry(dir)
                    .or_insert_with(HashMap::new)
                    .insert(name, stat.bonus(at));
            }
        }
        result
    }

    // Keep SQLite's relevance order as the baseline. Only move a document a few places.
    pub fn rank_content(&self, hits: &mut Vec<UnifiedHit>) {
        if self.paths.is_empty() {
            return;
        }
        let at = now();
        let mut ordered: Vec<_> = hits
            .drain(..)
            .enumerate()
            .map(|(pos, hit)| {
                let bonus = self.paths.get(hit.path()).map_or(0, |s| s.bonus(at));
                (pos as i64 * 12 - i64::from(bonus), hit)
            })
            .collect();
        ordered.sort_by_key(|(key, _)| *key);
        hits.extend(ordered.into_iter().map(|(_, hit)| hit));
    }
}

struct State {
    conn: Option<Connection>,
    enabled: bool,
    ranking: Arc<Ranking>,
}

pub struct Usage(Mutex<State>);

impl Usage {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_millis(100))?;
        conn.execute_batch("
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 100;
            CREATE TABLE IF NOT EXISTS choices(q TEXT,path TEXT,n INTEGER,stamp INTEGER,PRIMARY KEY(q,path));
            CREATE TABLE IF NOT EXISTS usage(path TEXT PRIMARY KEY, opens INTEGER NOT NULL, last INTEGER NOT NULL) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS preference(id INTEGER PRIMARY KEY, enabled INTEGER NOT NULL);
            INSERT OR IGNORE INTO preference VALUES(1,1);
        ")?;
        let enabled = conn.query_row("SELECT enabled FROM preference WHERE id=1", [], |r| {
            r.get(0)
        })?;
        let mut ranking = Ranking::default();
        let mut stmt =
            conn.prepare("SELECT path,opens,last FROM usage ORDER BY last DESC LIMIT ?1")?;
        let rows = stmt.query_map([CAPACITY], |r| {
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                Stat {
                    opens: r.get(1)?,
                    last: r.get(2)?,
                },
            ))
        })?;
        for row in rows {
            let (path, stat) = row?;
            ranking.paths.insert(path, stat);
        }
        drop(stmt);
        let mut stmt = conn.prepare("SELECT q,path,n,stamp FROM choices")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                PathBuf::from(r.get::<_, String>(1)?),
                Stat {
                    opens: r.get(2)?,
                    last: r.get(3)?,
                },
            ))
        })? {
            let (q, p, n) = row?;
            ranking.choices.entry(q).or_default().insert(p, n);
        }
        drop(stmt);
        Ok(Self(Mutex::new(State {
            conn: Some(conn),
            enabled,
            ranking: Arc::new(ranking),
        })))
    }

    pub fn close_until(&self, deadline: Instant) -> bool {
        let Some(mut state) = crate::lifecycle::try_lock_until(&self.0, deadline) else {
            return false;
        };
        if let Some(conn) = state.conn.take() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining >= Duration::from_millis(40) {
                let cp_timeout = (remaining / 4).min(Duration::from_millis(100));
                let _ = conn.busy_timeout(cp_timeout);
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
            drop(conn);
        }
        true
    }

    pub fn snapshot(&self) -> Arc<Ranking> {
        let state = self.0.lock().unwrap();
        if state.enabled {
            Arc::clone(&state.ranking)
        } else {
            Arc::default()
        }
    }

    pub fn enabled(&self) -> bool {
        self.0.lock().unwrap().enabled
    }

    pub fn set_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        let mut state = self.0.lock().unwrap();
        let conn = state
            .conn
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("使用记录数据库已关闭"))?;
        conn.execute("UPDATE preference SET enabled=?1 WHERE id=1", [enabled])?;
        state.enabled = enabled;
        Ok(())
    }

    pub fn clear(&self) -> anyhow::Result<()> {
        let mut state = self.0.lock().unwrap();
        let conn = state
            .conn
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("使用记录数据库已关闭"))?;
        let tx = conn.transaction()?;
        tx.execute_batch("DELETE FROM usage; DELETE FROM choices;")?;
        tx.commit()?;
        state.ranking = Arc::default();
        Ok(())
    }

    #[cfg(test)]
    pub fn record(&self, path: &Path) -> anyhow::Result<()> {
        self.record_choice(path, "")
    }
    pub fn record_choice(&self, path: &Path, keyword: &str) -> anyhow::Result<()> {
        let Some(text) = path.to_str() else {
            return Ok(());
        };
        let mut state = self.0.lock().unwrap();
        if !state.enabled {
            return Ok(());
        }
        let paths = &state.ranking.paths;
        let old = paths.get(path);
        let stat = Stat {
            opens: old.map_or(1, |s| s.opens.saturating_add(1)),
            last: now(),
        };
        let victim = if old.is_none() && paths.len() >= CAPACITY {
            paths
                .iter()
                .min_by_key(|(_, s)| s.last)
                .map(|(p, _)| p.clone())
        } else {
            None
        };
        let q = super::apps::compact(keyword);
        let learn = !q.is_empty() && q.len() <= 100;
        let mut evicted = None;
        {
            let conn = state
                .conn
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("使用记录数据库已关闭"))?;
            let tx = conn.transaction()?;
            if let Some(v) = &victim {
                tx.execute("DELETE FROM usage WHERE path=?1", [v.to_str()])?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO usage(path,opens,last) VALUES(?1,?2,?3)",
                params![text, stat.opens, stat.last],
            )?;
            if learn {
                tx.execute("INSERT INTO choices VALUES(?1,?2,1,?3) ON CONFLICT(q,path) DO UPDATE SET n=min(n+1,5),stamp=excluded.stamp",params![q,text,stat.last])?;
                use rusqlite::OptionalExtension;
                evicted=tx.query_row("DELETE FROM choices WHERE rowid IN (SELECT rowid FROM choices ORDER BY stamp DESC,rowid DESC LIMIT 1 OFFSET 512) RETURNING q,path",[],|r|Ok((r.get::<_,String>(0)?,PathBuf::from(r.get::<_,String>(1)?)))).optional()?;
            }
            tx.commit()?;
        }
        let ranking = Arc::make_mut(&mut state.ranking);
        if learn {
            let count = ranking
                .choices
                .entry(q)
                .or_default()
                .entry(path.to_owned())
                .or_default();
            count.opens = (count.opens + 1).min(5);
            count.last = stat.last;
        }
        if let Some((q, p)) = evicted {
            if let Some(paths) = ranking.choices.get_mut(&q) {
                paths.remove(&p);
                if paths.is_empty() {
                    ranking.choices.remove(&q);
                }
            }
        }
        let paths = &mut ranking.paths;
        if let Some(v) = victim {
            paths.remove(&v);
        }
        paths.insert(path.to_owned(), stat);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_learning_is_local_scoped_and_clearable() {
        let db = std::env::temp_dir().join(format!("omni-query-{}.db", std::process::id()));
        let p = Path::new("launcher.exe");
        {
            let usage = Usage::open(&db).unwrap();
            usage.clear().unwrap();
            usage.record_choice(p, " AR ").unwrap();
            assert_eq!(usage.snapshot().keyword_bonus("ar", p), 22);
            assert_eq!(usage.snapshot().keyword_bonus("ac", p), 0);
            usage.set_enabled(false).unwrap();
            usage.record_choice(p, "ar").unwrap();
        }
        let usage = Usage::open(&db).unwrap();
        assert_eq!(usage.snapshot().keyword_bonus("ar", p), 0);
        usage.set_enabled(true).unwrap();
        assert_eq!(usage.snapshot().keyword_bonus("ar", p), 22);
        usage.clear().unwrap();
        assert_eq!(usage.snapshot().keyword_bonus("ar", p), 0);
        drop(usage);
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn frequency_is_bounded_and_decays() {
        let first = Stat { opens: 1, last: 1 };
        let frequent = Stat { opens: 16, last: 1 };
        assert!(first.bonus(1) < frequent.bonus(1));
        assert!(frequent.bonus(1 + 30 * DAY) < first.bonus(1));
        assert_eq!(frequent.bonus(1 + 365 * DAY), 0);
        assert!(
            Stat {
                opens: u32::MAX,
                last: 1
            }
            .bonus(0)
                <= 96
        );
    }

    #[test]
    fn usage_reorders_close_content_matches_only() {
        let usage = Usage::open(Path::new(":memory:")).unwrap();
        let mut hits: Vec<_> = (0..12)
            .map(|id| UnifiedHit::Content {
                name: format!("{id}.txt"),
                path: PathBuf::from(format!("D:\\docs\\{id}.txt")),
                ext: "txt".into(),
                snippet: String::new(),
            })
            .collect();
        usage.record(hits[2].path()).unwrap();
        usage.record(hits[11].path()).unwrap();
        usage.snapshot().rank_content(&mut hits);
        assert_eq!(hits[0].name(), "2.txt");
        assert_eq!(hits[1].name(), "0.txt");
        assert_eq!(hits[8].name(), "11.txt");
    }

    #[test]
    fn persists_pauses_and_clears() {
        let db = std::env::temp_dir().join(format!("omnisearch-usage-{}.db", std::process::id()));
        let path = Path::new(r"D:\项目\main.rs");
        {
            let u = Usage::open(&db).unwrap();
            u.clear().unwrap();
            u.set_enabled(true).unwrap();
            u.record(path).unwrap();
            u.set_enabled(false).unwrap();
            u.record(path).unwrap();
            assert!(u.snapshot().paths.is_empty());
        }
        {
            let u = Usage::open(&db).unwrap();
            assert!(!u.enabled());
            u.set_enabled(true).unwrap();
            assert_eq!(u.snapshot().paths[path].opens, 1);
            u.clear().unwrap();
        }
        assert!(Usage::open(&db).unwrap().snapshot().paths.is_empty());
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }

    #[test]
    fn wal_and_normal_sync_enabled_and_close_until_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage-wal.db");
        let u = Usage::open(&db).unwrap();
        u.record_choice(Path::new(r"D:\code\demo.rs"), "demo")
            .unwrap();
        {
            let state = u.0.lock().unwrap();
            let conn = state.conn.as_ref().unwrap();
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            let sync: i64 = conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal");
            assert_eq!(sync, 1); // NORMAL
        }
        assert!(u.close_until(Instant::now() + Duration::from_secs(1)));
        let wal = dir.path().join("usage-wal.db-wal");
        if wal.exists() {
            assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        }
    }
}
