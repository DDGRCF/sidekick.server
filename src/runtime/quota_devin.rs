//! Devin（Codeium）额度（对照基线 `quota_devin_http.go`）。
//!
//! Devin 把套餐额度藏在 Connect 端点
//! `SeatManagementService/GetUserStatus` 后面。CLI 只在 TUI 里显示，但它存下的
//! 凭据足够直接调用该端点：不需要 PTY，也不需要抓屏。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::frames::{QuotaInfo, QuotaWindow};
use crate::runtime::http::{HttpRequest, HttpTransport, round_to_percent};
use crate::runtime::timefmt::parse_unix_seconds;

/// 请求超时。
pub const USAGE_TIMEOUT_SECS: u64 = 12;
/// 额度缓存 TTL。
pub const QUOTA_TTL_SECS: u64 = 60;
/// Connect 端点路径。
pub const USAGE_PATH: &str = "/exa.seat_management_pb.SeatManagementService/GetUserStatus";
/// 默认 API 服务器。
pub const DEFAULT_SERVER: &str = "https://server.codeium.com";
/// 负载里嵌着整个模型目录（约 600 KiB），只取上限 4 MiB。
pub const MAX_BODY_BYTES: usize = 4 << 20;
/// 报告额度时附带的 IDE 身份（与基线一致）。
pub const IDE_NAME: &str = "windsurf";
/// IDE/扩展版本。
pub const IDE_VERSION: &str = "3.10.67";
/// 区域。
pub const LOCALE: &str = "zh-cn";

/// Devin 的凭据文件。
pub fn credentials_path(home: &Path) -> PathBuf {
    home.join(".local")
        .join("share")
        .join("devin")
        .join("credentials.toml")
}

/// 凭据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    /// `windsurf_api_key`。
    pub api_key: String,
    /// `api_server_url`；空表示用默认服务器。
    pub api_server_url: String,
}

/// 读取凭据；缺失或不可解析返回 `None`。
pub fn read_credentials(home: &Path) -> Option<Credentials> {
    let raw = std::fs::read_to_string(credentials_path(home)).ok()?;
    let table: toml::Table = raw.parse().ok()?;
    let api_key = table
        .get("windsurf_api_key")
        .and_then(toml::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if api_key.is_empty() {
        return None;
    }
    let api_server_url = table
        .get("api_server_url")
        .and_then(toml::Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_owned();
    Some(Credentials {
        api_key,
        api_server_url,
    })
}

/// Connect 请求体：api key 放在 `metadata` 块里，而不是 Authorization 头。
pub fn request_body(api_key: &str) -> Vec<u8> {
    let mut metadata = Map::new();
    metadata.insert("apiKey".to_owned(), Value::String(api_key.to_owned()));
    metadata.insert("ideName".to_owned(), Value::String(IDE_NAME.to_owned()));
    metadata.insert(
        "ideVersion".to_owned(),
        Value::String(IDE_VERSION.to_owned()),
    );
    metadata.insert(
        "extensionName".to_owned(),
        Value::String(IDE_NAME.to_owned()),
    );
    metadata.insert(
        "extensionVersion".to_owned(),
        Value::String(IDE_VERSION.to_owned()),
    );
    metadata.insert("locale".to_owned(), Value::String(LOCALE.to_owned()));
    let mut root = Map::new();
    root.insert("metadata".to_owned(), Value::Object(metadata));
    serde_json::to_vec(&Value::Object(root)).unwrap_or_default()
}

/// 读取「数值或字符串」的 64 位整数：Connect 的 JSON 编码把 int64 发成字符串。
fn flex_int64(value: Option<&Value>) -> i64 {
    let Some(value) = value else {
        return 0;
    };
    match value {
        Value::Number(number) => number.as_i64().unwrap_or(0),
        Value::String(text) => parse_unix_seconds(text).unwrap_or(0),
        _ => 0,
    }
}

fn float_of(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn text_of(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// 解析 `GetUserStatus` 负载；非对象或空负载返回 `None`。
pub fn parse_user_status_json(raw: &[u8], updated_unix_ms: i64) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let plan_status = parsed
        .get("userStatus")
        .and_then(|value| value.get("planStatus"));
    let plan_info = plan_status.and_then(|value| value.get("planInfo"));

    let mut info = QuotaInfo {
        updated_unix_ms,
        ..Default::default()
    };
    info.plan = text_of(plan_info.and_then(|value| value.get("planName")));
    if info.plan.is_empty() {
        info.plan = text_of(plan_info.and_then(|value| value.get("teamsTier")));
    }
    let hide_daily = plan_info
        .and_then(|value| value.get("hideDailyQuota"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hide_weekly = plan_info
        .and_then(|value| value.get("hideWeeklyQuota"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut add_window = |label: &str, minutes: u64, key: &str, reset_key: &str, hidden: bool| {
        if hidden {
            return;
        }
        let Some(remaining) = float_of(plan_status.and_then(|value| value.get(key))) else {
            return;
        };
        let remaining = remaining.clamp(0.0, 100.0);
        info.windows.push(QuotaWindow {
            label: label.to_owned(),
            used_percent: round_to_percent(100.0 - remaining),
            window_minutes: minutes,
            resets_at_unix_sec: flex_int64(plan_status.and_then(|value| value.get(reset_key))),
        });
    };
    add_window(
        "7d",
        7 * 24 * 60,
        "weeklyQuotaRemainingPercent",
        "weeklyQuotaResetAtUnix",
        hide_weekly,
    );
    add_window(
        "1d",
        24 * 60,
        "dailyQuotaRemainingPercent",
        "dailyQuotaResetAtUnix",
        hide_daily,
    );

    let overage_micros =
        flex_int64(plan_status.and_then(|value| value.get("overageBalanceMicros")));
    if overage_micros != 0 {
        info.summary = format!("溢出余额 {:.2}", overage_micros as f64 / 1_000_000.0);
    }
    if info.plan.is_empty() && info.windows.is_empty() && info.summary.is_empty() {
        return None;
    }
    Some(info)
}

/// 抓取额度；没有凭据、传输失败或非 200 都返回 `None`。
pub fn fetch_quota(
    transport: &dyn HttpTransport,
    home: &Path,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    let credentials = read_credentials(home)?;
    let server = if credentials.api_server_url.is_empty() {
        DEFAULT_SERVER.to_owned()
    } else {
        credentials.api_server_url.clone()
    };
    let request = HttpRequest {
        method: "POST".to_owned(),
        url: format!("{server}{USAGE_PATH}"),
        headers: vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Connect-Protocol-Version".to_owned(), "1".to_owned()),
        ],
        body: Some(request_body(&credentials.api_key)),
        timeout_secs: USAGE_TIMEOUT_SECS,
        max_body_bytes: MAX_BODY_BYTES,
    };
    let response = transport.request(&request).ok()?;
    if response.status != 200 {
        return None;
    }
    parse_user_status_json(&response.body, updated_unix_ms)
}
