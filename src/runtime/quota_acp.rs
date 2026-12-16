//! Grok 额度（对照基线 `quota_acp.go`）。
//!
//! Grok 只在 ACP 服务器上暴露套餐积分：TUI 的 `/usage` 会发 JSON-RPC 扩展方法
//! `_x.ai/billing`。没有 CLI 子命令也没有公开 HTTP 端点，所以这里驱动一次
//! `grok agent stdio`：initialize → 调用扩展方法 → 拿到回复就杀掉进程。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Map, Value};

use crate::frames::{QuotaInfo, QuotaWindow};
use crate::runtime::http::clamp_percent;
use crate::runtime::timefmt::{format_month_day, parse_rfc3339};

/// 单次抓取超时（调用方按此设置外层等待）。
pub const CMD_TIMEOUT_SECS: u64 = 12;
/// 失败后的重试间隔。
pub const FAILURE_RETRY_AFTER_SECS: u64 = 30;
/// 额度缓存 TTL。
pub const QUOTA_TTL_SECS: u64 = 60;
/// ACP 扩展方法。
pub const BILLING_METHOD: &str = "_x.ai/billing";
/// 启动参数。
pub const AGENT_ARGS: [&str; 2] = ["agent", "stdio"];

/// Grok 二进制的候选位置（`~/.grok/bin/grok` 只对交互式 shell 在 PATH 里）。
pub fn binary_candidates(home: &Path) -> Vec<PathBuf> {
    vec![home.join(".grok").join("bin").join("grok")]
}

/// 找到 grok 二进制：先看覆盖表，再看候选路径。
///
/// # Errors
/// 都找不到时返回错误描述。
pub fn resolve_binary(
    overrides: &BTreeMap<String, String>,
    home: &Path,
) -> Result<PathBuf, String> {
    if let Some(path) = overrides.get("grok")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path.trim()));
    }
    for candidate in binary_candidates(home) {
        if let Ok(meta) = std::fs::metadata(&candidate)
            && !meta.is_dir()
        {
            return Ok(candidate);
        }
    }
    Err("grok binary not found".to_owned())
}

/// 一次 ACP 扩展调用的抽象（测试可替换成假服务器）。
pub trait AcpStdio {
    /// 启动 ACP 服务器、initialize、调用 `method`，返回 `result` 对象。
    ///
    /// # Errors
    /// 进程、协议或超时失败时返回错误描述。
    fn call(&self, binary: &Path, args: &[String], method: &str) -> Result<Value, String>;
}

/// 默认实现：真实驱动 stdio。
#[derive(Clone, Debug, Default)]
pub struct ProcessAcpStdio;

impl AcpStdio for ProcessAcpStdio {
    fn call(&self, binary: &Path, args: &[String], method: &str) -> Result<Value, String> {
        let mut child = Command::new("timeout")
            .args(["-k", "1s", "10s"])
            .arg(binary)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("{binary:?}: {error}"))?;
        let result = (|| {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "acp: stdin unavailable".to_owned())?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "acp: stdout unavailable".to_owned())?;
            let mut write = |payload: Value| -> Result<(), String> {
                let mut line = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
                line.push(b'\n');
                stdin
                    .write_all(&line)
                    .map_err(|error| format!("acp write: {error}"))
            };
            let mut init = Map::new();
            init.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
            init.insert("id".to_owned(), Value::Number(1.into()));
            init.insert("method".to_owned(), Value::String("initialize".to_owned()));
            let mut params = Map::new();
            params.insert("protocolVersion".to_owned(), Value::Number(1.into()));
            params.insert("clientCapabilities".to_owned(), Value::Object(Map::new()));
            init.insert("params".to_owned(), Value::Object(params));
            write(Value::Object(init))?;

            let mut reader = BufReader::new(stdout);
            let mut init_done = false;
            loop {
                let mut line = String::new();
                let read = reader
                    .read_line(&mut line)
                    .map_err(|error| format!("acp read: {error}"))?;
                if read == 0 {
                    return Err("acp closed stdout".to_owned());
                }
                let Ok(envelope) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let id = envelope.get("id").cloned().unwrap_or(Value::Null);
                if !init_done {
                    // 服务器通知（`_x.ai/*`）会先于回复到达。
                    if id != Value::Number(1.into()) {
                        continue;
                    }
                    if let Some(error) = envelope.get("error") {
                        return Err(format!("acp initialize: {}", error_message(error)));
                    }
                    init_done = true;
                    let mut call = Map::new();
                    call.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
                    call.insert("id".to_owned(), Value::Number(2.into()));
                    call.insert("method".to_owned(), Value::String(method.to_owned()));
                    call.insert("params".to_owned(), Value::Object(Map::new()));
                    write(Value::Object(call))?;
                    continue;
                }
                if id != Value::Number(2.into()) {
                    continue;
                }
                if let Some(error) = envelope.get("error") {
                    return Err(format!("acp {method}: {}", error_message(error)));
                }
                return Ok(envelope.get("result").cloned().unwrap_or(Value::Null));
            }
        })();
        let _ = child.kill();
        let _ = child.wait();
        result
    }
}

fn error_message(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error")
        .to_owned()
}

/// 用量金额。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quantity {
    /// 金额。
    pub value: f64,
}

fn quantity_of(value: Option<&Value>) -> Quantity {
    match value
        .and_then(|entry| entry.get("val"))
        .and_then(Value::as_f64)
    {
        Some(value) => Quantity { value },
        None => Quantity::default(),
    }
}

/// 解析 `_x.ai/billing` 的 `result`。
pub fn parse_billing_json(raw: &[u8], updated_unix_ms: i64) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    if !parsed.is_object() {
        return None;
    }
    let plan = parsed
        .get("subscription_tier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let mut info = QuotaInfo {
        plan,
        updated_unix_ms,
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    let config = parsed.get("config");
    if let Some(config) = config {
        let used_percent = used_percent(used_on_demand(config), on_demand_cap(config));
        if let Some(period) = config.get("currentPeriod") {
            let end = period.get("end").and_then(Value::as_str).unwrap_or("");
            if !end.trim().is_empty()
                && let Some(end) = parse_rfc3339(end)
            {
                info.windows.push(QuotaWindow {
                    label: "weekly".to_owned(),
                    used_percent,
                    window_minutes: 7 * 24 * 60,
                    resets_at_unix_sec: end,
                });
            }
            let start = period.get("start").and_then(Value::as_str).unwrap_or("");
            if !start.trim().is_empty()
                && let Some(start) = parse_rfc3339(start)
            {
                notes.push(format!("周期自 {}", format_month_day(start)));
            }
        }
        let prepaid = quantity_of(config.get("prepaidBalance"));
        if prepaid.value > 0.0 {
            notes.push(format!("预付 {:.2}", prepaid.value));
        }
        let cap = quantity_of(config.get("onDemandCap"));
        if cap.value > 0.0 {
            notes.push(format!(
                "随用随付 {:.2}/{:.2}",
                quantity_of(config.get("onDemandUsed")).value,
                cap.value
            ));
        }
    }
    info.summary = notes.join(" · ");
    if info.plan.is_empty() && info.windows.is_empty() && info.summary.is_empty() {
        return None;
    }
    Some(info)
}

fn used_on_demand(config: &Value) -> f64 {
    quantity_of(config.get("onDemandUsed")).value
}

fn on_demand_cap(config: &Value) -> f64 {
    quantity_of(config.get("onDemandCap")).value
}

/// 随用随付消耗占上限的比例；套餐内含积分端点不发布，所以未知上限报 0。
fn used_percent(used: f64, cap: f64) -> i32 {
    if cap <= 0.0 {
        return 0;
    }
    clamp_percent((used / cap * 100.0 + 0.5) as i32)
}

/// 抓取额度；任何失败都返回 `None`。
pub fn fetch_quota(
    stdio: &dyn AcpStdio,
    overrides: &BTreeMap<String, String>,
    home: &Path,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    let binary = resolve_binary(overrides, home).ok()?;
    let args: Vec<String> = AGENT_ARGS.iter().map(|arg| (*arg).to_owned()).collect();
    let result = stdio.call(&binary, &args, BILLING_METHOD).ok()?;
    let raw = serde_json::to_vec(&result).ok()?;
    parse_billing_json(&raw, updated_unix_ms)
}
