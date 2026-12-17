//! 一次性 OAuth 授权和设备码。
use super::{DeviceCode, Store, StoreError, nullable_int, nullable_text};
use sqlx::{Row, sqlite::SqliteRow};
#[derive(Clone, Copy)]
enum OneTime {
    Auth,
    Mfa,
}

impl Store {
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
        self.run(async |conn| {
            sqlx::query(
                "INSERT INTO oauth_states(state, redirect_uri, expires_at) VALUES(?1, ?2, ?3)",
            )
            .bind(state)
            .bind(redirect_uri)
            .bind(expires_at)
            .execute(&mut *conn)
            .await
            .map(|_| ())
            .map_err(StoreError::from)
        })
    }

    /// 校验并消费 OAuth state，返回 redirect_uri。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回 `NotFound`/`Used`/`Expired`。
    pub fn consume_oauth_state(&self, state: &str) -> Result<String, StoreError> {
        self.run(async |conn| {
            let row: Option<(String, i64, Option<i64>)> = sqlx::query_as(
                "SELECT redirect_uri, expires_at, used_at FROM oauth_states WHERE state = ?1",
            )
            .bind(state)
            .fetch_optional(&mut *conn)
            .await?;
            let (redirect_uri, expires_at, used_at) = row.ok_or(StoreError::NotFound)?;
            if used_at.is_some() {
                return Err(StoreError::Used);
            }
            if self.now() > expires_at {
                return Err(StoreError::Expired);
            }
            let changed = sqlx::query(
                "UPDATE oauth_states SET used_at = ?1 WHERE state = ?2 AND used_at IS NULL",
            )
            .bind(self.now())
            .bind(state)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 0 {
                return Err(StoreError::Used);
            }
            Ok(redirect_uri)
        })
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
        self.run(async |conn| {
            sqlx::query("INSERT INTO auth_codes(code, user_id, expires_at) VALUES(?1, ?2, ?3)")
                .bind(code)
                .bind(user_id)
                .bind(expires_at)
                .execute(&mut *conn)
                .await
                .map(|_| ())
                .map_err(StoreError::from)
        })
    }

    /// 校验并消费授权码，返回 user_id。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn consume_auth_code(&self, code: &str) -> Result<String, StoreError> {
        self.consume_one_time(OneTime::Auth, code)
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
        self.run(async |conn| {
            sqlx::query("INSERT INTO mfa_tickets(ticket, user_id, expires_at) VALUES(?1, ?2, ?3)")
                .bind(ticket)
                .bind(user_id)
                .bind(expires_at)
                .execute(&mut *conn)
                .await
                .map(|_| ())
                .map_err(StoreError::from)
        })
    }

    /// 读取有效且未使用的 MFA 工单（不消费）。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn get_mfa_ticket(&self, ticket: &str) -> Result<String, StoreError> {
        self.peek_one_time(OneTime::Mfa, ticket)
    }

    /// 消费 MFA 工单并返回 user_id。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn consume_mfa_ticket(&self, ticket: &str) -> Result<String, StoreError> {
        self.consume_one_time(OneTime::Mfa, ticket)
    }

    /// 一次性表通用消费：返回 user_id。
    fn consume_one_time(&self, kind: OneTime, value: &str) -> Result<String, StoreError> {
        let owner = self.peek_one_time(kind, value)?;
        self.run(async |conn| {
            let query = match kind {
                OneTime::Auth => {
                    "UPDATE auth_codes SET used_at=?1 WHERE code=?2 AND used_at IS NULL"
                }
                OneTime::Mfa => {
                    "UPDATE mfa_tickets SET used_at=?1 WHERE ticket=?2 AND used_at IS NULL"
                }
            };
            let changed = sqlx::query(query)
                .bind(self.now())
                .bind(value)
                .execute(&mut *conn)
                .await?
                .rows_affected();
            if changed == 0 {
                return Err(StoreError::Used);
            }
            Ok(owner)
        })
    }

    fn peek_one_time(&self, kind: OneTime, value: &str) -> Result<String, StoreError> {
        self.run(async |conn| {
            let query = match kind {
                OneTime::Auth => "SELECT user_id,expires_at,used_at FROM auth_codes WHERE code=?1",
                OneTime::Mfa => {
                    "SELECT user_id,expires_at,used_at FROM mfa_tickets WHERE ticket=?1"
                }
            };
            let row: Option<(String, i64, Option<i64>)> = sqlx::query_as(query)
                .bind(value)
                .fetch_optional(&mut *conn)
                .await?;
            let (user_id, expires_at, used_at) = row.ok_or(StoreError::NotFound)?;
            if used_at.is_some() {
                return Err(StoreError::Used);
            }
            if self.now() > expires_at {
                return Err(StoreError::Expired);
            }
            Ok(user_id)
        })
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
        self.run(async |conn| {
            sqlx::query(
                "INSERT INTO device_codes(device_code, user_code, interval_s, expires_at)
             VALUES(?1, ?2, ?3, ?4)",
            )
            .bind(device_code)
            .bind(user_code)
            .bind(interval_s)
            .bind(expires_at)
            .execute(&mut *conn)
            .await
            .map(|_| ())
            .map_err(StoreError::from)
        })
    }

    /// 按设备码读取记录。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_device_code(&self, device_code: &str) -> Result<DeviceCode, StoreError> {
        self.run(async |conn| {
            sqlx::query(
                "SELECT device_code, user_code, user_id, interval_s, expires_at, approved_at
             FROM device_codes WHERE device_code = ?1",
            )
            .bind(device_code)
            .try_map(|row: SqliteRow| {
                Ok(DeviceCode {
                    device_code: row.try_get(0)?,
                    user_code: row.try_get(1)?,
                    user_id: nullable_text(&row, 2)?,
                    interval_s: row.try_get(3)?,
                    expires_at: row.try_get(4)?,
                    approved_at: nullable_int(&row, 5)?,
                })
            })
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(StoreError::NotFound)
        })
    }

    /// 批准设备码。
    ///
    /// # Errors
    /// 不存在/已用/过期分别返回对应错误。
    pub fn approve_device_code(&self, user_code: &str, user_id: &str) -> Result<(), StoreError> {
        self.run(async |conn| {
            let row: Option<(i64, Option<i64>)> = sqlx::query_as(
                "SELECT expires_at, approved_at FROM device_codes WHERE user_code = ?1",
            )
            .bind(user_code)
            .fetch_optional(&mut *conn)
            .await?;
            let (expires_at, approved_at) = row.ok_or(StoreError::NotFound)?;
            if approved_at.is_some() {
                return Err(StoreError::Used);
            }
            if self.now() > expires_at {
                return Err(StoreError::Expired);
            }
            let changed = sqlx::query(
                "UPDATE device_codes SET user_id = ?1, approved_at = ?2
             WHERE user_code = ?3 AND approved_at IS NULL",
            )
            .bind(user_id)
            .bind(self.now())
            .bind(user_code)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 0 {
                return Err(StoreError::Used);
            }
            Ok(())
        })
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
        self.run(async |conn| {
            let changed = sqlx::query(
                "DELETE FROM device_codes WHERE device_code = ?1 AND approved_at IS NOT NULL",
            )
            .bind(device_code)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 0 {
                return Err(StoreError::Used);
            }
            Ok(record)
        })
    }
}
