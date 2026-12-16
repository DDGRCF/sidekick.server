//! OpenCode SQLite 解析（对照基线 `internal/history/opencode.go`）。
//!
//! 直接读 `~/.local/share/opencode/opencode.db` 而不是调 CLI：`opencode session
//! list` 只看当前工作目录，会把 Bridge 工作目录之外的会话全部藏起来。
//!
//! 结构：`session` 一行一个会话，`message` 存角色/模型/时间，`part` 存正文、
//! 思考与工具状态。工具调用的结果在同一个 part 的 `state.output` 里，解析时
//! 拆成独立的 `ROLE_TOOL` 消息，好让共享的配对逻辑结算调用状态。

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;

use crate::frames::{
    ContextUsage, Conversation, HistoryEntry, Message, Part, Role, TextPart, ThinkingPart,
    ToolCallPart, ToolCallStatus, ToolResultPart,
};
use crate::history::tool_status::reconcile_tool_call_statuses;
use crate::history::{
    Handle, HistoryError, Parser, SummaryCache, ToolCfg, env_or, expand_home, json_string, preview,
    truncate_output,
};

/// 一次性 `/btw` 会话的标题，列表与定位都要隐藏。
const BTW_TITLE: &str = "sidekick btw";
/// 列表最多返回的会话数（与基线一致）。
const LIST_MAX: i64 = 300;
/// 只读打开时的 busy timeout。
const BUSY_TIMEOUT_MS: u64 = 3_000;

/// OpenCode 解析器。
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenCodeParser;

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

fn is_btw_title(title: &str) -> bool {
    title.trim().eq_ignore_ascii_case(BTW_TITLE)
}

/// 把 `part.data` 转成部件，并把工具结果拆成独立消息。
///
/// 返回（消息本体部件, 结果部件列表）；两者都空表示该消息无内容。
fn convert_parts(part_data: &[String]) -> (Vec<Part>, Vec<Part>) {
    let mut parts: Vec<Part> = Vec::new();
    let mut results: Vec<Part> = Vec::new();
    for raw in part_data {
        let Ok(part) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        match part.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                if text.trim().is_empty() {
                    continue;
                }
                parts.push(Part::Text(TextPart {
                    text: text.to_owned(),
                }));
            }
            "reasoning" => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                if text.trim().is_empty() {
                    continue;
                }
                parts.push(Part::Thinking(ThinkingPart {
                    text: text.to_owned(),
                }));
            }
            "tool" => {
                let (call, result) = convert_tool(&part);
                if let Some(call) = call {
                    parts.push(call);
                }
                if let Some(result) = result {
                    results.push(result);
                }
            }
            _ => {}
        }
    }
    (parts, results)
}

fn convert_tool(part: &Value) -> (Option<Part>, Option<Part>) {
    let call_id = part
        .get("callID")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if call_id.is_empty() {
        return (None, None);
    }
    let state = part.get("state").unwrap_or(&Value::Null);
    let status_text = state.get("status").and_then(Value::as_str).unwrap_or("");
    let status = match status_text {
        "completed" => ToolCallStatus::Completed,
        "error" => ToolCallStatus::Failed,
        _ => ToolCallStatus::Running,
    };
    let call = Part::ToolCall(ToolCallPart {
        call_id: call_id.clone(),
        name: part
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        input_json: json_string(state.get("input")),
        status,
    });
    let output = state.get("output").and_then(Value::as_str).unwrap_or("");
    if output.trim().is_empty() {
        return (Some(call), None);
    }
    let (output, truncated) = truncate_output(output);
    let result = Part::ToolResult(ToolResultPart {
        call_id,
        output,
        is_error: status_text == "error",
        truncated,
    });
    (Some(call), Some(result))
}

/// 读取一个会话的全部消息。
///
/// # Errors
/// 数据库读取失败时返回 `Storage` 错误，会话不存在时返回 [`HistoryError::NotFound`]。
pub fn load_messages(db_path: &Path, conv_id: &str) -> Result<Vec<Message>, HistoryError> {
    if !db_path.exists() {
        return Err(HistoryError::NotFound);
    }
    let connection = open_ro(db_path)?;
    let mut message_statement = connection
        .prepare(
            "SELECT id, time_created, data FROM message
             WHERE session_id = ?1 ORDER BY time_created, id",
        )
        .map_err(|err| HistoryError::Storage(format!("prepare messages: {err}")))?;
    let mut rows = message_statement
        .query(params![conv_id])
        .map_err(|err| HistoryError::Storage(format!("query messages: {err}")))?;
    let mut messages_raw: Vec<(String, i64, String)> = Vec::new();
    loop {
        let row = rows
            .next()
            .map_err(|err| HistoryError::Storage(format!("read messages: {err}")))?;
        let Some(row) = row else {
            break;
        };
        messages_raw.push((
            row.get(0)
                .map_err(|err| HistoryError::Storage(format!("message id: {err}")))?,
            row.get(1)
                .map_err(|err| HistoryError::Storage(format!("time_created: {err}")))?,
            row.get(2)
                .map_err(|err| HistoryError::Storage(format!("message data: {err}")))?,
        ));
    }
    drop(rows);
    drop(message_statement);

    let mut part_statement = connection
        .prepare(
            "SELECT message_id, data FROM part
             WHERE session_id = ?1 ORDER BY time_created, id",
        )
        .map_err(|err| HistoryError::Storage(format!("prepare parts: {err}")))?;
    let mut part_rows = part_statement
        .query(params![conv_id])
        .map_err(|err| HistoryError::Storage(format!("query parts: {err}")))?;
    let mut parts_by_message: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    loop {
        let row = part_rows
            .next()
            .map_err(|err| HistoryError::Storage(format!("read parts: {err}")))?;
        let Some(row) = row else {
            break;
        };
        let message_id: String = row
            .get(0)
            .map_err(|err| HistoryError::Storage(format!("part message_id: {err}")))?;
        let data: String = row
            .get(1)
            .map_err(|err| HistoryError::Storage(format!("part data: {err}")))?;
        parts_by_message.entry(message_id).or_default().push(data);
    }
    drop(part_rows);
    drop(part_statement);

    let mut out: Vec<Message> = Vec::new();
    let mut seq = 0u64;
    for (message_id, created, raw) in messages_raw {
        let empty: Vec<String> = Vec::new();
        let part_data = parts_by_message.get(&message_id).unwrap_or(&empty);
        for message in convert_message(&message_id, created, &raw, part_data) {
            seq += 1;
            let mut message = message;
            message.seq = seq;
            out.push(message);
        }
    }
    reconcile_tool_call_statuses(&mut out);
    Ok(out)
}

fn convert_message(
    message_id: &str,
    created: i64,
    raw: &str,
    part_data: &[String],
) -> Vec<Message> {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let role = match data
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase()
        .trim()
    {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        _ => return Vec::new(),
    };
    let (parts, results) = convert_parts(part_data);
    if parts.is_empty() && results.is_empty() {
        return Vec::new();
    }
    let mut ts = data
        .get("time")
        .and_then(|time| time.get("created"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if ts == 0 {
        ts = created;
    }
    let model_id = data
        .get("model")
        .and_then(|model| model.get("modelID"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider_id = data
        .get("model")
        .and_then(|model| model.get("providerID"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = if provider_id.is_empty() || model_id.is_empty() {
        model_id.to_owned()
    } else {
        format!("{provider_id}/{model_id}")
    };
    let mut out = vec![Message {
        id: message_id.to_owned(),
        role,
        parts,
        created_unix_ms: ts,
        model: model.clone(),
        ..Default::default()
    }];
    for result in results {
        let call_id = match &result {
            Part::ToolResult(tool_result) => tool_result.call_id.clone(),
            _ => String::new(),
        };
        out.push(Message {
            id: format!("{message_id}-{call_id}"),
            role: Role::Tool,
            parts: vec![result],
            created_unix_ms: ts,
            model: model.clone(),
            ..Default::default()
        });
    }
    out
}

/// 读取会话最近一次有效回复的 token 用量（用于额度/上下文展示）。
///
/// 返回（provider, model, 用量）；没有可用数据时全部为空。
pub fn context_usage(db_path: &Path, conv_id: &str) -> Option<(String, String, ContextUsage)> {
    if !db_path.exists() || conv_id.is_empty() {
        return None;
    }
    let connection = open_ro(db_path).ok()?;
    let mut statement = connection
        .prepare(
            // 基线只读顶层 providerID/modelID；实际库里这两项在 model 对象内，
            // 因此这里同时回退到 model.providerID / model.modelID。
            "SELECT COALESCE(json_extract(data,'$.providerID'), json_extract(data,'$.model.providerID'), ''),
                    COALESCE(json_extract(data,'$.modelID'), json_extract(data,'$.model.modelID'), ''),
                    json_extract(data,'$.tokens')
             FROM message
             WHERE session_id = ?1 AND json_extract(data,'$.role') = 'assistant'
             ORDER BY time_created DESC, id DESC LIMIT 8",
        )
        .ok()?;
    let mut rows = statement.query(params![conv_id]).ok()?;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            _ => break,
        };
        let provider: String = row.get(0).unwrap_or_default();
        let model: String = row.get(1).unwrap_or_default();
        let raw: String = row.get(2).unwrap_or_default();
        let Ok(tokens) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let number = |key: &str| tokens.get(key).and_then(Value::as_u64).unwrap_or(0);
        let cache_read = tokens
            .get("cache")
            .and_then(|cache| cache.get("read"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write = tokens
            .get("cache")
            .and_then(|cache| cache.get("write"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut total = number("total");
        let input = number("input");
        let output = number("output");
        let reasoning = number("reasoning");
        if total == 0 {
            total = input
                .saturating_add(output)
                .saturating_add(reasoning)
                .saturating_add(cache_read)
                .saturating_add(cache_write);
        }
        if total == 0 {
            continue;
        }
        return Some((
            provider,
            model,
            ContextUsage {
                used_tokens: total,
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: cache_read,
                cache_write_tokens: cache_write,
                percent: -1,
                max_tokens: 0,
                cost_usd: 0.0,
                has_cost: false,
            },
        ));
    }
    None
}

impl Parser for OpenCodeParser {
    fn provider(&self) -> &'static str {
        "opencode"
    }

    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf> {
        let explicit = cfg.root.trim();
        if !explicit.is_empty() {
            return vec![PathBuf::from(expand_home(explicit, &cfg.home))];
        }
        let data_dir = env_or(cfg, "OPENCODE_DATA");
        if !data_dir.trim().is_empty() {
            return vec![Path::new(&expand_home(data_dir.trim(), &cfg.home)).join("opencode.db")];
        }
        let xdg = env_or(cfg, "XDG_DATA_HOME");
        if !xdg.trim().is_empty() {
            return vec![
                Path::new(&expand_home(xdg.trim(), &cfg.home))
                    .join("opencode")
                    .join("opencode.db"),
            ];
        }
        let home = expand_home("~", &cfg.home);
        if home.is_empty() || home == "~" {
            return Vec::new();
        }
        vec![
            Path::new(&home)
                .join(".local")
                .join("share")
                .join("opencode")
                .join("opencode.db"),
        ]
    }

    fn list(&self, root: &Path, _cache: &SummaryCache) -> Result<Vec<HistoryEntry>, HistoryError> {
        if !root.exists() {
            return Ok(Vec::new());
        }
        let connection = open_ro(root)?;
        let mut statement = connection
            .prepare(
                "SELECT id, COALESCE(directory, ''), COALESCE(title, ''),
                        time_created, time_updated
                 FROM session
                 WHERE COALESCE(time_archived, 0) = 0 AND parent_id IS NULL
                 ORDER BY time_updated DESC
                 LIMIT ?1",
            )
            .map_err(|err| HistoryError::Storage(format!("prepare sessions: {err}")))?;
        let mut rows = statement
            .query(params![LIST_MAX])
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
            let title: String = row
                .get(2)
                .map_err(|err| HistoryError::Storage(format!("title: {err}")))?;
            let created: i64 = row
                .get(3)
                .map_err(|err| HistoryError::Storage(format!("created: {err}")))?;
            let updated: i64 = row
                .get(4)
                .map_err(|err| HistoryError::Storage(format!("updated: {err}")))?;
            if is_btw_title(&title) {
                continue;
            }
            entries.push(HistoryEntry {
                conversation: Some(Box::new(Conversation {
                    id,
                    provider: "opencode".to_owned(),
                    resumable: true,
                })),
                tool: "opencode".to_owned(),
                cwd,
                title: preview(&title),
                created_unix_ms: created,
                updated_unix_ms: updated,
                ..Default::default()
            });
        }
        Ok(entries)
    }

    fn find(
        &self,
        root: &Path,
        conv_id: &str,
        _cache: &SummaryCache,
    ) -> Result<Handle, HistoryError> {
        let conv_id = conv_id.trim();
        if !conv_id.starts_with("ses_") {
            return Err(HistoryError::NotFound);
        }
        if !root.exists() {
            return Err(HistoryError::NotFound);
        }
        let connection = open_ro(root)?;
        let mut statement = connection
            .prepare(
                "SELECT COALESCE(directory, ''), COALESCE(title, '') FROM session WHERE id = ?1",
            )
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
        let title: String = row
            .get(1)
            .map_err(|err| HistoryError::Storage(format!("find title: {err}")))?;
        if is_btw_title(&title) {
            return Err(HistoryError::NotFound);
        }
        Ok(Handle {
            provider: "opencode".to_owned(),
            conversation_id: conv_id.to_owned(),
            path: root.to_path_buf(),
            cwd,
            resumable: true,
        })
    }

    fn snapshot(
        &self,
        handle: &Handle,
        _cache: &crate::history::incremental::TranscriptCache,
    ) -> Result<std::sync::Arc<Vec<Message>>, HistoryError> {
        let messages = load_messages(&handle.path, &handle.conversation_id)?;
        Ok(std::sync::Arc::new(messages))
    }

    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError> {
        let handle = handle.clone();
        let _ = load_messages(&handle.path, &handle.conversation_id)?;
        Ok(crate::history::watch::watch_messages(
            move || load_messages(&handle.path, &handle.conversation_id),
            poll,
        ))
    }
}
