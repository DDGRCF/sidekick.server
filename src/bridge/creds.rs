//! Bridge 身份、设备与凭据（对照基线 `creds.go`）。
//!
//! 落盘位置：`identity.key`（X25519 私钥，base64）、`device.json`、
//! `credentials.json`，三者都是 0600。凭据刷新遇到 401/403 会返回
//! [`AuthError::Fatal`]，调用方必须硬退避——重放或撤销的 refresh token 只能靠
//! 重新登录解决，继续轮换只会把问题放大。

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::runtime::http::{HttpRequest, HttpTransport};

/// 认证请求超时。
pub const HTTP_TIMEOUT_SECS: u64 = 15;
/// 认证响应体上限。
pub const MAX_AUTH_BODY_BYTES: usize = 2 << 20;
/// 设备授权的默认轮询间隔。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// 不可重试的认证失败（需重新登录）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// 无法通过重试修复（refresh token 重放/撤销、设备被吊销）。
    Fatal(String),
    /// 可重试或可诊断的普通错误。
    Other(String),
}

impl AuthError {
    /// 是否致命。
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Fatal(_))
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fatal(detail) => write!(f, "fatal auth error: {detail}"),
            Self::Other(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for AuthError {}

impl From<std::io::Error> for AuthError {
    fn from(error: std::io::Error) -> Self {
        Self::Other(error.to_string())
    }
}

impl From<serde_json::Error> for AuthError {
    fn from(error: serde_json::Error) -> Self {
        Self::Other(error.to_string())
    }
}

/// 设备记录（`device.json`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// 设备 id。
    pub device_id: String,
    /// Relay WebSocket URL。
    pub relay_url: String,
    /// 设备名。
    pub device_name: String,
    /// base64 公钥。
    pub pubkey: String,
}

/// 凭据（`credentials.json`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    /// 访问令牌。
    pub access_token: String,
    /// 刷新令牌。
    pub refresh_token: String,
    /// 过期时间（Unix 毫秒）。
    pub expires_at_ms: i64,
    /// 用户 id。
    #[serde(default)]
    pub user_id: String,
}

/// X25519 静态身份密钥对。
#[derive(Clone)]
pub struct IdentityKey {
    secret: StaticSecret,
    public: PublicKey,
}

impl IdentityKey {
    /// base64 编码的 32 字节公钥。
    pub fn pubkey_base64(&self) -> String {
        BASE64.encode(self.public.as_bytes())
    }

    /// 公钥字节。
    pub fn public_bytes(&self) -> [u8; 32] {
        *self.public.as_bytes()
    }

    /// 私钥字节（仅为落盘/测试，生产代码不应日志化）。
    pub fn private_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    /// `sha256(pubkey)` 前 12 位小写十六进制。
    pub fn fingerprint(&self) -> String {
        fingerprint_bytes(self.public.as_bytes())
    }
}

fn fingerprint_bytes(bytes: &[u8]) -> String {
    let sum = Sha256::digest(bytes);
    sum[..6].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 从 base64 公钥算指纹；解码失败返回空串。
pub fn fingerprint_from_base64(public_base64: &str) -> String {
    match BASE64.decode(public_base64.trim()) {
        Ok(bytes) => fingerprint_bytes(&bytes),
        Err(_) => String::new(),
    }
}

/// 读取或创建身份密钥（缺失时生成并 0600 落盘）。
///
/// # Errors
/// 已有文件格式非法或读写失败时返回错误。
pub fn load_or_create_identity(path: &Path) -> Result<IdentityKey, AuthError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => decode_identity(&raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut private = [0u8; 32];
            getrandom::fill(&mut private)
                .map_err(|error| AuthError::Other(format!("generate identity: {error}")))?;
            // RFC 7748 夹取标量（x25519-dalek 也会夹，这里保持与基线字节一致）。
            private[0] &= 248;
            private[31] &= 127;
            private[31] |= 64;
            let identity = identity_from_private(private);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| AuthError::Other(error.to_string()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
            let encoded = format!("{}\n", BASE64.encode(identity.private_bytes()));
            write_private(path, &encoded)?;
            Ok(identity)
        }
        Err(error) => Err(AuthError::Other(error.to_string())),
    }
}

/// 仅加载已有身份。缺少密钥时禁止生成新身份。
///
/// # Errors
/// 文件不可读或密钥格式非法时返回错误。
pub fn load_identity(path: &Path) -> Result<IdentityKey, AuthError> {
    decode_identity(&std::fs::read_to_string(path)?)
}

fn decode_identity(raw: &str) -> Result<IdentityKey, AuthError> {
    let private = BASE64
        .decode(raw.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| AuthError::Other("invalid identity.key".into()))?;
    Ok(identity_from_private(private))
}

fn identity_from_private(private: [u8; 32]) -> IdentityKey {
    let secret = StaticSecret::from(private);
    let public = PublicKey::from(&secret);
    IdentityKey { secret, public }
}

/// 写入 `device.json`（0600）。
///
/// # Errors
/// 目录或文件写入失败时返回错误。
pub fn save_device(dir: &Path, device: &DeviceRecord) -> Result<(), AuthError> {
    write_json_0600(&dir.join("device.json"), device)
}

/// 读取 `device.json`。
///
/// # Errors
/// 文件缺失或 JSON 非法时返回错误。
pub fn load_device(dir: &Path) -> Result<DeviceRecord, AuthError> {
    read_json(&dir.join("device.json"))
}

/// 写入 `credentials.json`（0600）。
///
/// # Errors
/// 目录或文件写入失败时返回错误。
pub fn save_credentials(dir: &Path, credentials: &Credentials) -> Result<(), AuthError> {
    write_json_0600(&dir.join("credentials.json"), credentials)
}

/// 读取 `credentials.json`。
///
/// # Errors
/// 文件缺失或 JSON 非法时返回错误。
pub fn load_credentials(dir: &Path) -> Result<Credentials, AuthError> {
    read_json(&dir.join("credentials.json"))
}

fn write_json_0600<T: Serialize>(path: &Path, value: &T) -> Result<(), AuthError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| AuthError::Other(error.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut body = serde_json::to_string_pretty(value)?;
    body.push('\n');
    write_private(path, &body)
}

fn write_private(path: &Path, body: &str) -> Result<(), AuthError> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(body.as_bytes())?;
    file.flush()?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, AuthError> {
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

/// `ws(s)://` → `http(s)://`。
pub fn relay_http_url(relay_url: &str) -> String {
    let trimmed = relay_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("wss://") {
        return format!("https://{rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("ws://") {
        return format!("http://{rest}");
    }
    trimmed.to_owned()
}

/// `http(s)://` → `ws(s)://`。
pub fn relay_ws_url(relay_url: &str) -> String {
    let trimmed = relay_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        return format!("wss://{rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        return format!("ws://{rest}");
    }
    trimmed.to_owned()
}

/// `POST /auth/device/code` 的响应（RFC 8628）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCodeResp {
    /// 设备码。
    pub device_code: String,
    /// 展示给用户的短码。
    pub user_code: String,
    /// 验证地址。
    #[serde(default)]
    pub verification_uri: String,
    /// 有效期（秒）。
    #[serde(default)]
    pub expires_in: i64,
    /// 轮询间隔（秒）。
    #[serde(default)]
    pub interval: i64,
}

/// `POST /devices/register` 的响应。
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RegisterDeviceResp {
    /// 设备 id。
    #[serde(default)]
    pub device_id: String,
    /// 新访问令牌。
    #[serde(default)]
    pub access_token: String,
    /// 新刷新令牌。
    #[serde(default)]
    pub refresh_token: String,
    /// 过期时间（Unix 毫秒）。
    #[serde(default)]
    pub expires_at_ms: i64,
}

/// `POST /devices/enroll` 的响应。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollResp {
    /// 配对 id。
    pub enroll_id: String,
    /// 用户短码。
    pub user_code: String,
    /// 轮询令牌。
    pub poll_token: String,
    /// 过期时间。
    #[serde(default)]
    pub expires_at: i64,
}

/// `GET /devices/enroll/poll` 的响应。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollPollResp {
    /// 状态（`pending`/`approved`/…）。
    pub status: String,
    /// 用户 id。
    #[serde(default)]
    pub user_id: String,
    /// 手机设备 id。
    #[serde(default)]
    pub phone_device_id: String,
    /// 手机公钥。
    #[serde(default)]
    pub phone_pubkey: String,
}

/// 注入式轮询等待（测试用）。
pub trait Sleeper {
    /// 等待 `duration`；返回 `false` 表示被取消。
    fn sleep(&self, duration: Duration) -> bool;
}

/// 真实等待。
#[derive(Debug, Default)]
pub struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&self, duration: Duration) -> bool {
        std::thread::sleep(duration);
        true
    }
}

/// Relay 认证客户端。
pub struct AuthClient<'a> {
    transport: &'a dyn HttpTransport,
    sleeper: &'a dyn Sleeper,
    base_url: String,
    config_dir: PathBuf,
}

impl<'a> AuthClient<'a> {
    /// 用 relay URL 与状态目录构造。
    pub fn new(
        transport: &'a dyn HttpTransport,
        sleeper: &'a dyn Sleeper,
        relay_url: &str,
        config_dir: &Path,
    ) -> Self {
        Self {
            transport,
            sleeper,
            base_url: relay_http_url(relay_url),
            config_dir: config_dir.to_path_buf(),
        }
    }

    /// 基础 URL（诊断用）。
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn do_json(
        &self,
        method: &str,
        path: &str,
        bearer: &str,
        payload: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>), AuthError> {
        let mut headers: Vec<(String, String)> = Vec::new();
        if payload.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        if !bearer.is_empty() {
            headers.push(("Authorization".to_owned(), format!("Bearer {bearer}")));
        }
        let request = HttpRequest {
            method: method.to_owned(),
            url: format!("{}{path}", self.base_url),
            headers,
            body: payload,
            timeout_secs: HTTP_TIMEOUT_SECS,
            max_body_bytes: MAX_AUTH_BODY_BYTES,
        };
        let response = self.transport.request(&request).map_err(AuthError::Other)?;
        if response.status == 0 {
            return Err(AuthError::Other("auth request failed".to_owned()));
        }
        Ok((response.status, response.body))
    }

    /// 开始 RFC 8628 设备授权。
    ///
    /// # Errors
    /// 非 200、JSON 解析失败或传输失败。
    pub fn start_device_login(&self) -> Result<DeviceCodeResp, AuthError> {
        let (status, body) = self.do_json("POST", "/auth/device/code", "", None)?;
        if status != 200 {
            return Err(AuthError::Other(format!(
                "device/code failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// 用本机 relay 的开发端点批准设备登录（仅 loopback + `dev_login` 时可用）。
    ///
    /// # Errors
    /// 非 200、空令牌或传输失败。
    pub fn approve_device_login_via_dev(&self, user_code: &str) -> Result<(), AuthError> {
        let payload = serde_json::to_vec(&serde_json::json!({}))?;
        let (status, body) = self.do_json("POST", "/auth/dev/login", "", Some(payload))?;
        if status != 200 {
            return Err(AuthError::Other(format!(
                "dev/login failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        let token: Credentials = serde_json::from_slice(&body)?;
        if token.access_token.is_empty() {
            return Err(AuthError::Other(
                "dev/login returned empty access_token".to_owned(),
            ));
        }
        let payload = serde_json::to_vec(&serde_json::json!({ "user_code": user_code }))?;
        let (status, body) = self.do_json(
            "POST",
            "/auth/device/approve",
            &token.access_token,
            Some(payload),
        )?;
        if status != 200 {
            return Err(AuthError::Other(format!(
                "device/approve failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok(())
    }

    /// 轮询设备令牌直到批准，然后注册 bridge 设备并落盘三份状态。
    ///
    /// # Errors
    /// 轮询失败、注册失败、身份或落盘失败。
    pub fn poll_and_register_device(
        &self,
        device_code: &DeviceCodeResp,
        device_name: &str,
        ws_relay_url: &str,
    ) -> Result<(DeviceRecord, Credentials), AuthError> {
        let interval = if device_code.interval > 0 {
            Duration::from_secs(device_code.interval as u64)
        } else {
            DEFAULT_POLL_INTERVAL
        };
        let payload =
            serde_json::to_vec(&serde_json::json!({ "device_code": device_code.device_code }))?;
        let mut credentials = loop {
            let (status, body) =
                self.do_json("POST", "/auth/device/token", "", Some(payload.clone()))?;
            if status == 200 {
                break serde_json::from_slice::<Credentials>(&body)?;
            }
            if status != 202 {
                return Err(AuthError::Other(format!(
                    "device/token failed ({status}): {}",
                    String::from_utf8_lossy(&body)
                )));
            }
            if !self.sleeper.sleep(interval) {
                return Err(AuthError::Other("device login cancelled".to_owned()));
            }
        };

        let identity = load_or_create_identity(&self.config_dir.join("identity.key"))?;
        let name = if device_name.trim().is_empty() {
            hostname().unwrap_or_else(|| "sidekick-bridge".to_owned())
        } else {
            device_name.trim().to_owned()
        };
        let payload = serde_json::to_vec(&serde_json::json!({
            "kind": "bridge",
            "name": name,
            "pubkey": identity.pubkey_base64(),
        }))?;
        let (status, body) =
            self.do_json("POST", "/devices", &credentials.access_token, Some(payload))?;
        if status != 200 {
            return Err(AuthError::Other(format!(
                "register device failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        let registered: RegisterDeviceResp = serde_json::from_slice(&body)?;
        if !registered.access_token.is_empty() {
            credentials.access_token = registered.access_token.clone();
        }
        if !registered.refresh_token.is_empty() {
            credentials.refresh_token = registered.refresh_token.clone();
        }
        if registered.expires_at_ms > 0 {
            credentials.expires_at_ms = registered.expires_at_ms;
        }

        let relay_url = if ws_relay_url.is_empty() {
            relay_ws_url(&self.base_url)
        } else {
            ws_relay_url.to_owned()
        };
        let device = DeviceRecord {
            device_id: registered.device_id,
            relay_url,
            device_name: name,
            pubkey: identity.pubkey_base64(),
        };
        save_device(&self.config_dir, &device)?;
        save_credentials(&self.config_dir, &credentials)?;
        Ok((device, credentials))
    }

    /// 用 refresh token 轮换令牌；401/403 视为致命错误。
    ///
    /// # Errors
    /// 401/403 返回 `AuthError::Fatal`，其它失败返回普通错误。
    pub fn refresh(&self, credentials: &Credentials) -> Result<Credentials, AuthError> {
        let payload =
            serde_json::to_vec(&serde_json::json!({ "refresh_token": credentials.refresh_token }))?;
        let (status, body) = self.do_json("POST", "/auth/token/refresh", "", Some(payload))?;
        if status != 200 {
            if status == 401 || status == 403 {
                return Err(AuthError::Fatal(format!(
                    "refresh failed ({status}): {}",
                    String::from_utf8_lossy(&body)
                )));
            }
            return Err(AuthError::Other(format!(
                "refresh failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        let next: Credentials = serde_json::from_slice(&body)?;
        save_credentials(&self.config_dir, &next)?;
        Ok(next)
    }

    /// 发起配对 enrollment（401 时先用 refresh token 重试一次）。
    ///
    /// # Errors
    /// 非 200 或 JSON 解析失败。
    pub fn create_enrollment(
        &self,
        credentials: &Credentials,
    ) -> Result<(EnrollResp, Credentials), AuthError> {
        let mut creds = credentials.clone();
        let (mut status, mut body) =
            self.do_json("POST", "/devices/enroll", &creds.access_token, None)?;
        if status == 401
            && !creds.refresh_token.is_empty()
            && let Ok(next) = self.refresh(&creds)
        {
            creds = next;
            (status, body) = self.do_json("POST", "/devices/enroll", &creds.access_token, None)?;
        }
        if status != 200 {
            return Err(AuthError::Other(format!(
                "devices/enroll failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok((serde_json::from_slice(&body)?, creds))
    }

    /// 轮询配对状态。
    ///
    /// # Errors
    /// 非 200 或 JSON 解析失败。
    pub fn poll_enrollment(
        &self,
        credentials: &Credentials,
        poll_token: &str,
    ) -> Result<EnrollPollResp, AuthError> {
        let path = format!("/devices/enroll/poll?token={poll_token}");
        let (status, body) = self.do_json("GET", &path, &credentials.access_token, None)?;
        if status != 200 {
            return Err(AuthError::Other(format!(
                "enroll/poll failed ({status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// 吊销设备并删除本地状态（失败不阻塞）。
    pub fn logout(&self) -> Result<(), AuthError> {
        let device = load_device(&self.config_dir);
        let credentials = load_credentials(&self.config_dir);
        if let (Ok(device), Ok(creds)) = (&device, &credentials)
            && !device.device_id.is_empty()
            && !creds.access_token.is_empty()
        {
            let path = format!("/devices/{}", device.device_id);
            let _ = self.do_json("DELETE", &path, &creds.access_token, None);
        }
        if let Ok(creds) = &credentials
            && !creds.refresh_token.is_empty()
        {
            let payload =
                serde_json::to_vec(&serde_json::json!({ "refresh_token": creds.refresh_token }))?;
            let _ = self.do_json("POST", "/auth/logout", "", Some(payload));
        }
        let _ = std::fs::remove_file(self.config_dir.join("device.json"));
        let _ = std::fs::remove_file(self.config_dir.join("credentials.json"));
        Ok(())
    }
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|name| !name.is_empty())
}
