//! 原生日志摘要索引。文件枚举决定哪些条目仍存在，SQLite 只用于加速冷启动。
use crate::frames::HistoryEntry;
use futures_executor::block_on;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::{Mutex, Once};

/// 列表摘要缓存项（按 provider+路径缓存，按大小与修改时间失效）。
#[derive(Clone, Debug, PartialEq)]
pub struct CachedSummary {
    /// 命中时的文件大小。
    pub size: i64,
    /// 命中时的修改时间（Unix 纳秒）。
    pub mod_nano: i64,
    /// 解析出的会话 id（可能为空）。
    pub id: String,
    /// 解析出的 cwd。
    pub cwd: String,
    /// 生成的列表条目（id 为空时为 None）。
    pub entry: Option<crate::frames::HistoryEntry>,
}

const MAX_ROWS: usize = 8192;
const MAX_BYTES: usize = 8 << 20;

#[derive(Default, Debug)]
struct Entries {
    rows: HashMap<String, (CachedSummary, usize)>,
    order: VecDeque<String>,
    dirty: HashSet<String>,
    bytes: usize,
}

impl Entries {
    fn insert(&mut self, key: String, row: CachedSummary, changed: bool) {
        let weight = key.len() * 3
            + row.id.len()
            + row.cwd.len()
            + row.entry.as_ref().map_or(0, HistoryEntry::encoded_len)
            + 448;
        if weight > 65536 {
            return;
        }
        if let Some((_, old)) = self.rows.remove(&key) {
            self.bytes -= old;
        } else {
            self.order.push_back(key.clone());
        }
        self.bytes += weight;
        if changed {
            self.dirty.insert(key.clone());
        }
        self.rows.insert(key, (row, weight));
        while self.rows.len() > MAX_ROWS || self.bytes > MAX_BYTES {
            let Some(k) = self.order.pop_front() else {
                break;
            };
            self.dirty.remove(&k);
            if let Some((_, size)) = self.rows.remove(&k) {
                self.bytes -= size;
            }
        }
    }
}

/// 按日志路径、大小、纳秒修改时间校验的有界摘要缓存。
#[derive(Debug, Default)]
pub struct SummaryCache {
    inner: Mutex<Entries>,
    loaded: Once,
}

impl SummaryCache {
    /// 创建空的内存缓存，不访问磁盘。
    pub fn new() -> Self {
        Self::default()
    }
    /// 仅返回元数据完全匹配的摘要。
    pub fn get(&self, key: &str, size: i64, mod_nano: i64) -> Option<CachedSummary> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (row, _) = guard.rows.get(key)?;
        (row.size == size && row.mod_nano == mod_nano).then(|| row.clone())
    }
    /// 登记新解析的摘要，过大的单条记录跳过缓存。
    pub fn put(
        &self,
        key: String,
        size: i64,
        mod_nano: i64,
        id: &str,
        cwd: &str,
        entry: Option<HistoryEntry>,
    ) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key,
            CachedSummary {
                size,
                mod_nano,
                id: id.into(),
                cwd: cwd.into(),
                entry,
            },
            true,
        );
    }

    pub(super) fn warm(&self, dir: &Path) {
        self.loaded.call_once(||{
            // 缓存故障不能阻止原生日志读取。
            let _=block_on(async {
                let mut db=open(dir).await?;
                let mut offset=0i64;
                loop {
                    let rows=sqlx::query_as::<_,(i64,String,i64,i64,String,String,Vec<u8>)>(
                        "SELECT rowid,k,size,mtime,id,cwd,entry FROM summaries WHERE rowid>? AND length(entry)<=65536 ORDER BY rowid LIMIT 128"
                    ).bind(offset).fetch_all(&mut db).await?;
                    if rows.is_empty(){break;}
                    let mut entries=self.inner.lock().unwrap_or_else(|e|e.into_inner());
                    for (seq,key,size,mod_nano,id,cwd,bytes) in rows {
                        offset=seq;
                        if entries.rows.contains_key(&key){continue;}
                        if let Ok(entry)=HistoryEntry::decode(&bytes){
                            entries.insert(key,CachedSummary{size,mod_nano,id,cwd,entry:Some(entry)},false);
                        }
                    }
                }
                Ok::<_,sqlx::Error>(())
            });
        });
    }

    pub(super) fn flush(&self, dir: &Path) {
        let changes = {
            let mut entries = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut entries.dirty)
                .into_iter()
                .filter_map(|key| {
                    let (row, _) = entries.rows.get(&key)?;
                    row.entry.as_ref()?;
                    Some((key, row.clone()))
                })
                .collect::<Vec<_>>()
        };
        if changes.is_empty() {
            return;
        }
        // 写失败仅影响下次启动时的命中率。避免持有缓存锁等待文件系统。
        let _ = block_on(async {
            let mut db = open(dir).await?;
            let mut tx = db.begin().await?;
            for (key, row) in changes {
                if let Some(entry) = row.entry {
                    sqlx::query("INSERT OR REPLACE INTO summaries(k,size,mtime,id,cwd,entry) VALUES(?,?,?,?,?,?)")
                        .bind(key).bind(row.size).bind(row.mod_nano).bind(row.id).bind(row.cwd).bind(entry.encode()).execute(&mut *tx).await?;
                }
            }
            sqlx::query("DELETE FROM summaries WHERE rowid <= (SELECT rowid FROM summaries ORDER BY rowid DESC LIMIT 1 OFFSET 8192)").execute(&mut *tx).await?;
            tx.commit().await
        });
    }
}

async fn open(dir: &Path) -> Result<SqliteConnection, sqlx::Error> {
    let folder = dir.join(".history-index");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&folder)?;
    let meta = folder.symlink_metadata()?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(sqlx::Error::Protocol(
            "private cache directory required".into(),
        ));
    }
    let path = folder.join("summary-v1.db");
    if path.is_symlink() {
        return Err(sqlx::Error::Protocol("invalid cache file".into()));
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::from_millis(150))
        .pragma("max_page_count", "8192");
    let mut db = SqliteConnection::connect_with(&options).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS summaries(k TEXT PRIMARY KEY,size INTEGER,mtime INTEGER,id TEXT,cwd TEXT,entry BLOB)").execute(&mut db).await?;
    Ok(db)
}
#[cfg(test)]
mod cache_tests {
    use super::*;
    #[test]
    fn summary_index_reuses_only_unchanged_metadata() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("oms-history-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let cache = SummaryCache::new();
        cache.warm(&dir);
        cache.put(
            "pi\0file".into(),
            23,
            7,
            "id",
            "/",
            Some(crate::frames::HistoryEntry {
                title: "indexed".into(),
                ..Default::default()
            }),
        );
        cache.flush(&dir);
        let fresh = SummaryCache::new();
        fresh.warm(&dir);
        assert_eq!(
            fresh
                .get("pi\0file", 23, 7)
                .and_then(|r| r.entry)
                .map(|e| e.title)
                .as_deref(),
            Some("indexed")
        );
        assert!(fresh.get("pi\0file", 23, 8).is_none());
        assert!(fresh.get("pi\0file", 24, 7).is_none());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
