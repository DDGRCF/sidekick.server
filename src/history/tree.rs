//! 树状 JSONL 解析（Pi / Oh My Pi，对照基线 `internal/history/pi.go` 与 `omp.go`）。
//!
//! 这类记录是树而不是线性流：每个 `message` 节点带 `parentId`，会话可能有分叉。
//! 只有「从最后一个消息节点沿 `parentId` 回溯到根」这条链才是主链，分叉节点
//! 必须丢弃。Pi 的根目录还会读 `settings.json` 的 `sessionDir`。
//!
//! 同一套解析逻辑用 [`TreeJsonlParser`] 参数化 Provider 名与根目录规则，避免
//! 每个 Provider 复制一份。[`TreeJsonlParser::pi`] 与 [`TreeJsonlParser::omp`]
//! 是两个现成实例。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::{
    Conversation, HistoryEntry, Message, Part, Role, TextPart, ThinkingPart, ToolCallPart,
    ToolCallStatus, ToolResultPart,
};
use crate::history::jsonl::{
    FileMeta, collect_recent_jsonl, read_head_and_tail, read_header_lines,
};
use crate::history::tool_status::reconcile_tool_call_statuses;
use crate::history::{
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, clean_user_prompt, env_or, expand_home,
    flatten_tool_result, json_string, last_preview, parse_timestamp, preview, truncate_output,
};

const FULL_PARSE_LIMIT: i64 = 256 * 1024;
const SUMMARY_HEAD_BYTES: i64 = 128 * 1024;
const SUMMARY_TAIL_BYTES: i64 = 96 * 1024;
const LIST_MAX_SCAN_FILES: usize = 250;
const HEADER_BYTES: i64 = 32 * 1024;
const HEADER_LINES: usize = 6;

/// 树状 JSONL Provider 解析器（Provider 名 + 根目录规则）。
#[derive(Clone, Copy, Debug)]
pub struct TreeJsonlParser {
    provider: &'static str,
    roots: fn(&ToolCfg) -> Vec<PathBuf>,
}

impl TreeJsonlParser {
    /// Pi agent（`~/.pi/agent/sessions`，受 `PI_CODING_AGENT_*` 与 settings.json 影响）。
    pub fn pi() -> Self {
        Self {
            provider: "pi",
            roots: pi_roots,
        }
    }

    /// Oh My Pi（`~/.omp/agent/sessions`，受 `OMP_SESSION_DIR` 影响）。
    pub fn omp() -> Self {
        Self {
            provider: "omp",
            roots: omp_roots,
        }
    }
}

impl Default for TreeJsonlParser {
    fn default() -> Self {
        Self::pi()
    }
}

/// 一个树节点（`session`/`title`/`message`/`model_change` 等）。
#[derive(Clone, Debug, Default)]
struct PiNode {
    fork_parent: String,
    kind: String,
    id: String,
    parent_id: String,
    cwd: String,
    title: String,
    timestamp: Value,
    message: Option<Value>,
}

impl PiNode {
    fn from_value(mut raw: Value) -> Self {
        Self {
            fork_parent: raw
                .get("parentSession")
                .and_then(Value::as_str)
                .and_then(|path| {
                    Path::new(path)
                        .file_name()?
                        .to_str()?
                        .strip_suffix(".jsonl")
                })
                .and_then(|name| name.split_once('_'))
                .map(|(_, id)| id.to_owned())
                .unwrap_or_default(),
            kind: raw
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            id: raw
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            parent_id: raw
                .get("parentId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            cwd: raw
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            title: raw
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            timestamp: raw.get("timestamp").cloned().unwrap_or(Value::Null),
            message: raw.get_mut("message").map(Value::take),
        }
    }
}

/// 一次性解析结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeParsed {
    fork_parent: String,
    /// 会话 id（`type=session` 的 `id`）。
    pub id: String,
    /// 会话工作目录。
    pub cwd: String,
    /// 标题（`type=title` 节点或首条用户文本）。
    pub title: String,
    /// 首条事件时间（Unix 毫秒）。
    pub created_ms: i64,
    /// 最后事件时间（Unix 毫秒）。
    pub updated_ms: i64,
    /// 主链上的节点 id（供 Watch 判断分叉切换）。
    pub chain_ids: Vec<String>,
    /// 归一化消息。
    pub msgs: Vec<Message>,
}

/// 整份解析一个 Pi 树状 JSONL。
///
/// # Errors
/// 文件读取失败时返回 `Io` 错误。
pub fn parse_tree_file(path: &Path) -> Result<TreeParsed, HistoryError> {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let mut buffer = Vec::new();
    let mut parsed = TreeParsed::default();
    let mut nodes = HashMap::new();
    let mut last_message_id = String::new();

    loop {
        buffer.clear();
        let limit = super::incremental::MAX_LINE_BYTES;
        let n = reader
            .by_ref()
            .take(limit as u64 + 2)
            .read_until(b'\n', &mut buffer)?;
        if n == 0 {
            break;
        }
        if n > limit + usize::from(buffer.last() == Some(&b'\n')) {
            return Err(HistoryError::Parse("tree JSONL line exceeds limit".into()));
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let node = PiNode::from_value(raw);
        let ts = parse_timestamp(&node.timestamp);
        if ts > 0 {
            if parsed.created_ms == 0 {
                parsed.created_ms = ts;
            }
            if ts > parsed.updated_ms {
                parsed.updated_ms = ts;
            }
        }
        match node.kind.as_str() {
            "session" => {
                if !node.id.is_empty() {
                    parsed.id = node.id.clone();
                    parsed.fork_parent.clone_from(&node.fork_parent);
                }
                if !node.cwd.is_empty() {
                    parsed.cwd = node.cwd.clone();
                }
                continue;
            }
            "title" => {
                let title = preview(&node.title);
                if !title.is_empty() {
                    parsed.title = title;
                }
                continue;
            }
            _ => {}
        }
        if node.id.is_empty() {
            continue;
        }
        let message = if node.kind == "message" && node.message.is_some() {
            last_message_id.clone_from(&node.id);
            convert_tree_node(&node)
        } else {
            None
        };
        nodes.insert(node.id, (node.parent_id, message));
    }

    // 移出已访问节点，循环引用会自然终止，主链回溯只需一次遍历。
    let mut current = last_message_id;
    while !current.is_empty() {
        let Some((parent, message)) = nodes.remove(&current) else {
            break;
        };
        if let Some(message) = message {
            parsed.msgs.push(message);
        }
        current = parent;
    }
    drop(nodes);
    parsed.msgs.reverse();
    for (index, message) in parsed.msgs.iter_mut().enumerate() {
        message.seq = index as u64 + 1;
        if parsed.title.is_empty() && message.role == Role::User {
            for part in &message.parts {
                if let Part::Text(text) = part
                    && !text.text.trim().is_empty()
                {
                    parsed.title = preview(&text.text);
                    break;
                }
            }
        }
        parsed.chain_ids.push(message.id.clone());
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

/// 把一个 message 节点转成归一化消息。
fn convert_tree_node(node: &PiNode) -> Option<Message> {
    let message = node.message.as_ref()?;
    let mut ts = parse_timestamp(&node.timestamp);
    let message_ts = parse_timestamp(message.get("timestamp").unwrap_or(&Value::Null));
    if message_ts > 0 {
        ts = message_ts;
    }
    let raw_role = message.get("role").and_then(Value::as_str).unwrap_or("");
    let role = match raw_role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "toolResult" | "tool" => Role::Tool,
        _ => return None,
    };
    let mut parts = parse_tree_parts(
        message.get("content"),
        role == Role::Tool,
        message
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        message
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    );
    if role == Role::Assistant {
        crate::pi_text::normalize(&mut parts);
    }
    if role == Role::User {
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
    }
    if parts.is_empty() {
        return None;
    }
    Some(Message {
        id: node.id.clone(),
        role,
        parts,
        created_unix_ms: ts,
        model: message
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        ..Default::default()
    })
}

/// 解析 `message.content`：字符串或内容块数组。
fn parse_tree_parts(
    content: Option<&Value>,
    is_tool_result: bool,
    tool_call_id: &str,
    is_error: bool,
) -> Vec<Part> {
    let Some(content) = content else {
        return Vec::new();
    };
    if let Value::String(text) = content {
        if text.is_empty() {
            return Vec::new();
        }
        if is_tool_result {
            let (output, truncated) = truncate_output(text);
            return vec![Part::ToolResult(ToolResultPart {
                call_id: tool_call_id.to_owned(),
                output,
                is_error,
                truncated,
            })];
        }
        return vec![Part::Text(TextPart { text: text.clone() })];
    }
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    if is_tool_result {
        let joined = blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let (output, truncated) = truncate_output(&joined);
        return vec![Part::ToolResult(ToolResultPart {
            call_id: tool_call_id.to_owned(),
            output,
            is_error,
            truncated,
        })];
    }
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
            "toolCall" | "tool_call" => {
                let call_id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or_else(|| block.get("call_id").and_then(Value::as_str))
                    .unwrap_or("");
                let args = block.get("arguments").filter(|value| !value.is_null());
                let input = args.or_else(|| block.get("input"));
                parts.push(Part::ToolCall(ToolCallPart {
                    call_id: call_id.to_owned(),
                    name: block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    input_json: json_string(input),
                    status: ToolCallStatus::Completed,
                }));
            }
            "toolResult" | "tool_result" => {
                let call_id = block
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or_else(|| block.get("tool_use_id").and_then(Value::as_str))
                    .unwrap_or("");
                let (output, truncated) =
                    truncate_output(&flatten_tool_result(block.get("content")));
                parts.push(Part::ToolResult(ToolResultPart {
                    call_id: call_id.to_owned(),
                    output,
                    is_error: block
                        .get("isError")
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

/// Pi 的根目录：`PI_CODING_AGENT_SESSION_DIR` → `settings.json:sessionDir` →
/// `PI_CODING_AGENT_DIR` → `~/.pi/agent/sessions`。
fn pi_roots(cfg: &ToolCfg) -> Vec<PathBuf> {
    if !cfg.root.is_empty() {
        return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
    }
    let session_dir = env_or(cfg, "PI_CODING_AGENT_SESSION_DIR");
    if !session_dir.is_empty() {
        return vec![PathBuf::from(expand_home(&session_dir, &cfg.home))];
    }
    let mut agent_dir = expand_home("~/.pi/agent", &cfg.home);
    let configured = env_or(cfg, "PI_CODING_AGENT_DIR");
    if !configured.is_empty() {
        agent_dir = expand_home(&configured, &cfg.home);
    }
    let settings_path = Path::new(&agent_dir).join("settings.json");
    if let Ok(raw) = std::fs::read(&settings_path)
        && let Ok(settings) = serde_json::from_slice::<Value>(&raw)
        && let Some(dir) = settings.get("sessionDir").and_then(Value::as_str)
        && !dir.is_empty()
    {
        return vec![PathBuf::from(expand_home(dir, &cfg.home))];
    }
    vec![Path::new(&agent_dir).join("sessions")]
}

/// Oh My Pi 的根目录：`OMP_SESSION_DIR` → `~/.omp/agent/sessions`。
fn omp_roots(cfg: &ToolCfg) -> Vec<PathBuf> {
    if !cfg.root.is_empty() {
        return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
    }
    let session_dir = env_or(cfg, "OMP_SESSION_DIR");
    if !session_dir.is_empty() {
        return vec![PathBuf::from(expand_home(&session_dir, &cfg.home))];
    }
    let agent_dir = expand_home("~/.omp/agent", &cfg.home);
    vec![Path::new(&agent_dir).join("sessions")]
}

fn read_tree_header_meta(path: &Path) -> (String, String) {
    let Ok(lines) = read_header_lines(path, HEADER_BYTES, HEADER_LINES) else {
        return (String::new(), String::new());
    };
    for line in &lines {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let node = PiNode::from_value(raw);
        if node.kind == "session" {
            return (node.id, node.cwd);
        }
    }
    (String::new(), String::new())
}

/// 列表条目的字段集合（避免 build_entry 参数过多）。
struct EntrySpec<'a> {
    id: &'a str,
    cwd: &'a str,
    title: &'a str,
    created_ms: i64,
    updated_ms: i64,
    message_count: u32,
    preview: String,
}

fn build_entry(provider: &str, spec: EntrySpec<'_>) -> HistoryEntry {
    HistoryEntry {
        conversation: Some(Box::new(Conversation {
            id: spec.id.to_owned(),
            provider: provider.to_owned(),
            resumable: true,
        })),
        tool: provider.to_owned(),
        cwd: spec.cwd.to_owned(),
        title: spec.title.to_owned(),
        created_unix_ms: spec.created_ms,
        updated_unix_ms: spec.updated_ms,
        message_count: spec.message_count,
        preview: spec.preview,
        ..Default::default()
    }
}

fn parse_tree_summary(
    provider: &str,
    meta: &FileMeta,
    cache: &SummaryCache,
) -> Result<Option<(HistoryEntry, String, String)>, HistoryError> {
    let key = format!("{provider}\u{0}{}", meta.path.display());
    if let Some(cached) = cache.get(&key, meta.size, meta.mod_nano) {
        return Ok(cached
            .entry
            .clone()
            .map(|entry| (entry, cached.id, cached.cwd)));
    }
    let mut entry = None;
    let mut fork_parent = String::new();
    let mut id = String::new();
    let mut cwd = String::new();
    if meta.size <= FULL_PARSE_LIMIT {
        let parsed = parse_tree_file(&meta.path)?;
        fork_parent = parsed.fork_parent;
        id = parsed.id.clone();
        cwd = parsed.cwd.clone();
        if !parsed.id.is_empty() {
            entry = Some(build_entry(
                provider,
                EntrySpec {
                    id: &parsed.id,
                    cwd: &parsed.cwd,
                    title: &parsed.title,
                    created_ms: parsed.created_ms,
                    updated_ms: parsed.updated_ms,
                    message_count: parsed.msgs.len() as u32,
                    preview: last_preview(&parsed.msgs),
                },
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
        let mut created_ms = 0i64;
        let mut updated_ms = 0i64;
        let mut preview_msgs: Vec<Message> = Vec::new();
        let mut process = |lines: &[String], capture_title: bool, out: &mut Vec<Message>| {
            for line in lines {
                let Ok(raw) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let node = PiNode::from_value(raw);
                let ts = parse_timestamp(&node.timestamp);
                if ts > 0 {
                    if created_ms == 0 {
                        created_ms = ts;
                    }
                    if ts > updated_ms {
                        updated_ms = ts;
                    }
                }
                match node.kind.as_str() {
                    "session" => {
                        fork_parent.clone_from(&node.fork_parent);
                        if !node.id.is_empty() {
                            id = node.id.clone();
                        }
                        if !node.cwd.is_empty() {
                            cwd = node.cwd.clone();
                        }
                    }
                    "title" => {
                        let candidate = preview(&node.title);
                        if !candidate.is_empty() {
                            title = candidate;
                        }
                    }
                    "message" => {
                        let Some(message) = convert_tree_node(&node) else {
                            continue;
                        };
                        if capture_title
                            && title.is_empty()
                            && message.role == Role::User
                            && let Some(Part::Text(text)) = message.parts.first()
                            && !text.text.is_empty()
                        {
                            title = preview(&text.text);
                        }
                        out.push(message);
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
            let est_count = u32::try_from((meta.size / 2048).max(1)).unwrap_or(u32::MAX);
            entry = Some(build_entry(
                provider,
                EntrySpec {
                    id: &id,
                    cwd: &cwd,
                    title: &title,
                    created_ms,
                    updated_ms,
                    message_count: est_count,
                    preview: last_preview(&preview_msgs),
                },
            ));
        }
    }
    if let Some(e) = entry.as_mut() {
        super::relation::Origin::fork(&fork_parent).attach(e);
    }
    cache.put(key, meta.size, meta.mod_nano, &id, &cwd, entry.clone());
    Ok(entry.map(|entry| (entry, id, cwd)))
}

impl Parser for TreeJsonlParser {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        (self.roots)(cfg)
    }

    fn list(&self, root: &Path, cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        let files = collect_recent_jsonl(root, LIST_MAX_SCAN_FILES)?;
        let mut entries = Vec::with_capacity(files.len());
        for meta in &files {
            match parse_tree_summary(self.provider, meta, cache) {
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
        cache: &SummaryCache,
    ) -> Result<Handle, HistoryError> {
        let files = collect_recent_jsonl(root, 0)?;
        for meta in &files {
            if !meta.name.contains(conv_id) {
                continue;
            }
            let (id, cwd) = read_tree_header_meta(&meta.path);
            if id == conv_id {
                return Ok(make_handle(self.provider, conv_id, meta, cwd));
            }
        }
        for meta in &files {
            let key = format!("{}\u{0}{}", self.provider, meta.path.display());
            if let Some(cached) = cache.get(&key, meta.size, meta.mod_nano) {
                if cached.id == conv_id {
                    return Ok(make_handle(self.provider, conv_id, meta, cached.cwd));
                }
                if cached.size == meta.size
                    && cached.mod_nano == meta.mod_nano
                    && !cached.id.is_empty()
                {
                    continue;
                }
            }
            let (id, cwd) = read_tree_header_meta(&meta.path);
            if id == conv_id {
                return Ok(make_handle(self.provider, conv_id, meta, cwd));
            }
        }
        Err(HistoryError::NotFound)
    }

    fn snapshot(
        &self,
        handle: &Handle,
        cache: &crate::history::incremental::TranscriptCache,
    ) -> Result<std::sync::Arc<Vec<Message>>, HistoryError> {
        cache.tree_snapshot(self.provider, &handle.path)
    }

    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError> {
        let path = handle.path.clone();
        Ok(crate::history::watch::watch_messages(
            move || parse_tree_file(&path).map(|parsed| parsed.msgs),
            poll,
        ))
    }
}

fn make_handle(provider: &str, conv_id: &str, meta: &FileMeta, cwd: String) -> Handle {
    Handle {
        provider: provider.to_owned(),
        conversation_id: conv_id.to_owned(),
        path: meta.path.clone(),
        cwd,
        resumable: true,
    }
}
