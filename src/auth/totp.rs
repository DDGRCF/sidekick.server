//! TOTP 注册与恢复码（对照基线 `auth/server.go` 的 `handleTOTPEnroll`/`Confirm`/`Verify` 辅助）。
//!
//! 恢复码哈希这一侧用 Argon2id（PHC 字符串）替代基线的 bcrypt：两者都是
//! 慢哈希 + 盐，格式不可互换（旧库里已有的 bcrypt 恢复码需要重新生成）。

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};

use crate::auth::http::query_escape;
use crate::auth::server::{TotpReplayGuard, base32_decode, totp_code, validate_totp};
use crate::auth::tokens::{generate_opaque_token, random_code};

/// TOTP 发行方名称（otpauth URI 的 issuer）。
pub const TOTP_ISSUER: &str = "sidekick-relay";
/// TOTP 时间步（秒）。
pub const TOTP_PERIOD_SECS: u64 = 30;
/// 恢复码数量。
pub const RECOVERY_CODE_COUNT: usize = 10;
/// 恢复码长度。
pub const RECOVERY_CODE_LENGTH: usize = 10;
/// 恢复码字母表（与设备码同款去混淆字符集）。
pub const RECOVERY_CODE_ALPHABET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// 生成新的 TOTP 密钥（20 字节随机 → 无填充大写 base32）。
///
/// # Errors
/// 随机源失败时返回错误。
pub fn generate_totp_secret() -> Result<String, String> {
    let mut bytes = [0u8; 20];
    getrandom::fill(&mut bytes).map_err(|error| format!("random failed: {error}"))?;
    Ok(crate::auth::server::base32_encode(&bytes))
}

/// 生成 `otpauth://` 绑定 URI（供认证器扫码或手输）。
pub fn otpauth_uri(account: &str, secret: &str) -> String {
    let label = format!("{}:{}", query_escape(TOTP_ISSUER), query_escape(account));
    format!(
        "otpauth://totp/{label}?algorithm=SHA1&digits=6&issuer={}&period={}&secret={}",
        query_escape(TOTP_ISSUER),
        TOTP_PERIOD_SECS,
        query_escape(secret)
    )
}

/// 生成一批一次性恢复码（明文）。
///
/// # Errors
/// 随机源失败时返回错误。
pub fn generate_recovery_codes() -> Result<Vec<String>, String> {
    let mut codes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    for _ in 0..RECOVERY_CODE_COUNT {
        let code = random_code(RECOVERY_CODE_LENGTH, RECOVERY_CODE_ALPHABET)
            .map_err(|error| error.to_string())?;
        codes.push(code);
    }
    Ok(codes)
}

/// 恢复码哈希器（Argon2id，参数取较低内存以贴近基线 bcrypt.MinCost 的开销）。
fn hasher() -> Argon2<'static> {
    let params = Params::new(4096, 2, 1, None).unwrap_or_default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// 计算恢复码哈希（PHC 字符串）。
///
/// # Errors
/// 随机盐或哈希过程失败时返回错误。
pub fn hash_recovery_code(code: &str) -> Result<String, String> {
    let mut salt_bytes = [0u8; 16];
    getrandom::fill(&mut salt_bytes).map_err(|error| format!("random failed: {error}"))?;
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|error| error.to_string())?;
    let hash = hasher()
        .hash_password(code.as_bytes(), &salt)
        .map_err(|error| error.to_string())?;
    Ok(hash.to_string())
}

/// 校验恢复码（不区分大小写，归一到大写后比较）。
pub fn verify_recovery_code(code: &str, phc_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc_hash) else {
        return false;
    };
    hasher()
        .verify_password(code.trim().to_uppercase().as_bytes(), &parsed)
        .is_ok()
}

/// 校验 TOTP 码（并防止同一时间步重放）。
pub fn verify_totp_code(
    guard: &mut TotpReplayGuard,
    user_id: &str,
    secret_base32: &str,
    code: &str,
    now_secs: u64,
) -> bool {
    if secret_base32.is_empty() {
        return false;
    }
    guard.verify(user_id, secret_base32, code.trim(), now_secs)
}

/// 生成单个 MFA 工单（返回明文与哈希）——目前仅用明文落库。
///
/// # Errors
/// 随机源失败时返回错误。
pub fn generate_mfa_ticket() -> Result<String, String> {
    generate_opaque_token()
        .map(|(raw, _)| raw)
        .map_err(|error| error.to_string())
}

/// 当前时间步（30 秒）内的 TOTP 码（测试/诊断用）。
pub fn current_code(secret_base32: &str, now_secs: u64) -> Option<String> {
    base32_decode(secret_base32)?;
    totp_code(secret_base32, now_secs)
}

/// 校验码是否符合 TOTP（不看重放；对外暴露给工具脚本）。
pub fn is_valid_totp(secret_base32: &str, code: &str, now_secs: u64) -> bool {
    validate_totp(secret_base32, code, now_secs)
}
