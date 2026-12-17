//! Codex 额度与历史扫描。
use super::*;
/// 解析 Codex rollout 文件里的 `rate_limits`（取最后一条）。
pub fn parse_codex_rollout_rate_limits(path: &Path, fallback_ms: i64) -> Option<QuotaInfo> {
    let raw = read_file_tail(path, CODEX_ROLLOUT_TAIL_BYTES)?;
    if raw.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&raw);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(rate_limits) = row
            .get("payload")
            .and_then(|value| value.get("rate_limits"))
        else {
            continue;
        };
        if rate_limits.is_null() {
            continue;
        }
        let ms = row["timestamp"]
            .as_str()
            .and_then(parse_rfc3339_nanos_ms)
            .unwrap_or(fallback_ms);
        if let Some(quota) = codex_quota(rate_limits, ms) {
            return Some(quota);
        }
    }
    None
}

/// Codex 原生 app-server 通知和 rollout 分别使用 camelCase 与 snake_case。
pub(crate) fn codex_quota(rate_limits: &Value, updated_unix_ms: i64) -> Option<QuotaInfo> {
    let mut quota = QuotaInfo {
        plan: text_of(
            rate_limits
                .get("planType")
                .or_else(|| rate_limits.get("plan_type")),
        ),
        updated_unix_ms,
        ..Default::default()
    };
    for (key, fallback_label) in [("primary", "5h"), ("secondary", "7d")] {
        if let Some(window) = rate_limits.get(key).filter(|value| !value.is_null()) {
            let Some(percent) = window
                .get("usedPercent")
                .or_else(|| window.get("used_percent"))
                .and_then(Value::as_f64)
            else {
                continue;
            };
            let minutes = window
                .get("windowDurationMins")
                .or_else(|| window.get("window_minutes"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            quota.windows.push(QuotaWindow {
                label: format_quota_window_label(minutes, fallback_label),
                used_percent: round_to_percent(percent),
                window_minutes: minutes,
                resets_at_unix_sec: window
                    .get("resetsAt")
                    .or_else(|| window.get("resets_at"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            });
        }
    }
    if let Some(credits) = rate_limits.get("credits").filter(|value| !value.is_null()) {
        let unlimited = credits
            .get("unlimited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_credits = credits
            .get("hasCredits")
            .or_else(|| credits.get("has_credits"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let balance = text_of(credits.get("balance"));
        if unlimited {
            quota.summary = "Unlimited".to_owned();
        } else if has_credits && !balance.is_empty() {
            quota.summary = balance;
        }
    }
    (!quota.windows.is_empty() || !quota.summary.is_empty() || !quota.plan.is_empty())
        .then_some(quota)
}

/// 解析带纳秒的 RFC3339（超出基础解析范围时回落到秒级）。
fn parse_rfc3339_nanos_ms(raw: &str) -> Option<i64> {
    let seconds = parse_rfc3339(raw)?;
    let mut millis = 0;
    if let Some(dot) = raw.find('.') {
        let digits: String = raw[dot + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let padded = format!("{digits:0<3}");
        millis = padded[..3].parse::<i64>().unwrap_or(0);
    }
    Some(seconds * 1000 + millis)
}

/// 最近修改的 rollout 文件里最新的额度；找不到返回 `None`。
pub fn read_latest_codex_rollout_quota(home: &Path) -> Option<QuotaInfo> {
    let root = home.join(".codex").join("sessions");
    if !root.is_dir() {
        return None;
    }
    let mut files: Vec<(PathBuf, SystemTime)> = Vec::new();
    collect_jsonl(&root, &mut files, 200);
    if files.is_empty() {
        return None;
    }
    files.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    files.truncate(3);
    for (path, modified) in files {
        let modified_ms = modified
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        if let Some(quota) = parse_codex_rollout_rate_limits(&path, modified_ms) {
            return Some(quota);
        }
    }
    None
}

/// 有界收集 `.jsonl` 文件（不递归无限深）。
fn collect_jsonl(dir: &Path, out: &mut Vec<(PathBuf, SystemTime)>, budget: usize) {
    if out.len() >= budget {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= budget {
            return;
        }
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            collect_jsonl(&path, out, budget);
            continue;
        }
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        out.push((path, modified));
    }
}
