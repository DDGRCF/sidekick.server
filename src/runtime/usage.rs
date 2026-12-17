//! 用量与额度汇总（对照基线 `usage.go` 的纯逻辑部分）。
//!
//! 这里只做「读与算」：上下文占用百分比、额度窗口标签、Codex rollout 的
//! rate_limits、Antigravity/OMP 的 `usage --json` 负载、以及各 Provider 转录
//! 末尾的 (模型, 思考级别, 上下文占用) 快照。会话/管理器接线（写入 `cfg` 并广播
//! `config_updated`）在会话层完成。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::frames::{ContextUsage, QuotaInfo, QuotaWindow};
use crate::runtime::http::{clamp_percent, round_to_percent};
use crate::runtime::timefmt::parse_rfc3339;

/// Antigravity `usage --json` 超时。
pub const AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(25);
/// Antigravity 抓取失败后的重试间隔。
pub const AGY_FAILURE_RETRY_AFTER: Duration = Duration::from_secs(15);
/// Antigravity 额度缓存 TTL。
pub const AGY_QUOTA_TTL: Duration = Duration::from_secs(60);
/// OMP `usage --json` 超时。
pub const OMP_USAGE_TIMEOUT: Duration = Duration::from_secs(8);
/// OMP 额度缓存 TTL。
pub const OMP_QUOTA_TTL: Duration = Duration::from_secs(60);
/// 转录只读尾部这么多字节。
pub const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;
/// Codex rollout 只读尾部这么多字节。
pub const CODEX_ROLLOUT_TAIL_BYTES: u64 = 128 * 1024;

/// 两个候选里取第一个非空（基线 `chooseNonEmpty`）。
pub fn choose_non_empty(first: &str, second: &str) -> String {
    let trimmed = first.trim();
    if trimmed.is_empty() {
        second.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 上下文占用百分比；上限未知返回 -1。
pub fn compute_context_percent(used: u64, limit: u64) -> i32 {
    if limit == 0 {
        return -1;
    }
    clamp_percent(round_to_percent(used as f64 * 100.0 / limit as f64))
}

pub(super) fn context(used_tokens: u64, max_tokens: u64) -> ContextUsage {
    ContextUsage {
        used_tokens,
        max_tokens,
        percent: compute_context_percent(used_tokens, max_tokens),
        ..Default::default()
    }
}

/// 窗口分钟数转紧凑标签（`5h`/`7d`/`30m`），0 时用回退值。
pub fn format_quota_window_label(window_minutes: u64, fallback: &str) -> String {
    if window_minutes == 0 {
        return if fallback.is_empty() {
            "窗口".to_owned()
        } else {
            fallback.to_owned()
        };
    }
    if window_minutes.is_multiple_of(60 * 24) {
        return format!("{}d", window_minutes / (60 * 24));
    }
    if window_minutes.is_multiple_of(60) {
        return format!("{}h", window_minutes / 60);
    }
    format!("{window_minutes}m")
}

/// Claude 在 stream-json 报告 `contextWindow` 之前的保守回退值。
pub fn infer_claude_context_window(model: &str) -> u64 {
    let lowered = model.trim().to_lowercase();
    if lowered.is_empty() {
        return 0;
    }
    if lowered.contains("[1m]") || lowered.contains("1m") {
        return 1_000_000;
    }
    if lowered.contains("claude")
        || lowered.contains("sonnet")
        || lowered.contains("opus")
        || lowered.contains("haiku")
    {
        return 200_000;
    }
    0
}

/// Antigravity 的上下文窗口推断（Gemini 一律 1M）。
pub fn infer_antigravity_context_window(model: &str) -> u64 {
    let lowered = model.trim().to_lowercase();
    if lowered.is_empty() {
        return 0;
    }
    if lowered.contains("claude")
        || lowered.contains("sonnet")
        || lowered.contains("opus")
        || lowered.contains("haiku")
    {
        if lowered.contains("1m") || lowered.contains("[1m]") {
            return 1_000_000;
        }
        return 200_000;
    }
    if lowered.contains("gemini") {
        return 1_000_000;
    }
    0
}

/// 把 `gpt-5-high` 这类模型串拆成模型与思考级别。
pub fn split_antigravity_model_and_thinking(raw_model: &str) -> (String, String) {
    let trimmed = raw_model.trim();
    for suffix in ["-xhigh", "-high", "-medium", "-low"] {
        if let Some(prefix) = trimmed.strip_suffix(suffix)
            && !prefix.trim().is_empty()
        {
            return (
                prefix.trim().to_owned(),
                suffix.trim_start_matches('-').to_owned(),
            );
        }
    }
    (trimmed.to_owned(), String::new())
}

/// 读取文件尾部（最多 `max_tail` 字节）；读不到返回 `None`。
pub fn read_file_tail(path: &Path, max_tail: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let limit = if max_tail == 0 {
        size
    } else {
        max_tail.min(size)
    };
    file.seek(SeekFrom::Start(size - limit)).ok()?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(bytes)
}

pub(super) fn unix_ms_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Codex rollout rate limits
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Antigravity usage --json
// ---------------------------------------------------------------------------

/// 解析 Antigravity 的 `usage --json`。
///
/// 分组名归一化为 `Gemini` / `Claude/GPT`，组内窗口按 5h → 7d → 其它排序；
/// 活动模型是 Claude/GPT 时第三方分组排前面，否则 Gemini 排前面。
pub fn parse_antigravity_usage_json(
    raw: &[u8],
    active_model: &str,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let data = parsed
        .get("command")
        .and_then(|value| value.get("data"))
        .filter(|value| !value.is_null())?;
    let groups = data
        .get("groups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    struct Grouped {
        third_party: bool,
        windows: Vec<QuotaWindow>,
    }
    let mut grouped: Vec<Grouped> = Vec::new();
    for group in groups {
        let name = text_of(group.get("name"));
        let lowered = name.to_lowercase();
        let mut short_group = name.clone();
        let mut third_party = false;
        if lowered.contains("gemini") {
            short_group = "Gemini".to_owned();
        } else if lowered.contains("claude") || lowered.contains("gpt") {
            short_group = "Claude/GPT".to_owned();
            third_party = true;
        }

        let buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut items: Vec<(u8, QuotaWindow)> = Vec::new();
        for bucket in buckets {
            let window_text = text_of(bucket.get("window"));
            let window_lower = window_text.to_lowercase();
            let bucket_name = text_of(bucket.get("name"));
            let bucket_name_lower = bucket_name.to_lowercase();
            let bucket_id = text_of(bucket.get("id"));
            let (label, minutes, order) = if window_lower == "5h"
                || bucket_name_lower.contains("five hour")
                || bucket_id.contains("5h")
            {
                ("5h".to_owned(), 300, 0)
            } else if window_lower == "weekly"
                || bucket_name_lower.contains("weekly")
                || bucket_id.contains("weekly")
            {
                ("7d".to_owned(), 7 * 24 * 60, 1)
            } else {
                (choose_non_empty(&window_text, &bucket_name), 0, 2)
            };

            let Some(remaining) = bucket.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let remaining = remaining.clamp(0.0, 1.0);
            let used_percent = clamp_percent(round_to_percent((1.0 - remaining) * 100.0));
            let resets_at = bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
                .filter(|seconds| *seconds > 0)
                .unwrap_or(0);
            let full_label = if short_group.is_empty() {
                label
            } else {
                format!("{short_group} {label}")
            };
            items.push((
                order,
                QuotaWindow {
                    label: full_label,
                    used_percent,
                    window_minutes: minutes,
                    resets_at_unix_sec: resets_at,
                },
            ));
        }
        items.sort_by_key(|(order, _)| *order);
        let windows: Vec<QuotaWindow> = items.into_iter().map(|(_, window)| window).collect();
        if !windows.is_empty() {
            grouped.push(Grouped {
                third_party,
                windows,
            });
        }
    }
    if grouped.is_empty() {
        return None;
    }

    let model_lower = active_model.trim().to_lowercase();
    let prefer_third_party = model_lower.contains("claude") || model_lower.contains("gpt");
    grouped.sort_by_key(|group| {
        if prefer_third_party {
            !group.third_party
        } else {
            group.third_party
        }
    });

    let mut quota = QuotaInfo {
        updated_unix_ms: if updated_unix_ms == 0 {
            unix_ms_now()
        } else {
            updated_unix_ms
        },
        ..Default::default()
    };
    for group in grouped {
        quota.windows.extend(group.windows);
    }
    Some(quota)
}

// ---------------------------------------------------------------------------
// OMP usage --json
// ---------------------------------------------------------------------------

/// OMP 的 Provider 显示名。
pub fn omp_provider_label(provider: &str) -> String {
    let lowered = provider.trim().to_lowercase();
    if lowered.contains("codex") || lowered.contains("openai") {
        return "Codex".to_owned();
    }
    if lowered.contains("anthropic") || lowered.contains("claude") {
        return "Claude".to_owned();
    }
    if lowered.contains("google") || lowered.contains("gemini") {
        return "Gemini".to_owned();
    }
    if lowered.contains("copilot") {
        return "Copilot".to_owned();
    }
    if lowered.is_empty() {
        return String::new();
    }
    provider.trim().to_owned()
}

/// 解析 OMP 的 `usage --json`。
///
/// 活动模型（`provider/model` 前缀）对应的报告排前面；没有模型时只有唯一报告
/// 才敢宣称套餐名，避免把别的订阅当成当前套餐。
pub fn parse_omp_usage_json(
    raw: &[u8],
    active_model: &str,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let reports = parsed
        .get("reports")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if reports.is_empty() {
        return None;
    }

    let trimmed_model = active_model.trim();
    let active_prefix = trimmed_model
        .find('/')
        .filter(|index| *index > 0)
        .map(|index| trimmed_model[..index].trim().to_lowercase())
        .unwrap_or_default();
    let active_label = omp_provider_label(&active_prefix).to_lowercase();

    struct ReportGroup {
        preferred: bool,
        plan: String,
        windows: Vec<QuotaWindow>,
    }
    let mut groups: Vec<ReportGroup> = Vec::new();
    let mut latest_ts = parsed
        .get("generatedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    for report in reports {
        let provider = text_of(report.get("provider"));
        if let Some(fetched) = report.get("fetchedAt").and_then(Value::as_i64)
            && fetched > latest_ts
        {
            latest_ts = fetched;
        }
        let preferred_label = omp_provider_label(&provider);
        let provider_lower = provider.to_lowercase();
        let preferred = !active_prefix.is_empty()
            && !provider_lower.is_empty()
            && (provider_lower == active_prefix
                || (!active_label.is_empty() && preferred_label.to_lowercase() == active_label));

        let limits = report
            .get("limits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut entries: Vec<(i64, QuotaWindow)> = Vec::new();
        for limit in limits {
            let Some(amount) = limit.get("amount").filter(|value| !value.is_null()) else {
                continue;
            };
            let used_percent = if let Some(fraction) = amount
                .get("usedFraction")
                .filter(|value| !value.is_null())
                .and_then(Value::as_f64)
            {
                round_to_percent(fraction * 100.0)
            } else if let Some(fraction) = amount
                .get("remainingFraction")
                .filter(|value| !value.is_null())
                .and_then(Value::as_f64)
            {
                round_to_percent((1.0 - fraction) * 100.0)
            } else {
                let used = amount.get("used").and_then(Value::as_f64).unwrap_or(0.0);
                let cap = amount.get("limit").and_then(Value::as_f64).unwrap_or(0.0);
                if cap > 0.0 {
                    round_to_percent(used * 100.0 / cap)
                } else {
                    round_to_percent(used)
                }
            };

            let mut duration_ms = 0;
            let mut resets_at_sec = 0;
            let mut window_minutes = 0;
            let short: String;
            if let Some(window) = limit.get("window").filter(|value| !value.is_null()) {
                duration_ms = window
                    .get("durationMs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if duration_ms > 0 {
                    window_minutes = (duration_ms / 60_000) as u64;
                }
                if let Some(resets) = window.get("resetsAt").and_then(Value::as_i64)
                    && resets > 0
                {
                    resets_at_sec = resets / 1000;
                }
                let window_id = text_of(window.get("id"));
                if !window_id.is_empty() && window_id.chars().count() <= 6 {
                    short = window_id;
                } else if window_minutes > 0 {
                    short =
                        format_quota_window_label(window_minutes, &text_of(window.get("label")));
                } else {
                    short = choose_non_empty(
                        &text_of(window.get("label")),
                        &text_of(limit.get("label")),
                    );
                }
            } else {
                short = text_of(limit.get("label"));
            }

            let label = format!("{preferred_label} {short}").trim().to_owned();
            let label = if label.is_empty() {
                "窗口".to_owned()
            } else {
                label
            };
            entries.push((
                duration_ms,
                QuotaWindow {
                    label,
                    used_percent,
                    window_minutes,
                    resets_at_unix_sec: resets_at_sec,
                },
            ));
        }
        entries.sort_by_key(|(duration, _)| *duration);
        let windows: Vec<QuotaWindow> = entries.into_iter().map(|(_, window)| window).collect();
        let plan = text_of(
            report
                .get("metadata")
                .and_then(|value| value.get("planType")),
        );
        if windows.is_empty() && plan.is_empty() {
            continue;
        }
        groups.push(ReportGroup {
            preferred,
            plan,
            windows,
        });
    }
    if groups.is_empty() {
        return None;
    }

    groups.sort_by_key(|group| !group.preferred);
    let mut updated = updated_unix_ms;
    if updated == 0 {
        updated = latest_ts;
    }
    if updated == 0 {
        updated = unix_ms_now();
    }
    let mut quota = QuotaInfo {
        updated_unix_ms: updated,
        ..Default::default()
    };
    if groups[0].preferred || (active_prefix.is_empty() && groups.len() == 1) {
        quota.plan = groups[0].plan.clone();
    }
    for group in &groups {
        if group.preferred && group.plan != quota.plan {
            quota.plan.clear();
        }
        quota.windows.extend(group.windows.iter().cloned());
    }
    if quota.plan.is_empty() && quota.windows.is_empty() {
        return None;
    }
    Some(quota)
}

fn text_of(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 转录快照（模型 / 思考级别 / 上下文占用）
// ---------------------------------------------------------------------------

/// 一次转录快照。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptSnapshot {
    /// 模型 id（可能带思考级别后缀）。
    pub model: String,
    /// 思考级别。
    pub thinking: String,
    /// 上下文占用（没读到用量时为 `None`）。
    pub usage: Option<ContextUsage>,
}

/// 按工具读取转录快照；不支持的工具有空快照。
pub fn read_transcript_snapshot(tool: &str, path: &Path) -> TranscriptSnapshot {
    match crate::runtime::local_thinking::canonical_tool(tool).as_str() {
        "antigravity" => read_antigravity_transcript_snapshot_from_path(path),
        "codex" => read_codex_transcript_snapshot_from_path(path),
        "claude" => read_claude_transcript_snapshot_from_path(path),
        _ => TranscriptSnapshot::default(),
    }
}

/// Antigravity 会话 id 对应的转录路径（拒绝路径穿越）。
pub fn antigravity_transcript_path(home: &Path, conversation_id: &str) -> Option<PathBuf> {
    let id = conversation_id.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return None;
    }
    Some(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
    )
}

/// 读 Antigravity 转录快照。
pub fn read_antigravity_transcript_snapshot(
    home: &Path,
    conversation_id: &str,
) -> TranscriptSnapshot {
    match antigravity_transcript_path(home, conversation_id) {
        Some(path) => read_antigravity_transcript_snapshot_from_path(&path),
        None => TranscriptSnapshot::default(),
    }
}

/// 读 Antigravity 转录尾部：取最后一个 `PLANNER_RESPONSE` 的用量。
pub fn read_antigravity_transcript_snapshot_from_path(path: &Path) -> TranscriptSnapshot {
    let Some(raw) = read_file_tail(path, TRANSCRIPT_TAIL_BYTES) else {
        return TranscriptSnapshot::default();
    };
    let text = String::from_utf8_lossy(&raw);
    let mut latest_raw_model = String::new();
    let mut usage: Option<ContextUsage> = None;
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if text_of(record.get("type")) != "PLANNER_RESPONSE" {
            continue;
        }
        let model = text_of(record.get("model"));
        if latest_raw_model.is_empty() && !model.is_empty() {
            latest_raw_model = model.clone();
        }
        let input_tokens = record
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = record
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read_tokens = record
            .get("cache_read_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = input_tokens.saturating_add(cache_read_tokens);
        if used > 0 {
            let model_ref = choose_non_empty(&model, &latest_raw_model);
            let max_window = infer_antigravity_context_window(&model_ref);
            usage = Some(ContextUsage {
                used_tokens: used,
                max_tokens: max_window,
                percent: compute_context_percent(used, max_window),
                input_tokens,
                output_tokens,
                cache_read_tokens,
                ..Default::default()
            });
            break;
        }
    }
    let (model, thinking) = split_antigravity_model_and_thinking(&latest_raw_model);
    TranscriptSnapshot {
        model,
        thinking,
        usage,
    }
}

/// 读 Codex 转录尾部：`turn_context` 给模型/思考级别，`token_count` 给用量。
pub fn read_codex_transcript_snapshot_from_path(path: &Path) -> TranscriptSnapshot {
    let Some(raw) = read_file_tail(path, TRANSCRIPT_TAIL_BYTES) else {
        return TranscriptSnapshot::default();
    };
    let snapshot = codex_snapshot(&raw);
    if snapshot.usage.is_some() || (raw.len() as u64) < TRANSCRIPT_TAIL_BYTES {
        return snapshot;
    }
    // 大段工具输出有时覆盖尾部，恢复只追加一次有界读取。
    read_file_tail(path, 8 * TRANSCRIPT_TAIL_BYTES).map_or(snapshot, |bytes| codex_snapshot(&bytes))
}

fn codex_snapshot(raw: &[u8]) -> TranscriptSnapshot {
    let text = String::from_utf8_lossy(raw);
    let mut snapshot = TranscriptSnapshot::default();
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if snapshot.model.is_empty()
            && line.contains("\"turn_context\"")
            && let Ok(value) = serde_json::from_str::<Value>(line)
            && text_of(value.get("type")) == "turn_context"
            && let Some(payload) = value.get("payload")
        {
            snapshot.model = text_of(payload.get("model"));
            if snapshot.thinking.is_empty() {
                snapshot.thinking = text_of(payload.get("effort"));
            }
        }
        if snapshot.usage.is_none()
            && line.contains("\"token_count\"")
            && let Ok(value) = serde_json::from_str::<Value>(line)
            && text_of(value.get("type")) == "event_msg"
            && text_of(value.get("payload").and_then(|payload| payload.get("type")))
                == "token_count"
            && let Some(info) = value
                .get("payload")
                .and_then(|payload| payload.get("info"))
                .filter(|value| !value.is_null())
            && let Some(usage) = info
                .get("last_token_usage")
                .filter(|value| !value.is_null())
        {
            let input_tokens = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read_tokens = usage
                .get("cached_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut used = usage
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if used == 0 {
                used = input_tokens;
            }
            if used > 0 {
                let max_window = info
                    .get("model_context_window")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                snapshot.usage = Some(ContextUsage {
                    used_tokens: used,
                    max_tokens: max_window,
                    percent: compute_context_percent(used, max_window),
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    ..Default::default()
                });
            }
        }
        if !snapshot.model.is_empty() && snapshot.usage.is_some() {
            break;
        }
    }
    snapshot
}

/// 读 Claude 转录尾部：最后一个 assistant 的 `message.usage`。
pub fn read_claude_transcript_snapshot_from_path(path: &Path) -> TranscriptSnapshot {
    let Some(raw) = read_file_tail(path, TRANSCRIPT_TAIL_BYTES) else {
        return TranscriptSnapshot::default();
    };
    let text = String::from_utf8_lossy(&raw);
    let mut snapshot = TranscriptSnapshot::default();
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if text_of(row.get("type")) != "assistant" {
            continue;
        }
        let Some(message) = row.get("message") else {
            continue;
        };
        let model = text_of(message.get("model"));
        if model.is_empty() || model == "<synthetic>" {
            continue;
        }
        if snapshot.model.is_empty() {
            snapshot.model = model.clone();
        }
        let Some(usage) = message.get("usage").filter(|value| !value.is_null()) else {
            continue;
        };
        let input_tokens = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read_tokens = usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write_tokens = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        if used > 0 {
            let max_window = infer_claude_context_window(&model);
            snapshot.usage = Some(ContextUsage {
                used_tokens: used,
                max_tokens: max_window,
                percent: compute_context_percent(used, max_window),
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                ..Default::default()
            });
            break;
        }
    }
    snapshot
}

// ---------------------------------------------------------------------------
// 原始负载缓存（Antigravity / OMP 的 `usage --json`）
// ---------------------------------------------------------------------------

/// 保存「原始 JSON + 抓取时间」的缓存，供每次用不同活动模型重新解析。
///
/// 与 `QuotaCache` 的区别：基线对这两个 Provider 缓存的是原始字节而不是解析结果。
#[derive(Clone, Default)]
pub struct RawQuotaCache {
    state: Arc<Mutex<RawState>>,
}

#[derive(Default)]
struct RawState {
    raw: Vec<u8>,
    fetched_ms: Option<i64>,
    last_attempt_ms: Option<i64>,
    in_flight: bool,
}

/// 一次缓存读取结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedRaw {
    /// 原始负载。
    pub raw: Vec<u8>,
    /// 抓取时间（Unix 毫秒）。
    pub fetched_ms: i64,
}

impl RawQuotaCache {
    /// 创建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取缓存；过期且允许时用 `fetch` 刷新（`background` 决定是否起线程）。
    ///
    /// `fetch` 返回 `None` 表示失败：保留旧负载并开始退避。
    pub fn get(
        &self,
        now_ms: i64,
        ttl_ms: i64,
        retry_after_ms: i64,
        background: bool,
        fetch: impl FnOnce() -> Option<Vec<u8>> + Send + 'static,
    ) -> Option<CachedRaw> {
        let (cached, warm) = {
            let mut state = lock(&self.state);
            let cached = state.snapshot();
            let stale = match (state.raw.is_empty(), state.fetched_ms) {
                (false, Some(fetched)) => now_ms.saturating_sub(fetched) >= ttl_ms,
                _ => true,
            };
            let retry_ok = match (state.last_attempt_ms, state.fetched_ms) {
                (None, _) => true,
                (Some(attempt), Some(fetched)) => {
                    attempt <= fetched || now_ms.saturating_sub(attempt) >= retry_after_ms
                }
                (Some(attempt), None) => now_ms.saturating_sub(attempt) >= retry_after_ms,
            };
            let warm = stale && retry_ok && !state.in_flight;
            if warm {
                state.in_flight = true;
            }
            (cached, warm)
        };
        if !warm {
            return cached;
        }
        if background {
            let shared = Arc::clone(&self.state);
            std::thread::spawn(move || {
                let fetched = fetch();
                store_raw(&shared, unix_ms_now(), fetched);
            });
            return cached;
        }
        let fetched = fetch();
        store_raw(&self.state, now_ms, fetched);
        cached
    }

    /// 当前负载（不触发刷新）。
    pub fn peek(&self) -> Option<CachedRaw> {
        lock(&self.state).snapshot()
    }

    /// 是否有在途刷新。
    pub fn in_flight(&self) -> bool {
        lock(&self.state).in_flight
    }
}

impl RawState {
    fn snapshot(&self) -> Option<CachedRaw> {
        if self.raw.is_empty() {
            return None;
        }
        Some(CachedRaw {
            raw: self.raw.clone(),
            fetched_ms: self.fetched_ms.unwrap_or(0),
        })
    }
}

/// 记录一次刷新结果：`None` 只推进退避，不清空旧负载。
fn store_raw(state: &Mutex<RawState>, now_ms: i64, fetched: Option<Vec<u8>>) {
    let mut state = lock(state);
    state.last_attempt_ms = Some(now_ms);
    if let Some(raw) = fetched {
        state.raw = raw;
        state.fetched_ms = Some(now_ms);
    }
    state.in_flight = false;
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
