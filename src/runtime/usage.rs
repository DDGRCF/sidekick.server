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

pub use crate::session::compute_context_percent;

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

fn text_of(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

mod codex;
pub(crate) use codex::codex_quota;
pub use codex::{parse_codex_rollout_rate_limits, read_latest_codex_rollout_quota};
mod antigravity;
pub use antigravity::parse_antigravity_usage_json;
mod omp;
pub(crate) use omp::omp_index;
pub use omp::{omp_provider_label, parse_omp_usage_json};
mod transcript;
pub use transcript::{
    TranscriptSnapshot, antigravity_transcript_path, read_antigravity_transcript_snapshot,
    read_antigravity_transcript_snapshot_from_path, read_claude_transcript_snapshot_from_path,
    read_codex_transcript_snapshot_from_path, read_transcript_snapshot,
};
mod cache;
pub use cache::{CachedRaw, RawQuotaCache};
