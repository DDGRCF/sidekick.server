//! `Store` 的全部查询（对照基线 `store.go` 的方法体）。

use rusqlite::{OptionalExtension, params};

use crate::store::{
    AuditEvent, Device, DeviceCode, Enrollment, Store, StoreError, User, exec, lock, nullable_int,
    nullable_text, sql,
};

/// 刷新令牌行（user_id, family_id, device_id, expires_at, revoked_at）。
type RefreshRow = (String, String, Option<String>, i64, Option<i64>);

const USER_COLUMNS: &str = "id, gh_id, login, display_name, avatar_url, totp_secret, totp_enabled, disabled_at, created_at";
const DEVICE_COLUMNS: &str = "id, user_id, kind, name, pubkey, enroll_state, push_endpoint, push_kind, created_at, last_seen_at, revoked_at";

fn scan_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        gh_id: row.get(1)?,
        login: row.get(2)?,
        display_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        avatar_url: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        totp_secret: nullable_text(row, 5)?,
        totp_enabled: row.get::<_, i64>(6)? != 0,
        disabled_at: nullable_int(row, 7)?,
        created_at: row.get(8)?,
    })
}

fn scan_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        id: row.get(0)?,
        user_id: nullable_text(row, 1)?,
        kind: row.get(2)?,
        name: row.get(3)?,
        pubkey: row.get(4)?,
        enroll_state: row.get(5)?,
        push_endpoint: nullable_text(row, 6)?,
        push_kind: nullable_text(row, 7)?,
        created_at: row.get(8)?,
        last_seen_at: row.get(9)?,
        revoked_at: nullable_int(row, 10)?,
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
        let conn = lock(&self.conn);
        sql(conn.execute(
            "INSERT INTO users (id, gh_id, login, display_name, avatar_url, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(gh_id) DO UPDATE SET
                 login = excluded.login,
                 display_name = excluded.display_name,
                 avatar_url = excluded.avatar_url",
            params![id, gh_id, login, display_name, avatar_url, self.now()],
        ))?;
        drop(conn);
        self.get_user_by_gh_id(gh_id)
    }

    /// 按 id 取用户。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_user_by_id(&self, id: &str) -> Result<User, StoreError> {
        let conn = lock(&self.conn);
        let query = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1");
        conn.query_row(&query, params![id], scan_user)
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 按 GitHub id 取用户。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_user_by_gh_id(&self, gh_id: i64) -> Result<User, StoreError> {
        let conn = lock(&self.conn);
        let query = format!("SELECT {USER_COLUMNS} FROM users WHERE gh_id = ?1");
        conn.query_row(&query, params![gh_id], scan_user)
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 列出全部用户（按创建时间升序）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_users(&self) -> Result<Vec<User>, StoreError> {
        let conn = lock(&self.conn);
        let query = format!("SELECT {USER_COLUMNS} FROM users ORDER BY created_at ASC");
        let mut statement = sql(conn.prepare(&query))?;
        let rows = sql(statement.query_map([], scan_user))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql(row)?);
        }
        Ok(out)
    }

    /// 启用/禁用账号。
    ///
    /// # Errors
    /// 用户不存在返回 `NotFound`。
    pub fn set_user_disabled(&self, user_id: &str, disabled: bool) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let value = if disabled { Some(self.now()) } else { None };
        let changed = sql(conn.execute(
            "UPDATE users SET disabled_at = ?1 WHERE id = ?2",
            params![value, user_id],
        ))?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 保存待确认的 TOTP 密钥（不改启用位）。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`；已启用返回 `Used`。
    pub fn set_user_totp_secret(&self, user_id: &str, secret: &str) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let changed = sql(conn.execute(
            "UPDATE users SET totp_secret = ?1, totp_enabled = 0 WHERE id = ?2 AND totp_enabled = 0",
            params![secret, user_id],
        ))?;
        if changed == 0 {
            drop(conn);
            return match self.get_user_by_id(user_id) {
                Ok(_) => Err(StoreError::Used),
                Err(error) => Err(error),
            };
        }
        Ok(())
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
        let mut conn = lock(&self.conn);
        let transaction = sql(conn.transaction())?;
        let changed = sql(transaction.execute(
            "UPDATE users SET totp_enabled = 1 WHERE id = ?1",
            params![user_id],
        ))?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        sql(transaction.execute(
            "DELETE FROM recovery_codes WHERE user_id = ?1",
            params![user_id],
        ))?;
        for hash in recovery_hashes {
            sql(transaction.execute(
                "INSERT INTO recovery_codes(user_id, code_hash) VALUES(?1, ?2)",
                params![user_id, hash],
            ))?;
        }
        sql(transaction.commit())
    }

    /// 列出未使用的恢复码哈希。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_unused_recovery_hashes(&self, user_id: &str) -> Result<Vec<String>, StoreError> {
        let conn = lock(&self.conn);
        let mut statement = sql(conn.prepare(
            "SELECT code_hash FROM recovery_codes WHERE user_id = ?1 AND used_at IS NULL",
        ))?;
        let rows = sql(statement.query_map(params![user_id], |row| row.get::<_, String>(0)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql(row)?);
        }
        Ok(out)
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
        let conn = lock(&self.conn);
        let changed = sql(conn.execute(
            "UPDATE recovery_codes SET used_at = ?1
             WHERE user_id = ?2 AND code_hash = ?3 AND used_at IS NULL",
            params![self.now(), user_id, code_hash],
        ))?;
        if changed == 0 {
            return Err(StoreError::Used);
        }
        Ok(())
    }

    /// 保存一次性 OAuth state。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_oauth_state(
        &self,
        state: &str,
        redirect_uri: &str,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        exec(conn.execute(
            "INSERT INTO oauth_states(state, redirect_uri, expires_at) VALUES(?1, ?2, ?3)",
            params![state, redirect_uri, expires_at],
        ))
    }

    /// 校验并消费 OAuth state，返回 redirect_uri。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回 `NotFound`/`Used`/`Expired`。
    pub fn consume_oauth_state(&self, state: &str) -> Result<String, StoreError> {
        let conn = lock(&self.conn);
        let row: Option<(String, i64, Option<i64>)> = conn
            .query_row(
                "SELECT redirect_uri, expires_at, used_at FROM oauth_states WHERE state = ?1",
                params![state],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (redirect_uri, expires_at, used_at) = row.ok_or(StoreError::NotFound)?;
        if used_at.is_some() {
            return Err(StoreError::Used);
        }
        if self.now() > expires_at {
            return Err(StoreError::Expired);
        }
        let changed = sql(conn.execute(
            "UPDATE oauth_states SET used_at = ?1 WHERE state = ?2 AND used_at IS NULL",
            params![self.now(), state],
        ))?;
        if changed == 0 {
            return Err(StoreError::Used);
        }
        Ok(redirect_uri)
    }

    /// 保存一次性授权码。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_auth_code(
        &self,
        code: &str,
        user_id: &str,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        exec(conn.execute(
            "INSERT INTO auth_codes(code, user_id, expires_at) VALUES(?1, ?2, ?3)",
            params![code, user_id, expires_at],
        ))
    }

    /// 校验并消费授权码，返回 user_id。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn consume_auth_code(&self, code: &str) -> Result<String, StoreError> {
        self.consume_one_time("auth_codes", "code", code, true)
    }

    /// 创建 MFA 工单。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_mfa_ticket(
        &self,
        ticket: &str,
        user_id: &str,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        exec(conn.execute(
            "INSERT INTO mfa_tickets(ticket, user_id, expires_at) VALUES(?1, ?2, ?3)",
            params![ticket, user_id, expires_at],
        ))
    }

    /// 读取有效且未使用的 MFA 工单（不消费）。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn get_mfa_ticket(&self, ticket: &str) -> Result<String, StoreError> {
        self.peek_one_time("mfa_tickets", "ticket", ticket, true)
    }

    /// 消费 MFA 工单并返回 user_id。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn consume_mfa_ticket(&self, ticket: &str) -> Result<String, StoreError> {
        self.consume_one_time("mfa_tickets", "ticket", ticket, true)
    }

    /// 一次性表通用消费：返回 user_id。
    fn consume_one_time(
        &self,
        table: &str,
        key_column: &str,
        value: &str,
        has_user: bool,
    ) -> Result<String, StoreError> {
        let owner = self.peek_one_time(table, key_column, value, has_user)?;
        let conn = lock(&self.conn);
        let query =
            format!("UPDATE {table} SET used_at = ?1 WHERE {key_column} = ?2 AND used_at IS NULL");
        let changed = sql(conn.execute(&query, params![self.now(), value]))?;
        if changed == 0 {
            return Err(StoreError::Used);
        }
        Ok(owner)
    }

    /// 一次性表通用读取：返回 user_id。
    fn peek_one_time(
        &self,
        table: &str,
        key_column: &str,
        value: &str,
        _has_user: bool,
    ) -> Result<String, StoreError> {
        let conn = lock(&self.conn);
        let query =
            format!("SELECT user_id, expires_at, used_at FROM {table} WHERE {key_column} = ?1");
        let row: Option<(String, i64, Option<i64>)> = conn
            .query_row(&query, params![value], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let (user_id, expires_at, used_at) = row.ok_or(StoreError::NotFound)?;
        if used_at.is_some() {
            return Err(StoreError::Used);
        }
        if self.now() > expires_at {
            return Err(StoreError::Expired);
        }
        Ok(user_id)
    }

    /// 创建 RFC 8628 CLI 设备码。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_device_code(
        &self,
        device_code: &str,
        user_code: &str,
        interval_s: i64,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        exec(conn.execute(
            "INSERT INTO device_codes(device_code, user_code, interval_s, expires_at)
             VALUES(?1, ?2, ?3, ?4)",
            params![device_code, user_code, interval_s, expires_at],
        ))
    }

    /// 按设备码读取记录。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_device_code(&self, device_code: &str) -> Result<DeviceCode, StoreError> {
        let conn = lock(&self.conn);
        conn.query_row(
            "SELECT device_code, user_code, user_id, interval_s, expires_at, approved_at
             FROM device_codes WHERE device_code = ?1",
            params![device_code],
            |row| {
                Ok(DeviceCode {
                    device_code: row.get(0)?,
                    user_code: row.get(1)?,
                    user_id: nullable_text(row, 2)?,
                    interval_s: row.get(3)?,
                    expires_at: row.get(4)?,
                    approved_at: nullable_int(row, 5)?,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    /// 批准设备码。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn approve_device_code(&self, user_code: &str, user_id: &str) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let row: Option<(i64, Option<i64>)> = conn
            .query_row(
                "SELECT expires_at, approved_at FROM device_codes WHERE user_code = ?1",
                params![user_code],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (expires_at, approved_at) = row.ok_or(StoreError::NotFound)?;
        if approved_at.is_some() {
            return Err(StoreError::Used);
        }
        if self.now() > expires_at {
            return Err(StoreError::Expired);
        }
        let changed = sql(conn.execute(
            "UPDATE device_codes SET user_id = ?1, approved_at = ?2
             WHERE user_code = ?3 AND approved_at IS NULL",
            params![user_id, self.now(), user_code],
        ))?;
        if changed == 0 {
            return Err(StoreError::Used);
        }
        Ok(())
    }

    /// 消费已批准的设备码（签发令牌后调用）。
    ///
    /// # Errors
    /// 不存在/过期返回对应错误；已用返回 `Used`。
    pub fn consume_approved_device_code(
        &self,
        device_code: &str,
    ) -> Result<DeviceCode, StoreError> {
        let record = self.get_device_code(device_code)?;
        if self.now() > record.expires_at {
            return Err(StoreError::Expired);
        }
        if record.approved_at.is_none() || record.user_id.is_empty() {
            return Ok(record);
        }
        let conn = lock(&self.conn);
        let changed = sql(conn.execute(
            "DELETE FROM device_codes WHERE device_code = ?1 AND approved_at IS NOT NULL",
            params![device_code],
        ))?;
        if changed == 0 {
            return Err(StoreError::Used);
        }
        Ok(record)
    }

    /// 在同一令牌族里插入刷新令牌。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_refresh_token(
        &self,
        id: &str,
        user_id: &str,
        family_id: &str,
        token_hash: &str,
        device_id: &str,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let device = if device_id.is_empty() {
            None
        } else {
            Some(device_id)
        };
        exec(conn.execute(
            "INSERT INTO refresh_tokens(id, user_id, family_id, token_hash, device_id, expires_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, user_id, family_id, token_hash, device, expires_at],
        ))
    }

    /// 轮换刷新令牌：吊销旧令牌并在同族插入新令牌。
    ///
    /// 旧令牌已被吊销时**吊销整个令牌族**并返回 `TokenReplay`。
    ///
    /// # Errors
    /// 不存在/过期/重放分别返回对应错误。
    pub fn rotate_refresh_token(
        &self,
        old_hash: &str,
        new_id: &str,
        new_hash: &str,
        new_expires_at: i64,
    ) -> Result<(String, String, String), StoreError> {
        let mut conn = lock(&self.conn);
        let transaction = sql(conn.transaction())?;
        let row: Option<RefreshRow> = transaction
            .query_row(
                "SELECT user_id, family_id, device_id, expires_at, revoked_at
                 FROM refresh_tokens WHERE token_hash = ?1",
                params![old_hash],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let (user_id, family_id, device_id, expires_at, revoked_at) =
            row.ok_or(StoreError::NotFound)?;
        let now = self.now();
        if revoked_at.is_some() {
            // 重放：吊销整个族并提交吊销结果。
            sql(transaction.execute(
                "UPDATE refresh_tokens SET revoked_at = COALESCE(revoked_at, ?1) WHERE family_id = ?2",
                params![now, family_id],
            ))?;
            sql(transaction.commit())?;
            return Err(StoreError::TokenReplay);
        }
        if now > expires_at {
            return Err(StoreError::Expired);
        }
        sql(transaction.execute(
            "UPDATE refresh_tokens SET revoked_at = ?1 WHERE token_hash = ?2",
            params![now, old_hash],
        ))?;
        sql(transaction.execute(
            "INSERT INTO refresh_tokens(id, user_id, family_id, token_hash, device_id, expires_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                new_id,
                user_id,
                family_id,
                new_hash,
                device_id,
                new_expires_at
            ],
        ))?;
        sql(transaction.commit())?;
        Ok((user_id, device_id.unwrap_or_default(), family_id))
    }

    /// 吊销令牌族（按其中一个令牌哈希定位）。
    ///
    /// # Errors
    /// 查询或写入失败时返回错误。
    pub fn revoke_refresh_family_by_token_hash(&self, token_hash: &str) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let family: Option<String> = conn
            .query_row(
                "SELECT family_id FROM refresh_tokens WHERE token_hash = ?1",
                params![token_hash],
                |row| row.get(0),
            )
            .optional()?;
        let Some(family_id) = family else {
            return Ok(());
        };
        exec(conn.execute(
            "UPDATE refresh_tokens SET revoked_at = COALESCE(revoked_at, ?1) WHERE family_id = ?2",
            params![self.now(), family_id],
        ))
    }

    /// 注册设备。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_device(&self, device: Device) -> Result<Device, StoreError> {
        let now = self.now();
        let mut device = device;
        if device.created_at == 0 {
            device.created_at = now;
        }
        if device.last_seen_at == 0 {
            device.last_seen_at = now;
        }
        if device.enroll_state.is_empty() {
            device.enroll_state = "registered".to_owned();
        }
        let conn = lock(&self.conn);
        sql(conn.execute(
            "INSERT INTO devices(id, user_id, kind, name, pubkey, enroll_state, created_at, last_seen_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                device.id,
                device.user_id,
                device.kind,
                device.name,
                device.pubkey,
                device.enroll_state,
                device.created_at,
                device.last_seen_at,
            ],
        ))?;
        Ok(device)
    }

    /// 按 id 取设备。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_device(&self, id: &str) -> Result<Device, StoreError> {
        let conn = lock(&self.conn);
        let query = format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE id = ?1");
        conn.query_row(&query, params![id], scan_device)
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 列出用户未吊销的设备（按创建时间倒序）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_devices_by_user(&self, user_id: &str) -> Result<Vec<Device>, StoreError> {
        self.list_devices(
            "user_id = ?1 AND revoked_at IS NULL ORDER BY created_at DESC",
            user_id,
        )
    }

    /// 设置离线推送端点（仅手机设备）。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn set_device_push(
        &self,
        user_id: &str,
        device_id: &str,
        endpoint: &str,
        kind: &str,
    ) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let changed = sql(conn.execute(
            "UPDATE devices SET push_endpoint = ?1, push_kind = ?2
             WHERE id = ?3 AND user_id = ?4 AND kind = 'phone' AND revoked_at IS NULL",
            params![endpoint, kind, device_id, user_id],
        ))?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 清除离线推送端点。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn clear_device_push(&self, user_id: &str, device_id: &str) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let changed = sql(conn.execute(
            "UPDATE devices SET push_endpoint = '', push_kind = ''
             WHERE id = ?1 AND user_id = ?2 AND revoked_at IS NULL",
            params![device_id, user_id],
        ))?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 列出配置了推送的手机设备。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_push_targets_for_user(&self, user_id: &str) -> Result<Vec<Device>, StoreError> {
        self.list_devices(
            "user_id = ?1 AND kind = 'phone' AND revoked_at IS NULL AND push_endpoint != ''",
            user_id,
        )
    }

    /// 更新设备最近活跃时间。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn touch_device(&self, id: &str) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        exec(conn.execute(
            "UPDATE devices SET last_seen_at = ?1 WHERE id = ?2",
            params![self.now(), id],
        ))
    }

    /// 吊销设备。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn revoke_device(&self, user_id: &str, device_id: &str) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        let changed = sql(conn.execute(
            "UPDATE devices SET revoked_at = COALESCE(revoked_at, ?1) WHERE id = ?2 AND user_id = ?3",
            params![self.now(), device_id, user_id],
        ))?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    fn list_devices(&self, condition: &str, user_id: &str) -> Result<Vec<Device>, StoreError> {
        let conn = lock(&self.conn);
        let query = format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE {condition}");
        let mut statement = sql(conn.prepare(&query))?;
        let rows = sql(statement.query_map(params![user_id], scan_device))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql(row)?);
        }
        Ok(out)
    }

    /// 创建待配对请求。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_enrollment(&self, enrollment: Enrollment) -> Result<(), StoreError> {
        let conn = lock(&self.conn);
        exec(conn.execute(
            "INSERT INTO enrollments(id, bridge_device_id, user_code, poll_token, user_id, expires_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                enrollment.id,
                enrollment.bridge_device_id,
                enrollment.user_code,
                enrollment.poll_token,
                if enrollment.user_id.is_empty() {
                    None
                } else {
                    Some(enrollment.user_id)
                },
                enrollment.expires_at,
            ],
        ))
    }

    /// 按轮询令牌取配对请求。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_enrollment_by_poll_token(&self, poll_token: &str) -> Result<Enrollment, StoreError> {
        let conn = lock(&self.conn);
        conn.query_row(
            "SELECT id, bridge_device_id, user_code, poll_token, user_id, phone_device_id,
                    phone_pubkey, expires_at, approved_at
             FROM enrollments WHERE poll_token = ?1",
            params![poll_token],
            scan_enrollment,
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    /// 批准配对请求（按 id 或用户短码定位）。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn approve_enrollment(
        &self,
        enroll_id: &str,
        user_code: &str,
        user_id: &str,
        phone: &Device,
    ) -> Result<Enrollment, StoreError> {
        let mut conn = lock(&self.conn);
        let transaction = sql(conn.transaction())?;
        let (query, argument) = if !enroll_id.is_empty() {
            (
                "SELECT id, bridge_device_id, user_code, poll_token, user_id, phone_device_id,
                        phone_pubkey, expires_at, approved_at
                 FROM enrollments WHERE id = ?1",
                enroll_id,
            )
        } else {
            (
                "SELECT id, bridge_device_id, user_code, poll_token, user_id, phone_device_id,
                        phone_pubkey, expires_at, approved_at
                 FROM enrollments WHERE user_code = ?1",
                user_code,
            )
        };
        let existing: Option<Enrollment> = transaction
            .query_row(query, params![argument], scan_enrollment)
            .optional()?;
        let mut enrollment = existing.ok_or(StoreError::NotFound)?;
        if enrollment.approved_at.is_some() {
            return Err(StoreError::Used);
        }
        if self.now() > enrollment.expires_at {
            return Err(StoreError::Expired);
        }
        if !enrollment.user_id.is_empty() && enrollment.user_id != user_id {
            return Err(StoreError::NotFound);
        }
        let now = self.now();
        sql(transaction.execute(
            "UPDATE enrollments
             SET user_id = ?1, phone_device_id = ?2, phone_pubkey = ?3, approved_at = ?4
             WHERE id = ?5 AND approved_at IS NULL",
            params![user_id, phone.id, phone.pubkey, now, enrollment.id],
        ))?;
        sql(transaction.execute(
            "UPDATE devices SET enroll_state = 'paired' WHERE id IN (?1, ?2)",
            params![enrollment.bridge_device_id, phone.id],
        ))?;
        sql(transaction.commit())?;
        enrollment.user_id = user_id.to_owned();
        enrollment.phone_device_id = phone.id.clone();
        enrollment.phone_pubkey = phone.pubkey.clone();
        enrollment.approved_at = Some(now);
        Ok(enrollment)
    }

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
        let conn = lock(&self.conn);
        exec(conn.execute(
            "INSERT INTO audit_events(user_id, device_id, event, detail, ip, ts)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                if user_id.is_empty() {
                    None
                } else {
                    Some(user_id)
                },
                if device_id.is_empty() {
                    None
                } else {
                    Some(device_id)
                },
                event,
                detail,
                ip,
                self.now(),
            ],
        ))
    }
    /// 按用户聚合审计事件（最近时间与总数）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn user_activity_by_user(
        &self,
    ) -> Result<std::collections::BTreeMap<String, crate::store::UserActivity>, StoreError> {
        let conn = lock(&self.conn);
        let mut statement = sql(conn.prepare(
            "SELECT user_id, MAX(ts) AS last_seen, COUNT(*) AS events
             FROM audit_events WHERE user_id IS NOT NULL GROUP BY user_id",
        ))?;
        let rows = sql(statement.query_map([], |row| {
            Ok(crate::store::UserActivity {
                user_id: row.get(0)?,
                last_seen: row.get(1)?,
                events: row.get(2)?,
            })
        }))?;
        let mut out = std::collections::BTreeMap::new();
        for row in rows {
            let activity = sql(row)?;
            out.insert(activity.user_id.clone(), activity);
        }
        Ok(out)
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
        let conn = lock(&self.conn);
        let mut statement = sql(conn.prepare(
            "SELECT ts, event FROM audit_events WHERE ts >= ?1 ORDER BY ts ASC LIMIT ?2",
        ))?;
        let rows = sql(statement.query_map(params![from_ms, limit], |row| {
            Ok(crate::store::AuditEventCount {
                ts: row.get(0)?,
                event: row.get(1)?,
            })
        }))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql(row)?);
        }
        Ok(out)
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
        let conn = lock(&self.conn);
        let mut statement = sql(conn.prepare(
            "SELECT id, COALESCE(user_id, ''), COALESCE(device_id, ''), event, detail, ip, ts
             FROM audit_events ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        ))?;
        let rows = sql(statement.query_map(params![limit, offset], |row| {
            Ok(AuditEvent {
                id: row.get(0)?,
                user_id: row.get(1)?,
                device_id: row.get(2)?,
                event: row.get(3)?,
                detail: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ip: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                ts: row.get(6)?,
            })
        }))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql(row)?);
        }
        Ok(out)
    }
}

fn scan_enrollment(row: &rusqlite::Row<'_>) -> rusqlite::Result<Enrollment> {
    Ok(Enrollment {
        id: row.get(0)?,
        bridge_device_id: row.get(1)?,
        user_code: row.get(2)?,
        poll_token: row.get(3)?,
        user_id: nullable_text(row, 4)?,
        phone_device_id: nullable_text(row, 5)?,
        phone_pubkey: nullable_text(row, 6)?,
        expires_at: row.get(7)?,
        approved_at: nullable_int(row, 8)?,
    })
}
