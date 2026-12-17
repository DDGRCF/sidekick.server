//! 在临时目录创建或更新合成的历史数据库。
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
pub fn apply(path: impl AsRef<std::path::Path>, sql: &'static str) -> sqlx::Result<()> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    futures_executor::block_on(async {
        let mut conn = SqliteConnection::connect_with(&options).await?;
        sqlx::raw_sql(sql).execute(&mut conn).await?;
        conn.close().await
    })
}
