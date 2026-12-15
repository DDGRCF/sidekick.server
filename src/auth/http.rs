//! 认证 HTTP 层的纯逻辑：错误响应、请求 id、日志静默路径、开发登录校验、
//! GitHub 授权跳转与会话信息。

use std::collections::BTreeMap;
use std::net::IpAddr;

use crate::net::http::HttpResponse;

/// 开发登录需要被拒绝的代理头（任一出现即视为经过反向代理）。
pub const PROXY_HEADERS: &[&str] = &[
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
    "x-forwarded-host",
];

/// 构造 `{"error":{"code":…,"message":…}}` 错误响应。
///
/// # Errors
/// JSON 序列化失败时返回错误。
pub fn json_error(
    status: u16,
    code: &str,
    message: &str,
) -> Result<HttpResponse, serde_json::Error> {
    HttpResponse::json(
        status,
        &serde_json::json!({
            "error": {
                "code": code,
                "message": message,
            }
        }),
    )
}

/// 取请求 id：入站头有效（非空且 ≤64 字符）则沿用，否则生成 8 位。
pub fn request_id_from_header(inbound: Option<&str>, generated: &str) -> String {
    let trimmed = inbound.unwrap_or("").trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        generated.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 是否属于访问日志里应静默的路径（管理界面静态资源）。
pub fn is_quiet_path(path: &str) -> bool {
    let base = crate::auth::server::ADMIN_UI_BASE_PATH;
    path.starts_with(&format!("{base}/_next/"))
        || path.starts_with(&format!("{base}/favicon"))
        || path.starts_with(&format!("{base}/icon"))
        || path.starts_with(&format!("{base}/apple-icon"))
}

/// 请求是否带任一反向代理头。
pub fn has_proxy_headers(headers: &BTreeMap<String, String>) -> bool {
    PROXY_HEADERS.iter().any(|header| {
        headers
            .get(*header)
            .is_some_and(|value| !value.trim().is_empty())
    })
}

fn parse_host(remote_addr: &str) -> Option<IpAddr> {
    let trimmed = remote_addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, _) = rest.split_once(']')?;
        return host.parse::<IpAddr>().ok();
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip);
    }
    let (host, _) = trimmed.rsplit_once(':')?;
    host.parse::<IpAddr>().ok()
}

fn parse_ip(value: &str) -> Option<IpAddr> {
    value.trim().trim_matches(['[', ']']).parse::<IpAddr>().ok()
}

/// 无密码开发登录是否可用：开关打开、socket 对端是回环、且客户端 IP
/// （若可解析）也是回环。
pub fn dev_login_available(dev_login_enabled: bool, client_ip: &str, remote_addr: &str) -> bool {
    if !dev_login_enabled {
        return false;
    }
    let Some(socket_ip) = parse_host(remote_addr) else {
        return false;
    };
    if !socket_ip.is_loopback() {
        return false;
    }
    match parse_ip(client_ip) {
        None => true,
        Some(ip) => ip.is_loopback(),
    }
}

/// `/auth/relay` 应答体。
pub fn relay_info_body(public_url: &str, require_totp: bool, dev_login: bool) -> serde_json::Value {
    serde_json::json!({
        "public_url": public_url.trim_end_matches('/'),
        "require_totp": require_totp,
        "dev_login": dev_login,
    })
}

/// 百分号编码（Go `url.QueryEscape` 语义：空格变 `+`，未保留字符原样）。
pub fn query_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// 查询串百分号解码（`+` 变空格，Go `url.QueryUnescape` 语义）。
pub fn query_unescape(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push((high * 16 + low) as u8);
                        index += 3;
                    }
                    _ => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 按键字典序编码查询串（与 Go `url.Values.Encode()` 一致）。
pub fn encode_query(params: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(&str, &str)> = params.to_vec();
    sorted.sort_by(|left, right| left.0.cmp(right.0));
    sorted
        .iter()
        .map(|(key, value)| format!("{}={}", query_escape(key), query_escape(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 生成 GitHub 授权跳转地址。
pub fn github_authorize_url(
    public_url: &str,
    github_web_url: &str,
    client_id: &str,
    state: &str,
    redirect_uri: &str,
) -> String {
    // 跳转地址里的 redirect_uri 始终是 relay 自己的回调；客户端要求的
    // 最终回跳目标存在 state 记录里（此处不参与编码）。
    let _ = redirect_uri;
    let public = public_url.trim_end_matches('/');
    let callback = format!("{public}/auth/github/callback");
    let query = encode_query(&[
        ("client_id", client_id),
        ("redirect_uri", &callback),
        ("scope", "read:user"),
        ("state", state),
    ]);
    format!(
        "{}/login/oauth/authorize?{query}",
        github_web_url.trim_end_matches('/')
    )
}

/// `redirect_uri` 为空时回落到 relay 自身的 GitHub 回调地址。
pub fn default_redirect_uri(public_url: &str, redirect_uri: &str) -> String {
    if redirect_uri.is_empty() {
        format!("{}/auth/github/callback", public_url.trim_end_matches('/'))
    } else {
        redirect_uri.to_owned()
    }
}
