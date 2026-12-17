//! 审计和活动计数。
use super::{AuditEvent, Store, StoreError};
use sqlx::{Row, sqlite::SqliteRow};

impl Store {
    /// 追加审计事件。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn add_audit_event(
        &self,
        user_id: &str,
        device_id: &str,
        event: &str,
        detail: &str,
        ip: &str,
    ) -> Result<(), StoreError> {
        self.run(async |conn| {
            sqlx::query(
                "INSERT INTO audit_events(user_id, device_id, event, detail, ip, ts)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(if user_id.is_empty() {
                None
            } else {
                Some(user_id)
            })
            .bind(if device_id.is_empty() {
                None
            } else {
                Some(device_id)
            })
            .bind(event)
            .bind(detail)
            .bind(ip)
            .bind(self.now())
            .execute(&mut *conn)
            .await
            .map(|_| ())
            .map_err(StoreError::from)
        })
    }
    /// 按用户聚合审计事件（最近时间与总数）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn user_activity_by_user(
        &self,
    ) -> Result<std::collections::BTreeMap<String, crate::store::UserActivity>, StoreError> {
        self.run(async |conn| {
            let rows = sqlx::query(
                "SELECT user_id, MAX(ts) AS last_seen, COUNT(*) AS events
             FROM audit_events WHERE user_id IS NOT NULL GROUP BY user_id",
            )
            .try_map(|row: SqliteRow| {
                Ok(crate::store::UserActivity {
                    user_id: row.try_get(0)?,
                    last_seen: row.try_get(1)?,
                    events: row.try_get(2)?,
                })
            })
            .fetch_all(&mut *conn)
            .await?;
            let mut out = std::collections::BTreeMap::new();
            for row in rows {
                let activity = row;
                out.insert(activity.user_id.clone(), activity);
            }
            Ok(out)
        })
    }

    /// 自 `from_ms` 起的 `(ts, event)` 对（按时间升序、最多 `limit` 行）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn audit_event_counts_since(
        &self,
        from_ms: i64,
        limit: i64,
    ) -> Result<Vec<crate::store::AuditEventCount>, StoreError> {
        let limit = if limit <= 0 || limit > 20_000 {
            20_000
        } else {
            limit
        };
        self.run(async |conn| {
            let rows = sqlx::query(
                "SELECT ts, event FROM audit_events WHERE ts >= ?1 ORDER BY ts ASC LIMIT ?2",
            )
            .bind(from_ms)
            .bind(limit)
            .try_map(|row: SqliteRow| {
                Ok(crate::store::AuditEventCount {
                    ts: row.try_get(0)?,
                    event: row.try_get(1)?,
                })
            })
            .fetch_all(&mut *conn)
            .await?;
            Ok(rows)
        })
    }

    /// 分页读取审计事件（新到旧）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_audit_events(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AuditEvent>, StoreError> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit };
        let offset = offset.max(0);
        self.run(async |conn| {
            let rows = sqlx::query(
                "SELECT id, COALESCE(user_id, ''), COALESCE(device_id, ''), event, detail, ip, ts
             FROM audit_events ORDER BY id DESC LIMIT ?1 OFFSET ?2",
            )
            .bind(limit)
            .bind(offset)
            .try_map(|row: SqliteRow| {
                Ok(AuditEvent {
                    id: row.try_get(0)?,
                    user_id: row.try_get(1)?,
                    device_id: row.try_get(2)?,
                    event: row.try_get(3)?,
                    detail: row.try_get::<Option<String>, _>(4)?.unwrap_or_default(),
                    ip: row.try_get::<Option<String>, _>(5)?.unwrap_or_default(),
                    ts: row.try_get(6)?,
                })
            })
            .fetch_all(&mut *conn)
            .await?;
            Ok(rows)
        })
    }
}
