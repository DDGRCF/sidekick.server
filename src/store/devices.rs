//! 设备登记、推送和配对事务。
use super::{Device, Enrollment, Store, StoreError, nullable_int, nullable_text};
use sqlx::{Connection, Row, sqlite::SqliteRow};
macro_rules! select_device { ($clause:literal)=>{concat!("SELECT id, user_id, kind, name, pubkey, enroll_state, push_endpoint, push_kind, created_at, last_seen_at, revoked_at FROM devices ",$clause)}; }

fn scan_device(row: SqliteRow) -> sqlx::Result<Device> {
    Ok(Device {
        id: row.try_get(0)?,
        user_id: nullable_text(&row, 1)?,
        kind: row.try_get(2)?,
        name: row.try_get(3)?,
        pubkey: row.try_get(4)?,
        enroll_state: row.try_get(5)?,
        push_endpoint: nullable_text(&row, 6)?,
        push_kind: nullable_text(&row, 7)?,
        created_at: row.try_get(8)?,
        last_seen_at: row.try_get(9)?,
        revoked_at: nullable_int(&row, 10)?,
    })
}

fn scan_enrollment(row: SqliteRow) -> sqlx::Result<Enrollment> {
    Ok(Enrollment {
        id: row.try_get(0)?,
        bridge_device_id: row.try_get(1)?,
        user_code: row.try_get(2)?,
        poll_token: row.try_get(3)?,
        user_id: nullable_text(&row, 4)?,
        phone_device_id: nullable_text(&row, 5)?,
        phone_pubkey: nullable_text(&row, 6)?,
        expires_at: row.try_get(7)?,
        approved_at: nullable_int(&row, 8)?,
    })
}

impl Store {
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
        self.run(async |conn| {
            sqlx::query(
                "INSERT INTO devices(id, user_id, kind, name, pubkey, enroll_state,
                                 created_at, last_seen_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .bind(&device.id)
            .bind(&device.user_id)
            .bind(&device.kind)
            .bind(&device.name)
            .bind(&device.pubkey)
            .bind(&device.enroll_state)
            .bind(device.created_at)
            .bind(device.last_seen_at)
            .execute(&mut *conn)
            .await?;
            Ok(device)
        })
    }

    /// 按 id 取设备。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_device(&self, id: &str) -> Result<Device, StoreError> {
        self.run(async |conn| {
            let query = select_device!("WHERE id = ?1");
            sqlx::query(query)
                .bind(id)
                .try_map(scan_device)
                .fetch_optional(&mut *conn)
                .await?
                .ok_or(StoreError::NotFound)
        })
    }

    /// 列出用户未吊销的设备（按创建时间倒序）。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_devices_by_user(&self, user_id: &str) -> Result<Vec<Device>, StoreError> {
        self.list_devices(
            select_device!("WHERE user_id = ?1 AND revoked_at IS NULL ORDER BY created_at DESC"),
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
        self.run(async |conn| {
            let changed = sqlx::query(
                "UPDATE devices SET push_endpoint = ?1, push_kind = ?2
             WHERE id = ?3 AND user_id = ?4 AND kind = 'phone' AND revoked_at IS NULL",
            )
            .bind(endpoint)
            .bind(kind)
            .bind(device_id)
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

    /// 清除离线推送端点。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn clear_device_push(&self, user_id: &str, device_id: &str) -> Result<(), StoreError> {
        self.run(async |conn| {
            let changed = sqlx::query(
                "UPDATE devices SET push_endpoint = '', push_kind = ''
             WHERE id = ?1 AND user_id = ?2 AND revoked_at IS NULL",
            )
            .bind(device_id)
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

    /// 列出配置了推送的手机设备。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn list_push_targets_for_user(&self, user_id: &str) -> Result<Vec<Device>, StoreError> {
        self.list_devices(
            select_device!("WHERE user_id = ?1 AND kind = 'phone' AND revoked_at IS NULL AND push_endpoint != ''"),
            user_id,
        )
    }

    /// 更新设备最近活跃时间。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn touch_device(&self, id: &str) -> Result<(), StoreError> {
        self.run(async |conn| {
            sqlx::query("UPDATE devices SET last_seen_at = ?1 WHERE id = ?2")
                .bind(self.now())
                .bind(id)
                .execute(&mut *conn)
                .await
                .map(|_| ())
                .map_err(StoreError::from)
        })
    }

    /// 吊销设备。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn revoke_device(&self, user_id: &str, device_id: &str) -> Result<(), StoreError> {
        self.run(async |conn| {
            let changed = sqlx::query(
                "UPDATE devices SET revoked_at = COALESCE(revoked_at, ?1)
                WHERE id = ?2 AND user_id = ?3",
            )
            .bind(self.now())
            .bind(device_id)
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

    fn list_devices(&self, query: &'static str, user_id: &str) -> Result<Vec<Device>, StoreError> {
        self.run(async |conn| {
            Ok(sqlx::query(query)
                .bind(user_id)
                .try_map(scan_device)
                .fetch_all(&mut *conn)
                .await?)
        })
    }

    /// 创建待配对请求。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub fn create_enrollment(&self, enrollment: Enrollment) -> Result<(), StoreError> {
        self.run(async |conn| {
            sqlx::query(
                "INSERT INTO enrollments(id, bridge_device_id, user_code, poll_token,
                                     user_id, expires_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(&enrollment.id)
            .bind(&enrollment.bridge_device_id)
            .bind(&enrollment.user_code)
            .bind(&enrollment.poll_token)
            .bind(if enrollment.user_id.is_empty() {
                None
            } else {
                Some(enrollment.user_id)
            })
            .bind(enrollment.expires_at)
            .execute(&mut *conn)
            .await
            .map(|_| ())
            .map_err(StoreError::from)
        })
    }

    /// 按轮询令牌取配对请求。
    ///
    /// # Errors
    /// 不存在返回 `NotFound`。
    pub fn get_enrollment_by_poll_token(&self, poll_token: &str) -> Result<Enrollment, StoreError> {
        self.run(async |conn| {
            sqlx::query(
                "SELECT id, bridge_device_id, user_code, poll_token, user_id, phone_device_id,
                    phone_pubkey, expires_at, approved_at
             FROM enrollments WHERE poll_token = ?1",
            )
            .bind(poll_token)
            .try_map(scan_enrollment)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(StoreError::NotFound)
        })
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
        self.run(async |conn| {
            let mut transaction = conn.begin_with("BEGIN IMMEDIATE").await?;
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
            let existing: Option<Enrollment> = sqlx::query(query)
                .bind(argument)
                .try_map(scan_enrollment)
                .fetch_optional(&mut *transaction)
                .await?;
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
            sqlx::query(
                "UPDATE enrollments
             SET user_id = ?1, phone_device_id = ?2, phone_pubkey = ?3, approved_at = ?4
             WHERE id = ?5 AND approved_at IS NULL",
            )
            .bind(user_id)
            .bind(&phone.id)
            .bind(&phone.pubkey)
            .bind(now)
            .bind(&enrollment.id)
            .execute(&mut *transaction)
            .await?;
            sqlx::query("UPDATE devices SET enroll_state = 'paired' WHERE id IN (?1, ?2)")
                .bind(&enrollment.bridge_device_id)
                .bind(&phone.id)
                .execute(&mut *transaction)
                .await?;
            transaction.commit().await?;
            enrollment.user_id = user_id.to_owned();
            enrollment.phone_device_id = phone.id.clone();
            enrollment.phone_pubkey = phone.pubkey.clone();
            enrollment.approved_at = Some(now);
            Ok(enrollment)
        })
    }
}
