//! Relay 的 SQLite 数据库、迁移与查询（对照基线 `internal/store`）。
//!
//! 单写连接（`SQLITE_BUSY` 防护）、WAL、`busy_timeout`、外键约束；迁移按文件名
//! 排序后逐条在 `BEGIN IMMEDIATE` 里应用并记入 `schema_migrations`。时间戳由
//! 注入时钟给出，因此过期/一次性语义可以确定性测试。

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Row, params};

mod queries;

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

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error.to_string())
    }
}

fn sql<T>(value: rusqlite::Result<T>) -> Result<T, StoreError> {
    value.map_err(StoreError::from)
}

/// 只关心「写入成功」的辅助（`execute` 的受影响行数被丢弃）。
fn exec<T>(value: rusqlite::Result<T>) -> Result<(), StoreError> {
    value.map(|_| ()).map_err(StoreError::from)
}

/// 迁移脚本（与基线逐字节一致，随二进制内嵌）。
pub const MIGRATIONS: [(&str, &str); 2] = [
    (
        "0001_init.sql",
        include_str!("../../fixtures/migrations/0001_init.sql"),
    ),
    (
        "0002_device_push.sql",
        include_str!("../../fixtures/migrations/0002_device_push.sql"),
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
    conn: Mutex<rusqlite::Connection>,
    clock: Clock,
}

impl Store {
    /// 打开（或创建）数据库。
    ///
    /// # Errors
    /// 无法打开或初始化 PRAGMA 时返回错误。
    pub fn open(path: &Path, clock: Clock) -> Result<Self, StoreError> {
        let conn = if path.as_os_str() == ":memory:" {
            rusqlite::Connection::open_in_memory()
        } else {
            rusqlite::Connection::open(path)
        }
        .map_err(StoreError::from)?;
        // WAL + busy_timeout + 外键（与基线 PRAGMA 一致）。
        conn.busy_timeout(std::time::Duration::from_millis(5000))
            .map_err(StoreError::from)?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "foreign_keys", "ON");
        Ok(Self {
            conn: Mutex::new(conn),
            clock,
        })
    }

    /// 应用未执行的迁移（按文件名排序，逐条事务）。
    ///
    /// # Errors
    /// 任意迁移失败时返回错误（该迁移回滚）。
    pub fn migrate(&self) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        sql(conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version TEXT PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );",
        ))?;
        for (name, body) in MIGRATIONS {
            let applied: i64 = sql(conn.query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
                params![name],
                |row| row.get(0),
            ))?;
            if applied > 0 {
                continue;
            }
            let now = (self.clock)();
            sql(conn.execute_batch("BEGIN IMMEDIATE"))?;
            if let Err(error) = conn.execute_batch(body) {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(StoreError::from(error));
            }
            let recorded = conn.execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES(?1, ?2)",
                params![name, now],
            );
            if let Err(error) = recorded {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(StoreError::from(error));
            }
            sql(conn.execute_batch("COMMIT"))?;
        }
        Ok(())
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

fn nullable_text(row: &Row<'_>, index: usize) -> rusqlite::Result<String> {
    Ok(row.get::<_, Option<String>>(index)?.unwrap_or_default())
}

fn nullable_int(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
    row.get::<_, Option<i64>>(index)
}
