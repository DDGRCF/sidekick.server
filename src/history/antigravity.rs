//! Antigravity CLI（`agy`）解析（对照基线 `internal/history/antigravity.go`）。
//!
//! 会话元数据在 `conversation_summaries.db`（`conversation_summaries` 表），
//! 对话正文在 `brain/<conversation_id>/.system_generated/logs/transcript.jsonl`。
//! transcript 的同一 `step_index` 会被反复追加成快照，必须**原位替换**而不是
//! 追加；工具调用在 `PLANNER_RESPONSE` 里先登记为 RUNNING，等 `GENERIC` 行
//! 到达才配对成完成/失败，没有结果的调用在下一步或系统消息处收尾。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;

use crate::frames::{
    Conversation, HistoryEntry, Message, Part, Role, TextPart, ThinkingPart, ToolCallPart,
    ToolCallStatus, ToolResultPart,
};
use crate::history::incremental::{IncrementalState, TranscriptCache};
use crate::history::{
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, clean_user_prompt, env_or, expand_home,
    json_string, last_preview, paginate, parse_timestamp, preview, truncate_output,
};

/// 只读打开时的 busy timeout（与基线一致）。
const BUSY_TIMEOUT_MS: u64 = 3_000;

/// Antigravity CLI 解析器。
#[derive(Clone, Copy, Debug, Default)]
pub struct AntigravityParser;

fn open_ro(path: &Path) -> Result<Connection, HistoryError> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|err| HistoryError::Storage(format!("open {}: {err}", path.display())))?;
    connection
        .busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|err| HistoryError::Storage(format!("busy timeout: {err}")))?;
    Ok(connection)
}

/// 会话 id 必须是单层目录名。
fn safe_conv_id(conv_id: &str) -> bool {
    !conv_id.is_empty()
        && Path::new(conv_id).file_name().map(|name| name.to_str()) == Some(Some(conv_id))
        && !conv_id.contains("..")
        && !conv_id.contains('/')
        && !conv_id.contains('\\')
}

/// `brain/<id>/.system_generated/logs/transcript.jsonl` 路径。
///
/// # Errors
/// 会话 id 不安全时返回 [`HistoryError::NotFound`]。
pub fn transcript_path(root: &Path, conv_id: &str) -> Result<PathBuf, HistoryError> {
    if !safe_conv_id(conv_id) {
        return Err(HistoryError::NotFound);
    }
    Ok(root
        .join("brain")
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl"))
}

/// 解析 Antigravity 的时间戳：RFC3339 与 `YYYY-MM-DD HH:MM:SS[.frac][Z07:00]`。
pub fn parse_antigravity_time(raw: &str) -> i64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let direct = parse_timestamp(&Value::String(trimmed.to_owned()));
    if direct > 0 {
        return direct;
    }
    // 空格分隔的日期时间：换成 T 后按 RFC3339 解析；无时区时按 UTC。
    if let Some((date, rest)) = trimmed.split_once(' ') {
        let candidate = format!("{date}T{rest}");
        let parsed = parse_timestamp(&Value::String(candidate.clone()));
        if parsed > 0 {
            return parsed;
        }
        let has_zone = rest.ends_with('Z')
            || rest.ends_with('z')
            || rest.contains('+')
            || rest[1..].contains('-');
        if !has_zone {
            let utc = format!("{candidate}Z");
            return parse_timestamp(&Value::String(utc));
        }
    }
    0
}

/// 从 `workspace_uris` JSON 数组里取第一个可用的绝对路径。
pub fn parse_workspace_uri(raw_json: &str) -> String {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(uris) = serde_json::from_str::<Vec<String>>(trimmed) else {
        return String::new();
    };
    for uri in uris {
        let uri = uri.trim();
        if uri.is_empty() {
            continue;
        }
        if let Some(rest) = uri.strip_prefix("file://") {
            return percent_decode(rest);
        }
        if uri.starts_with('/') {
            return uri.to_owned();
        }
    }
    String::new()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push(high << 4 | low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 取用户提示：优先 `<USER_REQUEST>` 正文，否则先剔除元数据标签再清洗。
pub fn extract_user_prompt(content: &str) -> String {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let rest = &content[start + "<USER_REQUEST>".len()..];
        let inner = match rest.find("</USER_REQUEST>") {
            Some(end) => &rest[..end],
            None => rest,
        };
        return clean_user_prompt(inner);
    }
    let stripped = strip_meta_blocks(content);
    clean_user_prompt(&stripped)
}

/// 删除 `<ADDITIONAL_METADATA>…</ADDITIONAL_METADATA>` 与 `<USER_SETTINGS_CHANGE>…>`。
fn strip_meta_blocks(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = find_meta_open(rest) {
        out.push_str(&rest[..start.0]);
        let after_open = &rest[start.1..];
        match find_closing(after_open, start.2) {
            Some(close_end) => rest = &after_open[close_end..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// 找到最近的元数据开标签：返回（起点, 开标签之后的位置, 标签名）。
fn find_meta_open(content: &str) -> Option<(usize, usize, &'static str)> {
    let mut best: Option<(usize, usize, &'static str)> = None;
    for tag in ["ADDITIONAL_METADATA", "USER_SETTINGS_CHANGE"] {
        let open = format!("<{tag}>");
        if let Some(position) = content.find(&open) {
            let candidate = (position, position + open.len(), tag);
            if best.map(|current| candidate.0 < current.0).unwrap_or(true) {
                best = Some(candidate);
            }
        }
    }
    best
}

fn find_closing(content: &str, tag: &str) -> Option<usize> {
    let close = format!("</{tag}>");
    content.find(&close).map(|position| position + close.len())
}

/// 解析好的 transcript：消息与时间范围。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptParsed {
    /// 归一化消息。
    pub msgs: Vec<Message>,
    /// 首条用户提示的预览。
    pub title: String,
    /// 首条记录时间（Unix 毫秒）。
    pub created_ms: i64,
    /// 最后记录时间（Unix 毫秒）。
    pub updated_ms: i64,
}

fn step_index(record: &Value) -> Option<i64> {
    record.get("step_index").and_then(Value::as_i64)
}

fn record_str<'a>(record: &'a Value, key: &str) -> &'a str {
    record.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 按记录顺序跑状态机，产出消息。
fn build_parsed(records: &[Value]) -> TranscriptParsed {
    let mut parsed = TranscriptParsed::default();
    let mut seq = 0u64;
    let mut unpaired: Vec<String> = Vec::new();
    // 保存每个调用的当前状态（消息里持有的是状态副本，最后统一回写）。
    let mut statuses: HashMap<String, ToolCallStatus> = HashMap::new();

    for (record_index, record) in records.iter().enumerate() {
        let ts = parse_antigravity_time(record_str(record, "created_at"));
        if ts > 0 {
            if parsed.created_ms == 0 {
                parsed.created_ms = ts;
            }
            if ts > parsed.updated_ms {
                parsed.updated_ms = ts;
            }
        }
        let step = step_index(record).unwrap_or(record_index as i64);
        let msg_id = format!("step-{step}");
        let kind = record_str(record, "type");
        let source = record_str(record, "source");
        let thinking = record_str(record, "thinking");
        let content = record_str(record, "content");
        let tool_calls = record
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if kind == "USER_INPUT" || source == "USER_EXPLICIT" {
            finalize_pending(&mut statuses, &mut unpaired);
            let text = extract_user_prompt(content);
            if text.is_empty() {
                continue;
            }
            if parsed.title.is_empty() {
                parsed.title = preview(&text);
            }
            seq += 1;
            parsed.msgs.push(Message {
                seq,
                id: msg_id,
                role: Role::User,
                parts: vec![Part::Text(TextPart { text })],
                created_unix_ms: ts,
                ..Default::default()
            });
        } else if kind == "PLANNER_RESPONSE"
            || (source == "MODEL" && (!thinking.is_empty() || !tool_calls.is_empty()))
        {
            finalize_pending(&mut statuses, &mut unpaired);
            let mut parts: Vec<Part> = Vec::new();
            let trimmed_thinking = thinking.trim();
            if !trimmed_thinking.is_empty() {
                parts.push(Part::Thinking(ThinkingPart {
                    text: trimmed_thinking.to_owned(),
                }));
            }
            let trimmed_content = content.trim();
            if !trimmed_content.is_empty() {
                parts.push(Part::Text(TextPart {
                    text: trimmed_content.to_owned(),
                }));
            }
            for (index, call) in tool_calls.iter().enumerate() {
                let call_id = format!("{msg_id}-tc-{index}");
                unpaired.push(call_id.clone());
                // PLANNER_RESPONSE 常在发出工具调用时就把 status 写成 DONE：先记 RUNNING，
                // 等配对的 GENERIC 结果或下一步再收尾。
                statuses.insert(call_id.clone(), ToolCallStatus::Running);
                parts.push(Part::ToolCall(ToolCallPart {
                    call_id,
                    name: record_str(call, "name").to_owned(),
                    input_json: json_string(call.get("args")),
                    status: ToolCallStatus::Running,
                }));
            }
            if parts.is_empty() {
                continue;
            }
            seq += 1;
            parsed.msgs.push(Message {
                seq,
                id: msg_id,
                role: Role::Assistant,
                parts,
                created_unix_ms: ts,
                model: record_str(record, "model").to_owned(),
                ..Default::default()
            });
        } else if source == "MODEL" && kind == "GENERIC" {
            let call_id = if unpaired.is_empty() {
                String::new()
            } else {
                unpaired.remove(0)
            };
            let status = record_str(record, "status");
            let is_error = record.get("error").is_some_and(|value| !value.is_null())
                || status.eq_ignore_ascii_case("ERROR")
                || status.eq_ignore_ascii_case("FAILED");
            let is_running = !is_error
                && (status.eq_ignore_ascii_case("RUNNING")
                    || status.eq_ignore_ascii_case("PENDING"));
            if let Some(entry) = statuses.get_mut(&call_id) {
                if is_error {
                    *entry = ToolCallStatus::Failed;
                } else if is_running {
                    // 后台命令的 GENERIC 不会重写本步：保留 pending，等下一步收尾。
                    *entry = ToolCallStatus::Running;
                } else {
                    *entry = ToolCallStatus::Completed;
                }
            }
            let mut output = content.trim().to_owned();
            if is_error {
                let error_text = json_string(record.get("error"));
                if output.is_empty() {
                    output = error_text;
                } else if !error_text.is_empty() {
                    output.push('\n');
                    output.push_str(&error_text);
                }
            }
            if output.is_empty() {
                continue;
            }
            let (output, truncated) = truncate_output(&output);
            seq += 1;
            parsed.msgs.push(Message {
                seq,
                id: msg_id,
                role: Role::Tool,
                parts: vec![Part::ToolResult(ToolResultPart {
                    call_id,
                    output,
                    is_error,
                    truncated,
                })],
                created_unix_ms: ts,
                ..Default::default()
            });
        } else if kind == "SYSTEM_MESSAGE" {
            // 后台任务完成通知只在前台调用都配对后出现：此时收尾剩余调用。
            if unpaired.is_empty() && !statuses.is_empty() {
                finalize_pending(&mut statuses, &mut unpaired);
            }
        }
    }
    sync_tool_statuses(&mut parsed.msgs, &statuses);
    parsed
}

/// 把调用状态回写到消息里（消息持有的是创建时的副本）。
fn sync_tool_statuses(messages: &mut [Message], statuses: &HashMap<String, ToolCallStatus>) {
    for message in messages.iter_mut() {
        for part in &mut message.parts {
            if let Part::ToolCall(call) = part
                && let Some(status) = statuses.get(&call.call_id)
            {
                call.status = *status;
            }
        }
    }
}

/// 收尾：仍在 RUNNING/PENDING 的调用改为 COMPLETED，并清空待配对队列。
fn finalize_pending(statuses: &mut HashMap<String, ToolCallStatus>, unpaired: &mut Vec<String>) {
    for status in statuses.values_mut() {
        if matches!(status, ToolCallStatus::Running | ToolCallStatus::Pending) {
            *status = ToolCallStatus::Completed;
        }
    }
    unpaired.clear();
}

/// 解析 transcript，同一 `step_index` 的后续快照原位替换。
///
/// # Errors
/// 文件读取失败时返回 `Io` 错误。
pub fn parse_antigravity_transcript(path: &Path) -> Result<TranscriptParsed, HistoryError> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut records: Vec<Value> = Vec::new();
    let mut positions: HashMap<i64, usize> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(index) = step_index(&record) {
            if let Some(position) = positions.get(&index).copied() {
                records[position] = record;
                continue;
            }
            positions.insert(index, records.len());
        }
        records.push(record);
    }
    let mut parsed = build_parsed(&records);
    if parsed.updated_ms == 0
        && let Ok(meta) = std::fs::metadata(path)
        && let Ok(modified) = meta.modified()
        && let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        parsed.updated_ms = i64::try_from(elapsed.as_millis()).unwrap_or(0);
    }
    Ok(parsed)
}

/// transcript 的增量状态：累积记录（同 step_index 原位替换），快照时重跑状态机。
#[derive(Clone, Debug, Default)]
pub struct AntigravityState {
    records: Vec<Value>,
    positions: HashMap<i64, usize>,
}

impl AntigravityState {
    /// 记录条数（供诊断与测试）。
    pub fn records(&self) -> usize {
        self.records.len()
    }
}

impl IncrementalState for AntigravityState {
    fn prepare_append(&mut self) {}

    fn consume(&mut self, line: &str) -> Result<(), HistoryError> {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return Ok(());
        };
        if let Some(index) = step_index(&record) {
            if let Some(position) = self.positions.get(&index).copied() {
                self.records[position] = record;
                return Ok(());
            }
            self.positions.insert(index, self.records.len());
        }
        self.records.push(record);
        Ok(())
    }

    fn snapshot(&mut self) -> Vec<Message> {
        build_parsed(&self.records).msgs
    }
}

/// 一行 `conversation_summaries`。
#[derive(Clone, Debug, Default)]
struct SummaryRow {
    id: String,
    title: String,
    preview: String,
    step_count: i64,
    updated_ms: i64,
    cwd: String,
    parent_id: String,
}

fn summaries_db(root: &Path) -> PathBuf {
    root.join("conversation_summaries.db")
}

fn query_summaries(root: &Path) -> Result<Option<Vec<SummaryRow>>, HistoryError> {
    let db_path = summaries_db(root);
    if !db_path.exists() {
        return Ok(None);
    }
    let connection = open_ro(&db_path)?;
    let mut statement = connection
        .prepare(
            "SELECT conversation_id,
                    COALESCE(title, ''),
                    COALESCE(preview, ''),
                    COALESCE(step_count, 0),
                    COALESCE(last_modified_time, ''),
                    COALESCE(workspace_uris, ''),
                    COALESCE(parent_conversation_id, '')
             FROM conversation_summaries
             ORDER BY last_modified_time DESC",
        )
        .map_err(|err| HistoryError::Storage(format!("prepare summaries: {err}")))?;
    let mut rows = statement
        .query([])
        .map_err(|err| HistoryError::Storage(format!("query summaries: {err}")))?;
    let mut out = Vec::new();
    loop {
        let row = rows
            .next()
            .map_err(|err| HistoryError::Storage(format!("read summaries: {err}")))?;
        let Some(row) = row else {
            break;
        };
        let id: String = row
            .get(0)
            .map_err(|err| HistoryError::Storage(format!("id: {err}")))?;
        let title: String = row
            .get(1)
            .map_err(|err| HistoryError::Storage(format!("title: {err}")))?;
        let preview_text: String = row
            .get(2)
            .map_err(|err| HistoryError::Storage(format!("preview: {err}")))?;
        let step_count: i64 = row
            .get(3)
            .map_err(|err| HistoryError::Storage(format!("step_count: {err}")))?;
        let modified: String = row
            .get(4)
            .map_err(|err| HistoryError::Storage(format!("last_modified_time: {err}")))?;
        let uris: String = row
            .get(5)
            .map_err(|err| HistoryError::Storage(format!("workspace_uris: {err}")))?;
        let parent_id: String = row
            .get(6)
            .map_err(|err| HistoryError::Storage(format!("parent: {err}")))?;
        out.push(SummaryRow {
            id,
            title,
            preview: preview_text,
            step_count,
            updated_ms: parse_antigravity_time(&modified),
            cwd: parse_workspace_uri(&uris),
            parent_id,
        });
    }
    Ok(Some(out))
}

fn query_workspace_uri(root: &Path, conv_id: &str) -> String {
    let db_path = summaries_db(root);
    if !db_path.exists() {
        return String::new();
    }
    let Ok(connection) = open_ro(&db_path) else {
        return String::new();
    };
    let mut statement = match connection.prepare(
        "SELECT COALESCE(workspace_uris, '') FROM conversation_summaries
         WHERE conversation_id = ?1 LIMIT 1",
    ) {
        Ok(statement) => statement,
        Err(_) => return String::new(),
    };
    let mut rows = match statement.query(params![conv_id]) {
        Ok(rows) => rows,
        Err(_) => return String::new(),
    };
    let Ok(Some(row)) = rows.next() else {
        return String::new();
    };
    let uris: String = row.get(0).unwrap_or_default();
    parse_workspace_uri(&uris)
}

impl Parser for AntigravityParser {
    fn provider(&self) -> &'static str {
        "antigravity"
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        if !cfg.root.is_empty() {
            return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
        }
        let appdata = env_or(cfg, "ANTIGRAVITY_APPDATA_DIR");
        if !appdata.is_empty() {
            return vec![PathBuf::from(expand_home(&appdata, &cfg.home))];
        }
        vec![PathBuf::from(expand_home(
            "~/.gemini/antigravity-cli",
            &cfg.home,
        ))]
    }

    fn list(&self, root: &Path, _cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        if let Some(summaries) = query_summaries(root)? {
            for summary in summaries {
                if !summary.parent_id.trim().is_empty() {
                    continue;
                }
                let Ok(path) = transcript_path(root, &summary.id) else {
                    continue;
                };
                match std::fs::metadata(&path) {
                    Ok(meta) if !meta.is_dir() => {}
                    _ => continue,
                }
                let title = if summary.title.trim().is_empty() {
                    preview(&summary.preview)
                } else {
                    summary.title.trim().to_owned()
                };
                entries.push(HistoryEntry {
                    conversation: Some(Box::new(Conversation {
                        id: summary.id,
                        provider: "antigravity".to_owned(),
                        resumable: true,
                    })),
                    tool: "antigravity".to_owned(),
                    cwd: summary.cwd,
                    title,
                    created_unix_ms: summary.updated_ms,
                    updated_unix_ms: summary.updated_ms,
                    message_count: u32::try_from(summary.step_count.max(0)).unwrap_or(0),
                    preview: preview(&summary.preview),
                    ..Default::default()
                });
            }
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_unix_ms));
            return Ok(entries);
        }

        // 没有 summaries.db 的轻量样本：退回扫 brain 目录。
        let brain = root.join("brain");
        let Ok(dirs) = std::fs::read_dir(&brain) else {
            return Ok(Vec::new());
        };
        for entry in dirs.flatten() {
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let conv_id = entry.file_name().to_string_lossy().into_owned();
            let Ok(path) = transcript_path(root, &conv_id) else {
                continue;
            };
            let Ok(parsed) = parse_antigravity_transcript(&path) else {
                continue;
            };
            if parsed.msgs.is_empty() {
                continue;
            }
            let title = if parsed.title.is_empty() {
                last_preview(&parsed.msgs)
            } else {
                parsed.title.clone()
            };
            entries.push(HistoryEntry {
                conversation: Some(Box::new(Conversation {
                    id: conv_id,
                    provider: "antigravity".to_owned(),
                    resumable: true,
                })),
                tool: "antigravity".to_owned(),
                cwd: String::new(),
                title,
                created_unix_ms: parsed.created_ms,
                updated_unix_ms: parsed.updated_ms,
                message_count: u32::try_from(parsed.msgs.len()).unwrap_or(u32::MAX),
                preview: last_preview(&parsed.msgs),
                ..Default::default()
            });
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_unix_ms));
        Ok(entries)
    }

    fn find(
        &self,
        root: &Path,
        conv_id: &str,
        _cache: &SummaryCache,
    ) -> Result<Handle, HistoryError> {
        let path = transcript_path(root, conv_id)?;
        match std::fs::metadata(&path) {
            Ok(meta) if !meta.is_dir() => {}
            _ => return Err(HistoryError::NotFound),
        }
        Ok(Handle {
            provider: "antigravity".to_owned(),
            conversation_id: conv_id.to_owned(),
            path,
            cwd: query_workspace_uri(root, conv_id),
            resumable: true,
        })
    }

    fn messages(
        &self,
        handle: &Handle,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
        cache: &TranscriptCache,
    ) -> Result<(Vec<Message>, bool), HistoryError> {
        let messages = cache.messages("antigravity", &handle.path, || {
            Box::new(AntigravityState::default())
        })?;
        Ok(paginate(&messages, after_seq, before_seq, limit))
    }

    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError> {
        let path = handle.path.clone();
        let cache = std::sync::Arc::new(TranscriptCache::new());
        Ok(crate::history::watch::watch_messages(
            move || {
                cache.messages("antigravity", &path, || {
                    Box::new(AntigravityState::default())
                })
            },
            poll,
        ))
    }
}
