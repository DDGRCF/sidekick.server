//! OpenCode Go 系列订阅额度（对照基线 `quota_opencode.go`）。
//!
//! 额度从 `GET /inference/go/v1/usage` 读取，凭据是本地存储的 Go API key；
//! 没有 `opencode-go` 凭据（或只有 Zen key）时接口返回 403，这时不报额度，
//! 手机端只是不显示额度行。负载里没有套餐名，Plan 留空是刻意的。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::{QuotaInfo, QuotaWindow};
use crate::runtime::http::{HttpRequest, HttpTransport, round_to_percent};
use crate::runtime::timefmt::parse_rfc3339;

/// 请求超时。
pub const USAGE_TIMEOUT_SECS: u64 = 12;
/// 额度缓存 TTL。
pub const QUOTA_TTL_SECS: u64 = 60;
/// 额度接口。
pub const USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
/// Cloudflare 会拒绝 Go 默认 UA（error 1010），浏览器 UA 可以通过。
pub const USAGE_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 响应体上限。
pub const MAX_BODY_BYTES: usize = 1 << 20;

/// OpenCode 数据目录：`OPENCODE_DATA` > `XDG_DATA_HOME/opencode` > `~/.local/share/opencode`。
pub fn data_dir(home: &Path) -> PathBuf {
    let explicit = std::env::var("OPENCODE_DATA").unwrap_or_default();
    if !explicit.trim().is_empty() {
        return PathBuf::from(explicit.trim());
    }
    let xdg = std::env::var("XDG_DATA_HOME").unwrap_or_default();
    let base = if xdg.trim().is_empty() {
        home.join(".local").join("share")
    } else {
        PathBuf::from(xdg.trim())
    };
    base.join("opencode")
}

/// 读取 `auth.json` 里的 `opencode-go.key`；缺失时返回空串。
pub fn read_go_key(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join("auth.json")).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let key = parsed
        .get("opencode-go")
        .and_then(|entry| entry.get("key"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if key.is_empty() {
        return None;
    }
    Some(key)
}

/// 一个用量窗口。
#[derive(Clone, Debug, Default, PartialEq)]
struct UsageWindow {
    status: String,
    percent: f64,
    resets_at: String,
}

/// 解析用量负载；空负载或坏 JSON 返回 `None`。
pub fn parse_usage_json(raw: &[u8], updated_unix_ms: i64) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let usage = parsed.get("usage");

    let read_window = |key: &str| -> Option<UsageWindow> {
        let entry = usage?.get(key)?;
        if entry.is_null() {
            return None;
        }
        Some(UsageWindow {
            status: entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            percent: entry.get("percent")?.as_f64()?,
            resets_at: entry
                .get("resetsAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    };

    let mut windows: Vec<QuotaWindow> = Vec::new();
    let mut push = |window: Option<UsageWindow>, label: &str, minutes: u64| {
        let Some(window) = window else {
            return;
        };
        let resets_at = parse_rfc3339(&window.resets_at).unwrap_or(0);
        windows.push(QuotaWindow {
            label: label.to_owned(),
            used_percent: round_to_percent(window.percent),
            window_minutes: minutes,
            resets_at_unix_sec: resets_at,
        });
    };
    push(read_window("rolling"), "5h", 5 * 60);
    push(read_window("weekly"), "7d", 7 * 24 * 60);
    push(read_window("monthly"), "30d", 30 * 24 * 60);
    let plan = parsed["plan"]
        .as_str()
        .or_else(|| parsed["usage"]["plan"].as_str())
        .unwrap_or_default()
        .trim()
        .to_owned();
    if windows.is_empty() && plan.is_empty() {
        return None;
    }
    // 按消耗排序，最紧张的最前：紧凑界面只渲染 Windows[0]，接近闲置的 5h
    // 不能盖住已经打满的月度额度。用量相同时短窗口在前（稳定排序）。
    windows.sort_by_key(|window| -window.used_percent);
    Some(QuotaInfo {
        plan,
        windows,
        summary: String::new(),
        updated_unix_ms,
    })
}

/// 抓取额度；没凭据、传输失败或非 200 都返回 `None`。
pub fn fetch_quota(
    transport: &dyn HttpTransport,
    data_dir: &Path,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    let key = read_go_key(data_dir)?;
    let request = HttpRequest {
        method: "GET".to_owned(),
        url: USAGE_URL.to_owned(),
        headers: vec![
            ("Authorization".to_owned(), format!("Bearer {key}")),
            ("User-Agent".to_owned(), USAGE_UA.to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ],
        body: None,
        timeout_secs: USAGE_TIMEOUT_SECS,
        max_body_bytes: MAX_BODY_BYTES,
    };
    let response = transport.request(&request).ok()?;
    if response.status != 200 {
        return None;
    }
    parse_usage_json(&response.body, updated_unix_ms)
}
