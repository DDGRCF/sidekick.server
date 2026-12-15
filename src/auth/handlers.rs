//! 认证服务的 HTTP 处理函数（对照基线 `internal/auth/server.go` 的令牌与设备码流程）。
//!
//! 这一阶段覆盖：路由分发、`/auth/relay`、`/auth/device/code`、`/auth/token/exchange`、
//! `/auth/token/refresh`、`/auth/logout`，以及它们共用的登录结果/令牌签发逻辑。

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
use crate::push::{self, Notification, Sender};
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
pub type HttpTransportFn = dyn Fn(&crate::runtime::http::HttpRequest) -> Result<crate::runtime::http::HttpResponse, String>
    + Send
    + Sync;
/// 推送投递函数签名（`push::deliver` 可直接适配）。
pub type PushTransport = dyn Fn(&crate::runtime::http::HttpRequest) -> Result<crate::runtime::http::HttpResponse, String>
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
    /// 鉴权并加载用户（令牌无效、设备吊销、用户禁用都返回 `None`）。
    pub fn authenticate_user(&self, request: &HttpRequest) -> Option<AuthContext> {
        let (user_id, device_id) = self.authenticate(&request.headers)?;
        if !device_id.is_empty() {
            match self.store.get_device(&device_id) {
                Ok(device) if device.revoked_at.is_none() => {}
                _ => return None,
            }
        }
        let user = self.store.get_user_by_id(&user_id).ok()?;
        if user.disabled_at.is_some() {
            return None;
        }
        Some(AuthContext { user, device_id })
    }

    fn audit(&self, user_id: &str, device_id: &str, event: &str, detail: &str, ip: &str) {
        let _ = self
            .store
            .add_audit_event(user_id, device_id, event, detail, ip);
    }

    /// `/devices` 与 `/devices/pair`：登记设备并签发绑定该设备的令牌对。
    pub fn handle_create_device(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        let kind = body
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let name = body
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let pubkey = body
            .get("pubkey")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if (kind != "phone" && kind != "bridge") || name.is_empty() || pubkey.is_empty() {
            return error_response(
                400,
                "invalid_request",
                "kind (phone|bridge), name, and pubkey required",
            );
        }
        let now = self.store.now_ms();
        let device_id = uuid_v4();
        let created = self.store.create_device(Device {
            id: device_id.clone(),
            user_id: auth.user.id.clone(),
            kind: kind.to_owned(),
            name: name.to_owned(),
            pubkey: pubkey.to_owned(),
            enroll_state: "approved".to_owned(),
            push_endpoint: String::new(),
            push_kind: String::new(),
            created_at: now,
            last_seen_at: now,
            revoked_at: None,
        });
        let Ok(device) = created else {
            return error_response(500, "internal", "failed to create device");
        };
        self.audit(
            &auth.user.id,
            &device.id,
            "device_registered",
            &format!("{kind}:{name}"),
            &client_ip(request),
        );
        let Ok((access, exp_ms)) = issue_access_token(
            &self.signing,
            &auth.user.id,
            &device.id,
            self.access_ttl_secs(),
            now / 1000,
        ) else {
            return error_response(500, "internal", "failed to issue device token");
        };
        let Ok((raw_refresh, hash_refresh)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate refresh token");
        };
        if self
            .store
            .create_refresh_token(
                &uuid_v4(),
                &auth.user.id,
                &uuid_v4(),
                &hash_refresh,
                &device.id,
                now + self.refresh_ttl_ms(),
            )
            .is_err()
        {
            return error_response(500, "internal", "failed to store refresh token");
        }
        json_response(
            200,
            &serde_json::json!({
                "device_id": device.id,
                "device": device_json(&device),
                "access_token": access,
                "refresh_token": raw_refresh,
                "expires_at_ms": exp_ms,
            }),
        )
    }

    /// `/devices`（GET）：列出用户的设备并附在线标记。
    pub fn handle_list_devices(&self, auth: Option<&AuthContext>) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let Ok(devices) = self.store.list_devices_by_user(&auth.user.id) else {
            return error_response(500, "internal", "failed to list devices");
        };
        let items: Vec<serde_json::Value> = devices
            .iter()
            .map(|device| {
                let online = self
                    .is_device_online
                    .as_ref()
                    .map(|probe| probe(&device.id))
                    .unwrap_or(false);
                let mut value = device_json(device);
                if let Some(object) = value.as_object_mut() {
                    object.insert("online".to_owned(), serde_json::Value::Bool(online));
                }
                value
            })
            .collect();
        json_response(200, &serde_json::json!({ "devices": items }))
    }

    /// `/devices/enroll`：bridge 创建配对请求（6 位数字短码 + 轮询令牌）。
    pub fn handle_enroll_create(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        if auth.device_id.is_empty() {
            return error_response(403, "device_required", "must register bridge device first");
        }
        let bridge = self.store.get_device(&auth.device_id);
        let Ok(bridge) = bridge else {
            return error_response(
                403,
                "bridge_device_required",
                "valid bridge device credential required",
            );
        };
        if bridge.kind != "bridge" || bridge.revoked_at.is_some() {
            return error_response(
                403,
                "bridge_device_required",
                "valid bridge device credential required",
            );
        }
        let Ok(user_code) = random_code(6, "0123456789") else {
            return error_response(500, "internal", "failed to generate user_code");
        };
        let Ok((poll_token, _)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate poll_token");
        };
        let enroll_id = uuid_v4();
        let expires_at = self.store.now_ms() + 5 * 60 * 1000;
        if self
            .store
            .create_enrollment(crate::store::Enrollment {
                id: enroll_id.clone(),
                bridge_device_id: bridge.id.clone(),
                user_code: user_code.clone(),
                poll_token: poll_token.clone(),
                user_id: auth.user.id.clone(),
                phone_device_id: String::new(),
                phone_pubkey: String::new(),
                approved_at: None,
                expires_at,
            })
            .is_err()
        {
            return error_response(500, "internal", "failed to create enrollment");
        }
        self.audit(
            &auth.user.id,
            &bridge.id,
            "enroll_created",
            &enroll_id,
            &client_ip(request),
        );
        json_response(
            200,
            &serde_json::json!({
                "enroll_id": enroll_id,
                "user_code": user_code,
                "poll_token": poll_token,
                "expires_at": expires_at,
            }),
        )
    }

    /// `/devices/enroll/poll`：bridge 轮询配对状态。
    pub fn handle_enroll_poll(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let token = request
            .query_params()
            .into_iter()
            .find(|(key, _)| key == "token")
            .map(|(_, value)| value)
            .unwrap_or_default();
        if token.is_empty() {
            return error_response(400, "invalid_request", "token required");
        }
        let Ok(enrollment) = self.store.get_enrollment_by_poll_token(&token) else {
            return error_response(404, "not_found", "enrollment not found");
        };
        if enrollment.bridge_device_id != auth.device_id {
            return error_response(403, "forbidden", "enrollment belongs to another device");
        }
        if enrollment.approved_at.is_some() {
            return json_response(
                200,
                &serde_json::json!({
                    "status": "approved",
                    "user_id": enrollment.user_id,
                    "phone_device_id": enrollment.phone_device_id,
                    "phone_pubkey": enrollment.phone_pubkey,
                }),
            );
        }
        if self.store.now_ms() > enrollment.expires_at {
            return json_response(200, &serde_json::json!({ "status": "expired" }));
        }
        json_response(200, &serde_json::json!({ "status": "pending" }))
    }

    /// `/devices/enroll/approve`：手机批准配对。
    pub fn handle_enroll_approve(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        if !self.allow(&format!("enroll:{}", auth.user.id)) {
            return error_response(429, "rate_limited", "too many attempts");
        }
        let body = json_body(request);
        let text_field = |name: &str| {
            body.get(name)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let mut enroll_id = text_field("enroll_id");
        if enroll_id.is_empty() {
            enroll_id = text_field("eid");
        }
        let user_code = text_field("user_code");
        if enroll_id.is_empty() && user_code.is_empty() {
            return error_response(400, "invalid_request", "enroll_id or user_code required");
        }
        let mut phone_id = text_field("device_id");
        if phone_id.is_empty() {
            phone_id = auth.device_id.clone();
        }
        if phone_id.is_empty() {
            return error_response(400, "device_required", "phone device_id required");
        }
        let phone = self.store.get_device(&phone_id);
        let Ok(phone) = phone else {
            return error_response(403, "invalid_phone_device", "valid phone device required");
        };
        if phone.user_id != auth.user.id || phone.kind != "phone" || phone.revoked_at.is_some() {
            return error_response(403, "invalid_phone_device", "valid phone device required");
        }
        let approved =
            self.store
                .approve_enrollment(&enroll_id, user_code.trim(), &auth.user.id, &phone);
        let enrollment = match approved {
            Ok(enrollment) => enrollment,
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "enrollment not found");
            }
            Err(StoreError::Expired) => {
                return error_response(410, "expired", "enrollment expired");
            }
            Err(StoreError::Used) => {
                return error_response(409, "already_used", "enrollment already approved");
            }
            Err(_) => return error_response(500, "internal", "failed to approve enrollment"),
        };
        let bridge = self.store.get_device(&enrollment.bridge_device_id).ok();
        self.audit(
            &auth.user.id,
            &phone.id,
            "enroll_approved",
            &enrollment.bridge_device_id,
            &client_ip(request),
        );
        json_response(
            200,
            &serde_json::json!({
                "ok": true,
                "enroll_id": enrollment.id,
                "bridge_device_id": enrollment.bridge_device_id,
                "bridge_name": bridge.as_ref().map(|device| device.name.clone()).unwrap_or_default(),
                "bridge_pubkey": bridge.as_ref().map(|device| device.pubkey.clone()).unwrap_or_default(),
            }),
        )
    }

    /// `DELETE /devices/:id`：吊销设备。
    pub fn handle_revoke_device(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        match self.store.revoke_device(&auth.user.id, device_id) {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "device not found");
            }
            Err(_) => return error_response(500, "internal", "failed to revoke device"),
        }
        self.audit(
            &auth.user.id,
            device_id,
            "device_revoked",
            "",
            &client_ip(request),
        );
        if let Some(callback) = &self.on_device_revoked {
            callback(device_id);
        }
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// `PUT /devices/:id/push`：设置离线推送端点。
    pub fn handle_set_device_push(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        if !body.is_object() {
            return error_response(400, "invalid_request", "invalid json body");
        }
        let endpoint = body
            .get("endpoint")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let kind_raw = body
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let endpoint = match push::validate_endpoint(endpoint, self.push_allow_private) {
            Ok(endpoint) => endpoint,
            Err(error) => return error_response(400, "invalid_push_endpoint", &error),
        };
        let kind = match push::normalize_kind(kind_raw) {
            Ok(kind) => kind,
            Err(error) => return error_response(400, "invalid_push_kind", &error),
        };
        match self
            .store
            .set_device_push(&auth.user.id, device_id, &endpoint.url, &kind)
        {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "phone device not found");
            }
            Err(_) => return error_response(500, "internal", "failed to save push endpoint"),
        }
        self.audit(
            &auth.user.id,
            device_id,
            "device_push_updated",
            &kind,
            &client_ip(request),
        );
        json_response(
            200,
            &serde_json::json!({
                "ok": true,
                "push_endpoint": endpoint.url,
                "push_kind": kind,
            }),
        )
    }

    /// `DELETE /devices/:id/push`：清除离线推送端点。
    pub fn handle_clear_device_push(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        match self.store.clear_device_push(&auth.user.id, device_id) {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "device not found");
            }
            Err(_) => return error_response(500, "internal", "failed to clear push endpoint"),
        }
        self.audit(
            &auth.user.id,
            device_id,
            "device_push_cleared",
            "",
            &client_ip(request),
        );
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// `POST /devices/:id/push/test`：向该手机发送一条测试推送。
    pub fn handle_test_device_push(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let device = match self.store.get_device(device_id) {
            Ok(device)
                if device.revoked_at.is_none()
                    && device.user_id == auth.user.id
                    && device.kind == "phone" =>
            {
                device
            }
            _ => return error_response(404, "not_found", "phone device not found"),
        };
        if device.push_endpoint.trim().is_empty() {
            return error_response(
                400,
                "push_not_configured",
                "push endpoint is not configured for this device",
            );
        }
        let sender = Sender::new();
        let sender = if self.push_allow_private {
            sender.with_allow_private()
        } else {
            sender
        };
        let notification = Notification {
            version: 1,
            kind: "test".to_owned(),
            timestamp: self.store.now_ms(),
            ..Default::default()
        };
        let request_built = sender.build_request(
            &device.id,
            &device.push_endpoint,
            &device.push_kind,
            &notification,
            self.store.now_ms(),
        );
        let push_request = match request_built {
            Ok(Some(request)) => request,
            Ok(None) => return json_response(200, &serde_json::json!({ "ok": true })),
            Err(error) => return error_response(502, "push_delivery_failed", &error),
        };
        let delivered = match &self.push_transport {
            Some(transport) => {
                push::deliver(&|http_request| transport(http_request), &push_request)
            }
            None => {
                let transport = crate::runtime::http::CurlTransport::default();
                push::deliver(
                    &|http_request| {
                        crate::runtime::http::HttpTransport::request(&transport, http_request)
                    },
                    &push_request,
                )
            }
        };
        match delivered {
            Ok(()) => {
                let _ = request;
                json_response(200, &serde_json::json!({ "ok": true }))
            }
            Err(error) => error_response(502, "push_delivery_failed", &error),
        }
    }

    /// `GET /auth/device/approve`：返回内嵌批准页（`Cache-Control: no-store`）。
    pub fn handle_device_approve_page() -> HttpResponse {
        let html = include_str!("device_approve.html");
        HttpResponse {
            status: 200,
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("Cache-Control".to_owned(), "no-store".to_owned()),
            ],
            body: html.as_bytes().to_vec(),
        }
    }

    /// `POST /auth/device/approve`：用户批准设备码。
    pub fn handle_device_approve(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        let user_code = body
            .get("user_code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if user_code.is_empty() {
            return error_response(400, "invalid_request", "user_code required");
        }
        let normalized = user_code.trim().to_uppercase();
        match self.store.approve_device_code(&normalized, &auth.user.id) {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "user_code not found");
            }
            Err(StoreError::Expired) => return error_response(410, "expired", "user_code expired"),
            Err(StoreError::Used) => {
                return error_response(409, "already_used", "user_code already approved");
            }
            Err(_) => return error_response(500, "internal", "failed to approve device_code"),
        }
        self.audit(
            &auth.user.id,
            "",
            "device_code_approved",
            user_code,
            &client_ip(request),
        );
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// `POST /auth/device/token`：设备轮询换取令牌。
    pub fn handle_device_token(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let device_code = body
            .get("device_code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if device_code.is_empty() {
            return error_response(400, "invalid_request", "device_code required");
        }
        let record = match self.store.consume_approved_device_code(device_code) {
            Ok(record) => record,
            Err(StoreError::Expired) => {
                return error_response(410, "expired", "device_code expired");
            }
            Err(_) => return error_response(404, "not_found", "device_code not found"),
        };
        if record.approved_at.is_none() || record.user_id.is_empty() {
            return json_response(202, &serde_json::json!({ "status": "pending" }));
        }
        match self.store.get_user_by_id(&record.user_id) {
            Ok(user) if user.disabled_at.is_none() => {}
            _ => return error_response(403, "account_disabled", "account is disabled"),
        }
        self.issue_token_pair(&record.user_id, "")
    }
}

/// 设备记录的 JSON 形状（与基线 `store.Device` 标签一致）。
pub fn device_json(device: &Device) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "id".to_owned(),
        serde_json::Value::String(device.id.clone()),
    );
    if !device.user_id.is_empty() {
        object.insert(
            "user_id".to_owned(),
            serde_json::Value::String(device.user_id.clone()),
        );
    }
    object.insert(
        "kind".to_owned(),
        serde_json::Value::String(device.kind.clone()),
    );
    object.insert(
        "name".to_owned(),
        serde_json::Value::String(device.name.clone()),
    );
    object.insert(
        "pubkey".to_owned(),
        serde_json::Value::String(device.pubkey.clone()),
    );
    object.insert(
        "enroll_state".to_owned(),
        serde_json::Value::String(device.enroll_state.clone()),
    );
    if !device.push_endpoint.is_empty() {
        object.insert(
            "push_endpoint".to_owned(),
            serde_json::Value::String(device.push_endpoint.clone()),
        );
    }
    if !device.push_kind.is_empty() {
        object.insert(
            "push_kind".to_owned(),
            serde_json::Value::String(device.push_kind.clone()),
        );
    }
    object.insert(
        "created_at".to_owned(),
        serde_json::Value::from(device.created_at),
    );
    object.insert(
        "last_seen_at".to_owned(),
        serde_json::Value::from(device.last_seen_at),
    );
    if let Some(revoked_at) = device.revoked_at {
        object.insert("revoked_at".to_owned(), serde_json::Value::from(revoked_at));
    }
    serde_json::Value::Object(object)
}

impl AuthServer {
    /// 由 Bearer 令牌或 MFA 工单解析用户；返回 `(用户, 是否来自工单)`。
    ///
    /// # Errors
    /// 无凭证、令牌/工单无效、设备吊销或账号禁用时返回错误文案。
    pub fn resolve_user_from_auth_or_ticket(
        &self,
        request: &HttpRequest,
        mfa_ticket: &str,
    ) -> Result<(User, bool), String> {
        let header = request.header("authorization").unwrap_or("");
        if header.starts_with("Bearer ") {
            let Some((user_id, device_id)) = self.authenticate(&request.headers) else {
                return Err("invalid bearer token".to_owned());
            };
            if !device_id.is_empty() {
                match self.store.get_device(&device_id) {
                    Ok(device) if device.revoked_at.is_none() => {}
                    _ => return Err("device revoked".to_owned()),
                }
            }
            let user = self
                .store
                .get_user_by_id(&user_id)
                .map_err(|error| error.to_string())?;
            if user.disabled_at.is_some() {
                return Err("account disabled".to_owned());
            }
            return Ok((user, false));
        }
        if !mfa_ticket.is_empty() {
            let user_id = self
                .store
                .get_mfa_ticket(mfa_ticket)
                .map_err(|error| error.to_string())?;
            let user = self
                .store
                .get_user_by_id(&user_id)
                .map_err(|error| error.to_string())?;
            if user.disabled_at.is_some() {
                return Err("account disabled".to_owned());
            }
            return Ok((user, true));
        }
        Err("authorization or mfa_ticket required".to_owned())
    }

    fn verify_totp_no_replay(&self, user_id: &str, secret: &str, code: &str) -> bool {
        let now_secs = u64::try_from(self.store.now_ms() / 1000).unwrap_or(0);
        match self.totp_replay.lock() {
            Ok(mut guard) => verify_totp_code(&mut guard, user_id, secret, code, now_secs),
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                verify_totp_code(&mut guard, user_id, secret, code, now_secs)
            }
        }
    }

    /// `/auth/totp/enroll`：生成并保存待确认的 TOTP 密钥。
    pub fn handle_totp_enroll(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let ticket = body
            .get("mfa_ticket")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let user = match self.resolve_user_from_auth_or_ticket(request, ticket) {
            Ok((user, _)) => user,
            Err(error) => return error_response(401, "unauthorized", &error),
        };
        if user.totp_enabled {
            return error_response(409, "totp_already_enabled", "totp already enabled");
        }
        let Ok(secret) = generate_totp_secret() else {
            return error_response(500, "internal", "failed to generate totp secret");
        };
        match self.store.set_user_totp_secret(&user.id, &secret) {
            Ok(()) => {}
            Err(StoreError::Used) => {
                return error_response(409, "totp_already_enabled", "totp already enabled");
            }
            Err(_) => return error_response(500, "internal", "failed to save totp secret"),
        }
        json_response(
            200,
            &serde_json::json!({
                "secret": secret,
                "otpauth_uri": otpauth_uri(&user.login, &secret),
            }),
        )
    }

    /// `/auth/totp/confirm`：确认 TOTP 码并生成恢复码；来自工单时同时下发令牌对。
    pub fn handle_totp_confirm(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let ticket = body
            .get("mfa_ticket")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if code.is_empty() {
            return error_response(400, "invalid_request", "code required");
        }
        let (user, via_ticket) = match self.resolve_user_from_auth_or_ticket(request, ticket) {
            Ok(result) => result,
            Err(error) => return error_response(401, "unauthorized", &error),
        };
        if user.totp_secret.is_empty() {
            return error_response(400, "totp_not_enrolled", "call /auth/totp/enroll first");
        }
        if !self.verify_totp_no_replay(&user.id, &user.totp_secret, code.trim()) {
            return error_response(401, "invalid_totp", "invalid totp code");
        }
        let Ok(codes) = generate_recovery_codes() else {
            return error_response(500, "internal", "failed to generate recovery codes");
        };
        let mut hashes = Vec::with_capacity(codes.len());
        for code in &codes {
            match hash_recovery_code(code) {
                Ok(hash) => hashes.push(hash),
                Err(_) => {
                    return error_response(500, "internal", "failed to hash recovery code");
                }
            }
        }
        if self.store.enable_user_totp(&user.id, &hashes).is_err() {
            return error_response(500, "internal", "failed to enable totp");
        }
        self.audit(
            &user.id,
            "",
            "totp_enabled",
            &user.login,
            &client_ip(request),
        );
        if via_ticket {
            if self.store.consume_mfa_ticket(ticket).is_err() {
                return error_response(401, "invalid_ticket", "mfa ticket invalid");
            }
            let now = self.store.now_ms();
            let Ok((access, exp_ms)) = issue_access_token(
                &self.signing,
                &user.id,
                "",
                self.access_ttl_secs(),
                now / 1000,
            ) else {
                return error_response(500, "internal", "failed to issue access token");
            };
            let Ok((raw_refresh, hash_refresh)) = generate_opaque_token() else {
                return error_response(500, "internal", "failed to generate refresh token");
            };
            if self
                .store
                .create_refresh_token(
                    &uuid_v4(),
                    &user.id,
                    &uuid_v4(),
                    &hash_refresh,
                    "",
                    now + self.refresh_ttl_ms(),
                )
                .is_err()
            {
                return error_response(500, "internal", "failed to persist refresh token");
            }
            return json_response(
                200,
                &serde_json::json!({
                    "recovery_codes": codes,
                    "access_token": access,
                    "refresh_token": raw_refresh,
                    "expires_at_ms": exp_ms,
                    "user_id": user.id,
                }),
            );
        }
        json_response(200, &serde_json::json!({ "recovery_codes": codes }))
    }

    /// `/auth/totp/verify`：用工单 + TOTP/恢复码换取令牌对。
    pub fn handle_totp_verify(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let ticket = body
            .get("mfa_ticket")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if ticket.is_empty() || code.is_empty() {
            return error_response(400, "invalid_request", "mfa_ticket and code required");
        }
        if !self.allow(&format!("totp:{ticket}")) {
            return error_response(429, "rate_limited", "too many attempts");
        }
        let Ok(user_id) = self.store.get_mfa_ticket(ticket) else {
            return error_response(401, "invalid_ticket", "mfa ticket invalid or expired");
        };
        let user = match self.store.get_user_by_id(&user_id) {
            Ok(user) if user.disabled_at.is_none() => user,
            _ => return error_response(403, "account_disabled", "user unavailable"),
        };
        if !user.totp_enabled {
            return error_response(
                428,
                "totp_enroll_required",
                "must enroll and confirm totp first",
            );
        }
        let trimmed = code.trim();
        let mut valid = self.verify_totp_no_replay(&user.id, &user.totp_secret, trimmed);
        if !valid && let Ok(hashes) = self.store.list_unused_recovery_hashes(&user.id) {
            for hash in hashes {
                if verify_recovery_code(trimmed, &hash)
                    && self.store.mark_recovery_code_used(&user.id, &hash).is_ok()
                {
                    valid = true;
                    self.audit(&user.id, "", "recovery_code_used", "", &client_ip(request));
                    break;
                }
            }
        }
        if !valid {
            self.audit(&user.id, "", "totp_failed", "", &client_ip(request));
            return error_response(401, "invalid_totp", "invalid totp or recovery code");
        }
        if self.store.consume_mfa_ticket(ticket).is_err() {
            return error_response(401, "invalid_ticket", "mfa ticket already used");
        }
        self.audit(&user.id, "", "totp_verified", "", &client_ip(request));
        self.issue_token_pair(&user.id, "")
    }
}

/// GitHub 用户信息（`/user` 应答里用到的字段）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitHubUser {
    /// GitHub 数字 id。
    pub id: i64,
    /// 登录名。
    pub login: String,
    /// 展示名。
    pub name: String,
    /// 头像地址。
    pub avatar_url: String,
}

fn redirect_response(location: &str) -> HttpResponse {
    HttpResponse {
        status: 302,
        headers: vec![("Location".to_owned(), location.to_owned())],
        body: Vec::new(),
    }
}

impl AuthServer {
    fn query_value(request: &HttpRequest, key: &str) -> String {
        request
            .query_params()
            .into_iter()
            .find(|(name, _)| crate::auth::http::query_unescape(name) == key)
            .map(|(_, value)| crate::auth::http::query_unescape(&value))
            .unwrap_or_default()
    }

    fn transport_request(
        &self,
        request: &crate::runtime::http::HttpRequest,
    ) -> Result<crate::runtime::http::HttpResponse, String> {
        match &self.http_transport {
            Some(transport) => transport(request),
            None => {
                let transport = crate::runtime::http::CurlTransport::default();
                crate::runtime::http::HttpTransport::request(&transport, request)
            }
        }
    }

    /// `GET /auth/github/start`：生成 state 并重定向到 GitHub 授权页。
    pub fn handle_github_start(&self, request: &HttpRequest) -> HttpResponse {
        let redirect_uri = Self::query_value(request, "redirect_uri");
        if !allowed_redirect_uri(&self.config.public_url, &redirect_uri) {
            return error_response(400, "invalid_redirect_uri", "redirect_uri not allowlisted");
        }
        let redirect_uri = default_redirect_uri(&self.config.public_url, &redirect_uri);
        let Ok((state, _)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate state");
        };
        let expires_at = self.store.now_ms() + 5 * 60 * 1000;
        if self
            .store
            .create_oauth_state(&state, &redirect_uri, expires_at)
            .is_err()
        {
            return error_response(500, "internal", "failed to persist state");
        }
        redirect_response(&github_authorize_url(
            &self.config.public_url,
            &self.github_web_url,
            &self.config.gh_client_id,
            &state,
            &redirect_uri,
        ))
    }

    /// 用授权码换取 GitHub 访问令牌，再拉取用户资料。
    ///
    /// # Errors
    /// HTTP 失败、非 200、缺少字段时返回错误描述。
    pub fn exchange_github_code(&self, code: &str) -> Result<GitHubUser, String> {
        let form = encode_query(&[
            ("client_id", &self.config.gh_client_id),
            ("client_secret", &self.config.gh_client_secret),
            ("code", code),
        ]);
        let token_url = format!(
            "{}/login/oauth/access_token",
            self.github_web_url.trim_end_matches('/')
        );
        let token_response = self.transport_request(&crate::runtime::http::HttpRequest {
            method: "POST".to_owned(),
            url: token_url,
            headers: vec![
                ("Accept".to_owned(), "application/json".to_owned()),
                (
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ),
            ],
            body: Some(form.into_bytes()),
            timeout_secs: 8,
            max_body_bytes: 1 << 20,
        })?;
        if token_response.status != 200 {
            return Err(format!("github token status {}", token_response.status));
        }
        let token_body: serde_json::Value =
            serde_json::from_slice(&token_response.body).map_err(|error| error.to_string())?;
        let access_token = token_body
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if access_token.is_empty() {
            let reason = token_body
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            return Err(format!("missing access_token: {reason}"));
        }
        let user_url = format!("{}/user", self.github_api_url.trim_end_matches('/'));
        let user_response = self.transport_request(&crate::runtime::http::HttpRequest {
            method: "GET".to_owned(),
            url: user_url,
            headers: vec![
                ("Authorization".to_owned(), format!("Bearer {access_token}")),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: None,
            timeout_secs: 8,
            max_body_bytes: 1 << 20,
        })?;
        if user_response.status != 200 {
            return Err(format!("github user status {}", user_response.status));
        }
        let user_body: serde_json::Value =
            serde_json::from_slice(&user_response.body).map_err(|error| error.to_string())?;
        let id = user_body
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let login = user_body
            .get("login")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        if id == 0 || login.is_empty() {
            return Err("invalid github user response".to_owned());
        }
        Ok(GitHubUser {
            id,
            login,
            name: user_body
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            avatar_url: user_body
                .get("avatar_url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    }

    /// `GET /auth/github/callback`：消费 state、换令牌、落用户并回跳或直接登录。
    pub fn handle_github_callback(&self, request: &HttpRequest) -> HttpResponse {
        let code = Self::query_value(request, "code");
        let state = Self::query_value(request, "state");
        if code.is_empty() || state.is_empty() {
            return error_response(400, "invalid_request", "missing code or state");
        }
        let Ok(redirect_uri) = self.store.consume_oauth_state(&state) else {
            return error_response(400, "invalid_state", "oauth state invalid or expired");
        };
        let Ok(gh_user) = self.exchange_github_code(&code) else {
            return error_response(502, "oauth_failed", "github oauth exchange failed");
        };
        if !self.config.gh_allowed_logins.is_empty()
            && !self
                .config
                .gh_allowed_logins
                .iter()
                .any(|login| login == &gh_user.login)
        {
            self.audit("", "", "login_denied", &gh_user.login, &client_ip(request));
            return error_response(403, "login_denied", "github user not allowlisted");
        }
        let Ok(user) = self.store.upsert_github_user(
            &uuid_v4(),
            gh_user.id,
            &gh_user.login,
            &gh_user.name,
            &gh_user.avatar_url,
        ) else {
            return error_response(500, "internal", "failed to upsert user");
        };
        if user.disabled_at.is_some() {
            return error_response(403, "account_disabled", "account is disabled");
        }
        if redirect_uri.starts_with("sidekick://")
            || is_browser_redirect(&self.config.public_url, &redirect_uri)
        {
            let Ok((app_code, _)) = generate_opaque_token() else {
                return error_response(500, "internal", "failed to generate auth code");
            };
            let expires_at = self.store.now_ms() + 2 * 60 * 1000;
            if self
                .store
                .create_auth_code(&app_code, &user.id, expires_at)
                .is_err()
            {
                return error_response(500, "internal", "failed to save auth code");
            }
            self.audit(
                &user.id,
                "",
                "login_oauth",
                &user.login,
                &client_ip(request),
            );
            let target = append_query_param(&redirect_uri, "code", &app_code);
            return redirect_response(&target);
        }
        self.audit(
            &user.id,
            "",
            "login_oauth",
            &user.login,
            &client_ip(request),
        );
        self.respond_login_result(&user, "")
    }
}

/// 在 URL 上设置查询参数（保留其它参数并按 key 字典序重排，与 Go `url.Values.Encode` 相同）。
pub fn append_query_param(uri: &str, key: &str, value: &str) -> String {
    let (base, query) = match uri.split_once('?') {
        Some((base, query)) => (base, query),
        None => (uri, ""),
    };
    let mut params: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, raw)) => (name.to_owned(), raw.to_owned()),
            None => (pair.to_owned(), String::new()),
        })
        .collect();
    params.retain(|(name, _)| name != key);
    params.push((key.to_owned(), value.to_owned()));
    let refs: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, raw)| (name.as_str(), raw.as_str()))
        .collect();
    format!("{base}?{}", encode_query(&refs))
}

/// 审计直方图里视作「负面」的事件名（控制台标红用）。
pub const NEGATIVE_EVENTS: &[&str] = &[
    "login_denied",
    "account_disabled",
    "device_revoked",
    "device_revoke",
    "refresh_replay",
    "totp_failed",
    "admin_user_patched",
    "device_code_denied",
];

/// 一天的审计活动桶。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditDaily {
    /// 当天零点（Unix 毫秒）。
    pub day_start: i64,
    /// 事件总数。
    pub total: i64,
    /// 负面事件数。
    pub negative: i64,
}

/// 审计事件 JSON（与基线 `store.AuditEvent` 标签一致）。
pub fn audit_event_json(event: &crate::store::AuditEvent) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("id".to_owned(), serde_json::Value::from(event.id));
    if !event.user_id.is_empty() {
        object.insert(
            "user_id".to_owned(),
            serde_json::Value::String(event.user_id.clone()),
        );
    }
    if !event.device_id.is_empty() {
        object.insert(
            "device_id".to_owned(),
            serde_json::Value::String(event.device_id.clone()),
        );
    }
    object.insert(
        "event".to_owned(),
        serde_json::Value::String(event.event.clone()),
    );
    if !event.detail.is_empty() {
        object.insert(
            "detail".to_owned(),
            serde_json::Value::String(event.detail.clone()),
        );
    }
    if !event.ip.is_empty() {
        object.insert("ip".to_owned(), serde_json::Value::String(event.ip.clone()));
    }
    object.insert("ts".to_owned(), serde_json::Value::from(event.ts));
    serde_json::Value::Object(object)
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// 把审计事件按天分桶（`from_day_start` 为第一天零点，UTC；超出范围的行忽略）。
pub fn bucket_audit_days(
    rows: &[crate::store::AuditEventCount],
    from_day_start: i64,
    days: usize,
) -> Vec<AuditDaily> {
    let mut buckets: Vec<AuditDaily> = (0..days)
        .map(|index| AuditDaily {
            day_start: from_day_start + DAY_MS * index as i64,
            total: 0,
            negative: 0,
        })
        .collect();
    for row in rows {
        let offset = (row.ts - from_day_start).div_euclid(DAY_MS);
        if offset < 0 || offset >= days as i64 {
            continue;
        }
        let bucket = &mut buckets[offset as usize];
        bucket.total += 1;
        if NEGATIVE_EVENTS.iter().any(|name| *name == row.event) {
            bucket.negative += 1;
        }
    }
    buckets
}

impl AuthServer {
    fn decoded_query(request: &HttpRequest, key: &str) -> Option<String> {
        request
            .query_params()
            .into_iter()
            .find(|(name, _)| crate::auth::http::query_unescape(name) == key)
            .map(|(_, value)| crate::auth::http::query_unescape(&value))
    }

    /// `GET /admin/users`：用户列表 + 每用户审计足迹。
    pub fn handle_admin_users(&self, auth: Option<&AuthContext>) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let _ = auth;
        let Ok(users) = self.store.list_users() else {
            return error_response(500, "internal", "failed to list users");
        };
        let Ok(activity) = self.store.user_activity_by_user() else {
            return error_response(500, "internal", "failed to aggregate user activity");
        };
        let views: Vec<serde_json::Value> = users
            .iter()
            .map(|user| {
                let mut object = serde_json::Map::new();
                object.insert("id".to_owned(), serde_json::Value::String(user.id.clone()));
                object.insert("gh_id".to_owned(), serde_json::Value::from(user.gh_id));
                object.insert(
                    "login".to_owned(),
                    serde_json::Value::String(user.login.clone()),
                );
                object.insert(
                    "display_name".to_owned(),
                    serde_json::Value::String(user.display_name.clone()),
                );
                if !user.avatar_url.is_empty() {
                    object.insert(
                        "avatar_url".to_owned(),
                        serde_json::Value::String(user.avatar_url.clone()),
                    );
                }
                object.insert(
                    "totp_enabled".to_owned(),
                    serde_json::Value::Bool(user.totp_enabled),
                );
                if let Some(disabled_at) = user.disabled_at {
                    object.insert(
                        "disabled_at".to_owned(),
                        serde_json::Value::from(disabled_at),
                    );
                }
                object.insert(
                    "created_at".to_owned(),
                    serde_json::Value::from(user.created_at),
                );
                let mut last_seen_at = 0i64;
                let mut audit_events = 0i64;
                if let Some(stats) = activity.get(&user.id) {
                    last_seen_at = stats.last_seen;
                    audit_events = stats.events;
                }
                if last_seen_at != 0 {
                    object.insert(
                        "last_seen_at".to_owned(),
                        serde_json::Value::from(last_seen_at),
                    );
                }
                object.insert(
                    "audit_events".to_owned(),
                    serde_json::Value::from(audit_events),
                );
                serde_json::Value::Object(object)
            })
            .collect();
        json_response(200, &serde_json::json!({ "users": views }))
    }

    /// `GET /admin/audit`：分页审计事件。
    pub fn handle_admin_audit(&self, request: &HttpRequest) -> HttpResponse {
        let limit = Self::decoded_query(request, "limit")
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0);
        let offset = Self::decoded_query(request, "offset")
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0);
        let Ok(events) = self.store.list_audit_events(limit, offset) else {
            return error_response(500, "internal", "failed to list audit events");
        };
        let items: Vec<serde_json::Value> = events.iter().map(audit_event_json).collect();
        json_response(200, &serde_json::json!({ "events": items }))
    }

    /// `GET /admin/audit/stats`：最近 `days` 天（默认 14、上限 90）的每日事件计数。
    pub fn handle_admin_audit_stats(&self, request: &HttpRequest) -> HttpResponse {
        let days = Self::decoded_query(request, "days")
            .and_then(|raw| raw.parse::<i64>().ok())
            .filter(|days| *days > 0 && *days <= 90)
            .unwrap_or(14) as usize;
        let now_ms = self.store.now_ms();
        let today_start = now_ms.div_euclid(DAY_MS) * DAY_MS;
        let from_day_start = today_start - DAY_MS * (days as i64 - 1);
        let Ok(rows) = self.store.audit_event_counts_since(from_day_start, 20_000) else {
            return error_response(500, "internal", "failed to aggregate audit events");
        };
        let buckets = bucket_audit_days(&rows, from_day_start, days);
        let days_json: Vec<serde_json::Value> = buckets
            .iter()
            .map(|bucket| {
                serde_json::json!({
                    "day_start": bucket.day_start,
                    "total": bucket.total,
                    "negative": bucket.negative,
                })
            })
            .collect();
        json_response(200, &serde_json::json!({ "days": days_json }))
    }

    /// `PATCH /admin/users/:id`：启用/禁用用户；禁用时吊销其全部设备连接。
    pub fn handle_admin_patch_user(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        target_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        let Some(disabled) = body.get("disabled").and_then(serde_json::Value::as_bool) else {
            return error_response(400, "invalid_request", "disabled bool required");
        };
        match self.store.set_user_disabled(target_id, disabled) {
            Ok(()) => {}
            Err(StoreError::NotFound) => return error_response(404, "not_found", "user not found"),
            Err(_) => return error_response(500, "internal", "failed to update user"),
        }
        if disabled
            && let Some(callback) = &self.on_device_revoked
            && let Ok(devices) = self.store.list_devices_by_user(target_id)
        {
            for device in devices {
                callback(&device.id);
            }
        }
        self.audit(
            &auth.user.id,
            "",
            "admin_user_patched",
            &format!("{target_id}:disabled={disabled}"),
            &client_ip(request),
        );
        json_response(200, &serde_json::json!({ "ok": true }))
    }
}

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
