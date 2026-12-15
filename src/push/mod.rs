//! 离线推送（对照基线 `internal/push`）：端点校验、事件类型归一化、冷却与 ntfy 文案。
//!
//! 实际 HTTP 投递由服务层用走 curl 的传输完成；这里给出待发送请求的完整描述，
//! 便于离线测试 SSRF 防线与限流行为。

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// UnifiedPush 投递方式。
pub const KIND_UNIFIEDPUSH: &str = "unifiedpush";
/// ntfy 投递方式。
pub const KIND_NTFY: &str = "ntfy";

/// 端点 URL 长度上限。
pub const MAX_ENDPOINT_LEN: usize = 2048;

/// 手机离线时的粗粒度唤醒元数据（不含转录内容）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    /// 协议版本（缺省 1）。
    #[serde(rename = "v")]
    pub version: i32,
    /// 事件类型。
    pub kind: String,
    /// bridge 设备 id。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bridge_id: String,
    /// bridge 显示名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bridge_name: String,
    /// 会话 id。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sid: String,
    /// 工具名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool: String,
    /// 毫秒时间戳。
    #[serde(rename = "ts")]
    pub timestamp: i64,
}

impl PushRequest {
    /// 转为通用 HTTP 传输请求（8 秒超时、响应体上限 4 KiB）。
    pub fn to_http_request(&self) -> crate::runtime::http::HttpRequest {
        crate::runtime::http::HttpRequest {
            method: self.method.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            body: Some(self.body.clone()),
            timeout_secs: 8,
            max_body_bytes: 4096,
        }
    }
}

/// 用注入的传输投递一条已组装好的推送请求：仅 2xx 视为成功。
///
/// # Errors
/// 传输失败或响应状态码非 2xx 时返回错误描述。
pub fn deliver<F>(transport: &F, request: &PushRequest) -> Result<(), String>
where
    F: Fn(&crate::runtime::http::HttpRequest) -> Result<crate::runtime::http::HttpResponse, String>,
{
    let response = transport(&request.to_http_request())?;
    if !(200..300).contains(&response.status) {
        return Err(format!("push endpoint returned HTTP {}", response.status));
    }
    Ok(())
}

/// 归一化投递方式；空值视为 `unifiedpush`。
///
/// # Errors
/// 未知投递方式返回错误文案。
pub fn normalize_kind(raw: &str) -> Result<String, String> {
    let cleaned = raw.trim().to_ascii_lowercase();
    match cleaned.as_str() {
        "" => Ok(KIND_UNIFIEDPUSH.to_owned()),
        "unifiedpush" => Ok(KIND_UNIFIEDPUSH.to_owned()),
        "ntfy" => Ok(KIND_NTFY.to_owned()),
        _ => Err(format!(
            "unsupported push kind {raw:?} (want {KIND_UNIFIEDPUSH:?} or {KIND_NTFY:?})"
        )),
    }
}

/// 校验 bridge 上报的事件类型（未知类型返回 `None`）。
pub fn normalize_event_kind(raw: &str) -> Option<String> {
    let cleaned = raw.trim().to_ascii_lowercase();
    match cleaned.as_str() {
        "approval" | "question" | "turn_completed" | "error" | "test" => Some(cleaned),
        _ => None,
    }
}

/// 解析出的端点（scheme/host/port/path 原样保留）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// 规范化后的完整 URL。
    pub url: String,
    /// 主机名。
    pub host: String,
}

/// 校验推送端点 URL，防止通过 relay 发起 SSRF。
///
/// `allow_private` 为真时允许 `http://` 与内网主机（仅测试用）。
///
/// # Errors
/// 空、过长、非 https（或内网未放行）、带凭据、缺主机、指向 localhost/内网 IP 时返回错误。
pub fn validate_endpoint(raw: &str, allow_private: bool) -> Result<Endpoint, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty push endpoint".to_owned());
    }
    if trimmed.len() > MAX_ENDPOINT_LEN {
        return Err("push endpoint too long".to_owned());
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "invalid push endpoint URL: missing scheme".to_owned())?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && !(allow_private && scheme == "http") {
        return Err("push endpoint must use https://".to_owned());
    }
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.contains('@') {
        return Err("push endpoint must not embed credentials".to_owned());
    }
    let (host, port) = split_host_port(authority)?;
    if host.is_empty() {
        return Err("push endpoint missing host".to_owned());
    }
    if !allow_private {
        let lowered = host.to_ascii_lowercase();
        if lowered == "localhost" || lowered.ends_with(".local") {
            return Err("push endpoint cannot target localhost".to_owned());
        }
        if let Ok(ip) = host.parse::<IpAddr>()
            && is_blocked_ip(&ip)
        {
            return Err("push endpoint cannot target private or loopback IP".to_owned());
        }
    }
    let url = match port {
        Some(port) => format!("{scheme}://{host}:{port}{}", path_suffix(rest)),
        None => format!("{scheme}://{host}{}", path_suffix(rest)),
    };
    Ok(Endpoint { url, host })
}

fn path_suffix(rest: &str) -> String {
    match rest.find('/') {
        Some(index) => rest[index..].to_owned(),
        None => String::new(),
    }
}

fn split_host_port(authority: &str) -> Result<(String, Option<String>), String> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let Some((host, tail)) = stripped.split_once(']') else {
            return Err("invalid push endpoint URL: bad IPv6 host".to_owned());
        };
        let port = match tail.strip_prefix(':') {
            Some(port) if !port.is_empty() => Some(port.to_owned()),
            Some(_) => None,
            None if tail.is_empty() => None,
            None => return Err("invalid push endpoint URL: trailing junk".to_owned()),
        };
        return Ok((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            Ok((host.to_owned(), Some(port.to_owned())))
        }
        _ => Ok((authority.to_owned(), None)),
    }
}

/// 判定 IP 是否属于回环/私网/链路本地/组播/未指定等禁止段。
pub fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// 推送请求的完整描述（供服务层用任意 HTTP 传输发出）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushRequest {
    /// 目标 URL。
    pub url: String,
    /// HTTP 方法（固定 POST）。
    pub method: String,
    /// 请求头（顺序稳定）。
    pub headers: Vec<(String, String)>,
    /// 请求体。
    pub body: Vec<u8>,
}

/// 投递限流：按 设备+bridge+会话+类型 冷却。
pub struct Sender {
    cooldown: Duration,
    allow_private: bool,
    last_sent: Mutex<BTreeMap<String, Instant>>,
}

impl Default for Sender {
    fn default() -> Self {
        Self::new()
    }
}

impl Sender {
    /// 默认 15 秒冷却，禁止内网端点。
    pub fn new() -> Self {
        Self {
            cooldown: Duration::from_secs(15),
            allow_private: false,
            last_sent: Mutex::new(BTreeMap::new()),
        }
    }

    /// 放行内网端点（仅测试用）。
    pub fn with_allow_private(mut self) -> Self {
        self.allow_private = true;
        self
    }

    /// 自定义冷却时长。
    pub fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    /// 是否允许放行内网端点。
    pub fn allow_private(&self) -> bool {
        self.allow_private
    }

    /// 冷却基数：审批/提问降到 3 秒。
    fn effective_cooldown(&self, kind: &str) -> Duration {
        let base = if self.cooldown.is_zero() {
            Duration::from_secs(15)
        } else {
            self.cooldown
        };
        if kind == "approval" || kind == "question" {
            base.min(Duration::from_secs(3))
        } else {
            base
        }
    }

    /// 检查并记录冷却（`test` 类型永不限流）。
    pub fn allow(&self, device_id: &str, notification: &Notification) -> bool {
        self.allow_at(device_id, notification, Instant::now())
    }

    /// 带显式时间戳的冷却检查（测试用）。
    pub fn allow_at(&self, device_id: &str, notification: &Notification, now: Instant) -> bool {
        if notification.kind == "test" {
            return true;
        }
        let cooldown = self.effective_cooldown(&notification.kind);
        let key = format!(
            "{device_id}\u{0}{}\u{0}{}\u{0}{}",
            notification.bridge_id, notification.sid, notification.kind
        );
        let mut table = match self.last_sent.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(previous) = table.get(&key)
            && now.duration_since(*previous) < cooldown
        {
            return false;
        }
        table.insert(key, now);
        if table.len() > 2048 {
            table.retain(|_, timestamp| now.duration_since(*timestamp) <= Duration::from_secs(60));
        }
        true
    }

    /// 组装推送请求（校验端点/类型、补齐版本与时间戳、过冷却则返回 `None`）。
    ///
    /// # Errors
    /// 端点非法、投递方式未知或 JSON 序列化失败时返回错误。
    pub fn build_request(
        &self,
        device_id: &str,
        endpoint: &str,
        push_kind: &str,
        notification: &Notification,
        now_millis: i64,
    ) -> Result<Option<PushRequest>, String> {
        let endpoint = validate_endpoint(endpoint, self.allow_private)?;
        let kind = normalize_kind(push_kind)?;
        let mut notification = notification.clone();
        if notification.version == 0 {
            notification.version = 1;
        }
        if notification.timestamp == 0 {
            notification.timestamp = now_millis;
        }
        if !self.allow(device_id, &notification) {
            return Ok(None);
        }
        let body = serde_json::to_vec(&notification).map_err(|error| error.to_string())?;
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), "sidekick-relay/1".to_owned()),
        ];
        if kind == KIND_NTFY {
            let (title, priority, tags) = format_ntfy(&notification);
            headers[0].1 = "text/plain; charset=utf-8".to_owned();
            headers.push(("Title".to_owned(), title));
            headers.push(("Priority".to_owned(), priority));
            headers.push(("Tags".to_owned(), tags));
        }
        Ok(Some(PushRequest {
            url: endpoint.url,
            method: "POST".to_owned(),
            headers,
            body,
        }))
    }
}

/// ntfy 的 Title/Priority/Tags。
pub fn format_ntfy(notification: &Notification) -> (String, String, String) {
    let tool = notification.tool.trim();
    let tool = if tool.is_empty() { "Agent" } else { tool };
    let bridge = notification.bridge_name.trim();
    let prefix = if bridge.is_empty() {
        tool.to_owned()
    } else {
        format!("{bridge} · {tool}")
    };
    match notification.kind.as_str() {
        "approval" => (
            format!("{prefix} · Waiting for approval"),
            "4".to_owned(),
            "warning".to_owned(),
        ),
        "question" => (
            format!("{prefix} · Waiting for input"),
            "4".to_owned(),
            "question".to_owned(),
        ),
        "error" => (
            format!("{prefix} · Session error"),
            "4".to_owned(),
            "x".to_owned(),
        ),
        "test" => (
            "OMS · Offline push ready".to_owned(),
            "3".to_owned(),
            "white_check_mark".to_owned(),
        ),
        _ => (
            format!("{prefix} · Turn completed"),
            "3".to_owned(),
            "sparkles".to_owned(),
        ),
    }
}
