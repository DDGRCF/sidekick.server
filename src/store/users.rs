//! 用户和 MFA 凭据。
use super::{Store, StoreError, User, nullable_int, nullable_text};
use sqlx::{Connection, Row, sqlite::SqliteRow};
macro_rules! select_user { ($clause:literal)=>{concat!("SELECT id, gh_id, login, display_name, avatar_url, totp_secret, totp_enabled, disabled_at, created_at FROM users ",$clause)}; }

fn scan_user(row: SqliteRow) -> sqlx::Result<User> {
    Ok(User {
        id: row.try_get(0)?,
        gh_id: row.try_get(1)?,
        login: row.try_get(2)?,
        display_name: row.try_get::<Option<String>, _>(3)?.unwrap_or_default(),
        avatar_url: row.try_get::<Option<String>, _>(4)?.unwrap_or_default(),
        totp_secret: nullable_text(&row, 5)?,
        totp_enabled: row.try_get::<i64, _>(6)? != 0,
        disabled_at: nullable_int(&row, 7)?,
        created_at: row.try_get(8)?,
    })
}

impl Store {
    /// 按 `gh_id` 创建或更新用户。
    ///
    /// # Errors
    /// 写入或回读失败时返回错误。
    pub fn upsert_github_user(
        &self,
        id: &str,
        gh_id: i64,
        login: &str,
        display_name: &str,
        avatar_url: &str,
    ) -> Result<User, StoreError> {
        self.run(async |conn| {
            sqlx::query(
                "INSERT INTO users (id, gh_id, login, display_name, avatar_url, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(gh_id) DO UPDATE SET
                 login = excluded.login,
                 display_name = excluded.display_name,
                 avatar_url = excluded.avatar_url",
            )
            .bind(id)
            .bind(gh_id)
            .bind(login)
            .bind(display_name)
            .bind(avatar_url)
            .bind(self.now())
            .execute(&mut *conn)
            .await?;
            sqlx::query(select_user!("WHERE gh_id = ?1"))
                .bind(gh_id)
                .try_map(scan_user)
                .fetch_optional(&mut *conn)
                .await?
                .ok_or(StoreError::NotFound)
        })
    }

    /// 按 id 取用户。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_user_by_id(&self, id: &str) -> Result<User, StoreError> {
        self.run(async |conn| {
            let query = select_user!("WHERE id = ?1");
            sqlx::query(query)
                .bind(id)
                .try_map(scan_user)
                .fetch_optional(&mut *conn)
                .await?
                .ok_or(StoreError::NotFound)
        })
    }

    /// 按 GitHub id 取用户。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_user_by_gh_id(&self, gh_id: i64) -> Result<User, StoreError> {
        self.run(async |conn| {
            let query = select_user!("WHERE gh_id = ?1");
            sqlx::query(query)
                .bind(gh_id)
                .try_map(scan_user)
                .fetch_optional(&mut *conn)
                .await?
                .ok_or(StoreError::NotFound)
        })
    }

    /// 列出全部用户（按创建时间升序）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_users(&self) -> Result<Vec<User>, StoreError> {
        self.run(async |conn| {
            let query = select_user!("ORDER BY created_at ASC");
            Ok(sqlx::query(query)
                .try_map(scan_user)
                .fetch_all(&mut *conn)
                .await?)
        })
    }

    /// 启用/禁用账号。
    ///
    /// # Errors
    /// 用户不存在返回 `NotFound`。
    pub fn set_user_disabled(&self, user_id: &str, disabled: bool) -> Result<(), StoreError> {
        self.run(async |conn| {
            let value = if disabled { Some(self.now()) } else { None };
            let changed = sqlx::query("UPDATE users SET disabled_at = ?1 WHERE id = ?2")
                .bind(value)
                .bind(user_id)
                .execute(&mut *conn)
                .await?
                .rows_affected();
            if changed == 0 {
                return Err(StoreError::NotFound);
            }
            Ok(())
        })
    }

    /// 保存待确认的 TOTP 密钥（不改启用位）。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`；已启用返回 `Used`。
    pub fn set_user_totp_secret(&self, user_id: &str, secret: &str) -> Result<(), StoreError> {
        self.run(async |conn| {
            let changed = sqlx::query(
                "UPDATE users SET totp_secret = ?1, totp_enabled = 0
                WHERE id = ?2 AND totp_enabled = 0",
            )
            .bind(secret)
            .bind(user_id)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 0 {
                let exists = sqlx::query_scalar::<_, i64>("SELECT 1 FROM users WHERE id = ?1")
                    .bind(user_id)
                    .fetch_optional(&mut *conn)
                    .await?
                    .is_some();
                return Err(if exists {
                    StoreError::Used
                } else {
                    StoreError::NotFound
                });
            }
            Ok(())
        })
    }

    /// 启用 TOTP 并原子替换恢复码哈希。
    ///
    /// # Errors
    /// 用户不存在或事务失败时返回错误。
    pub fn enable_user_totp(
        &self,
        user_id: &str,
        recovery_hashes: &[String],
    ) -> Result<(), StoreError> {
        self.run(async |conn| {
            let mut transaction = conn.begin_with("BEGIN IMMEDIATE").await?;
            let changed = sqlx::query("UPDATE users SET totp_enabled = 1 WHERE id = ?1")
                .bind(user_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected();
            if changed == 0 {
                return Err(StoreError::NotFound);
            }
            sqlx::query("DELETE FROM recovery_codes WHERE user_id = ?1")
                .bind(user_id)
                .execute(&mut *transaction)
                .await?;
            for hash in recovery_hashes {
                sqlx::query("INSERT INTO recovery_codes(user_id, code_hash) VALUES(?1, ?2)")
                    .bind(user_id)
                    .bind(hash)
                    .execute(&mut *transaction)
                    .await?;
            }
            transaction.commit().await?;
            Ok(())
        })
    }

    /// 列出未使用的恢复码哈希。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_unused_recovery_hashes(&self, user_id: &str) -> Result<Vec<String>, StoreError> {
        self.run(async |conn| {
            Ok(sqlx::query_scalar(
                "SELECT code_hash FROM recovery_codes WHERE user_id = ?1 AND used_at IS NULL",
            )
            .bind(user_id)
            .fetch_all(&mut *conn)
            .await?)
        })
    }

    /// 标记某个恢复码已使用。
    ///
    /// # Errors
    /// 已使用或不存在返回 `Used`。
    pub fn mark_recovery_code_used(
        &self,
        user_id: &str,
        code_hash: &str,
    ) -> Result<(), StoreError> {
        self.run(async |conn| {
            let changed = sqlx::query(
                "UPDATE recovery_codes SET used_at = ?1
             WHERE user_id = ?2 AND code_hash = ?3 AND used_at IS NULL",
            )
            .bind(self.now())
            .bind(user_id)
            .bind(code_hash)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 0 {
                return Err(StoreError::Used);
            }
            Ok(())
        })
    }
}
