//! Codex CLI rollout JSONL 解析（对照基线 `internal/history/codex.go` 与
//! `codex_incremental.go`）。
//!
//! 一行一个事件：`session_meta` 给会话 id 与 cwd，`turn_context` 给当前模型，
//! `response_item` 才是对话内容。只有 `response_item` 消耗消息序号；通知类
//! 事件不影响序号。大文件按头/尾片段生成列表摘要，避免列表页整份解析。

mod names;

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
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, clean_user_prompt, env_or, expand_home,
    json_string, last_preview, parse_timestamp, truncate_output,
};

/// 超过该大小改用头/尾摘要而不是整份解析。
const FULL_PARSE_LIMIT: i64 = 256 * 1024;
const SUMMARY_HEAD_BYTES: i64 = 128 * 1024;
const SUMMARY_TAIL_BYTES: i64 = 96 * 1024;
const LIST_MAX_SCAN_FILES: usize = 250;
const HEADER_BYTES: i64 = 32 * 1024;
const HEADER_LINES: usize = 10;

/// Codex rollout 解析器。
#[derive(Clone, Copy, Debug, Default)]
pub struct CodexParser;

/// 一次完整解析的结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexParsed {
    origin: super::relation::Origin,
    /// 会话 id（`session_meta.id`）。
    pub id: String,
    /// 会话工作目录（`session_meta.cwd`）。
    pub cwd: String,
    /// 首条事件时间（Unix 毫秒）。
    pub created_ms: i64,
    /// 最后事件时间（Unix 毫秒）。
    pub updated_ms: i64,
    /// 首条用户消息的预览。
    pub title: String,
    /// 归一化后的消息序列。
    pub msgs: Vec<Message>,
    /// 最近一条非过程回复的位置，正文仍完整保留。
    pub reply_index: Option<usize>,
}

/// 逐行消费状态（对照 `codexIncrementalState`）。
#[derive(Clone, Debug, Default)]
pub struct CodexState {
    /// 累计结果。
    pub parsed: CodexParsed,
    /// `turn_context` 记录的当前模型。
    pub current_model: String,
    /// 已分配的最大消息序号。
    pub seq: u64,
}

impl CodexState {
    /// 消费一行 JSONL；无法解析的行按基线上报错误。
    ///
    /// # Errors
    /// 行不是合法 JSON 时返回 `Parse` 错误。
    pub fn consume(&mut self, line: &str) -> Result<(), HistoryError> {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            // 基线在这里返回 nil（忽略坏行），保持宽松以兼容半写入行。
            return Ok(());
        };
        let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = parse_timestamp(raw.get("timestamp").unwrap_or(&Value::Null));
        if ts > 0 {
            if self.parsed.created_ms == 0 {
                self.parsed.created_ms = ts;
            }
            if ts > self.parsed.updated_ms {
                self.parsed.updated_ms = ts;
            }
        }
        match event_type {
            "session_meta" => {
                let payload = raw.get("payload").unwrap_or(&Value::Null);
                if let Some(id) = payload.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    self.parsed.id = id.to_owned();
                    self.parsed.origin = super::relation::Origin::codex(payload);
                }
                if let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
                    && !cwd.is_empty()
                {
                    self.parsed.cwd = cwd.to_owned();
                }
                if let Some(meta_ts) = payload.get("timestamp") {
                    let meta_ms = parse_timestamp(meta_ts);
                    if meta_ms > 0 {
                        self.parsed.created_ms = meta_ms;
                    }
                }
            }
            "turn_context" => {
                if let Some(model) = raw
                    .get("payload")
                    .and_then(|payload| payload.get("model"))
                    .and_then(Value::as_str)
                    && !model.is_empty()
                {
                    self.current_model = model.to_owned();
                }
            }
            "response_item" => {
                let payload = raw.get("payload").unwrap_or(&Value::Null);
                let Some(message) = parse_response_item(payload, ts, &self.current_model) else {
                    return Ok(());
                };
                let mut message = message;
                if !crate::inline_questions::replay(&mut message, &self.parsed.msgs) {
                    return Ok(());
                }
                self.seq += 1;
                message.seq = self.seq;
                if self.parsed.title.is_empty() && message.role == Role::User {
                    for part in &message.parts {
                        if let Part::Text(text) = part
                            && !text.text.trim().is_empty()
                        {
                            self.parsed.title = super::request_title(&text.text);
                            break;
                        }
                    }
                }
                if message.role == Role::Assistant
                    && payload["phase"] != "commentary"
                    && message
                        .parts
                        .iter()
                        .any(|p| matches!(p, Part::Text(text) if !text.text.trim().is_empty()))
                {
                    self.parsed.reply_index = Some(self.parsed.msgs.len());
                }
                self.parsed.msgs.push(message);
            }
            _ => {}
        }
        Ok(())
    }
}

/// 整份解析一个 rollout 文件。
///
/// # Errors
/// 文件读取失败时返回 `Io` 错误。
pub fn parse_codex_file(path: &Path) -> Result<CodexParsed, HistoryError> {
    if std::fs::metadata(path)?.len() > 4_u64 << 30 {
        return Err(HistoryError::Parse("transcript too large".into()));
    }
    let mut state = CodexState::default();
    super::incremental::read_lines(path, 0, true, |line| state.consume(line))?;
    let mut parsed = state.parsed;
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

/// 解析一条 `response_item`（对照 `parseCodexResponseItem`）。
pub fn parse_response_item(payload: &Value, ts: i64, model: &str) -> Option<Message> {
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    match kind {
        "message" => {
            let role = map_codex_role(payload.get("role").and_then(Value::as_str).unwrap_or(""));
            if role == Role::System || role == Role::Unspecified {
                return None;
            }
            let mut parts: Vec<Part> = Vec::new();
            match payload.get("content") {
                Some(Value::Array(blocks)) => {
                    for block in blocks {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        if !text.is_empty() {
                            let body = if role == Role::User {
                                clean_user_prompt(text)
                            } else {
                                text.to_owned()
                            };
                            if !body.is_empty() {
                                parts.push(Part::Text(TextPart { text: body }));
                            }
                        }
                        if let Some(url) = block.get("image_url").and_then(Value::as_str)
                            && let Some(media) = build_data_media_part(url, "", "")
                        {
                            parts.push(media);
                        }
                    }
                }
                Some(Value::String(text)) if !text.is_empty() => {
                    let body = if role == Role::User {
                        clean_user_prompt(text)
                    } else {
                        text.clone()
                    };
                    if !body.is_empty() {
                        parts.push(Part::Text(TextPart { text: body }));
                    }
                }
                _ => {}
            }
            if role == Role::Assistant
                && let Some((key, input)) = crate::inline_questions::async_questions(payload)
            {
                parts.push(crate::inline_questions::call(&key, &input));
            }
            if parts.is_empty() {
                return None;
            }
            Some(Message {
                id,
                role,
                parts,
                created_unix_ms: ts,
                model: model.to_owned(),
                ..Default::default()
            })
        }
        "reasoning" => {
            let mut parts = Vec::new();
            if let Some(summary) = payload.get("summary").and_then(Value::as_array) {
                for item in summary {
                    if let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        parts.push(Part::Thinking(ThinkingPart {
                            text: text.to_owned(),
                        }));
                    }
                }
            }
            if parts.is_empty() {
                return None;
            }
            Some(Message {
                id,
                role: Role::Assistant,
                parts,
                created_unix_ms: ts,
                model: model.to_owned(),
                ..Default::default()
            })
        }
        "custom_tool_call" | "function_call" => {
            let mut input = json_string(payload.get("input"));
            if input.is_empty() {
                input = json_string(payload.get("arguments"));
            }
            let key = payload["call_id"].as_str().unwrap_or_default();
            let name = payload["name"].as_str().unwrap_or_default();
            let part =
                crate::inline_questions::async_function(name, key, &input).unwrap_or_else(|| {
                    Part::ToolCall(ToolCallPart {
                        call_id: key.into(),
                        name: name.into(),
                        input_json: input,
                        status: map_codex_tool_status(
                            payload["status"].as_str().unwrap_or_default(),
                        ),
                    })
                });
            Some(Message {
                id,
                role: Role::Assistant,
                parts: vec![part],
                created_unix_ms: ts,
                model: model.to_owned(),
                ..Default::default()
            })
        }
        "custom_tool_call_output" | "function_call_output" => {
            let (output, truncated) = truncate_output(&json_string(payload.get("output")));
            Some(Message {
                id,
                role: Role::Tool,
                parts: vec![Part::ToolResult(ToolResultPart {
                    call_id: payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    output,
                    is_error: false,
                    truncated,
                })],
                created_unix_ms: ts,
                model: model.to_owned(),
                ..Default::default()
            })
        }
        _ => None,
    }
}

fn map_codex_role(role: &str) -> Role {
    match role.to_ascii_lowercase().as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" | "developer" => Role::System,
        "tool" => Role::Tool,
        _ => Role::Unspecified,
    }
}

fn map_codex_tool_status(status: &str) -> ToolCallStatus {
    match status.to_ascii_lowercase().as_str() {
        "pending" => ToolCallStatus::Pending,
        "running" | "in_progress" => ToolCallStatus::Running,
        "failed" | "error" => ToolCallStatus::Failed,
        _ => ToolCallStatus::Completed,
    }
}

/// 生成列表摘要：小文件整份解析，大文件只读头/尾片段。
fn parse_codex_summary(
    meta: &FileMeta,
    cache: &SummaryCache,
) -> Result<Option<(HistoryEntry, String, String)>, HistoryError> {
    let key = format!("codex-v2\u{0}{}", meta.path.display());
    if let Some(cached) = cache.get(&key, meta.size, meta.mod_nano) {
        return Ok(cached
            .entry
            .clone()
            .map(|entry| (entry, cached.id, cached.cwd)));
    }
    let mut entry = None;
    let mut origin = super::relation::Origin::default();
    let mut id = String::new();
    let mut cwd = String::new();
    if meta.size <= FULL_PARSE_LIMIT {
        let parsed = parse_codex_file(&meta.path)?;
        origin = parsed.origin;
        id = parsed.id.clone();
        cwd = parsed.cwd.clone();
        if !parsed.id.is_empty() {
            entry = Some(build_entry(
                &parsed.id,
                &parsed.cwd,
                &parsed.title,
                parsed.created_ms,
                parsed.updated_ms,
                parsed.msgs.len() as u32,
                parsed
                    .reply_index
                    .and_then(|i| parsed.msgs.get(i))
                    .map(|m| last_preview(std::slice::from_ref(m)))
                    .unwrap_or_else(|| parsed.title.clone()),
            ));
        }
    } else {
        let (head, tail) = read_head_and_tail(
            &meta.path,
            meta.size,
            SUMMARY_HEAD_BYTES,
            SUMMARY_TAIL_BYTES,
        )?;
        let mut created_ms = 0i64;
        let mut updated_ms = 0i64;
        let mut title = String::new();
        let mut preview_msgs: Vec<Message> = Vec::new();
        let mut process = |lines: &[String], capture_title: bool, out: &mut Vec<Message>| {
            for line in lines {
                let Ok(raw) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let ts = parse_timestamp(raw.get("timestamp").unwrap_or(&Value::Null));
                if ts > 0 {
                    if created_ms == 0 {
                        created_ms = ts;
                    }
                    if ts > updated_ms {
                        updated_ms = ts;
                    }
                }
                match raw.get("type").and_then(Value::as_str).unwrap_or("") {
                    "session_meta" => {
                        let payload = raw.get("payload").unwrap_or(&Value::Null);
                        if let Some(meta_id) = payload.get("id").and_then(Value::as_str)
                            && !meta_id.is_empty()
                        {
                            id = meta_id.to_owned();
                            origin = super::relation::Origin::codex(payload);
                        }
                        if let Some(meta_cwd) = payload.get("cwd").and_then(Value::as_str)
                            && !meta_cwd.is_empty()
                        {
                            cwd = meta_cwd.to_owned();
                        }
                        let meta_ms =
                            parse_timestamp(payload.get("timestamp").unwrap_or(&Value::Null));
                        if meta_ms > 0 {
                            created_ms = meta_ms;
                        }
                    }
                    "response_item" => {
                        let payload = raw.get("payload").unwrap_or(&Value::Null);
                        let Some(mut message) = parse_response_item(payload, ts, "") else {
                            continue;
                        };
                        if !crate::inline_questions::replay(&mut message, out) {
                            continue;
                        }
                        if capture_title
                            && title.is_empty()
                            && message.role == Role::User
                            && let Some(Part::Text(text)) = message.parts.first()
                            && !text.text.trim().is_empty()
                        {
                            title = super::request_title(&text.text);
                        }
                        if message.role == Role::Assistant && payload["phase"] != "commentary" {
                            out.push(message);
                        }
                    }
                    _ => {}
                }
            }
        };
        process(&head, true, &mut preview_msgs);
        if !tail.is_empty() {
            preview_msgs.clear();
            process(&tail, false, &mut preview_msgs);
        }
        if updated_ms == 0 {
            updated_ms = meta.mod_nano / 1_000_000;
        }
        if created_ms == 0 {
            created_ms = updated_ms;
        }
        if !id.is_empty() {
            let est_count = (meta.size / 2048).max(preview_msgs.len() as i64).max(1);
            entry = Some(build_entry(
                &id,
                &cwd,
                &title,
                created_ms,
                updated_ms,
                u32::try_from(est_count).unwrap_or(u32::MAX),
                last_preview(&preview_msgs),
            ));
        }
    }
    if let Some(e) = entry.as_mut() {
        origin.attach(e);
    }
    cache.put(key, meta.size, meta.mod_nano, &id, &cwd, entry.clone());
    Ok(entry.map(|entry| (entry, id, cwd)))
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
            provider: "codex".to_owned(),
            resumable: true,
        })),
        tool: "codex".to_owned(),
        cwd: cwd.to_owned(),
        title: title.to_owned(),
        created_unix_ms: created_ms,
        updated_unix_ms: updated_ms,
        message_count,
        preview: preview_text,
        ..Default::default()
    }
}

/// 只读头部若干行拿 `session_meta` 的 id 与 cwd。
fn read_header_meta(path: &Path) -> (String, String, bool) {
    let Ok(lines) = read_header_lines(path, HEADER_BYTES, HEADER_LINES) else {
        return (String::new(), String::new(), false);
    };
    let mut id = String::new();
    let mut cwd = String::new();
    for line in &lines {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if raw.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let payload = raw.get("payload").unwrap_or(&Value::Null);
        if let Some(meta_id) = payload.get("id").and_then(Value::as_str)
            && !meta_id.is_empty()
        {
            id = meta_id.to_owned();
        }
        cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() {
            return (id, cwd, super::relation::Origin::codex(payload).resumable());
        }
    }
    (id, cwd, false)
}

impl Parser for CodexParser {
    fn provider(&self) -> &'static str {
        "codex"
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        if !cfg.root.is_empty() {
            return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
        }
        let codex_home = env_or(cfg, "CODEX_HOME");
        if !codex_home.is_empty() {
            return vec![PathBuf::from(format!(
                "{}/sessions",
                expand_home(&codex_home, &cfg.home)
            ))];
        }
        vec![PathBuf::from(expand_home("~/.codex/sessions", &cfg.home))]
    }

    fn list(&self, root: &Path, cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        let files = collect_recent_jsonl(root, LIST_MAX_SCAN_FILES)?;
        let mut entries = Vec::with_capacity(files.len());
        for meta in &files {
            match parse_codex_summary(meta, cache) {
                Ok(Some((entry, _, _))) => entries.push(entry),
                Ok(None) => {}
                Err(_) => continue,
            }
        }
        names::overlay(root, &mut entries);
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_unix_ms));
        Ok(entries)
    }

    fn find(
        &self,
        root: &Path,
        conv_id: &str,
        cache: &SummaryCache,
    ) -> Result<Handle, HistoryError> {
        let files = collect_recent_jsonl(root, 0)?;
        for meta in &files {
            if !meta.name.contains(conv_id) {
                continue;
            }
            let (id, cwd, resumable) = read_header_meta(&meta.path);
            if id == conv_id {
                return Ok(make_handle(conv_id, meta, cwd, resumable));
            }
        }
        for meta in &files {
            let key = format!("codex-v2\u{0}{}", meta.path.display());
            if let Some(cached) = cache.get(&key, meta.size, meta.mod_nano) {
                if cached.id == conv_id {
                    return Ok(make_handle(
                        conv_id,
                        meta,
                        cached.cwd,
                        cached
                            .entry
                            .and_then(|e| e.conversation)
                            .is_some_and(|c| c.resumable),
                    ));
                }
                if cached.size == meta.size
                    && cached.mod_nano == meta.mod_nano
                    && !cached.id.is_empty()
                {
                    continue;
                }
            }
            let (id, cwd, resumable) = read_header_meta(&meta.path);
            if id == conv_id {
                return Ok(make_handle(conv_id, meta, cwd, resumable));
            }
        }
        Err(HistoryError::NotFound)
    }

    fn snapshot(
        &self,
        handle: &Handle,
        cache: &TranscriptCache,
    ) -> Result<std::sync::Arc<Vec<Message>>, HistoryError> {
        cache.snapshot("codex", &handle.path, || Box::new(CodexState::default()))
    }

    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError> {
        let path = handle.path.clone();
        let cache = std::sync::Arc::new(TranscriptCache::new());
        Ok(crate::history::watch::watch_messages(
            move || cache.messages("codex", &path, || Box::new(CodexState::default())),
            poll,
        ))
    }
}

fn make_handle(conv_id: &str, meta: &FileMeta, cwd: String, resumable: bool) -> Handle {
    Handle {
        provider: "codex".to_owned(),
        conversation_id: conv_id.to_owned(),
        path: meta.path.clone(),
        cwd,
        resumable,
    }
}

impl IncrementalState for CodexState {
    fn message_buffer(&mut self) -> Option<&mut Vec<Message>> {
        Some(&mut self.parsed.msgs)
    }

    fn consume(&mut self, line: &str) -> Result<(), HistoryError> {
        CodexState::consume(self, line)
    }

    fn snapshot(&mut self) -> Vec<Message> {
        let mut messages = self.parsed.msgs.clone();
        reconcile_tool_call_statuses(&mut messages);
        messages
    }
}
