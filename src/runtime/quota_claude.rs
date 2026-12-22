//! Claude 额度与 OAuth 刷新（对照基线 `quota_claude.go` + `quota_claude_oauth.go`）。
//!
//! Claude 的访问令牌每小时轮换一次，所以读用量时要能刷新并把新的一对令牌写回，
//! 否则 CLI 手里会留着一个服务端已经消费过的 refresh token。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::{QuotaInfo, QuotaWindow};
use crate::runtime::http::{HttpRequest, HttpTransport, clamp_percent, round_to_percent};
use crate::runtime::timefmt::{parse_rfc3339, parse_unix_seconds};

/// 用量接口。
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// 令牌刷新接口。
pub const TOKEN_URL: &str = "https://api.anthropic.com/v1/oauth/token";
/// OAuth 客户端 id。
pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// CLI UA。
pub const CLI_USER_AGENT: &str = "claude-cli/2.1.339 (external, cli)";
/// 请求超时。
pub const QUOTA_TIMEOUT_SECS: u64 = 10;
/// 额度缓存 TTL。
pub const QUOTA_TTL_SECS: u64 = 60;
/// 响应体上限。
pub const MAX_BODY_BYTES: usize = 1 << 20;

/// 凭据文件路径。
pub fn credentials_path(home: &Path) -> PathBuf {
    home.join(".claude").join(".credentials.json")
}

/// 凭据里的 OAuth 部分。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    /// 访问令牌。
    pub access_token: String,
    /// 刷新令牌。
    pub refresh_token: String,
    /// 过期时间（Unix 毫秒，0 表示未知）。
    pub expires_at: i64,
    /// 订阅类型。
    pub subscription_type: String,
}

/// 读取凭据；缺失或没有访问令牌返回 `None`。
pub fn read_credentials(home: &Path) -> Option<Credentials> {
    let raw = std::fs::read_to_string(credentials_path(home)).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let oauth = parsed.get("claudeAiOauth")?;
    let access_token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if access_token.is_empty() {
        return None;
    }
    Some(Credentials {
        access_token,
        refresh_token: oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
        expires_at: oauth.get("expiresAt").map(numeric_int).unwrap_or(0),
        subscription_type: oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
    })
}

fn numeric_int(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number.as_i64().unwrap_or(0),
        Value::String(text) => parse_unix_seconds(text).unwrap_or(0),
        _ => 0,
    }
}

/// 令牌刷新结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenGrant {
    /// 新访问令牌。
    pub access_token: String,
    /// 新刷新令牌（可能为空）。
    pub refresh_token: String,
    /// 有效期秒数。
    pub expires_in: i64,
}

/// 用 refresh token 换一对新令牌；失败返回 `None`。
pub fn refresh_token(transport: &dyn HttpTransport, refresh_token: &str) -> Option<TokenGrant> {
    if refresh_token.trim().is_empty() {
        return None;
    }
    let payload = serde_json::to_vec(&serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token.trim(),
        "client_id": CLIENT_ID,
    }))
    .ok()?;
    let request = HttpRequest {
        method: "POST".to_owned(),
        url: TOKEN_URL.to_owned(),
        headers: vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), CLI_USER_AGENT.to_owned()),
        ],
        body: Some(payload),
        timeout_secs: QUOTA_TIMEOUT_SECS,
        max_body_bytes: MAX_BODY_BYTES,
    };
    let response = transport.request(&request).ok()?;
    if response.status != 200 {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&response.body).ok()?;
    let access_token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if access_token.is_empty() {
        return None;
    }
    Some(TokenGrant {
        access_token,
        refresh_token: parsed
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        expires_in: parsed.get("expires_in").map(numeric_int).unwrap_or(0),
    })
}

/// 把新令牌写回凭据文件，保留 CLI 存的其它字段。
///
/// 原子写入（临时文件 + rename，权限 0600），避免并发 CLI 读到半截文件。
///
/// # Errors
/// 凭据文件不可读、不是对象、或写盘失败时返回错误描述。
pub fn persist_tokens(home: &Path, grant: &TokenGrant, now_unix_ms: i64) -> Result<(), String> {
    let path = credentials_path(home);
    let raw = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let mut root: Value =
        serde_json::from_str(&raw).map_err(|_| "凭据不是 JSON 对象".to_owned())?;
    let Value::Object(ref mut map) = root else {
        return Err("凭据不是 JSON 对象".to_owned());
    };
    let Some(Value::Object(oauth)) = map.get_mut("claudeAiOauth") else {
        return Err("凭据缺少 claudeAiOauth".to_owned());
    };
    oauth.insert(
        "accessToken".to_owned(),
        Value::String(grant.access_token.clone()),
    );
    if !grant.refresh_token.is_empty() {
        oauth.insert(
            "refreshToken".to_owned(),
            Value::String(grant.refresh_token.clone()),
        );
    }
    if grant.expires_in > 0 {
        oauth.insert(
            "expiresAt".to_owned(),
            Value::Number((now_unix_ms + grant.expires_in * 1000).into()),
        );
    }
    let mut updated = serde_json::to_string_pretty(&root).map_err(|error| error.to_string())?;
    updated.push('\n');

    let dir = path.parent().unwrap_or(Path::new("."));
    let unique = format!(
        ".credentials-{}-{}.tmp",
        std::process::id(),
        now_unix_ms.unsigned_abs()
    );
    let temp = dir.join(unique);
    write_private(&temp, &updated)?;
    std::fs::rename(&temp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.to_string()
    })?;
    Ok(())
}

fn write_private(path: &Path, body: &str) -> Result<(), String> {
    use std::io::Write;
    let mut file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    file.write_all(body.as_bytes())
        .map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())?;
    Ok(())
}

/// 解析用量负载。
///
/// 接受两种形态：按窗口名索引的对象（`five_hour`、`seven_day`…）与限制条目列表；
/// 未知形态返回 `None`，绝不猜数字。
pub fn parse_usage_json(raw: &[u8], updated_unix_ms: i64) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let root: Value = serde_json::from_slice(raw).ok()?;
    let mut info = QuotaInfo {
        updated_unix_ms,
        ..Default::default()
    };

    let mut parse_entry = |name: &str, entry: &Value| {
        let label = window_label(name);
        if label.is_empty() {
            return;
        }
        let Some(used) = used_percent(entry) else {
            return;
        };
        let mut resets_at = 0;
        for key in ["resets_at", "resetsAt", "reset_at", "reset"] {
            if let Some(value) = entry.get(key) {
                resets_at = reset_unix(value);
                break;
            }
        }
        info.windows.push(QuotaWindow {
            label: label.to_owned(),
            used_percent: clamp_percent(used),
            window_minutes: window_minutes(label),
            resets_at_unix_sec: resets_at,
        });
    };

    match &root {
        Value::Object(map) => {
            info.plan = map
                .get("plan")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            for (key, value) in map {
                match value {
                    Value::Object(_) => parse_entry(key, value),
                    Value::Array(items) => {
                        for item in items {
                            if let Value::Object(entry) = item {
                                let name = entry
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .or_else(|| entry.get("kind").and_then(Value::as_str))
                                    .unwrap_or(key);
                                if let Value::Object(_) = item {
                                    parse_entry(name, item);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                let Value::Object(entry) = item else {
                    continue;
                };
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| entry.get("kind").and_then(Value::as_str))
                    .unwrap_or("");
                parse_entry(name, item);
            }
        }
        _ => return None,
    }

    // map 的遍历顺序是随机的，输出固定为 5h → 1d → 7d。
    info.windows
        .sort_by_key(|window| window_order(&window.label));
    if info.windows.is_empty() && info.plan.is_empty() {
        return None;
    }
    Some(info)
}

fn window_order(label: &str) -> i32 {
    match label {
        "5h" => 0,
        "1d" => 1,
        "7d" => 2,
        _ => 3,
    }
}

fn window_minutes(label: &str) -> u64 {
    match label {
        "5h" => 300,
        "7d" => 7 * 24 * 60,
        "1d" => 24 * 60,
        _ => 0,
    }
}

fn window_label(name: &str) -> &'static str {
    match name.trim().to_lowercase().as_str() {
        "five_hour" | "5h" | "fivehour" => "5h",
        "seven_day" | "7d" | "weekly" | "seven_day_opus" | "seven_day_sonnet" => "7d",
        "daily" | "1d" | "24h" => "1d",
        _ => "",
    }
}

fn used_percent(entry: &Value) -> Option<i32> {
    for key in [
        "utilization",
        "used_percent",
        "percent_used",
        "usedPercentage",
    ] {
        if let Some(raw) = entry.get(key)
            && let Some(mut value) = as_float(raw)
        {
            if (0.0..=1.0).contains(&value) {
                value *= 100.0;
            }
            return Some(round_to_percent(value));
        }
    }
    for key in ["used_fraction", "utilization_fraction"] {
        if let Some(raw) = entry.get(key)
            && let Some(value) = as_float(raw)
        {
            return Some(round_to_percent(value * 100.0));
        }
    }
    None
}

fn as_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn reset_unix(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number.as_i64().unwrap_or(0),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return 0;
            }
            parse_rfc3339(trimmed)
                .or_else(|| parse_unix_seconds(trimmed))
                .unwrap_or(0)
        }
        _ => 0,
    }
}

pub(crate) fn usage_request(token: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".to_owned(),
        url: USAGE_URL.to_owned(),
        headers: vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("anthropic-beta".to_owned(), "oauth-2025-04-20".to_owned()),
            ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
            ("User-Agent".to_owned(), CLI_USER_AGENT.to_owned()),
        ],
        body: None,
        timeout_secs: QUOTA_TIMEOUT_SECS,
        max_body_bytes: MAX_BODY_BYTES,
    }
}

/// 抓取额度（必要时刷新令牌）；任何一步失败都返回 `None`。
///
/// `now_unix_ms` 同时用于判断过期和计算新的 `expiresAt`。
pub fn fetch_quota(
    transport: &dyn HttpTransport,
    home: &Path,
    now_unix_ms: i64,
) -> Option<QuotaInfo> {
    let credentials = read_credentials(home)?;
    let mut token = credentials.access_token.clone();
    let expired = credentials.expires_at > 0 && now_unix_ms > credentials.expires_at;
    if expired {
        let grant = refresh_token(transport, &credentials.refresh_token)?;
        // 写盘失败不影响本次快照，CLI 可能需要重新登录。
        let _ = persist_tokens(home, &grant, now_unix_ms);
        token = grant.access_token;
    }

    let mut response = transport.request(&usage_request(&token)).ok()?;
    if response.status == 401 {
        let grant = refresh_token(transport, &credentials.refresh_token)?;
        let _ = persist_tokens(home, &grant, now_unix_ms);
        response = transport
            .request(&usage_request(&grant.access_token))
            .ok()?;
    }
    if response.status != 200 {
        return None;
    }
    let mut info = parse_usage_json(&response.body, now_unix_ms)?;
    if info.plan.is_empty() {
        info.plan = credentials.subscription_type;
    }
    Some(info)
}

/// 后台观察只使用 CLI 现有访问令牌，避免与正在运行的 CLI 同时轮换刷新令牌。
pub(crate) fn observe(transport: &dyn HttpTransport, home: &Path, now: i64) -> Option<QuotaInfo> {
    let credentials = read_credentials(home)?;
    let mut quota = if credentials.expires_at == 0 || credentials.expires_at > now {
        transport
            .request(&usage_request(&credentials.access_token))
            .ok()
            .filter(|response| response.status == 200)
            .and_then(|response| parse_usage_json(&response.body, now))
    } else {
        None
    }
    .unwrap_or_else(|| QuotaInfo {
        updated_unix_ms: now,
        ..Default::default()
    });
    if quota.plan.is_empty() {
        quota.plan = credentials.subscription_type;
    }
    (!quota.plan.is_empty() || !quota.windows.is_empty() || !quota.summary.is_empty())
        .then_some(quota)
}
