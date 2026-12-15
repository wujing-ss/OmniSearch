use super::database::FtsDatabases;
use super::FtsIndexEngine;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Default)]
pub struct Health {
    pub status: String,
    pub issues: Vec<(PathBuf, String)>,
    pub bytes: u64,
}

impl FtsIndexEngine {
    pub(in crate::engine) fn health(&self, retry: bool, check: bool) -> anyhow::Result<Health> {
        let mut status = String::new();
        if retry {
            let conn = self.db.lock_write()?;
            let n = conn.execute(
                "UPDATE files SET content_version=content_version+1,content_ok=0 \
                 WHERE content_ok=2 AND ext NOT IN ('jpg','jpeg','webp','png')",
                [],
            )?;
            status = format!("已重置 {n} 篇文档，正在重新核对");
        }
        let conn = FtsDatabases::open_read_only(&self.db_path, Duration::from_secs(3))?;
        if check {
            let r: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
            status = if r == "ok" {
                "数据库快速检查通过".into()
            } else {
                r
            };
        }
        if let Some(e) = self.write_error.lock().unwrap().as_ref() {
            status.push_str(e);
        }
        let mut stmt = conn.prepare(
            "SELECT f.path,coalesce(e.reason,\
             CASE WHEN f.size=0 THEN '空文件' \
                  WHEN f.size>31457280 THEN '超过 30 MB' \
                  WHEN f.ext='html' AND f.size>524288 THEN 'HTML 超过 512 KB' \
                  ELSE '未提取到正文，可重试查看原因' END) \
             FROM files f LEFT JOIN extraction_errors e ON e.file_id=f.id \
             WHERE f.content_ok=2 AND f.ext NOT IN ('jpg','jpeg','webp','png') \
             ORDER BY f.mtime_ns DESC",
        )?;
        let issues = stmt
            .query_map([], |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    r.get::<_, String>(1)?,
                ))
            })?
            .collect::<Result<_, _>>()?;
        Ok(Health {
            status,
            issues,
            bytes: std::fs::metadata(&self.db_path)?.len(),
        })
    }
}
