//! Relay 认证服务的纯逻辑部分：路由表、重定向白名单、TOTP 与防重放。
//!
//! 对照基线 `internal/auth/server.go`。HTTP 处理函数与存储写入留在服务层，
//! 这里只保留可以在没有网络与数据库的情况下断言的部分。

use std::collections::BTreeMap;

use sha1::{Digest, Sha1};

/// 管理界面的挂载前缀（与 `adminui.BasePath` 一致）。
pub const ADMIN_UI_BASE_PATH: &str = "/admin/ui";

/// 路由附加的限流档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimit {
    /// 不限流。
    None,
    /// `/auth` 组级限流。
    Group,
    /// 处理函数上再加一层（登录/注册类）。
    Double,
}

/// 一条路由声明。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    /// HTTP 方法。
    pub method: &'static str,
    /// 路径模式（`:` 开头的段为参数）。
    pub pattern: &'static str,
    /// 处理函数名（与基线一致，便于对照）。
    pub handler: &'static str,
    /// 是否需要 Bearer 鉴权。
    pub auth: bool,
    /// 是否仅管理员。
    pub admin: bool,
    /// 限流档位。
    pub rate_limit: RateLimit,
}

/// 完整路由表（顺序与基线 `Server.Router` 一致）。
pub fn routes() -> Vec<Route> {
    vec![
        Route {
            method: "GET",
            pattern: "/auth/github/start",
            handler: "handle_github_start",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "GET",
            pattern: "/auth/github/callback",
            handler: "handle_github_callback",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/token/exchange",
            handler: "handle_token_exchange",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/device/code",
            handler: "handle_device_code",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "GET",
            pattern: "/auth/device/approve",
            handler: "handle_device_approve_page",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "GET",
            pattern: "/auth/relay",
            handler: "handle_relay_info",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/dev/login",
            handler: "handle_dev_login",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Double,
        },
        Route {
            method: "POST",
            pattern: "/auth/device/approve",
            handler: "handle_device_approve",
            auth: true,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/device/token",
            handler: "handle_device_token",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/totp/verify",
            handler: "handle_totp_verify",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/totp/enroll",
            handler: "handle_totp_enroll",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/totp/confirm",
            handler: "handle_totp_confirm",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/token/refresh",
            handler: "handle_token_refresh",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/auth/logout",
            handler: "handle_logout",
            auth: false,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "POST",
            pattern: "/devices",
            handler: "handle_create_device",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "POST",
            pattern: "/devices/pair",
            handler: "handle_create_device",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "GET",
            pattern: "/devices",
            handler: "handle_list_devices",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "POST",
            pattern: "/devices/enroll",
            handler: "handle_enroll_create",
            auth: true,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "GET",
            pattern: "/devices/enroll/poll",
            handler: "handle_enroll_poll",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "POST",
            pattern: "/devices/enroll/approve",
            handler: "handle_enroll_approve",
            auth: true,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "PUT",
            pattern: "/devices/:id/push",
            handler: "handle_set_device_push",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "DELETE",
            pattern: "/devices/:id/push",
            handler: "handle_clear_device_push",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "POST",
            pattern: "/devices/:id/push/test",
            handler: "handle_test_device_push",
            auth: true,
            admin: false,
            rate_limit: RateLimit::Group,
        },
        Route {
            method: "DELETE",
            pattern: "/devices/:id",
            handler: "handle_revoke_device",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "GET",
            pattern: "/admin/users",
            handler: "handle_admin_users",
            auth: true,
            admin: true,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "GET",
            pattern: "/admin/audit",
            handler: "handle_admin_audit",
            auth: true,
            admin: true,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "GET",
            pattern: "/admin/audit/stats",
            handler: "handle_admin_audit_stats",
            auth: true,
            admin: true,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "PATCH",
            pattern: "/admin/users/:id",
            handler: "handle_admin_patch_user",
            auth: true,
            admin: true,
            rate_limit: RateLimit::None,
        },
        Route {
            method: "GET",
            pattern: "/ws/device",
            handler: "ws_handler",
            auth: true,
            admin: false,
            rate_limit: RateLimit::None,
        },
    ]
}

/// 匹配结果：命中的路由与路径参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedRoute {
    /// 命中的路由。
    pub route: Route,
    /// 路径参数（如 `id`）。
    pub params: Vec<(String, String)>,
}

/// 按方法与路径查路由（`:` 段匹配任意非空段）。
pub fn match_route(method: &str, path: &str) -> Option<MatchedRoute> {
    let request_segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    for route in routes() {
        if route.method != method {
            continue;
        }
        let pattern_segments: Vec<&str> = route.pattern.trim_matches('/').split('/').collect();
        if pattern_segments.len() != request_segments.len() {
            continue;
        }
        let mut params = Vec::new();
        let mut matched = true;
        for (pattern, actual) in pattern_segments.iter().zip(request_segments.iter()) {
            if let Some(name) = pattern.strip_prefix(':') {
                if actual.is_empty() {
                    matched = false;
                    break;
                }
                params.push((name.to_owned(), (*actual).to_owned()));
            } else if pattern != actual {
                matched = false;
                break;
            }
        }
        if matched {
            return Some(MatchedRoute { route, params });
        }
    }
    None
}

/// 登录回调白名单：`sidekick://` 任意深链、relay 自身的回跳、设备批准页与管理界面。
pub fn allowed_redirect_uri(public_url: &str, uri: &str) -> bool {
    if uri.is_empty() {
        return true;
    }
    if uri == "sidekick://auth/callback" {
        return true;
    }
    if uri.starts_with("sidekick://") {
        return uri.len() > "sidekick://".len();
    }
    let public = public_url.trim_end_matches('/');
    if public.is_empty() {
        return false;
    }
    if !uri.starts_with("http://") && !uri.starts_with("https://") {
        return false;
    }
    uri == format!("{public}/auth/github/callback")
        || uri == format!("{public}/auth/device/approve")
        || uri.starts_with(&format!("{public}{ADMIN_UI_BASE_PATH}/"))
}

/// 浏览器回跳（需要把一次性 code 放进查询串，而不是返回 JSON 令牌）。
pub fn is_browser_redirect(public_url: &str, uri: &str) -> bool {
    let public = public_url.trim_end_matches('/');
    if public.is_empty() {
        return false;
    }
    uri == format!("{public}/auth/device/approve")
        || uri.starts_with(&format!("{public}{ADMIN_UI_BASE_PATH}/"))
}

/// 提取 `Authorization: Bearer <token>` 里的令牌。
pub fn bearer_token(authorization: &str) -> Option<&str> {
    let rest = authorization.strip_prefix("Bearer ")?;
    let token = rest.trim();
    if token.is_empty() { None } else { Some(token) }
}

/// 解码 RFC 4648 base32（忽略空格、连字符、填充与大小写）。
pub fn base32_decode(input: &str) -> Option<Vec<u8>> {
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::new();
    for ch in input.chars() {
        if ch == '=' || ch == ' ' || ch == '-' {
            continue;
        }
        let value = match ch.to_ascii_uppercase() {
            'A'..='Z' => ch.to_ascii_uppercase() as u32 - 'A' as u32,
            '2'..='7' => ch as u32 - '2' as u32 + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

/// 编码为不带填充的大写 base32（TOTP 密钥展示用）。
pub fn base32_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in data {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let index = ((buffer >> bits) & 0x1F) as usize;
            out.push(ALPHABET[index] as char);
        }
    }
    if bits > 0 {
        let index = ((buffer << (5 - bits)) & 0x1F) as usize;
        out.push(ALPHABET[index] as char);
    }
    out
}

/// HMAC-SHA1。
fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let mut hasher = Sha1::new();
        hasher.update(key);
        block[..20].copy_from_slice(&hasher.finalize());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_key = [0u8; 64];
    let mut outer_key = [0u8; 64];
    for index in 0..64 {
        inner_key[index] = block[index] ^ 0x36;
        outer_key[index] = block[index] ^ 0x5C;
    }
    let mut inner = Sha1::new();
    inner.update(inner_key);
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha1::new();
    outer.update(outer_key);
    outer.update(inner_digest);
    let digest = outer.finalize();
    let mut out = [0u8; 20];
    out.copy_from_slice(&digest);
    out
}

/// HOTP（6 位，SHA-1）。
fn hotp(secret: &[u8], counter: u64) -> u32 {
    let digest = hmac_sha1(secret, &counter.to_be_bytes());
    let offset = usize::from(digest[19] & 0x0F);
    let binary = (u32::from(digest[offset]) & 0x7F) << 24
        | u32::from(digest[offset + 1]) << 16
        | u32::from(digest[offset + 2]) << 8
        | u32::from(digest[offset + 3]);
    binary % 1_000_000
}

/// 计算某时刻的 6 位 TOTP 码。
pub fn totp_code(secret_base32: &str, now_secs: u64) -> Option<String> {
    let secret = base32_decode(secret_base32)?;
    if secret.is_empty() {
        return None;
    }
    let counter = now_secs / 30;
    Some(format!("{:06}", hotp(&secret, counter)))
}

/// 校验 TOTP（±1 个时间窗，即 30 秒偏差容忍；常数时间比较）。
pub fn validate_totp(secret_base32: &str, code: &str, now_secs: u64) -> bool {
    if code.len() != 6 || !code.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    let Some(secret) = base32_decode(secret_base32) else {
        return false;
    };
    if secret.is_empty() {
        return false;
    }
    let counter = now_secs / 30;
    let candidate = code.as_bytes();
    let mut matched = false;
    for delta in [-1i64, 0, 1] {
        let Some(step) = i64::try_from(counter).ok().map(|step| step + delta) else {
            continue;
        };
        if step < 0 {
            continue;
        }
        let expected = format!("{:06}", hotp(&secret, step as u64));
        let expected_bytes = expected.as_bytes();
        let mut diff = 0u8;
        for index in 0..6 {
            diff |= expected_bytes[index] ^ candidate[index];
        }
        if diff == 0 {
            matched = true;
        }
    }
    matched
}

/// TOTP 防重放：同一用户的时间步只能成功一次。
#[derive(Default)]
pub struct TotpReplayGuard {
    last_step: BTreeMap<String, u64>,
}

impl TotpReplayGuard {
    /// 新建防重放记录。
    pub fn new() -> Self {
        Self::default()
    }

    /// 校验码并记录时间步；同一用户同一（或更早）时间步再次通过会被拒绝。
    pub fn verify(
        &mut self,
        user_id: &str,
        secret_base32: &str,
        code: &str,
        now_secs: u64,
    ) -> bool {
        if !validate_totp(secret_base32, code, now_secs) {
            return false;
        }
        let step = now_secs / 30;
        if let Some(previous) = self.last_step.get(user_id)
            && *previous >= step
        {
            return false;
        }
        self.last_step.insert(user_id.to_owned(), step);
        true
    }
}
