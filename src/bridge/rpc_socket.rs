//! RPC 会话的本地控制 socket 协议辅助（对照基线 `rpc_socket.go`）。
//!
//! 负责消息锚点（改写过也能检测）、工具输出摘要、事件 → 控制帧 JSON 的映射。

use sha2::{Digest, Sha256};

use crate::frames::{
    Message, Part, Role, Session, SessionActivity, ToolCallStatus, ToolResultPart,
};

/// 角色名（去掉 `ROLE_` 前缀，与 proto 枚举一致）。
pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Unspecified => "UNSPECIFIED",
        Role::User => "USER",
        Role::Assistant => "ASSISTANT",
        Role::System => "SYSTEM",
        Role::Tool => "TOOL",
        Role::Unknown(_) => "UNKNOWN",
    }
}

/// 工具调用状态的小写名（去掉 `TOOL_CALL_STATUS_` 前缀）。
pub fn tool_status_name(status: ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Unspecified => "unspecified",
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::Running => "running",
        ToolCallStatus::Completed => "completed",
        ToolCallStatus::Failed => "failed",
        ToolCallStatus::Unknown(_) => "unknown",
    }
}

/// 活动名（去掉 `SESSION_ACTIVITY_` 前缀）。
pub fn activity_name(activity: SessionActivity) -> &'static str {
    match activity {
        SessionActivity::Unspecified => "UNSPECIFIED",
        SessionActivity::Idle => "IDLE",
        SessionActivity::Working => "WORKING",
        SessionActivity::WaitingApproval => "WAITING_APPROVAL",
        SessionActivity::WaitingInput => "WAITING_INPUT",
        SessionActivity::Error => "ERROR",
        SessionActivity::Unknown(_) => "UNKNOWN",
    }
}

/// 消息锚点：确定性 protobuf 编码的 SHA-256 前 12 字节（24 位十六进制）。
///
/// 转录被改写但长度不变时也能检测出来。
pub fn message_anchor(message: &Message) -> String {
    let raw = message.encode();
    let digest = Sha256::digest(&raw);
    digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 工具结果摘要：`Completed · 输出` / `Failed · 输出`，按字节上限在字符边界截断。
pub fn tool_output(result: &ToolResultPart, limit: usize) -> String {
    let label = if result.is_error {
        "Failed"
    } else {
        "Completed"
    };
    let output = truncate_on_char_boundary(&result.output, limit);
    let mut text = format!("{label} · {output}");
    if result.truncated {
        text.push_str(" [truncated]");
    }
    text
}

fn truncate_on_char_boundary(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut cut = limit.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// 校验 `after` 位置的消息是否就是客户端预期的锚点（否则需要重置）。
///
/// `after == 0` 或消息数量不对、seq 不符、锚点不符都返回 `None`。
pub fn rpc_anchor<'a>(messages: &'a [Message], after: u64, anchor: &str) -> Option<&'a Message> {
    if after == 0 || messages.len() != 1 {
        return None;
    }
    let message = &messages[0];
    if message.seq != after {
        return None;
    }
    if !anchor.is_empty() && message_anchor(message) != anchor {
        return None;
    }
    Some(message)
}

/// `watchRPC` 推送的事件类别。
#[derive(Clone, Debug, PartialEq)]
pub enum ControlEvent {
    /// 转录重置。
    Reset,
    /// 完整消息。
    Message(Box<Message>),
    /// 流式草稿。
    Draft {
        /// 是否仍在生成。
        active: bool,
        /// 当前文本。
        text: String,
        /// 状态文案。
        status: String,
    },
    /// 运行时请求（审批/提问）。
    Request {
        /// 标题。
        title: String,
        /// 是否已解决。
        resolved: bool,
    },
    /// 会话元数据更新。
    Updated(Box<Session>),
    /// 运行状态变化。
    Config {
        /// 是否正在运行。
        running: bool,
    },
}

/// 把一条事件映射为控制帧 JSON；未知/空事件返回 `None`。
pub fn control_event_frame(event: &ControlEvent) -> Option<serde_json::Value> {
    let mut frame = serde_json::Map::new();
    frame.insert("ok".to_owned(), serde_json::Value::Bool(true));
    match event {
        ControlEvent::Reset => {
            frame.insert("reset".to_owned(), serde_json::Value::Bool(true));
        }
        ControlEvent::Message(message) => {
            let mut parts: Vec<String> = Vec::new();
            for part in &message.parts {
                match part {
                    Part::Text(text) => parts.push(text.text.clone()),
                    Part::ToolCall(call) => parts.push(format!(
                        "› {} · {}",
                        call.name,
                        tool_status_name(call.status)
                    )),
                    Part::ToolResult(result) => {
                        frame.insert("result".to_owned(), serde_json::Value::Bool(true));
                        parts.push(tool_output(result, 320));
                    }
                    Part::SystemEvent(system) => parts.push(system.title.clone()),
                    Part::Media(_) => parts.push("[Attachment]".to_owned()),
                    _ => {}
                }
            }
            frame.insert("seq".to_owned(), serde_json::Value::from(message.seq));
            frame.insert(
                "anchor".to_owned(),
                serde_json::Value::String(message_anchor(message)),
            );
            frame.insert(
                "role".to_owned(),
                serde_json::Value::String(role_name(message.role).to_owned()),
            );
            frame.insert(
                "text".to_owned(),
                serde_json::Value::String(parts.join("\n")),
            );
        }
        ControlEvent::Draft {
            active,
            text,
            status,
        } => {
            frame.insert("draft".to_owned(), serde_json::Value::Bool(*active));
            frame.insert("text".to_owned(), serde_json::Value::String(text.clone()));
            frame.insert(
                "status".to_owned(),
                serde_json::Value::String(status.clone()),
            );
        }
        ControlEvent::Request { title, resolved } => {
            frame.insert(
                "request".to_owned(),
                serde_json::Value::String(title.clone()),
            );
            frame.insert("resolved".to_owned(), serde_json::Value::Bool(*resolved));
        }
        ControlEvent::Updated(session) => {
            // 基线发完整 proto JSON；这里发结构化子集（接线时可按需扩展字段）。
            frame.insert(
                "session".to_owned(),
                serde_json::json!({
                    "id": session.id,
                    "tool": session.tool,
                    "cwd": session.cwd,
                    "live": session.live,
                    "activity": activity_name(session.activity),
                    "status_text": session.status_text,
                }),
            );
        }
        ControlEvent::Config { running } => {
            frame.insert("running".to_owned(), serde_json::Value::Bool(*running));
        }
    }
    Some(serde_json::Value::Object(frame))
}
