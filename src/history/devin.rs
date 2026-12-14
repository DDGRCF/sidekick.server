//! Devin CLI 会话解析（对照基线 `internal/history/devin.go`）。
//!
//! 数据在 `~/.local/share/devin/cli/sessions.db`：`sessions` 表记会话元数据
//! （`main_chain_id` 指向主链叶节点，`hidden` 标记归档），`message_nodes` 表
//! 按 `node_id`/`parent_node_id` 组成树。真实库里同一会话会积累大量影子兄弟行
//! （实测 4594 行里只有 262 行属于主链），所以按递归 CTE 从 `main_chain_id`
//! 向上走到根，而不是扫全部行；深度上限同时用来截断损坏库里的环。
//!
//! 数据库一律以只读方式打开并设置 3 秒 busy timeout：Bridge 绝不能写入用户库。

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;

use crate::frames::{
    Conversation, HistoryEntry, Message, Part, Role, TextPart, ThinkingPart, ToolCallPart,
    ToolCallStatus, ToolResultPart,
};
use crate::history::tool_status::reconcile_tool_call_statuses;
use crate::history::{
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, clean_user_prompt, expand_home,
    json_string, last_preview, paginate, parse_timestamp, truncate_output,
};

/// 只读打开时的 busy timeout（与基线一致）。
const BUSY_TIMEOUT_MS: u64 = 3_000;
/// 主链回溯深度上限（同时用于截断损坏库里的环）。
const MAX_CHAIN_DEPTH: i64 = 100_000;

/// Devin 解析器。
#[derive(Clone, Copy, Debug, Default)]
pub struct DevinParser;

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

/// 主链上的一行 `message_nodes`（顺序由 SQL 的 depth 决定，不保留 node_id）。
#[derive(Clone, Debug)]
struct DevinNode {
    raw_message: String,
    created: i64,
}

/// 解析一条 `chat_message` JSON。
fn parse_devin_message(node: &DevinNode, model: &str) -> Option<Message> {
    let chat: Value = serde_json::from_str(&node.raw_message).ok()?;
    let role = match chat
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => return None,
    };
    let mut parts: Vec<Part> = Vec::new();
    if let Some(thinking) = extract_devin_thinking(chat.get("thinking"))
        && !thinking.is_empty()
    {
        parts.push(Part::Thinking(ThinkingPart { text: thinking }));
    }
    let content = chat.get("content").and_then(Value::as_str).unwrap_or("");
    if !content.is_empty() {
        if role == Role::Tool {
            let (output, truncated) = truncate_output(content);
            parts.push(Part::ToolResult(ToolResultPart {
                call_id: chat
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                output,
                is_error: false,
                truncated,
            }));
        } else {
            let text = if role == Role::User {
                clean_user_prompt(content)
            } else {
                content.to_owned()
            };
            if !text.is_empty() {
                parts.push(Part::Text(TextPart { text }));
            }
        }
    }
    if let Some(calls) = chat.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            parts.push(Part::ToolCall(ToolCallPart {
                call_id: call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                name: call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                input_json: json_string(call.get("arguments")),
                status: ToolCallStatus::Completed,
            }));
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(Message {
        id: chat
            .get("message_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        role,
        parts,
        created_unix_ms: node.created,
        model: model.to_owned(),
        ..Default::default()
    })
}

/// `thinking` 字段可能是字符串，也可能是 `{thinking}` / `{text}` 对象。
fn extract_devin_thinking(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map
            .get("thinking")
            .and_then(Value::as_str)
            .or_else(|| map.get("text").and_then(Value::as_str))
            .map(str::to_owned),
        _ => None,
    }
}

/// 读取会话主链消息（按旧到新）。
fn load_chain(
    connection: &Connection,
    conv_id: &str,
    model: &str,
    main_chain_id: i64,
) -> Result<Vec<Message>, HistoryError> {
    if main_chain_id == 0 {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare(
            "WITH RECURSIVE chain(depth, node_id, parent_node_id, chat_message, created_at) AS (
                 SELECT 1, node_id, parent_node_id, chat_message, created_at
                 FROM message_nodes
                 WHERE session_id = ?1 AND node_id = ?2
                 UNION ALL
                 SELECT c.depth + 1, m.node_id, m.parent_node_id, m.chat_message, m.created_at
                 FROM message_nodes m
                 JOIN chain c ON m.node_id = c.parent_node_id AND m.session_id = ?1
                 WHERE c.depth < ?3
             )
             SELECT node_id, chat_message, created_at FROM chain ORDER BY depth DESC",
        )
        .map_err(|err| HistoryError::Storage(format!("prepare chain: {err}")))?;
    let mut rows = statement
        .query(params![conv_id, main_chain_id, MAX_CHAIN_DEPTH])
        .map_err(|err| HistoryError::Storage(format!("query chain: {err}")))?;
    let mut nodes: Vec<DevinNode> = Vec::new();
    loop {
        let row = rows
            .next()
            .map_err(|err| HistoryError::Storage(format!("read chain: {err}")))?;
        let Some(row) = row else {
            break;
        };
        let node = DevinNode {
            raw_message: row
                .get::<_, String>(1)
                .map_err(|err| HistoryError::Storage(format!("chat_message: {err}")))?,
            created: row
                .get::<_, i64>(2)
                .map_err(|err| HistoryError::Storage(format!("created_at: {err}")))?,
        };
        nodes.push(node);
    }
    let mut messages: Vec<Message> = Vec::with_capacity(nodes.len());
    let mut seq = 0u64;
    for node in &nodes {
        let Some(mut message) = parse_devin_message(node, model) else {
            continue;
        };
        seq += 1;
        message.seq = seq;
        messages.push(message);
    }
    reconcile_tool_call_statuses(&mut messages);
    Ok(messages)
}

/// 读取会话的元数据（model、main_chain_id）。
fn session_meta(
    connection: &Connection,
    conv_id: &str,
) -> Result<Option<(String, Option<i64>)>, HistoryError> {
    let mut statement = connection
        .prepare("SELECT model, main_chain_id FROM sessions WHERE id = ?1")
        .map_err(|err| HistoryError::Storage(format!("prepare session: {err}")))?;
    let mut rows = statement
        .query(params![conv_id])
        .map_err(|err| HistoryError::Storage(format!("query session: {err}")))?;
    let row = rows
        .next()
        .map_err(|err| HistoryError::Storage(format!("read session: {err}")))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let model: String = row
        .get(0)
        .map_err(|err| HistoryError::Storage(format!("model: {err}")))?;
    let main_chain: Option<i64> = row
        .get(1)
        .map_err(|err| HistoryError::Storage(format!("main_chain_id: {err}")))?;
    Ok(Some((model, main_chain)))
}

fn db_signature(path: &Path) -> (i64, i64) {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            let nanos = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX))
                .unwrap_or(0);
            (size, nanos)
        }
        Err(_) => (0, 0),
    }
}

impl Parser for DevinParser {
    fn provider(&self) -> &'static str {
        "devin"
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        if !cfg.root.is_empty() {
            return vec![PathBuf::from(expand_home(&cfg.root, &cfg.home))];
        }
        vec![PathBuf::from(expand_home(
            "~/.local/share/devin/cli/sessions.db",
            &cfg.home,
        ))]
    }

    fn list(&self, root: &Path, cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        if !root.exists() {
            return Ok(Vec::new());
        }
        let (size, nanos) = db_signature(root);
        let connection = open_ro(root)?;
        let mut statement = connection
            .prepare(
                "SELECT s.id, s.working_directory, s.model, s.created_at, s.last_activity_at,
                        COALESCE(s.title, ''), COALESCE(s.main_chain_id, 0)
                 FROM sessions s
                 WHERE COALESCE(s.hidden, 0) = 0
                 ORDER BY s.last_activity_at DESC",
            )
            .map_err(|err| HistoryError::Storage(format!("prepare sessions: {err}")))?;
        let mut rows = statement
            .query([])
            .map_err(|err| HistoryError::Storage(format!("query sessions: {err}")))?;
        let mut entries = Vec::new();
        loop {
            let row = rows
                .next()
                .map_err(|err| HistoryError::Storage(format!("read sessions: {err}")))?;
            let Some(row) = row else {
                break;
            };
            let id: String = row
                .get(0)
                .map_err(|err| HistoryError::Storage(format!("id: {err}")))?;
            let cwd: String = row
                .get(1)
                .map_err(|err| HistoryError::Storage(format!("cwd: {err}")))?;
            let model: String = row
                .get(2)
                .map_err(|err| HistoryError::Storage(format!("model: {err}")))?;
            let created: i64 = row
                .get(3)
                .map_err(|err| HistoryError::Storage(format!("created: {err}")))?;
            let updated: i64 = row
                .get(4)
                .map_err(|err| HistoryError::Storage(format!("updated: {err}")))?;
            let title: String = row
                .get(5)
                .map_err(|err| HistoryError::Storage(format!("title: {err}")))?;
            let main_chain: i64 = row
                .get(6)
                .map_err(|err| HistoryError::Storage(format!("main chain: {err}")))?;

            let key = format!("devin\u{0}{}\u{0}{id}", root.display());
            if let Some(cached) = cache.get(&key, size, nanos)
                && let Some(entry) = cached.entry
            {
                entries.push(entry);
                continue;
            }
            let messages = load_chain(&connection, &id, &model, main_chain)?;
            let entry = HistoryEntry {
                conversation: Some(Box::new(Conversation {
                    id: id.clone(),
                    provider: "devin".to_owned(),
                    resumable: true,
                })),
                tool: "devin".to_owned(),
                cwd,
                title,
                created_unix_ms: parse_timestamp(&Value::Number(created.into())),
                updated_unix_ms: parse_timestamp(&Value::Number(updated.into())),
                message_count: u32::try_from(messages.len()).unwrap_or(u32::MAX),
                preview: last_preview(&messages),
                ..Default::default()
            };
            cache.put(key, size, nanos, &id, &entry.cwd, Some(entry.clone()));
            entries.push(entry);
        }
        Ok(entries)
    }

    fn find(
        &self,
        root: &Path,
        conv_id: &str,
        _cache: &SummaryCache,
    ) -> Result<Handle, HistoryError> {
        if !root.exists() {
            return Err(HistoryError::NotFound);
        }
        let connection = open_ro(root)?;
        let mut statement = connection
            .prepare("SELECT working_directory FROM sessions WHERE id = ?1")
            .map_err(|err| HistoryError::Storage(format!("prepare find: {err}")))?;
        let mut rows = statement
            .query(params![conv_id])
            .map_err(|err| HistoryError::Storage(format!("query find: {err}")))?;
        let row = rows
            .next()
            .map_err(|err| HistoryError::Storage(format!("read find: {err}")))?;
        let Some(row) = row else {
            return Err(HistoryError::NotFound);
        };
        let cwd: String = row
            .get(0)
            .map_err(|err| HistoryError::Storage(format!("find cwd: {err}")))?;
        Ok(Handle {
            provider: "devin".to_owned(),
            conversation_id: conv_id.to_owned(),
            path: root.to_path_buf(),
            cwd,
            resumable: true,
        })
    }

    fn messages(
        &self,
        handle: &Handle,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
        _cache: &crate::history::incremental::TranscriptCache,
    ) -> Result<(Vec<Message>, bool), HistoryError> {
        let messages = load_handle_messages(handle)?;
        Ok(paginate(&messages, after_seq, before_seq, limit))
    }

    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError> {
        let handle = handle.clone();
        // 先做一次探测，确保库与会话存在（基线的 Watch 也会先打开库）。
        let _ = load_handle_messages(&handle)?;
        Ok(crate::history::watch::watch_messages(
            move || load_handle_messages(&handle),
            poll,
        ))
    }
}

/// 读取句柄指向会话的主链消息。
///
/// # Errors
/// 数据库不可读或会话不存在时返回错误。
pub fn load_handle_messages(handle: &Handle) -> Result<Vec<Message>, HistoryError> {
    let connection = open_ro(&handle.path)?;
    let Some((model, main_chain)) = session_meta(&connection, &handle.conversation_id)? else {
        return Err(HistoryError::NotFound);
    };
    load_chain(
        &connection,
        &handle.conversation_id,
        &model,
        main_chain.unwrap_or(0),
    )
}
