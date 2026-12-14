//! 统一翻译器的纯逻辑（对照基线 `translator.go`）。
//!
//! 适配器把原生事件转成 [`Event`]；这里提供消息判定、运行中工具状态标签与
//! 「由已提交消息推断当前草稿」的规则——后者是手机端流式气泡的唯一来源。

use std::path::Path;

use serde_json::Value;

use crate::frames::{Message, Part, Role, StreamingDraft, ToolCallStatus};

/// 适配器产出的一条结构化更新（四者择一）。
#[derive(Clone, Debug, Default)]
pub struct Event {
    /// 已提交消息。
    pub message: Option<Message>,
    /// 草稿更新。
    pub draft: Option<StreamingDraft>,
    /// 要求订阅方重置（如切换会话）。
    pub reset: bool,
    /// 错误文案。
    pub error: Option<String>,
}

/// 观察请求：解析器句柄与可选的 sideband 路径。
#[derive(Clone, Debug, Default)]
pub struct WatchRequest {
    /// 工具名。
    pub tool: String,
    /// 原生会话 id。
    pub conversation_id: String,
    /// 转录路径。
    pub path: String,
    /// 状态目录。
    pub state_dir: String,
    /// sideband control 路径。
    pub control_path: String,
}

/// 适配器注册表键（`agy` 归一为 `antigravity`）。
pub fn canonical_tool(tool: &str) -> String {
    let lowered = tool.trim().to_lowercase();
    if lowered == "agy" {
        "antigravity".to_owned()
    } else {
        lowered
    }
}

/// 消息是否包含非空文本片段。
pub fn message_has_text(message: &Message) -> bool {
    message.parts.iter().any(|part| match part {
        Part::Text(text) => !text.text.trim().is_empty(),
        _ => false,
    })
}

/// 正在运行/待运行的工具状态标签（`正在运行 read · a.rs…`）。
pub fn format_running_tool_status(message: &Message) -> String {
    for part in &message.parts {
        let Part::ToolCall(call) = part else {
            continue;
        };
        if !matches!(
            call.status,
            ToolCallStatus::Running | ToolCallStatus::Pending
        ) {
            continue;
        }
        let name = if call.name.trim().is_empty() {
            "tool"
        } else {
            call.name.trim()
        };
        let target = extract_tool_draft_target(&call.input_json);
        if target.is_empty() {
            return format!("正在运行 {name}…");
        }
        return format!("正在运行 {name} · {target}…");
    }
    String::new()
}

/// 从工具入参 JSON 里提炼一句可读目标（路径取 basename、多行取首行、28 字截断）。
pub fn extract_tool_draft_target(raw_json: &str) -> String {
    let trimmed = raw_json.trim();
    if !trimmed.starts_with('{') {
        return String::new();
    }
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(trimmed) else {
        return String::new();
    };
    for key in [
        "toolSummary",
        "Path",
        "path",
        "file_path",
        "CommandLine",
        "command",
        "cmd",
        "pattern",
        "query",
        "Description",
    ] {
        let Some(Value::String(raw)) = object.get(key) else {
            continue;
        };
        let mut text = raw.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        if matches!(key, "Path" | "path" | "file_path") {
            text = Path::new(&text)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or(text);
        }
        if let Some(first_line) = text.split('\n').next() {
            text = first_line.trim().to_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        if chars.len() > 28 {
            text = format!("{}…", chars[..27].iter().collect::<String>());
        }
        return text;
    }
    String::new()
}

/// 是否包含交互式提问工具调用。
pub fn message_has_interactive_question(message: &Message) -> bool {
    message.parts.iter().any(|part| match part {
        Part::ToolCall(call) => matches!(
            call.name.trim().to_lowercase().as_str(),
            "ask_user_question" | "askuserquestion" | "ask_question"
        ),
        _ => false,
    })
}

/// 是否包含非提问类工具调用。
pub fn message_has_non_question_tool_call(message: &Message) -> bool {
    message.parts.iter().any(|part| match part {
        Part::ToolCall(call) => !matches!(
            call.name.trim().to_lowercase().as_str(),
            "ask_user_question" | "askuserquestion" | "ask_question"
        ),
        _ => false,
    })
}

/// 仅由已提交消息推断当前草稿；返回 `None` 表示不应改变草稿。
pub fn infer_draft_details(message: &Message, default_model: &str) -> Option<StreamingDraft> {
    let model = if message.model.is_empty() {
        default_model.to_owned()
    } else {
        message.model.clone()
    };
    let draft = |active: bool, status: &str| StreamingDraft {
        active,
        model: model.clone(),
        status: status.to_owned(),
        ..Default::default()
    };
    match message.role {
        Role::User => Some(draft(true, "思考中…")),
        Role::Tool => Some(draft(true, "思考下一步…")),
        Role::Assistant => {
            if message_has_interactive_question(message) {
                return Some(draft(false, ""));
            }
            let running = format_running_tool_status(message);
            if !running.is_empty() {
                return Some(draft(true, &running));
            }
            if message_has_non_question_tool_call(message) {
                // 助手先说话再调工具：保持轮次活跃，连续步骤不被拆开。
                return Some(draft(true, "执行工具中…"));
            }
            if message_has_text(message) {
                return Some(draft(false, ""));
            }
            // 只有思考内容的助手消息：轮次仍在进行。
            Some(draft(true, "思考中…"))
        }
        _ => None,
    }
}
