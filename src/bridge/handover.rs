//! 会话交接（对照基线 `handover.go`）。
//!
//! 把工作从 `source_session_id` 交给同一台机器上的另一个 Agent（或既有会话）：
//! 打包用户指令 + 最近对话/终端上下文，并写一份**不含对话内容**的
//! `agent-references/<id>.md`，供新 Agent 反查仍在运行的旧 Agent。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::frames::{Message, Part, Role};

/// 交接备注上限（32 KiB）。
pub const MAX_HANDOVER_NOTE_BYTES: usize = 32 * 1024;
/// 上下文总上限（2400 字节）。
pub const MAX_HANDOVER_CONTEXT_BYTES: usize = 2400;
/// 单轮上限（600 字节）。
pub const MAX_HANDOVER_TURN_BYTES: usize = 600;
/// 最多携带的历史轮数。
pub const MAX_HANDOVER_TURNS: usize = 6;
/// 终端捕获最多保留的行数。
pub const MAX_CAPTURE_LINES: usize = 20;

/// 按字节截断并追加省略号（只切在字符边界）。
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut cut = max_bytes.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// 取尾部 `max_bytes` 并加前导标记（只切在字符边界）。
pub fn tail_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…\n{}", &text[start..])
}

/// 引用 id 是否只含安全字符（`A-Za-z0-9_.-`）。
pub fn ref_id_safe(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

/// 交接的语义去重键（重试不会启动第二个会话）。
pub fn dedupe_key(
    source_session_id: &str,
    target_tool: &str,
    target_session_id: &str,
    note: &str,
) -> String {
    format!("handover\u{0}{source_session_id}\u{0}{target_tool}\u{0}{target_session_id}\u{0}{note}")
}

/// 引用文件 id：SID 里合法的实例号优先，否则 `sha256(tool\x1fsid)` 前 8 字节。
pub fn reference_id(source_sid: &str, source_tool: &str) -> String {
    if let Some(parsed) = crate::sid::parse_sid(source_sid)
        && let Some(instance) = parsed.instance_id
        && ref_id_safe(instance)
    {
        return instance.to_owned();
    }
    let mut hasher = Sha256::new();
    hasher.update(source_tool.as_bytes());
    hasher.update([0x1f]);
    hasher.update(source_sid.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 生成引用文件内容（不含任何对话正文）。
pub fn agent_reference_markdown(
    source_sid: &str,
    source_tool: &str,
    source_conversation_id: &str,
    cwd: &str,
    reference_id: &str,
    native_data_path: Option<&str>,
) -> String {
    let session_identity = if source_conversation_id.is_empty() {
        source_sid
    } else {
        source_conversation_id
    };
    let mut lines: Vec<String> = vec![
        "# Sidekick Running Agent Reference".to_owned(),
        String::new(),
        "This file identifies a running agent. It intentionally contains no conversation content."
            .to_owned(),
        String::new(),
        format!("- Agent: `{source_tool}`"),
        format!("- Provider: `{source_tool}`"),
        format!("- Session: `{session_identity}`"),
        format!("- Sidekick session: `{source_sid}`"),
        format!("- Instance: `{reference_id}`"),
        format!("- Working directory: `{cwd}`"),
    ];
    if !source_conversation_id.is_empty() {
        lines.push(format!(
            "- Native conversation: `{source_tool}:{source_conversation_id}`"
        ));
        if let Some(path) = native_data_path {
            lines.push(format!("- Provider conversation data: `{path}`"));
        }
    }
    lines.extend([
        String::new(),
        "Query the running agent only when its information is needed:".to_owned(),
        String::new(),
        "```sh".to_owned(),
        format!("sidekick-bridge ctl capture {source_sid:?}"),
        "```".to_owned(),
    ]);
    format!("{}\n", lines.join("\n"))
}

/// 写入引用文件（0600），返回路径；无状态目录或写入失败返回 `None`。
pub fn write_agent_reference(
    state_dir: &str,
    source_sid: &str,
    source_tool: &str,
    source_conversation_id: &str,
    cwd: &str,
    native_data_path: Option<&str>,
) -> Option<PathBuf> {
    if state_dir.trim().is_empty() || source_sid.trim().is_empty() {
        return None;
    }
    let id = reference_id(source_sid, source_tool);
    let dir = Path::new(state_dir).join("agent-references");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{id}.md"));
    let body = agent_reference_markdown(
        source_sid,
        source_tool,
        source_conversation_id,
        cwd,
        &id,
        native_data_path,
    );
    let mut file = std::fs::File::create(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .ok()?;
    }
    use std::io::Write;
    file.write_all(body.as_bytes()).ok()?;
    Some(path)
}

/// 从结构化消息里收集最近几轮上下文（空返回空串）。
pub fn collect_context_from_messages(messages: &[Message]) -> String {
    let mut turns = Vec::new();
    let mut remaining = MAX_HANDOVER_CONTEXT_BYTES;
    for message in messages.iter().rev() {
        let role = match message.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            _ => continue,
        };
        let mut body = String::new();
        for part in &message.parts {
            if let Part::Text(text) = part {
                let text = text.text.trim();
                if text.is_empty() {
                    continue;
                }
                if !body.is_empty() {
                    body.push('\n');
                }
                let room = MAX_HANDOVER_TURN_BYTES.saturating_sub(body.len());
                body.push_str(&text[..text.floor_char_boundary(room.min(text.len()))]);
                if text.len() > room || body.len() >= MAX_HANDOVER_TURN_BYTES {
                    break;
                }
            }
        }
        if body.is_empty() {
            continue;
        }
        let turn = format!("[{role}] {body}");
        let cost = turn.len() + if turns.is_empty() { 0 } else { 2 };
        if cost > remaining {
            break;
        }
        turns.push(turn);
        remaining -= cost;
        if turns.len() == MAX_HANDOVER_TURNS {
            break;
        }
    }
    turns.reverse();
    turns.join("\n\n")
}

/// 从终端捕获里收集上下文：剥 ANSI、去空行、保留最后 20 行、按上限截尾。
pub fn collect_context_from_capture(capture: &str) -> String {
    let cleaned = crate::bridge::dialog::strip_ansi(capture).replace("\r\n", "\n");
    let mut lines: Vec<&str> = Vec::new();
    for line in cleaned.split('\n') {
        let trimmed = line.trim_end_matches([' ', '\t']);
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() > MAX_CAPTURE_LINES {
        lines = lines.split_off(lines.len() - MAX_CAPTURE_LINES);
    }
    let joined = lines.join("\n");
    if joined.len() > MAX_HANDOVER_CONTEXT_BYTES {
        return tail_utf8(&joined, MAX_HANDOVER_CONTEXT_BYTES - "…\n".len());
    }
    joined
}

/// 交接备注是否超限。
pub fn note_within_limit(note: &str) -> bool {
    note.trim().len() <= MAX_HANDOVER_NOTE_BYTES
}
