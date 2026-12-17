//! Relay 的 SQLite 数据库、迁移与查询（对照基线 `internal/store`）。
//!
//! 单写连接（`SQLITE_BUSY` 防护）、WAL、`busy_timeout`、外键约束；迁移按文件名
//! 排序后逐条在 `BEGIN IMMEDIATE` 里应用并记入 `schema_migrations`。时间戳由
//! 注入时钟给出，因此过期/一次性语义可以确定性测试。

use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_executor::block_on;
use sqlx::{
    Connection, Row, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteRow},
};

mod audit;
mod devices;
mod grants;
mod refresh;
mod users;

/// 注入式时钟（Unix 毫秒）。
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 存储错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// 行不存在。
    NotFound,
    /// 一次性令牌/工单已过期。
    Expired,
    /// 一次性令牌/工单已被使用。
    Used,
    /// 检测到刷新令牌重放（整个令牌族已吊销）。
    TokenReplay,
    /// 数据库错误。
    Sql(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::Expired => f.write_str("expired"),
            Self::Used => f.write_str("already used"),
            Self::TokenReplay => f.write_str("refresh token replay detected"),
            Self::Sql(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error.to_string())
    }
}

/// 迁移脚本（与基线逐字节一致，随二进制内嵌）。
pub const MIGRATIONS: [(&str, &str); 2] = [
    (
        "0001_init.sql",
        include_str!("../../migrations/0001_init.sql"),
    ),
    (
        "0002_device_push.sql",
        include_str!("../../migrations/0002_device_push.sql"),
    ),
];

/// Relay 账号。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct User {
    /// 用户 id。
    pub id: String,
    /// GitHub 数字 id。
    pub gh_id: i64,
    /// 登录名。
    pub login: String,
    /// 展示名。
    pub display_name: String,
    /// 头像地址。
    pub avatar_url: String,
    /// TOTP 密钥（待确认的也在这里）。
    pub totp_secret: String,
    /// TOTP 是否已启用。
    pub totp_enabled: bool,
    /// 禁用时间（Unix 毫秒）。
    pub disabled_at: Option<i64>,
    /// 创建时间。
    pub created_at: i64,
}

/// 已配对手机/bridge 设备。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// 设备 id。
    pub id: String,
    /// 所属用户。
    pub user_id: String,
    /// `phone` 或 `bridge`。
    pub kind: String,
    /// 名称。
    pub name: String,
    /// 公钥（base64）。
    pub pubkey: String,
    /// 配对状态。
    pub enroll_state: String,
    /// 离线推送端点。
    pub push_endpoint: String,
    /// 推送类型。
    pub push_kind: String,
    /// 创建时间。
    pub created_at: i64,
    /// 最近活跃。
    pub last_seen_at: i64,
    /// 吊销时间。
    pub revoked_at: Option<i64>,
}

/// 手机 ↔ bridge 配对请求。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Enrollment {
    /// 配对 id。
    pub id: String,
    /// bridge 设备 id。
    pub bridge_device_id: String,
    /// 用户短码。
    pub user_code: String,
    /// 轮询令牌。
    pub poll_token: String,
    /// 所属用户。
    pub user_id: String,
    /// 手机设备 id。
    pub phone_device_id: String,
    /// 手机公钥。
    pub phone_pubkey: String,
    /// 过期时间。
    pub expires_at: i64,
    /// 批准时间。
    pub approved_at: Option<i64>,
}

/// 每用户的审计足迹（聚合查询结果）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserActivity {
    /// 用户 id。
    pub user_id: String,
    /// 最近一次审计时间（Unix 毫秒）。
    pub last_seen: i64,
    /// 事件总数。
    pub events: i64,
}

/// 审计活动直方图的一行。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditEventCount {
    /// 事件时间（Unix 毫秒）。
    pub ts: i64,
    /// 事件名。
    pub event: String,
}

/// 审计事件。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditEvent {
    /// 自增 id。
    pub id: i64,
    /// 用户。
    pub user_id: String,
    /// 设备。
    pub device_id: String,
    /// 事件名。
    pub event: String,
    /// 详情。
    pub detail: String,
    /// 来源地址。
    pub ip: String,
    /// 时间戳。
    pub ts: i64,
}

/// RFC 8628 CLI 设备授权记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceCode {
    /// 设备码。
    pub device_code: String,
    /// 用户短码。
    pub user_code: String,
    /// 批准后的用户。
    pub user_id: String,
    /// 轮询间隔（秒）。
    pub interval_s: i64,
    /// 过期时间。
    pub expires_at: i64,
    /// 批准时间。
    pub approved_at: Option<i64>,
}

/// SQLite 存储。
pub struct Store {
    conn: Mutex<Option<SqliteConnection>>,
    available: std::sync::Condvar,
    clock: Clock,
}

// 仅在有界阻塞池中等待唯一连接，SQLx 执行期间不持有互斥锁。
// 归还由 Drop 负责，事务回滚先于下一位调用者的查询进入 SQLite 工作队列。
struct Lease<'a> {
    store: &'a Store,
    conn: Option<SqliteConnection>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        *lock(&self.store.conn) = self.conn.take();
        self.store.available.notify_one();
    }
}

impl Store {
    fn run<T>(
        &self,
        operation: impl AsyncFnOnce(&mut SqliteConnection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let conn = {
            let (mut slot, _) = self
                .available
                .wait_timeout_while(
                    lock(&self.conn),
                    std::time::Duration::from_secs(5),
                    |slot| slot.is_none(),
                )
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.take()
                .ok_or_else(|| StoreError::Sql("SQLite connection busy".into()))?
        };
        let mut lease = Lease {
            store: self,
            conn: Some(conn),
        };
        let connection = lease
            .conn
            .as_mut()
            .ok_or_else(|| StoreError::Sql("missing SQLite connection".into()))?;
        block_on(operation(connection))
    }

    /// 打开（或创建）数据库。
    ///
    /// # Errors
    /// 无法打开或初始化 PRAGMA 时返回错误。
    pub fn open(path: &Path, clock: Clock) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5))
            .statement_cache_capacity(48)
            .journal_mode(SqliteJournalMode::Wal);
        // 同步认证服务运行在有界阻塞池，单连接只创建一个 SQLx SQLite 工作线程。
        let conn = block_on(SqliteConnection::connect_with(&options))?;
        Ok(Self {
            conn: Mutex::new(Some(conn)),
            available: std::sync::Condvar::new(),
            clock,
        })
    }

    /// 应用未执行的迁移（按文件名排序，逐条事务）。
    ///
    /// # Errors
    /// 任意迁移失败时返回错误（该迁移回滚）。
    pub fn migrate(&self) -> Result<(), StoreError> {
        self.run(async |conn| {
        sqlx::query("CREATE TABLE IF NOT EXISTS schema_migrations (version TEXT PRIMARY KEY, applied_at INTEGER NOT NULL)").execute(&mut *conn).await?;
        for (name, body) in MIGRATIONS {
            let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
            let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations WHERE version = ?1")
                    .bind(name)
                    .fetch_one(&mut *tx).await?;
            if applied == 0 {
                sqlx::raw_sql(body).execute(&mut *tx).await?;
                sqlx::query(
                        "INSERT INTO schema_migrations(version, applied_at) VALUES(?1, ?2)",
                    )
                    .bind(name)
                    .bind(self.now())
                    .execute(&mut *tx).await?;
            }
            tx.commit().await?;
        }
        Ok(())
        })
    }

    /// 当前时间（注入时钟，Unix 毫秒）。
    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    /// 当前时间（注入时钟）。
    fn now(&self) -> i64 {
        (self.clock)()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn nullable_text(row: &SqliteRow, index: usize) -> sqlx::Result<String> {
    Ok(row.try_get::<Option<String>, _>(index)?.unwrap_or_default())
}

fn nullable_int(row: &SqliteRow, index: usize) -> sqlx::Result<Option<i64>> {
    row.try_get::<Option<i64>, _>(index)
}
