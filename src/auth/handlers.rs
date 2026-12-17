//! 认证服务的 HTTP 处理函数（对照基线 `internal/auth/server.go` 的令牌与设备码流程）。
//!
//! 这一阶段覆盖：路由分发、`/auth/relay`、`/auth/device/code`、`/auth/token/exchange`、
//! `/auth/token/refresh`、`/auth/logout`，以及它们共用的登录结果/令牌签发逻辑。

mod devices;
pub use devices::device_json;
mod github;
mod mfa;
pub use github::{GitHubUser, append_query_param};
mod admin;
pub use admin::{AuditDaily, NEGATIVE_EVENTS, audit_event_json, bucket_audit_days};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ed25519_dalek::SigningKey;

use crate::auth::http::{
    default_redirect_uri, dev_login_available, encode_query, github_authorize_url, json_error,
    relay_info_body, request_id_from_header,
};
use crate::auth::ratelimit::RateLimiter;
use crate::auth::server::TotpReplayGuard;
use crate::auth::server::{Route, allowed_redirect_uri, is_browser_redirect, match_route};
use crate::auth::tokens::{
    generate_opaque_token, hash_token, issue_access_token, random_code, verify_access_token,
};
use crate::auth::totp::{
    generate_recovery_codes, generate_totp_secret, hash_recovery_code, otpauth_uri,
    verify_recovery_code, verify_totp_code,
};
use crate::config::RelayConfig;
use crate::net::http::{HttpRequest, HttpResponse};
use crate::push::{Notification, Sender};
use crate::store::{Device, Store, StoreError, User};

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

/// 已鉴权请求的上下文。
#[derive(Clone, Debug)]
pub struct AuthContext {
    /// 当前用户（已校验未被禁用）。
    pub user: User,
    /// 令牌绑定的设备 id（可空）。
    pub device_id: String,
}

/// 设备在线查询回调签名。
pub type DeviceOnlineFn = dyn Fn(&str) -> bool + Send + Sync;
/// 设备吊销回调签名。
pub type DeviceRevokedFn = dyn Fn(&str) + Send + Sync;
/// 通用 HTTP 传输签名（GitHub OAuth 交换用）。
pub type HttpTransportFn = dyn Fn(&crate::net::outbound::HttpRequest) -> Result<crate::net::outbound::HttpResponse, String>
    + Send
    + Sync;
/// 推送投递函数签名（`push::deliver` 可直接适配）。
pub type PushTransport = dyn Fn(&crate::net::outbound::HttpRequest) -> Result<crate::net::outbound::HttpResponse, String>
    + Send
    + Sync;

/// 认证 HTTP 服务实体。
pub struct AuthServer {
    /// 配置。
    pub config: RelayConfig,
    /// 存储。
    pub store: Store,
    /// JWT 签名密钥。
    pub signing: SigningKey,
    /// 每键限流器（`ip:`/`enroll:`/`totp:` 键）。
    pub limiter: Mutex<RateLimiter>,
    /// 设备在线查询回调（relay 的 Hub 提供）。
    pub is_device_online: Option<Arc<DeviceOnlineFn>>,
    /// 设备吊销回调（relay 的 Hub 关闭连接并广播）。
    pub on_device_revoked: Option<Arc<DeviceRevokedFn>>,
    /// 推送投递函数；未设置时用 `curl` 传输层。
    pub push_transport: Option<Arc<PushTransport>>,
    /// 是否允许推送内网端点（开发/测试用）。
    pub push_allow_private: bool,
    /// TOTP 时间步防重放。
    totp_replay: Mutex<TotpReplayGuard>,
    /// GitHub 网页地址（默认 `https://github.com`）。
    pub github_web_url: String,
    /// GitHub API 地址（默认 `https://api.github.com`）。
    pub github_api_url: String,
    /// GitHub OAuth 交换用的 HTTP 传输（未设置时用 `curl`）。
    pub http_transport: Option<Arc<HttpTransportFn>>,
}

impl AuthServer {
    /// 构造服务实体。
    pub fn new(config: RelayConfig, store: Store, signing: SigningKey) -> Self {
        Self {
            config,
            store,
            signing,
            limiter: Mutex::new(RateLimiter::new(120, 40)),
            is_device_online: None,
            on_device_revoked: None,
            push_transport: None,
            push_allow_private: false,
            totp_replay: Mutex::new(TotpReplayGuard::new()),
            github_web_url: "https://github.com".to_owned(),
            github_api_url: "https://api.github.com".to_owned(),
            http_transport: None,
        }
    }

    /// 限流检查（`key` 为空直接放行）。
    fn allow(&self, key: &str) -> bool {
        let now = self.store.now_ms();
        match self.limiter.lock() {
            Ok(mut limiter) => limiter.allow(key, now),
            Err(poisoned) => poisoned.into_inner().allow(key, now),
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
        // 管理界面是静态资源，不参与 bearer/admin 校验（与基线挂载方式一致）。
        if crate::auth::admin_ui::is_admin_ui_path(&request.path) {
            return crate::auth::admin_ui::serve(&request.path);
        }
        let Some(matched) = match_route(&request.method, &request.path) else {
            return error_response(404, "not_found", "route not found");
        };
        let auth = if matched.route.auth {
            match self.authenticate_user(request) {
                Some(context) => Some(context),
                None => return error_response(401, "unauthorized", "authorization required"),
            }
        } else {
            None
        };
        if matched.route.admin {
            let is_admin = auth.as_ref().is_some_and(|context| {
                self.config
                    .admin_logins
                    .iter()
                    .any(|login| login == &context.user.login)
            });
            if !is_admin {
                return error_response(403, "forbidden", "admin privilege required");
            }
        }
        match self.invoke(
            &matched.route,
            request,
            peer_addr,
            &matched.params,
            auth.as_ref(),
        ) {
            Some(response) => response,
            None => error_response(501, "not_implemented", "handler not migrated yet"),
        }
    }

    fn invoke(
        &self,
        route: &Route,
        request: &HttpRequest,
        peer_addr: &str,
        params: &[(String, String)],
        auth: Option<&AuthContext>,
    ) -> Option<HttpResponse> {
        let param_id = params
            .iter()
            .find(|(name, _)| name == "id")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        match route.handler {
            "handle_relay_info" => Some(self.handle_relay_info(request, peer_addr)),
            "handle_device_code" => Some(self.handle_device_code()),
            "handle_token_exchange" => Some(self.handle_token_exchange(request)),
            "handle_token_refresh" => Some(self.handle_token_refresh(request)),
            "handle_logout" => Some(self.handle_logout(request)),
            "handle_create_device" => Some(self.handle_create_device(request, auth)),
            "handle_list_devices" => Some(self.handle_list_devices(auth)),
            "handle_enroll_create" => Some(self.handle_enroll_create(request, auth)),
            "handle_enroll_poll" => Some(self.handle_enroll_poll(request, auth)),
            "handle_enroll_approve" => Some(self.handle_enroll_approve(request, auth)),
            "handle_revoke_device" => Some(self.handle_revoke_device(request, auth, &param_id)),
            "handle_set_device_push" => Some(self.handle_set_device_push(request, auth, &param_id)),
            "handle_clear_device_push" => {
                Some(self.handle_clear_device_push(request, auth, &param_id))
            }
            "handle_test_device_push" => {
                Some(self.handle_test_device_push(request, auth, &param_id))
            }
            "handle_device_approve_page" => Some(Self::handle_device_approve_page()),
            "handle_device_approve" => Some(self.handle_device_approve(request, auth)),
            "handle_device_token" => Some(self.handle_device_token(request)),
            "handle_totp_enroll" => Some(self.handle_totp_enroll(request)),
            "handle_totp_confirm" => Some(self.handle_totp_confirm(request)),
            "handle_totp_verify" => Some(self.handle_totp_verify(request)),
            "handle_dev_login" => Some(self.handle_dev_login(request, peer_addr)),
            "handle_github_start" => Some(self.handle_github_start(request)),
            "handle_github_callback" => Some(self.handle_github_callback(request)),
            "handle_admin_users" => Some(self.handle_admin_users(auth)),
            "handle_admin_audit" => Some(self.handle_admin_audit(request)),
            "handle_admin_audit_stats" => Some(self.handle_admin_audit_stats(request)),
            "handle_admin_patch_user" => {
                Some(self.handle_admin_patch_user(request, auth, &param_id))
            }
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

impl AuthServer {
    /// `POST /auth/dev/login`：仅回环直连、无代理头时签发管理员会话（开发用）。
    pub fn handle_dev_login(&self, request: &HttpRequest, peer_addr: &str) -> HttpResponse {
        if crate::auth::http::has_proxy_headers(&request.headers) {
            return error_response(
                403,
                "dev_login_proxied",
                "dev login must reach the relay directly, not through a reverse proxy",
            );
        }
        let client = client_ip(request);
        if !dev_login_available(self.config.dev_login, &client, peer_addr) {
            return error_response(
                403,
                "dev_login_disabled",
                "dev login is disabled or not a loopback client",
            );
        }
        let login = self
            .config
            .admin_logins
            .first()
            .cloned()
            .unwrap_or_else(|| "dev".to_owned());
        let Ok(user) = self
            .store
            .upsert_github_user(&uuid_v4(), 0, &login, &login, "")
        else {
            return error_response(500, "internal", "failed to upsert dev user");
        };
        self.audit(&user.id, "", "dev_login", &login, &client);
        self.issue_token_pair(&user.id, "")
    }
}
