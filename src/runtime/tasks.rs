//! 将独立任务通知压缩为可回放的状态快照。只传标识和状态，不复制子任务输出。
use super::DriverEvent;
use crate::frames::{Message, Part, Role, ToolCallPart, ToolCallStatus};
use serde_json::{Value, json};

fn id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 512)
}

pub(super) fn claude(value: &Value) -> Option<DriverEvent> {
    let task = id(&value["task_id"])?;
    let state = match value["subtype"].as_str()? {
        "task_started" | "task_progress" => "running",
        "task_notification" => match value["status"].as_str()? {
            status @ ("completed" | "failed" | "stopped") => status,
            _ => return None,
        },
        _ => return None,
    };
    let call = id(&value["tool_use_id"]).unwrap_or_default();
    let key = format!("sidekick:task:{task}:{state}");
    Some(DriverEvent::Message(Box::new(Message {
        id: key.clone(),
        role: Role::Assistant,
        parts: vec![Part::ToolCall(ToolCallPart {
            call_id: key,
            name: "background_task_state".into(),
            input_json: json!({"taskId":task,"callId":call,"state":state}).to_string(),
            status: ToolCallStatus::Completed,
        })],
        ..Default::default()
    })))
}

pub(super) fn is_task(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "agent"
            | "task"
            | "subagent"
            | "sub_agent"
            | "spawn_agent"
            | "delegate"
            | "delegate_task"
            | "manage_task"
            | "run_subagent"
            | "launch_agent"
            | "background_task"
            | "task_output"
            | "taskoutput"
            | "taskstop"
            | "task_stop"
    )
}

// ACP 的 title 可以是可读描述。优先使用明确的工具名或子任务专有参数。
pub(super) fn acp_name(update: &Value) -> Option<&str> {
    let input = &update["rawInput"];
    for field in [
        &update["toolName"],
        &update["_meta"]["toolName"],
        &update["title"],
    ] {
        if let Some(name) = id(field).filter(|s| is_task(s)) {
            return Some(name);
        }
    }
    if input["subagent_type"].is_string() || input["subagentType"].is_string() {
        return Some("subagent");
    }
    if input["TaskId"].is_string() && input["Action"].is_string() {
        return Some("manage_task");
    }
    None
}

// 提取已知结构，避免将完整 rawOutput 或 metadata 放入增量消息。
pub(super) fn fields(output: &Value) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    for obj in [
        output,
        &output["metadata"],
        &output["details"],
        &output["task"],
    ] {
        for key in [
            "task_id",
            "taskId",
            "TaskId",
            "agent_id",
            "agentId",
            "sessionId",
            "sessionID",
            "session_id",
            "status",
            "Status",
            "state",
            "taskStatus",
            "backgroundTaskId",
        ] {
            if let Some(v) = id(&obj[key]) {
                fields.entry(key).or_insert_with(|| Value::from(v));
            }
        }
    }
    fields
}
