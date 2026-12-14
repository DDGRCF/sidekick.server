//! Ed25519 访问令牌与不透明刷新令牌（对照基线 `tokens.go`）。
//!
//! JWT 用 `EdDSA`（ed25519）签名，claims 里带 `sub`/`jti`/`iat`/`exp` 与可选的
//! `device_id`。为了不引入 JOSE 生态，签名段按 RFC 7519 规范手工拼装，并用
//! base64url（无填充）编码。

use std::path::Path;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::pkcs8::{DecodePrivateKey, EncodePrivateKey, KeypairBytes};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

/// JWT 头部（固定 `alg=EdDSA`）。
pub const JWT_HEADER: &str = r#"{"alg":"EdDSA","typ":"JWT"}"#;
/// 不透明令牌的随机字节数。
pub const OPAQUE_TOKEN_BYTES: usize = 32;

/// 访问令牌 claims。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Claims {
    /// 用户 id（`sub`）。
    pub subject: String,
    /// 令牌 id（`jti`）。
    pub token_id: String,
    /// 签发时间（Unix 秒）。
    pub issued_at: i64,
    /// 过期时间（Unix 秒）。
    pub expires_at: i64,
    /// 设备 id（可空）。
    pub device_id: String,
}

/// 令牌错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenError(String);

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TokenError {}

fn token_error(detail: impl Into<String>) -> TokenError {
    TokenError(detail.into())
}

/// 读取或创建 PKCS8 Ed25519 私钥（PEM；缺失时生成并 0600 落盘）。
///
/// # Errors
/// PEM 非法、不是 Ed25519、或读写失败时返回错误。
pub fn load_or_create_ed25519_key(path: &Path) -> Result<SigningKey, TokenError> {
    if !path.as_os_str().is_empty() {
        match std::fs::read_to_string(path) {
            Ok(pem) => {
                return SigningKey::from_pkcs8_pem(&pem)
                    .map_err(|error| token_error(format!("parse Ed25519 key: {error}")));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(token_error(error.to_string())),
        }
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|error| token_error(error.to_string()))?;
    let signing = SigningKey::from_bytes(&seed);
    if !path.as_os_str().is_empty() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| token_error(error.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let bytes = KeypairBytes::from(&signing);
        let der = bytes
            .to_pkcs8_der()
            .map_err(|error| token_error(format!("encode Ed25519 key: {error}")))?;
        let pem = encode_pem("PRIVATE KEY", der.as_bytes());
        write_private(path, pem.as_bytes())?;
    }
    Ok(signing)
}

fn write_private(path: &Path, body: &[u8]) -> Result<(), TokenError> {
    use std::io::Write;
    let mut file = std::fs::File::create(path).map_err(|error| token_error(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| token_error(error.to_string()))?;
    }
    file.write_all(body)
        .map_err(|error| token_error(error.to_string()))?;
    Ok(())
}

/// 签发访问令牌，返回 (JWT, 过期时间 Unix 毫秒)。
///
/// # Errors
/// 序列化或签名失败时返回错误。
pub fn issue_access_token(
    signing: &SigningKey,
    user_id: &str,
    device_id: &str,
    ttl_secs: i64,
    now_secs: i64,
) -> Result<(String, i64), TokenError> {
    let claims = Claims {
        subject: user_id.to_owned(),
        token_id: uuid_like(now_secs),
        issued_at: now_secs,
        expires_at: now_secs.saturating_add(ttl_secs),
        device_id: device_id.to_owned(),
    };
    let mut payload = serde_json::Map::new();
    payload.insert(
        "sub".to_owned(),
        serde_json::Value::String(claims.subject.clone()),
    );
    payload.insert(
        "jti".to_owned(),
        serde_json::Value::String(claims.token_id.clone()),
    );
    payload.insert(
        "iat".to_owned(),
        serde_json::Value::Number(claims.issued_at.into()),
    );
    payload.insert(
        "exp".to_owned(),
        serde_json::Value::Number(claims.expires_at.into()),
    );
    if !claims.device_id.is_empty() {
        payload.insert(
            "device_id".to_owned(),
            serde_json::Value::String(claims.device_id.clone()),
        );
    }
    let payload_text = serde_json::to_string(&serde_json::Value::Object(payload))
        .map_err(|error| token_error(error.to_string()))?;
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(JWT_HEADER),
        URL_SAFE_NO_PAD.encode(payload_text.as_bytes())
    );
    let signature: Signature = signing.sign(signing_input.as_bytes());
    let token = format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    );
    Ok((token, claims.expires_at.saturating_mul(1000)))
}

/// PKCS8 DER → PEM（标准 base64，64 列换行，RFC 7468）。
fn encode_pem(label: &str, der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in body.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// 校验访问令牌。
///
/// # Errors
/// 格式、算法、签名、过期时间或 claims 非法时返回错误。
pub fn verify_access_token(
    verifying: &VerifyingKey,
    token: &str,
    now_secs: i64,
) -> Result<Claims, TokenError> {
    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3 {
        return Err(token_error("malformed token"));
    }
    let header_raw = URL_SAFE_NO_PAD
        .decode(segments[0])
        .map_err(|error| token_error(error.to_string()))?;
    let header: serde_json::Value = serde_json::from_slice(&header_raw)
        .map_err(|error| token_error(format!("invalid token header: {error}")))?;
    let algorithm = header
        .get("alg")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if algorithm != "EdDSA" {
        return Err(token_error(format!(
            "unexpected signing method: {algorithm}"
        )));
    }
    let signature_raw = URL_SAFE_NO_PAD
        .decode(segments[2])
        .map_err(|error| token_error(error.to_string()))?;
    let signature = Signature::from_slice(&signature_raw)
        .map_err(|error| token_error(format!("invalid signature: {error}")))?;
    let signing_input = format!("{}.{}", segments[0], segments[1]);
    verifying
        .verify(signing_input.as_bytes(), &signature)
        .map_err(|error| token_error(format!("invalid token: {error}")))?;

    let payload_raw = URL_SAFE_NO_PAD
        .decode(segments[1])
        .map_err(|error| token_error(error.to_string()))?;
    let payload: serde_json::Value = serde_json::from_slice(&payload_raw)
        .map_err(|error| token_error(format!("invalid token claims: {error}")))?;
    let subject = payload
        .get("sub")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    if subject.is_empty() {
        return Err(token_error("invalid token claims"));
    }
    let expires_at = payload
        .get("exp")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    if expires_at != 0 && now_secs > expires_at {
        return Err(token_error("token expired"));
    }
    Ok(Claims {
        subject,
        token_id: payload
            .get("jti")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned(),
        issued_at: payload
            .get("iat")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        expires_at,
        device_id: payload
            .get("device_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

/// 生成 32 字节 base64url 令牌及其 SHA-256 十六进制摘要。
///
/// # Errors
/// 随机源失败时返回错误。
pub fn generate_opaque_token() -> Result<(String, String), TokenError> {
    let mut buffer = [0u8; OPAQUE_TOKEN_BYTES];
    getrandom::fill(&mut buffer).map_err(|error| token_error(error.to_string()))?;
    let raw = URL_SAFE_NO_PAD.encode(buffer);
    let hash = hash_token(&raw);
    Ok((raw, hash))
}

/// 令牌的 SHA-256 小写十六进制摘要。
pub fn hash_token(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 从字母表里生成 n 个字符的随机码。
///
/// # Errors
/// 字母表为空或随机源失败时返回错误。
pub fn random_code(length: usize, alphabet: &str) -> Result<String, TokenError> {
    if alphabet.is_empty() {
        return Err(token_error("empty alphabet"));
    }
    let mut buffer = vec![0u8; length];
    getrandom::fill(&mut buffer).map_err(|error| token_error(error.to_string()))?;
    let chars: Vec<char> = alphabet.chars().collect();
    Ok(buffer
        .iter()
        .map(|byte| chars[(*byte as usize) % chars.len()])
        .collect())
}

/// UUID v4 形状的令牌 id（时间戳 + 随机字节，避免额外依赖）。
fn uuid_like(now_secs: i64) -> String {
    let mut random = [0u8; 10];
    let _ = getrandom::fill(&mut random);
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&(now_secs as u64).to_be_bytes());
    bytes[8..].copy_from_slice(&random[..8]);
    // RFC 4122 变体与版本位。
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}
