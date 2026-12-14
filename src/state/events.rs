//! 原生 hook 事件尾读与会话活动分类（对照 Go `internal/state/events.go`）。
//!
//! 从 `<state>/events/<tool>-<conv>.jsonl` 等日志的尾部至多 64 KiB
//! 中逆序寻找第一条可分类事件。候选文件按修改时间新者优先：
//! 额外给定的旁路日志、按会话命名的日志、Pi 专属 `pi/<conv>.events.jsonl`
//! 与共享的 `<tool>-unknown.jsonl`（按对话编号过滤）。活动为「处理中」
//! 但时间戳距注入的 now 超过 15 分钟时降级为「空闲」，与基线一致。
//!
//! 本模块不监听文件、不启动任务，只做一次有界读取：调用方决定何时
//! 以何种 now 调用。日志正文之外的字段若类型错误，整行跳过。

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

/// 尾读字节数上限（与 Go 的 64 KiB 一致）。
const TAIL_BYTES: u64 = 64 * 1024;
/// 「处理中」活动晚于此时长视为陈旧并降级为空闲：15 分钟（毫秒）。
const STALE_WORKING_MS: i64 = 15 * 60 * 1000;

/// 会话活动，与 proto `SessionActivity` 的数值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionActivity {
    /// 未指定（0），无法分类时占位，不会从事件日志得出。
    Unspecified,
    /// 空闲（1）。
    Idle,
    /// 处理中（2）。
    Working,
    /// 等待审批（3）。
    WaitingApproval,
    /// 等待用户输入/选择（4）。
    WaitingInput,
    /// 错误（5，事件日志不产生）。
    Error,
}

impl SessionActivity {
    /// 对应的 proto 枚举数值。
    pub fn proto_value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Idle => 1,
            Self::Working => 2,
            Self::WaitingApproval => 3,
            Self::WaitingInput => 4,
            Self::Error => 5,
        }
    }
}

/// 最新原生事件的活动摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeActivity {
    /// 分类结果。
    pub activity: SessionActivity,
    /// 展示用状态文本（中文，与基线逐字一致；空闲时为空）。
    pub status_text: String,
    /// 事件时间戳（Unix 毫秒）；无法解析时为候选文件修改时间。
    pub updated_ms: i64,
}

/// 读取 `(tool, conv_id)` 的最新原生活动（无额外旁路日志）。
///
/// `now_ms` 为注入的当前时间（Unix 毫秒），仅用于「处理中」陈旧降级。
/// 无任何可用候选或候选中无可分类事件时返回 `None`。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::state::events::read_native_activity;
/// use std::path::Path;
///
/// // 不存在的状态目录没有活动。
/// assert!(read_native_activity(Path::new("/nonexistent-sk"), "claude", "c1", 0).is_none());
/// ```
pub fn read_native_activity(
    state_dir: &Path,
    tool: &str,
    conv_id: &str,
    now_ms: i64,
) -> Option<NativeActivity> {
    read_native_activity_with_extra(state_dir, tool, conv_id, &[], now_ms)
}

/// 同 [`read_native_activity`]，并将 `extra_paths` 视为最高优先级的
/// 候选旁路日志（不按会话过滤，如托管 Pi 的控制事件文件）。
///
/// 当状态目录与 `extra_paths` 均为空，或 conv_id 为空且无额外路径时，
/// 按基线规则直接返回 `None`。
pub fn read_native_activity_with_extra(
    state_dir: &Path,
    tool: &str,
    conv_id: &str,
    extra_paths: &[PathBuf],
    now_ms: i64,
) -> Option<NativeActivity> {
    let state_empty = state_dir.as_os_str().is_empty();
    if (state_empty && extra_paths.is_empty()) || (conv_id.is_empty() && extra_paths.is_empty()) {
        return None;
    }
    let tool = tool.trim().to_lowercase();
    let mut prefixes: Vec<String> = vec![tool.clone()];
    match tool.as_str() {
        "antigravity" => prefixes.push("agy".to_owned()),
        "agy" => prefixes.push("antigravity".to_owned()),
        _ => {}
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for extra in extra_paths {
        add_candidate(&mut candidates, &mut seen, extra.clone(), false);
    }
    if !state_empty && !tool.contains(['/', '\\']) && !conv_id.contains(['/', '\\']) {
        let events_dir = state_dir.join("events");
        for prefix in &prefixes {
            if prefix.is_empty() {
                continue;
            }
            if !conv_id.is_empty() {
                add_candidate(
                    &mut candidates,
                    &mut seen,
                    events_dir.join(format!("{prefix}-{conv_id}.jsonl")),
                    false,
                );
                add_candidate(
                    &mut candidates,
                    &mut seen,
                    events_dir.join(format!("{prefix}-{conv_id}.events.jsonl")),
                    false,
                );
                if prefix == "pi" {
                    add_candidate(
                        &mut candidates,
                        &mut seen,
                        state_dir.join("pi").join(format!("{conv_id}.events.jsonl")),
                        false,
                    );
                }
            }
            add_candidate(
                &mut candidates,
                &mut seen,
                events_dir.join(format!("{prefix}-unknown.jsonl")),
                true,
            );
        }
    }
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.mod_time));
    for candidate in &candidates {
        if let Some(activity) = parse_tail(candidate, conv_id, now_ms) {
            return Some(activity);
        }
    }
    None
}

/// 一个候选事件日志及其元数据。
struct Candidate {
    path: PathBuf,
    mod_time: SystemTime,
    shared: bool,
}

/// 登记候选（去重、必须为非空普通文件；stat 失败即跳过，与基线一致）。
fn add_candidate(
    candidates: &mut Vec<Candidate>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    shared: bool,
) {
    if !seen.insert(path.clone()) {
        return;
    }
    if let Ok(info) = std::fs::metadata(&path)
        && !info.is_dir()
        && info.len() > 0
    {
        candidates.push(Candidate {
            path,
            mod_time: info.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            shared,
        });
    }
}

/// 解析候选文件尾部的最新可分类事件。
fn parse_tail(candidate: &Candidate, conv_id: &str, now_ms: i64) -> Option<NativeActivity> {
    let mut file = File::open(&candidate.path).ok()?;
    let size = file.metadata().ok()?.len();
    if size == 0 {
        return None;
    }
    let mut offset: u64 = 0;
    if size > TAIL_BYTES {
        offset = size - TAIL_BYTES;
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut buf = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut buf).ok()?;
    if offset > 0 {
        // 丢弃可能被截断的首行残段（找不到换行时整段作为一行，与基线一致）。
        if let Some(idx) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=idx);
        }
    }
    for raw_line in buf.split(|&b| b == b'\n').rev() {
        let line = raw_line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if let Some(activity) = classify_line(line, candidate, conv_id, now_ms) {
            return Some(activity);
        }
    }
    None
}

/// 分类一行事件 JSON；不可解析、字段类型错误、被共享过滤或事件未知时返回 None。
fn classify_line(
    line: &[u8],
    candidate: &Candidate,
    conv_id: &str,
    now_ms: i64,
) -> Option<NativeActivity> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let obj = value.as_object()?;
    let name = first_non_empty(&[
        str_field(obj, "hookEventName").ok()?,
        str_field(obj, "hook_event_name").ok()?,
        str_field(obj, "type").ok()?,
        str_field(obj, "event").ok()?,
    ]);
    if name.is_empty() {
        return None;
    }
    let tool_name = first_non_empty(&[
        str_field(obj, "toolName").ok()?,
        str_field(obj, "tool_name").ok()?,
    ]);
    if candidate.shared {
        let line_conv = first_non_empty(&[
            str_field(obj, "conversationId").ok()?,
            str_field(obj, "sessionId").ok()?,
            str_field(obj, "session_id").ok()?,
        ]);
        if !line_conv.is_empty() && line_conv != conv_id {
            return None;
        }
    }
    let (mut activity, mut status_text) = classify(name, tool_name)?;
    let raw_ts = obj
        .get("timestamp")
        .filter(|v| !v.is_null())
        .or_else(|| obj.get("ts"));
    let ts = parse_timestamp(raw_ts, system_time_ms(candidate.mod_time));
    if activity == SessionActivity::Working
        && ts > 0
        && now_ms.saturating_sub(ts) > STALE_WORKING_MS
    {
        activity = SessionActivity::Idle;
        status_text = String::new();
    }
    Some(NativeActivity {
        activity,
        status_text,
        updated_ms: ts,
    })
}

/// 读取可选字符串字段：缺失/null 为 None，字符串为 Some，其余类型为 Err（整行跳过）。
fn str_field<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ()> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(()),
    }
}

/// 取首个修剪后非空者，并返回修剪后的切片。
fn first_non_empty<'a>(values: &[Option<&'a str>]) -> &'a str {
    for value in values.iter().flatten() {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    ""
}

/// 事件名到活动的基线映射表（未知事件返回 None 表示继续逆序寻找）。
fn classify(name: &str, tool_name: &str) -> Option<(SessionActivity, String)> {
    match name {
        "UserPromptSubmit"
        | "user_prompt_submit"
        | "PreToolUse"
        | "pre_tool_use"
        | "PostToolUse"
        | "post_tool_use"
        | "PreCompact"
        | "pre_compact"
        | "PreInvocation"
        | "pre_invocation"
        | "agent_start"
        | "message_start"
        | "toolcall_start"
        | "tool_execution_start"
        | "tool_execution_end"
        | "ui_prompt_end"
        | "beforeSubmitPrompt"
        | "preToolUse"
        | "postToolUse"
        | "preCompact" => {
            if tool_name.is_empty() {
                Some((SessionActivity::Working, "正在处理…".to_owned()))
            } else {
                Some((SessionActivity::Working, format!("运行 {tool_name}")))
            }
        }
        "PermissionRequest" | "permission_request" => {
            if tool_name.is_empty() {
                Some((SessionActivity::WaitingApproval, "等待审批".to_owned()))
            } else {
                Some((
                    SessionActivity::WaitingApproval,
                    format!("申请执行 {tool_name}"),
                ))
            }
        }
        "Notification" | "notification" | "ui_prompt_start" | "extension_ui_request" => {
            Some((SessionActivity::WaitingInput, "等待你的选择".to_owned()))
        }
        "Stop" | "stop" | "agent_end" | "agent_settled" | "SessionStart" | "SessionEnd"
        | "session_start" | "session_end" | "sessionStart" | "sessionEnd" => {
            Some((SessionActivity::Idle, String::new()))
        }
        // Antigravity 在 LLM 调用结束后触发 PostInvocation，其后仍可能有工具执行
        // 或下一步规划；轮次结束以 Stop 为准（基线注释语义）。
        "PostInvocation" | "post_invocation" => {
            if tool_name.is_empty() {
                Some((SessionActivity::Working, "执行工具中…".to_owned()))
            } else {
                Some((SessionActivity::Working, format!("运行 {tool_name}")))
            }
        }
        _ => None,
    }
}

/// 解析事件时间戳（字符串 RFC3339 / 秒或毫秒数值 / 数字），失败时用 `fallback_ms`。
///
/// 数值小于 10^12 视为秒（乘 1000），否则视为毫秒，与基线一致；
/// 负数与零结果同样走数值分支的基线行为（仅正数进入换算）。
fn parse_timestamp(raw: Option<&Value>, fallback_ms: i64) -> i64 {
    let Some(value) = raw else {
        return fallback_ms;
    };
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return fallback_ms;
            }
            if let Some(ms) = parse_rfc3339_ms(trimmed) {
                return ms;
            }
            if let Ok(n) = trimmed.parse::<i64>()
                && n > 0
            {
                return if n < 1_000_000_000_000 { n * 1000 } else { n };
            }
            fallback_ms
        }
        Value::Number(number) => {
            if let Some(n) = number.as_i64() {
                if n > 0 {
                    return if n < 1_000_000_000_000 { n * 1000 } else { n };
                }
                return fallback_ms;
            }
            match number.as_f64() {
                Some(v) if v > 0.0 => {
                    let n = v as i64;
                    if n < 1_000_000_000_000 { n * 1000 } else { n }
                }
                _ => fallback_ms,
            }
        }
        _ => fallback_ms,
    }
}

/// `SystemTime` 转 Unix 毫秒（1970 年前为负）。
fn system_time_ms(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => {
            i64::try_from(e.duration().as_millis()).map_or(i64::MIN, |ms| ms.saturating_neg())
        }
    }
}

/// 解析 RFC3339/RFC3339Nano 形式的时间戳为 Unix 毫秒。
///
/// 形式为 `YYYY-MM-DD[Tt]HH:MM:SS[.fraction](Z|z|±HH:MM)`；日期按
/// 格里高利历校验（包括闰年），小数秒以毫秒精度截断。任何偏差
/// （包括 Go 不接受的形式）返回 None 由数值分支或回退值接手。
fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    // 最短形如 2006-01-02T15:04:05Z，共 20 字节。
    if bytes.len() < 20 {
        return None;
    }
    let digits = |start: usize, len: usize, b: &[u8]| -> Option<i64> {
        let slice = b.get(start..start + len)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let mut n: i64 = 0;
        for &digit in slice {
            n = n * 10 + i64::from(digit - b'0');
        }
        Some(n)
    };
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || !(bytes[10] == b'T' || bytes[10] == b't')
    {
        return None;
    }
    let year = digits(0, 4, bytes)?;
    let month = digits(5, 2, bytes)?;
    let day = digits(8, 2, bytes)?;
    let hour = digits(11, 2, bytes)?;
    let minute = digits(14, 2, bytes)?;
    let second = digits(17, 2, bytes)?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut idx = 19;
    let mut millis: i64 = 0;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            idx += 1;
        }
        if idx == start {
            return None;
        }
        let frac = &bytes[start..idx];
        for &digit in frac.iter().take(3) {
            millis = millis * 10 + i64::from(digit - b'0');
        }
        if frac.len() < 3 {
            millis *= 10_i64.pow((3 - frac.len()) as u32);
        }
    }
    let zone_ms: i64 = match bytes.get(idx) {
        Some(b'Z') | Some(b'z') => {
            idx += 1;
            0
        }
        Some(&sign) if sign == b'+' || sign == b'-' => {
            let zh = digits(idx + 1, 2, bytes)?;
            if bytes.get(idx + 3) != Some(&b':') {
                return None;
            }
            let zm = digits(idx + 4, 2, bytes)?;
            if zh > 23 || zm > 59 {
                return None;
            }
            idx += 6;
            let offset = (zh * 60 + zm) * 60_000;
            if sign == b'+' { -offset } else { offset }
        }
        _ => return None,
    };
    if idx != bytes.len() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = (((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis + zone_ms;
    Some(secs)
}

/// 公历月份天数（含闰年二月）。
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// 公元年月日转 1970-01-01 起天数（Howard Hinnant 算法）。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
