//! 认证服务的 HTTP 处理函数（对照基线 `internal/auth/server.go` 的令牌与设备码流程）。
//!
//! 这一阶段覆盖：路由分发、`/auth/relay`、`/auth/device/code`、`/auth/token/exchange`、
//! `/auth/token/refresh`、`/auth/logout`，以及它们共用的登录结果/令牌签发逻辑。

use std::collections::BTreeMap;
use std::sync::Arc;

use ed25519_dalek::SigningKey;

use crate::auth::http::{
    default_redirect_uri, dev_login_available, json_error, relay_info_body, request_id_from_header,
};
use crate::auth::server::{Route, match_route};
use crate::auth::tokens::{
    generate_opaque_token, hash_token, issue_access_token, random_code, verify_access_token,
};
use crate::config::RelayConfig;
use crate::net::http::{HttpRequest, HttpResponse};
use crate::store::{Store, User};

/// 设备码用户短码的字母表（去掉了易混淆字符）。
pub const USER_CODE_ALPHABET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
/// 设备码有效期（秒）。
pub const DEVICE_CODE_TTL_SECS: i64 = 600;
/// 设备码轮询间隔（秒）。
pub const DEVICE_CODE_INTERVAL_SECS: i64 = 5;
/// 默认访问令牌时长（秒）。
pub const DEFAULT_ACCESS_TTL_SECS: i64 = 900;
/// 默认刷新令牌时长（毫秒）。
pub const DEFAULT_REFRESH_TTL_MS: i64 = 720 * 3600 * 1000;

fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn json_response(status: u16, value: &serde_json::Value) -> HttpResponse {
    match HttpResponse::json(status, value) {
        Ok(response) => response,
        Err(_) => HttpResponse::text(500, "internal serialization error"),
    }
}

fn error_response(status: u16, code: &str, message: &str) -> HttpResponse {
    match json_error(status, code, message) {
        Ok(response) => response,
        Err(_) => HttpResponse::text(500, "internal serialization error"),
    }
}

/// 取请求体 JSON（解析失败按空对象处理）。
fn json_body(request: &HttpRequest) -> serde_json::Value {
    serde_json::from_slice(&request.body).unwrap_or(serde_json::Value::Null)
}

/// 客户端 IP（`X-Real-Ip` 优先，其次 `X-Forwarded-For` 首段，否则空）。
pub fn client_ip(request: &HttpRequest) -> String {
    if let Some(real) = request.header("x-real-ip")
        && !real.trim().is_empty()
    {
        return real.trim().to_owned();
    }
    if let Some(forwarded) = request.header("x-forwarded-for")
        && let Some(first) = forwarded.split(',').next()
        && !first.trim().is_empty()
    {
        return first.trim().to_owned();
    }
    String::new()
}

/// 认证 HTTP 服务实体。
pub struct AuthServer {
    /// 配置。
    pub config: RelayConfig,
    /// 存储。
    pub store: Store,
    /// JWT 签名密钥。
    pub signing: SigningKey,
}

impl AuthServer {
    /// 构造服务实体。
    pub fn new(config: RelayConfig, store: Store, signing: SigningKey) -> Self {
        Self {
            config,
            store,
            signing,
        }
    }

    /// 访问令牌时长（秒），配置非法时回落 15 分钟。
    pub fn access_ttl_secs(&self) -> i64 {
        match self.config.access_duration_ns() {
            Ok(ns) if ns > 0 => ns / 1_000_000_000,
            _ => DEFAULT_ACCESS_TTL_SECS,
        }
    }

    /// 刷新令牌时长（毫秒），配置非法时回落 720 小时。
    pub fn refresh_ttl_ms(&self) -> i64 {
        match self.config.refresh_duration_ns() {
            Ok(ns) if ns > 0 => ns / 1_000_000,
            _ => DEFAULT_REFRESH_TTL_MS,
        }
    }

    /// 处理一个 HTTP 请求：路由分发 + 请求 id + 统一错误。
    pub fn handle(&self, request: &HttpRequest, peer_addr: &str) -> HttpResponse {
        let generated = uuid_v4();
        let request_id = request_id_from_header(request.header("x-request-id"), &generated);
        let mut response = self.dispatch(request, peer_addr);
        response
            .headers
            .push(("X-Request-Id".to_owned(), request_id));
        response
    }

    fn dispatch(&self, request: &HttpRequest, peer_addr: &str) -> HttpResponse {
        let Some(matched) = match_route(&request.method, &request.path) else {
            return error_response(404, "not_found", "route not found");
        };
        match self.invoke(&matched.route, request, peer_addr, &matched.params) {
            Some(response) => response,
            None => error_response(501, "not_implemented", "handler not migrated yet"),
        }
    }

    fn invoke(
        &self,
        route: &Route,
        request: &HttpRequest,
        peer_addr: &str,
        _params: &[(String, String)],
    ) -> Option<HttpResponse> {
        match route.handler {
            "handle_relay_info" => Some(self.handle_relay_info(request, peer_addr)),
            "handle_device_code" => Some(self.handle_device_code()),
            "handle_token_exchange" => Some(self.handle_token_exchange(request)),
            "handle_token_refresh" => Some(self.handle_token_refresh(request)),
            "handle_logout" => Some(self.handle_logout(request)),
            _ => None,
        }
    }

    /// `/auth/relay`。
    pub fn handle_relay_info(&self, request: &HttpRequest, peer_addr: &str) -> HttpResponse {
        let client = client_ip(request);
        let available = dev_login_available(self.config.dev_login, &client, peer_addr);
        json_response(
            200,
            &relay_info_body(&self.config.public_url, self.config.require_totp, available),
        )
    }

    /// `/auth/device/code`。
    pub fn handle_device_code(&self) -> HttpResponse {
        let Ok((device_code, _)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate device_code");
        };
        let Ok(user_code) = random_code(8, USER_CODE_ALPHABET) else {
            return error_response(500, "internal", "failed to generate user_code");
        };
        let expires_at = self.store.now_ms() + DEVICE_CODE_TTL_SECS * 1000;
        if self
            .store
            .create_device_code(
                &device_code,
                &user_code,
                DEVICE_CODE_INTERVAL_SECS,
                expires_at,
            )
            .is_err()
        {
            return error_response(500, "internal", "failed to save device_code");
        }
        json_response(
            200,
            &serde_json::json!({
                "device_code": device_code,
                "user_code": user_code,
                "verification_uri": format!("{}/auth/device/approve", self.config.public_url.trim_end_matches('/')),
                "expires_in": DEVICE_CODE_TTL_SECS,
                "interval": DEVICE_CODE_INTERVAL_SECS,
            }),
        )
    }

    /// `/auth/token/exchange`。
    pub fn handle_token_exchange(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if code.is_empty() {
            return error_response(400, "invalid_request", "code required");
        }
        let Ok(user_id) = self.store.consume_auth_code(code) else {
            return error_response(401, "invalid_code", "auth code invalid or expired");
        };
        let Ok(user) = self.store.get_user_by_id(&user_id) else {
            return error_response(401, "unauthorized", "user not found");
        };
        if user.disabled_at.is_some() {
            return error_response(403, "account_disabled", "account is disabled");
        }
        self.respond_login_result(&user, "")
    }

    /// 登录成功后：强制 TOTP 时发 MFA 工单，否则直接签发令牌对。
    pub fn respond_login_result(&self, user: &User, device_id: &str) -> HttpResponse {
        if user.totp_enabled || self.config.require_totp {
            let Ok((ticket, _)) = generate_opaque_token() else {
                return error_response(500, "internal", "failed to issue mfa ticket");
            };
            let expires_at = self.store.now_ms() + 5 * 60 * 1000;
            if self
                .store
                .create_mfa_ticket(&ticket, &user.id, expires_at)
                .is_err()
            {
                return error_response(500, "internal", "failed to save mfa ticket");
            }
            return json_response(
                202,
                &serde_json::json!({
                    "mfa_required": true,
                    "mfa_ticket": ticket,
                    "totp_enrolled": user.totp_enabled,
                }),
            );
        }
        self.issue_token_pair(&user.id, device_id)
    }

    /// 签发访问令牌 + 不透明刷新令牌并落库。
    pub fn issue_token_pair(&self, user_id: &str, device_id: &str) -> HttpResponse {
        let now_ms = self.store.now_ms();
        let now_secs = now_ms / 1000;
        let Ok((access, exp_ms)) = issue_access_token(
            &self.signing,
            user_id,
            device_id,
            self.access_ttl_secs(),
            now_secs,
        ) else {
            return error_response(500, "internal", "failed to issue access token");
        };
        let Ok((raw_refresh, hash_refresh)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate refresh token");
        };
        let expires_at = now_ms + self.refresh_ttl_ms();
        if self
            .store
            .create_refresh_token(
                &uuid_v4(),
                user_id,
                &uuid_v4(),
                &hash_refresh,
                device_id,
                expires_at,
            )
            .is_err()
        {
            return error_response(500, "internal", "failed to store refresh token");
        }
        json_response(
            200,
            &serde_json::json!({
                "access_token": access,
                "refresh_token": raw_refresh,
                "expires_at_ms": exp_ms,
                "user_id": user_id,
                "device_id": device_id,
            }),
        )
    }

    /// `/auth/token/refresh`。
    pub fn handle_token_refresh(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let refresh = body
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if refresh.is_empty() {
            return error_response(400, "invalid_request", "refresh_token required");
        }
        let Ok((new_raw, new_hash)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate token");
        };
        let expires_at = self.store.now_ms() + self.refresh_ttl_ms();
        let rotated = self.store.rotate_refresh_token(
            &hash_token(refresh),
            &uuid_v4(),
            &new_hash,
            expires_at,
        );
        let (user_id, device_id) = match rotated {
            Ok((user_id, device_id, _family)) => (user_id, device_id),
            Err(error) => {
                if matches!(error, crate::store::StoreError::TokenReplay) {
                    let client = client_ip(request);
                    let _ = self
                        .store
                        .add_audit_event("", "", "refresh_replay", "", &client);
                }
                return error_response(
                    401,
                    "invalid_refresh_token",
                    "refresh token invalid or revoked",
                );
            }
        };
        match self.store.get_user_by_id(&user_id) {
            Ok(user) if user.disabled_at.is_none() => {}
            _ => return error_response(403, "account_disabled", "account disabled"),
        }
        if !device_id.is_empty() {
            match self.store.get_device(&device_id) {
                Ok(device) if device.revoked_at.is_none() => {}
                _ => return error_response(401, "device_revoked", "device revoked"),
            }
        }
        let now_secs = self.store.now_ms() / 1000;
        let Ok((access, exp_ms)) = issue_access_token(
            &self.signing,
            &user_id,
            &device_id,
            self.access_ttl_secs(),
            now_secs,
        ) else {
            return error_response(500, "internal", "failed to issue access token");
        };
        json_response(
            200,
            &serde_json::json!({
                "access_token": access,
                "refresh_token": new_raw,
                "expires_at_ms": exp_ms,
                "user_id": user_id,
                "device_id": device_id,
            }),
        )
    }

    /// `/auth/logout`：吊销刷新令牌家族（忽略非法请求体）。
    pub fn handle_logout(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let refresh = body
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !refresh.is_empty() {
            let _ = self
                .store
                .revoke_refresh_family_by_token_hash(&hash_token(refresh));
        }
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// 校验 Bearer 令牌并返回 `(user_id, device_id)`。
    pub fn authenticate(&self, headers: &BTreeMap<String, String>) -> Option<(String, String)> {
        let header = headers.get("authorization")?;
        let token = crate::auth::server::bearer_token(header)?;
        let now_secs = self.store.now_ms() / 1000;
        let claims = verify_access_token(&self.signing.verifying_key(), token, now_secs).ok()?;
        Some((claims.subject, claims.device_id))
    }

    /// 解析 GitHub 回跳地址（默认指向 relay 自身回调）。
    pub fn callback_redirect(&self, requested: &str) -> String {
        default_redirect_uri(&self.config.public_url, requested)
    }
}

/// 共享的 `Arc<AuthServer>` 便捷别名（服务层多线程持有时使用）。
pub type SharedAuthServer = Arc<AuthServer>;
