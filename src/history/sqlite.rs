//! 第三方会话库仅读取。SQLx 查询由历史工作线程驱动，禁止隐式建库及切换日志模式。
use super::HistoryError;
use futures_executor::block_on;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{path::Path, time::Duration};

pub(super) fn open_ro(path: &Path) -> Result<SqliteConnection, HistoryError> {
    open_with_timeout(path, Duration::from_secs(3))
}

pub(super) fn open_metrics(path: &Path) -> Result<SqliteConnection, HistoryError> {
    open_with_timeout(path, Duration::from_millis(50))
}

fn open_with_timeout(path: &Path, timeout: Duration) -> Result<SqliteConnection, HistoryError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(timeout)
        .statement_cache_capacity(8)
        .row_buffer_size(16);
    Ok(block_on(SqliteConnection::connect_with(&options))?)
}

impl From<sqlx::Error> for HistoryError {
    fn from(err: sqlx::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

#[test]
fn read_only_observes_wal_and_cannot_create_or_modify() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("history-sqlx-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let path = dir.join("agent.db");
    assert!(open_ro(&path).is_err());
    assert!(!path.exists());
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let mut writer = block_on(SqliteConnection::connect_with(&options))?;
    block_on(sqlx::query("CREATE TABLE events(id INTEGER)").execute(&mut writer))?;
    let mut reader = open_ro(&path)?;
    block_on(sqlx::query("INSERT INTO events VALUES (7)").execute(&mut writer))?;
    assert_eq!(
        block_on(sqlx::query_scalar::<_, i64>("SELECT id FROM events").fetch_one(&mut reader))?,
        7
    );
    assert!(block_on(sqlx::query("DELETE FROM events").execute(&mut reader)).is_err());
    block_on(reader.close())?;
    block_on(writer.close())?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
