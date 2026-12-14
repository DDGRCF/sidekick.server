//! Grok Build 会话解析（对照基线 `internal/history/grok.go` 与
//! `grok_incremental.go`）。
//!
//! 存储布局与其它 Provider 不同：`<root>/<urlencoded-cwd>/<session_id>/`
//! 目录下有 `chat_history.jsonl` 与可选的 `summary.json`。列表优先用
//! `summary.json`（标题、消息数、时间戳），缺失字段再回落到聊天记录。
//! reasoning 行的内容不会立刻落成消息，而是等到下一条 user/assistant/
//! tool_result 到来时合并，只有文件末尾的孤立 reasoning 才单独成条。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::{
    Conversation, HistoryEntry, Message, Part, Role, TextPart, ThinkingPart, ToolCallPart,
    ToolCallStatus, ToolResultPart,
};
use crate::history::incremental::{IncrementalState, TranscriptCache};
use crate::history::tool_status::reconcile_tool_call_statuses;
use crate::history::{
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, clean_user_prompt, env_or, expand_home,
    json_string, last_preview, paginate, parse_timestamp, preview, truncate_output,
};

/// Grok Build 解析器。
#[derive(Clone, Copy, Debug, Default)]
pub struct GrokParser;

/// 逐行消费状态（`chat_history.jsonl`）。
#[derive(Clone, Debug, Default)]
pub struct GrokState {
    /// 已产出的消息。
    pub msgs: Vec<Message>,
    /// 已分配的最大序号。
    pub seq: u64,
    /// 尚未合并的 reasoning 文本。
    pub pending_thinking: Vec<String>,
    /// 最近一次 assistant 行的模型 id。
    pub last_model: String,
    /// 缺省时间戳（文件修改时间，Unix 毫秒）。
    pub default_ts_ms: i64,
}

impl GrokState {
    /// 消费一行聊天记录（坏行忽略）。
    pub fn consume(&mut self, line: &str) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return;
        };
        self.consume_row(&row);
    }

    /// 消费一行已解析的记录。
    pub fn consume_row(&mut self, row: &Value) {
        let mut ts = parse_timestamp(row.get("timestamp").unwrap_or(&Value::Null));
        if ts == 0 {
            ts = parse_timestamp(row.get("created_at").unwrap_or(&Value::Null));
        }
        if ts == 0 {
            ts = self.default_ts_ms;
        }
        match row.get("type").and_then(Value::as_str).unwrap_or("") {
            "system" => {}
            "reasoning" => {
                let blocks: Vec<String> = row
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("text").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if !blocks.is_empty() {
                    self.pending_thinking.push(blocks.join("\n"));
                }
            }
            "user" => {
                if row
                    .get("synthetic_reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|reason| !reason.is_empty())
                {
                    return;
                }
                let Some(text) =
                    extract_grok_user_prompt(&flatten_grok_content(row.get("content")))
                else {
                    return;
                };
                self.flush_orphan_thinking(ts);
                self.seq += 1;
                self.msgs.push(Message {
                    seq: self.seq,
                    role: Role::User,
                    parts: vec![Part::Text(TextPart { text })],
                    created_unix_ms: ts,
                    ..Default::default()
                });
            }
            "assistant" => {
                if let Some(model) = row.get("model_id").and_then(Value::as_str)
                    && !model.is_empty()
                {
                    self.last_model = model.to_owned();
                }
                let mut parts = Vec::new();
                if let Some(joined) = self.take_thinking() {
                    parts.push(Part::Thinking(ThinkingPart { text: joined }));
                }
                let text = flatten_grok_content(row.get("content"));
                if !text.trim().is_empty() {
                    parts.push(Part::Text(TextPart {
                        text: text.trim().to_owned(),
                    }));
                }
                if let Some(calls) = row.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                        if id.is_empty() && name.is_empty() {
                            continue;
                        }
                        let mut input = json_string(call.get("arguments"));
                        if input.trim().is_empty() {
                            input = "{}".to_owned();
                        }
                        parts.push(Part::ToolCall(ToolCallPart {
                            call_id: id.to_owned(),
                            name: name.to_owned(),
                            input_json: input,
                            status: ToolCallStatus::Completed,
                        }));
                    }
                }
                if parts.is_empty() {
                    return;
                }
                self.seq += 1;
                self.msgs.push(Message {
                    seq: self.seq,
                    role: Role::Assistant,
                    parts,
                    created_unix_ms: ts,
                    model: row
                        .get("model_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    ..Default::default()
                });
            }
            "tool_result" => {
                self.flush_orphan_thinking(ts);
                let raw_output = flatten_grok_content(row.get("content"));
                let call_id = row
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if call_id.is_empty() && raw_output.trim().is_empty() {
                    return;
                }
                let (output, truncated) = truncate_output(&raw_output);
                self.seq += 1;
                self.msgs.push(Message {
                    seq: self.seq,
                    role: Role::Tool,
                    parts: vec![Part::ToolResult(ToolResultPart {
                        call_id: call_id.to_owned(),
                        output,
                        is_error: row
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        truncated,
                    })],
                    created_unix_ms: ts,
                    ..Default::default()
                });
            }
            _ => {}
        }
    }

    /// 取出并清空待合并的 reasoning 文本（拼接后为空则返回 None）。
    fn take_thinking(&mut self) -> Option<String> {
        if self.pending_thinking.is_empty() {
            return None;
        }
        let joined = self.pending_thinking.join("\n").trim().to_owned();
        self.pending_thinking.clear();
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    /// 把孤立 reasoning 落成一条 assistant 思考消息。
    fn flush_orphan_thinking(&mut self, ts: i64) {
        if let Some(text) = self.take_thinking() {
            self.seq += 1;
            self.msgs.push(Message {
                seq: self.seq,
                role: Role::Assistant,
                parts: vec![Part::Thinking(ThinkingPart { text })],
                created_unix_ms: ts,
                model: self.last_model.clone(),
                ..Default::default()
            });
        }
    }
}

/// 把 Grok 的 content 展平成字符串：字符串、`[{type,text}]`、`{text}` 或原样 JSON。
fn flatten_grok_content(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => match map.get("text").and_then(Value::as_str) {
            Some(text) if !text.is_empty() => text.to_owned(),
            _ => serde_json::to_string(&Value::Object(map.clone())).unwrap_or_default(),
        },
        Some(other) => serde_json::to_string(other)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    }
}

/// 从用户行里取真实提问：优先 `<user_query>` 正文，纯元数据返回 None。
fn extract_grok_user_prompt(raw: &str) -> Option<String> {
    if let Some(start) = raw.find("<user_query>") {
        let rest = &raw[start + "<user_query>".len()..];
        let inner = match rest.find("</user_query>") {
            Some(end) => &rest[..end],
            None => rest,
        };
        let cleaned = clean_user_prompt(inner);
        return if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        };
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<user_info>")
        || trimmed.starts_with("<system-reminder>")
    {
        return None;
    }
    let cleaned = clean_user_prompt(raw);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// 解析 `chat_history.jsonl`；文件不存在时返回空列表。
///
/// # Errors
/// 文件读取失败时返回 `Io` 错误。
pub fn parse_grok_chat_history(
    path: &Path,
    default_ts_ms: i64,
) -> Result<Vec<Message>, HistoryError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(HistoryError::Io(err)),
    };
    let mut default_ts_ms = default_ts_ms;
    if default_ts_ms == 0
        && let Ok(meta) = std::fs::metadata(path)
        && let Ok(modified) = meta.modified()
        && let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        default_ts_ms = i64::try_from(elapsed.as_millis()).unwrap_or(0);
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut state = GrokState {
        default_ts_ms,
        ..Default::default()
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        state.consume(line);
    }
    state.flush_orphan_thinking(default_ts_ms);
    reconcile_tool_call_statuses(&mut state.msgs);
    Ok(state.msgs)
}

/// 会话 id 必须是单层目录名：不能有空值、`.`/`..`、路径分隔符或空白。
fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id
            .chars()
            .any(|ch| matches!(ch, '/' | '\\' | ' ' | '\t' | '\r' | '\n'))
}

/// 目录名是 URL 编码的 cwd；解码失败或不绝对时返回空串。
fn decode_grok_cwd_dir(name: &str) -> String {
    let decoded = percent_decode(name);
    if decoded.starts_with('/') {
        decoded
    } else {
        String::new()
    }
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

/// 从 `summary.json` 与聊天记录生成列表条目。
fn parse_grok_summary(
    session_dir: &Path,
    fallback_id: &str,
    fallback_cwd: &str,
    cache: &SummaryCache,
) -> Option<(HistoryEntry, String, String)> {
    let chat_path = session_dir.join("chat_history.jsonl");
    let chat_meta = std::fs::metadata(&chat_path).ok()?;
    if chat_meta.is_dir() || chat_meta.len() == 0 {
        return None;
    }
    let summary_path = session_dir.join("summary.json");
    let summary_meta = std::fs::metadata(&summary_path).ok();
    let mut cache_size = i64::try_from(chat_meta.len()).unwrap_or(i64::MAX);
    let mut cache_mod = mtime_nanos(&chat_meta);
    if let Some(meta) = &summary_meta {
        cache_size += i64::try_from(meta.len()).unwrap_or(0);
        cache_mod = cache_mod.max(mtime_nanos(meta));
    }
    let key = format!("grok\u{0}{}", chat_path.display());
    if let Some(cached) = cache.get(&key, cache_size, cache_mod) {
        return cached
            .entry
            .clone()
            .map(|entry| (entry, cached.id, cached.cwd));
    }

    let mut id = fallback_id.to_owned();
    let mut cwd = fallback_cwd.to_owned();
    let mut title = String::new();
    let mut preview_text = String::new();
    let mut created_ms = 0i64;
    let mut updated_ms = 0i64;
    let mut message_count = 0u32;

    if let Ok(raw) = std::fs::read(&summary_path)
        && let Ok(doc) = serde_json::from_slice::<Value>(&raw)
    {
        if let Some(info) = doc.get("info") {
            if let Some(doc_id) = info.get("id").and_then(Value::as_str)
                && !doc_id.is_empty()
            {
                id = doc_id.to_owned();
            }
            if let Some(doc_cwd) = info.get("cwd").and_then(Value::as_str)
                && !doc_cwd.is_empty()
            {
                cwd = doc_cwd.to_owned();
            }
        }
        title = preview(
            doc.get("generated_title")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let summary = preview(
            doc.get("session_summary")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if title.is_empty() {
            title = summary.clone();
        }
        preview_text = summary;
        created_ms = parse_timestamp(doc.get("created_at").unwrap_or(&Value::Null));
        updated_ms = parse_timestamp(doc.get("last_active_at").unwrap_or(&Value::Null));
        let updated_at = parse_timestamp(doc.get("updated_at").unwrap_or(&Value::Null));
        if updated_at > updated_ms {
            updated_ms = updated_at;
        }
        message_count = doc
            .get("num_chat_messages")
            .and_then(Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
            .unwrap_or(0);
    }

    if updated_ms == 0 {
        updated_ms = i64::try_from(
            chat_meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
        .unwrap_or(0);
    }
    if created_ms == 0 {
        created_ms = updated_ms;
    }

    if (title.is_empty() || preview_text.is_empty() || message_count == 0)
        && let Ok(msgs) = parse_grok_chat_history(&chat_path, created_ms)
        && !msgs.is_empty()
    {
        if message_count == 0 {
            message_count = u32::try_from(msgs.len()).unwrap_or(u32::MAX);
        }
        if title.is_empty() {
            'outer: for message in &msgs {
                if message.role != Role::User {
                    continue;
                }
                for part in &message.parts {
                    if let Part::Text(text) = part
                        && !text.text.trim().is_empty()
                    {
                        title = preview(&text.text);
                        break 'outer;
                    }
                }
            }
        }
        if preview_text.is_empty() {
            preview_text = last_preview(&msgs);
        }
    }

    if id.is_empty() {
        return None;
    }
    if title.is_empty() {
        title = "Grok session".to_owned();
    }
    let entry = HistoryEntry {
        conversation: Some(Box::new(Conversation {
            id: id.clone(),
            provider: "grok".to_owned(),
            resumable: true,
        })),
        tool: "grok".to_owned(),
        cwd: cwd.clone(),
        title,
        created_unix_ms: created_ms,
        updated_unix_ms: updated_ms,
        message_count,
        preview: preview_text,
        ..Default::default()
    };
    cache.put(key, cache_size, cache_mod, &id, &cwd, Some(entry.clone()));
    Some((entry, id, cwd))
}

fn mtime_nanos(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

impl Parser for GrokParser {
    fn provider(&self) -> &'static str {
        "grok"
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        if !cfg.root.is_empty() {
            return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
        }
        let mut home = expand_home("~/.grok", &cfg.home);
        let configured = env_or(cfg, "GROK_HOME");
        if !configured.is_empty() {
            home = expand_home(&configured, &cfg.home);
        }
        vec![Path::new(&home).join("sessions")]
    }

    fn list(&self, root: &Path, cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        let Ok(cwd_dirs) = std::fs::read_dir(root) else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for cwd_entry in cwd_dirs.flatten() {
            if !cwd_entry
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let fallback_cwd = decode_grok_cwd_dir(&cwd_entry.file_name().to_string_lossy());
            let Ok(session_dirs) = std::fs::read_dir(cwd_entry.path()) else {
                continue;
            };
            for session_entry in session_dirs.flatten() {
                if !session_entry
                    .file_type()
                    .map(|kind| kind.is_dir())
                    .unwrap_or(false)
                {
                    continue;
                }
                let name = session_entry.file_name().to_string_lossy().into_owned();
                if !is_safe_session_id(&name) {
                    continue;
                }
                if let Some((entry, _, _)) =
                    parse_grok_summary(&session_entry.path(), &name, &fallback_cwd, cache)
                {
                    entries.push(entry);
                }
            }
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
        if !is_safe_session_id(conv_id) {
            return Err(HistoryError::NotFound);
        }
        let cwd_dirs = std::fs::read_dir(root).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                HistoryError::NotFound
            } else {
                HistoryError::Io(err)
            }
        })?;
        for cwd_entry in cwd_dirs.flatten() {
            if !cwd_entry
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let session_dir = cwd_entry.path().join(conv_id);
            let Ok(meta) = std::fs::metadata(&session_dir) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let chat_path = session_dir.join("chat_history.jsonl");
            let summary_path = session_dir.join("summary.json");
            if !chat_path.exists() && !summary_path.exists() {
                continue;
            }
            let mut cwd = decode_grok_cwd_dir(&cwd_entry.file_name().to_string_lossy());
            if let Ok(raw) = std::fs::read(&summary_path)
                && let Ok(doc) = serde_json::from_slice::<Value>(&raw)
                && let Some(doc_cwd) = doc
                    .get("info")
                    .and_then(|info| info.get("cwd"))
                    .and_then(Value::as_str)
                && !doc_cwd.is_empty()
            {
                cwd = doc_cwd.to_owned();
            }
            return Ok(Handle {
                provider: "grok".to_owned(),
                conversation_id: conv_id.to_owned(),
                path: chat_path,
                cwd,
                resumable: true,
            });
        }
        Err(HistoryError::NotFound)
    }

    fn messages(
        &self,
        handle: &Handle,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
        cache: &TranscriptCache,
    ) -> Result<(Vec<Message>, bool), HistoryError> {
        let default_ts = grok_mtime_ms(&handle.path);
        let messages = cache.messages("grok", &handle.path, move || {
            Box::new(GrokState {
                default_ts_ms: default_ts,
                ..Default::default()
            })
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
                let default_ts = grok_mtime_ms(&path);
                cache.messages("grok", &path, move || {
                    Box::new(GrokState {
                        default_ts_ms: default_ts,
                        ..Default::default()
                    })
                })
            },
            poll,
        ))
    }
}

fn grok_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

impl IncrementalState for GrokState {
    fn prepare_append(&mut self) {}

    fn consume(&mut self, line: &str) -> Result<(), HistoryError> {
        GrokState::consume(self, line);
        Ok(())
    }

    fn snapshot(&mut self) -> Vec<Message> {
        let mut messages = self.msgs.clone();
        reconcile_tool_call_statuses(&mut messages);
        messages
    }
}
