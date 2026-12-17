//! 刷新令牌与令牌族的轮换撤销。
use super::{Store, StoreError};
use sqlx::Connection;
/// 刷新令牌行（user_id, family_id, device_id, expires_at, revoked_at）。
type RefreshRow = (String, String, Option<String>, i64, Option<i64>);

const INSERT_REFRESH: &str =
    "INSERT INTO refresh_tokens(id, user_id, family_id, token_hash, device_id, expires_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)";

const REVOKE_FAMILY: &str =
    "UPDATE refresh_tokens SET revoked_at = COALESCE(revoked_at, ?1) WHERE family_id = ?2";

impl Store {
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
        self.run(async |conn| {
            let device = if device_id.is_empty() {
                None
            } else {
                Some(device_id)
            };
            sqlx::query(INSERT_REFRESH)
                .bind(id)
                .bind(user_id)
                .bind(family_id)
                .bind(token_hash)
                .bind(device)
                .bind(expires_at)
                .execute(&mut *conn)
                .await
                .map(|_| ())
                .map_err(StoreError::from)
        })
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
        self.run(async |conn| {
            let mut transaction = conn.begin_with("BEGIN IMMEDIATE").await?;
            let row: Option<RefreshRow> = sqlx::query_as(
                "SELECT user_id, family_id, device_id, expires_at, revoked_at
                 FROM refresh_tokens WHERE token_hash = ?1",
            )
            .bind(old_hash)
            .fetch_optional(&mut *transaction)
            .await?;
            let (user_id, family_id, device_id, expires_at, revoked_at) =
                row.ok_or(StoreError::NotFound)?;
            let now = self.now();
            if revoked_at.is_some() {
                // 重放：吊销整个族并提交吊销结果。
                sqlx::query(REVOKE_FAMILY)
                    .bind(now)
                    .bind(&family_id)
                    .execute(&mut *transaction)
                    .await?;
                transaction.commit().await?;
                return Err(StoreError::TokenReplay);
            }
            if now > expires_at {
                return Err(StoreError::Expired);
            }
            sqlx::query("UPDATE refresh_tokens SET revoked_at = ?1 WHERE token_hash = ?2")
                .bind(now)
                .bind(old_hash)
                .execute(&mut *transaction)
                .await?;
            sqlx::query(INSERT_REFRESH)
                .bind(new_id)
                .bind(&user_id)
                .bind(&family_id)
                .bind(new_hash)
                .bind(&device_id)
                .bind(new_expires_at)
                .execute(&mut *transaction)
                .await?;
            transaction.commit().await?;
            Ok((user_id, device_id.unwrap_or_default(), family_id))
        })
    }

    /// 吊销令牌族（按其中一个令牌哈希定位）。
    ///
    /// # Errors
    /// 查询或写入失败时返回错误。
    pub fn revoke_refresh_family_by_token_hash(&self, token_hash: &str) -> Result<(), StoreError> {
        self.run(async |conn| {
            let family: Option<String> =
                sqlx::query_scalar("SELECT family_id FROM refresh_tokens WHERE token_hash = ?1")
                    .bind(token_hash)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some(family_id) = family else {
                return Ok(());
            };
            sqlx::query(REVOKE_FAMILY)
                .bind(self.now())
                .bind(&family_id)
                .execute(&mut *conn)
                .await
                .map(|_| ())
                .map_err(StoreError::from)
        })
    }
}
