//! Claude Code JSONL 解析（对照基线 `internal/history/claude.go`）。
//!
//! 与 Codex 的差别：tool_result 块在 Claude 里挂在 `role="user"` 记录上，
//! 只含 tool_result 的记录要归为 `ROLE_TOOL`，否则多步助手回合会被拆开、
//! 工具调用无法与结果配对。标题依次取自手动命名、自动标题、摘要和首条有效请求。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::{
    Conversation, HistoryEntry, Message, Part, Role, TextPart, ThinkingPart, ToolCallPart,
    ToolCallStatus, ToolResultPart,
};
use crate::history::incremental::{IncrementalState, TranscriptCache};
use crate::history::jsonl::{
    FileMeta, collect_recent_jsonl, read_head_and_tail, read_header_lines,
};
use crate::history::media::build_data_media_part;
use crate::history::tool_status::reconcile_tool_call_statuses;
use crate::history::{
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, clean_user_prompt, expand_home,
    flatten_tool_result, json_string, last_preview, parse_timestamp, truncate_output,
};

const FULL_PARSE_LIMIT: i64 = 256 * 1024;
const SUMMARY_HEAD_BYTES: i64 = 128 * 1024;
const SUMMARY_TAIL_BYTES: i64 = 96 * 1024;
const LIST_MAX_SCAN_FILES: usize = 250;
const HEADER_BYTES: i64 = 32 * 1024;
const HEADER_LINES: usize = 12;

/// Claude Code 解析器。
#[derive(Clone, Copy, Debug, Default)]
pub struct ClaudeParser;

/// 一次性解析结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeParsed {
    /// 会话 id（`sessionId` 或 `session_id`）。
    pub id: String,
    /// 会话工作目录（首条带 `cwd` 的记录）。
    pub cwd: String,
    /// 用于会话列表的原生标题或首条有效请求。
    pub title: String,
    /// 首条事件时间（Unix 毫秒）。
    pub created_ms: i64,
    /// 最后事件时间（Unix 毫秒）。
    pub updated_ms: i64,
    /// 归一化消息。
    pub msgs: Vec<Message>,
}

/// 逐行状态（供后续增量解析复用）。
#[derive(Clone, Debug, Default)]
pub struct ClaudeState {
    /// 累计结果。
    pub parsed: ClaudeParsed,
    /// 已分配的最大序号。
    pub seq: u64,
    title_priority: u8,
}

fn read_title(raw: &Value, title: &mut String, priority: &mut u8) {
    let (field, rank) = match raw["type"].as_str() {
        Some("custom-title") => ("customTitle", 3),
        Some("ai-title") => ("aiTitle", 2),
        Some("summary") => ("summary", 1),
        _ => return,
    };
    if rank >= *priority
        && let Some(value) = raw[field].as_str()
    {
        let name = super::preview(value);
        if !name.is_empty() {
            *title = name;
            *priority = rank;
        }
    }
}

impl ClaudeState {
    /// 消费一行 JSONL（坏行忽略，与基线一致）。
    pub fn consume(&mut self, line: &str) {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if self.parsed.id.is_empty() {
            if let Some(id) = raw.get("sessionId").and_then(Value::as_str)
                && !id.is_empty()
            {
                self.parsed.id = id.to_owned();
            } else if let Some(id) = raw.get("session_id").and_then(Value::as_str)
                && !id.is_empty()
            {
                self.parsed.id = id.to_owned();
            }
        }
        if self.parsed.cwd.is_empty()
            && let Some(cwd) = raw.get("cwd").and_then(Value::as_str)
            && !cwd.is_empty()
        {
            self.parsed.cwd = cwd.to_owned();
        }
        let ts = parse_timestamp(raw.get("timestamp").unwrap_or(&Value::Null));
        if ts > 0 {
            if self.parsed.created_ms == 0 {
                self.parsed.created_ms = ts;
            }
            if ts > self.parsed.updated_ms {
                self.parsed.updated_ms = ts;
            }
        }

        let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "summary" | "ai-title" | "custom-title" => {
                read_title(&raw, &mut self.parsed.title, &mut self.title_priority);
            }
            "user" | "assistant" => {
                let message = raw.get("message").unwrap_or(&Value::Null);
                if message.is_null()
                    || raw.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
                    || raw
                        .get("isSidechain")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    return;
                }
                let assistant = event_type == "assistant"
                    || message.get("role").and_then(Value::as_str) == Some("assistant");
                let mut parts = parse_claude_parts(message.get("content"));
                let role = if assistant {
                    Role::Assistant
                } else {
                    classify_claude_user_record(&mut parts)
                };
                if parts.is_empty() {
                    return;
                }
                self.seq += 1;
                self.parsed.msgs.push(Message {
                    seq: self.seq,
                    id: raw
                        .get("uuid")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    role,
                    parts,
                    created_unix_ms: ts,
                    model: message
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    ..Default::default()
                });
            }
            _ => {}
        }
    }
}

/// 只含 tool_result 的 user 记录归为 TOOL，其余保留 USER 并清洗注入信封。
fn classify_claude_user_record(parts: &mut Vec<Part>) -> Role {
    let mut has_tool_result = false;
    let mut has_non_tool = false;
    let mut cleaned: Vec<Part> = Vec::with_capacity(parts.len());
    for part in parts.drain(..) {
        match part {
            Part::ToolResult(result) => {
                has_tool_result = true;
                cleaned.push(Part::ToolResult(result));
            }
            Part::Text(text) => {
                let body = clean_user_prompt(&text.text);
                if body.is_empty() {
                    continue;
                }
                has_non_tool = true;
                cleaned.push(Part::Text(TextPart { text: body }));
            }
            other => {
                has_non_tool = true;
                cleaned.push(other);
            }
        }
    }
    *parts = cleaned;
    if has_tool_result && !has_non_tool {
        Role::Tool
    } else {
        Role::User
    }
}

/// 解析 `message.content`：字符串或内容块数组。
pub fn parse_claude_parts(content: Option<&Value>) -> Vec<Part> {
    let Some(content) = content else {
        return Vec::new();
    };
    if let Value::String(text) = content {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![Part::Text(TextPart { text: text.clone() })];
    }
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    parts.push(Part::Text(TextPart {
                        text: text.to_owned(),
                    }));
                }
            }
            "image" => {
                let source = block.get("source").unwrap_or(&Value::Null);
                if source.get("type").and_then(Value::as_str) == Some("base64")
                    && let Some(data) = source.get("data").and_then(Value::as_str)
                    && let Some(part) = build_data_media_part(
                        data,
                        source
                            .get("media_type")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        "",
                    )
                {
                    parts.push(part);
                }
            }
            "thinking" => {
                let text = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or_else(|| block.get("text").and_then(Value::as_str))
                    .unwrap_or("");
                if !text.is_empty() {
                    parts.push(Part::Thinking(ThinkingPart {
                        text: text.to_owned(),
                    }));
                }
            }
            "tool_use" => parts.push(Part::ToolCall(ToolCallPart {
                call_id: block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                name: block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                input_json: json_string(block.get("input")),
                status: ToolCallStatus::Completed,
            })),
            "tool_result" => {
                let (output, truncated) =
                    truncate_output(&flatten_tool_result(block.get("content")));
                parts.push(Part::ToolResult(ToolResultPart {
                    call_id: block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    output,
                    is_error: block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    truncated,
                }));
            }
            _ => {}
        }
    }
    parts
}

/// 整份解析一个 Claude JSONL。
///
/// # Errors
/// 文件读取失败时返回 `Io` 错误。
pub fn parse_claude_file(path: &Path) -> Result<ClaudeParsed, HistoryError> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut state = ClaudeState::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        state.consume(line);
    }
    let mut parsed = state.parsed;
    if parsed.id.is_empty()
        && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
    {
        parsed.id = stem.to_owned();
    }
    if parsed.title.is_empty() {
        'outer: for message in &parsed.msgs {
            if message.role != Role::User {
                continue;
            }
            for part in &message.parts {
                if let Part::Text(text) = part
                    && !text.text.trim().is_empty()
                {
                    parsed.title = super::request_title(&text.text);
                    if !parsed.title.is_empty() {
                        break 'outer;
                    }
                }
            }
        }
    }
    if parsed.updated_ms == 0
        && let Ok(meta) = std::fs::metadata(path)
        && let Ok(modified) = meta.modified()
        && let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        parsed.updated_ms = i64::try_from(elapsed.as_millis()).unwrap_or(0);
    }
    reconcile_tool_call_statuses(&mut parsed.msgs);
    Ok(parsed)
}

fn build_entry(
    id: &str,
    cwd: &str,
    title: &str,
    created_ms: i64,
    updated_ms: i64,
    message_count: u32,
    preview_text: String,
) -> HistoryEntry {
    HistoryEntry {
        conversation: Some(Box::new(Conversation {
            id: id.to_owned(),
            provider: "claude".to_owned(),
            resumable: true,
        })),
        tool: "claude".to_owned(),
        cwd: cwd.to_owned(),
        title: title.to_owned(),
        created_unix_ms: created_ms,
        updated_unix_ms: updated_ms,
        message_count,
        preview: preview_text,
        ..Default::default()
    }
}

/// 列表摘要：小文件整份解析（且必须至少有一条消息），大文件读头/尾片段。
fn parse_claude_summary(
    meta: &FileMeta,
    cache: &SummaryCache,
) -> Result<Option<(HistoryEntry, String, String)>, HistoryError> {
    let key = format!("claude-v2\u{0}{}", meta.path.display());
    if let Some(cached) = cache.get(&key, meta.size, meta.mod_nano) {
        return Ok(cached
            .entry
            .clone()
            .map(|entry| (entry, cached.id, cached.cwd)));
    }
    let mut entry = None;
    let mut id = String::new();
    let mut cwd = String::new();
    if meta.size <= FULL_PARSE_LIMIT {
        let parsed = parse_claude_file(&meta.path)?;
        id = parsed.id.clone();
        cwd = parsed.cwd.clone();
        if !parsed.id.is_empty() && !parsed.msgs.is_empty() {
            entry = Some(build_entry(
                &parsed.id,
                &parsed.cwd,
                &parsed.title,
                parsed.created_ms,
                parsed.updated_ms,
                parsed.msgs.len() as u32,
                last_preview(&parsed.msgs),
            ));
        }
    } else {
        let (head, tail) = read_head_and_tail(
            &meta.path,
            meta.size,
            SUMMARY_HEAD_BYTES,
            SUMMARY_TAIL_BYTES,
        )?;
        let mut title = String::new();
        let mut title_priority = 0;
        let mut created_ms = 0i64;
        let mut updated_ms = 0i64;
        let mut preview_msgs: Vec<Message> = Vec::new();
        let mut process = |lines: &[String], out: &mut Vec<Message>| {
            for line in lines {
                let Ok(raw) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if id.is_empty() {
                    if let Some(session) = raw.get("sessionId").and_then(Value::as_str)
                        && !session.is_empty()
                    {
                        id = session.to_owned();
                    } else if let Some(session) = raw.get("session_id").and_then(Value::as_str)
                        && !session.is_empty()
                    {
                        id = session.to_owned();
                    }
                }
                if cwd.is_empty()
                    && let Some(dir) = raw.get("cwd").and_then(Value::as_str)
                    && !dir.is_empty()
                {
                    cwd = dir.to_owned();
                }
                let ts = parse_timestamp(raw.get("timestamp").unwrap_or(&Value::Null));
                if ts > 0 {
                    if created_ms == 0 {
                        created_ms = ts;
                    }
                    if ts > updated_ms {
                        updated_ms = ts;
                    }
                }
                let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
                read_title(&raw, &mut title, &mut title_priority);
                if event_type != "user" && event_type != "assistant" {
                    continue;
                }
                let message = raw.get("message").unwrap_or(&Value::Null);
                if message.is_null() {
                    continue;
                }
                let assistant = event_type == "assistant"
                    || message.get("role").and_then(Value::as_str) == Some("assistant");
                let mut parts = parse_claude_parts(message.get("content"));
                let role = if assistant {
                    Role::Assistant
                } else {
                    // 大文件摘要按基线的简化分类：清洗用户文本，不重分类 TOOL。
                    let mut cleaned = Vec::with_capacity(parts.len());
                    for part in parts.drain(..) {
                        match part {
                            Part::Text(text) => {
                                let body = clean_user_prompt(&text.text);
                                if body.is_empty() {
                                    continue;
                                }
                                cleaned.push(Part::Text(TextPart { text: body }));
                            }
                            other => cleaned.push(other),
                        }
                    }
                    parts = cleaned;
                    Role::User
                };
                if parts.is_empty() {
                    continue;
                }
                if title.is_empty()
                    && role == Role::User
                    && let Some(Part::Text(text)) = parts.first()
                    && !text.text.is_empty()
                {
                    title = super::request_title(&text.text);
                }
                out.push(Message {
                    role,
                    parts,
                    ..Default::default()
                });
            }
        };
        process(&head, &mut preview_msgs);
        if !tail.is_empty() {
            preview_msgs.clear();
            process(&tail, &mut preview_msgs);
        }
        if id.is_empty() {
            id = meta
                .name
                .strip_suffix(".jsonl")
                .unwrap_or(&meta.name)
                .to_owned();
        }
        if updated_ms == 0 {
            updated_ms = meta.mod_nano / 1_000_000;
        }
        if created_ms == 0 {
            created_ms = updated_ms;
        }
        if !id.is_empty() {
            let est_count = u32::try_from((meta.size / 2048).max(1)).unwrap_or(u32::MAX);
            entry = Some(build_entry(
                &id,
                &cwd,
                &title,
                created_ms,
                updated_ms,
                est_count,
                last_preview(&preview_msgs),
            ));
        }
    }
    // 子任务日志可能复用主会话 sessionId，以原生子任务文件和父目录联合标识。
    if let Some(e) = entry.as_mut()
        && let Some((parent, child)) = child_identity(&meta.path)
    {
        id = child;
        if let Some(c) = e.conversation.as_mut() {
            c.id.clone_from(&id);
        }
        super::relation::Origin::child(parent).attach(e);
    }
    cache.put(key, meta.size, meta.mod_nano, &id, &cwd, entry.clone());
    Ok(entry.map(|entry| (entry, id, cwd)))
}

fn child_identity(path: &Path) -> Option<(&str, String)> {
    let dir = path.parent()?;
    let stem = path.file_stem()?.to_str()?;
    if dir.file_name()? != "subagents" || !stem.starts_with("agent-") {
        return None;
    }
    let parent = dir.parent()?.file_name()?.to_str()?;
    Some((parent, format!("{parent}:{stem}")))
}

fn read_claude_header_cwd(path: &Path) -> String {
    let Ok(lines) = read_header_lines(path, HEADER_BYTES, HEADER_LINES) else {
        return String::new();
    };
    for line in &lines {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(cwd) = raw.get("cwd").and_then(Value::as_str)
            && !cwd.is_empty()
        {
            return cwd.to_owned();
        }
    }
    String::new()
}

impl Parser for ClaudeParser {
    fn provider(&self) -> &'static str {
        "claude"
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        if !cfg.root.is_empty() {
            return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
        }
        vec![PathBuf::from(expand_home("~/.claude/projects", &cfg.home))]
    }

    fn list(&self, root: &Path, cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        let files = collect_recent_jsonl(root, LIST_MAX_SCAN_FILES)?;
        let mut entries = Vec::with_capacity(files.len());
        for meta in &files {
            match parse_claude_summary(meta, cache) {
                Ok(Some((entry, _, _))) => entries.push(entry),
                Ok(None) => {}
                Err(_) => continue,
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
        let files = collect_recent_jsonl(root, 0)?;
        for meta in &files {
            let child = child_identity(&meta.path);
            if child.as_ref().map_or_else(
                || meta.name.strip_suffix(".jsonl") == Some(conv_id),
                |(_, id)| id == conv_id,
            ) {
                return Ok(Handle {
                    provider: "claude".to_owned(),
                    conversation_id: conv_id.to_owned(),
                    path: meta.path.clone(),
                    cwd: read_claude_header_cwd(&meta.path),
                    resumable: child.is_none(),
                });
            }
        }
        Err(HistoryError::NotFound)
    }

    fn snapshot(
        &self,
        handle: &Handle,
        cache: &TranscriptCache,
    ) -> Result<std::sync::Arc<Vec<Message>>, HistoryError> {
        cache.snapshot("claude", &handle.path, || Box::new(ClaudeState::default()))
    }

    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError> {
        let path = handle.path.clone();
        let cache = std::sync::Arc::new(TranscriptCache::new());
        Ok(crate::history::watch::watch_messages(
            move || cache.messages("claude", &path, || Box::new(ClaudeState::default())),
            poll,
        ))
    }
}

impl IncrementalState for ClaudeState {
    fn message_buffer(&mut self) -> Option<&mut Vec<Message>> {
        Some(&mut self.parsed.msgs)
    }

    fn consume(&mut self, line: &str) -> Result<(), HistoryError> {
        ClaudeState::consume(self, line);
        Ok(())
    }

    fn snapshot(&mut self) -> Vec<Message> {
        let mut messages = self.parsed.msgs.clone();
        reconcile_tool_call_statuses(&mut messages);
        messages
    }
}
