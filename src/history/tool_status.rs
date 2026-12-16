//! 工具调用与结果的配对收尾（对照基线 `tool_status.go`）。
//!
//! Provider 解析出的是「原样」消息：工具调用可能只有开始没有结果，也可能在
//! 中途被下一条对话推进。这里按时间顺序配对，保证在途调用保持 RUNNING、
//! 出错结果标记 FAILED、没有结果的调用在对话继续时收尾为 COMPLETED。

use crate::frames::{Message, Part, Role, ToolCallStatus};

/// 交互式提问类工具名（这些调用不需要结果就视为结束）。
pub fn is_question_tool_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "ask_question" | "ask_user_question" | "askuserquestion" | "request_user_input"
    )
}

/// 原地配对工具调用与结果的状态。
pub fn reconcile_tool_call_statuses(messages: &mut [Message]) {
    let mut pending: Vec<(String, (usize, usize))> = Vec::new();

    for message_index in 0..messages.len() {
        let role = messages[message_index].role;
        let mut has_tool_result = false;
        let mut has_text = false;
        let mut has_tool_call = false;

        // 先收集本条的判定，避免在遍历 parts 时又去改别的消息。
        let mut results: Vec<(String, bool)> = Vec::new();
        for part in &messages[message_index].parts {
            match part {
                Part::ToolResult(result) => {
                    has_tool_result = true;
                    results.push((result.call_id.clone(), result.is_error));
                }
                Part::Text(text) if !text.text.trim().is_empty() => has_text = true,
                Part::ToolCall(_) => has_tool_call = true,
                _ => {}
            }
        }
        for (call_id, is_error) in results {
            if let Some(pos) = pending.iter().position(|(id, _)| *id == call_id) {
                let (_, (msg, part)) = pending.remove(pos);
                if let Some(Part::ToolCall(call)) = messages[msg].parts.get_mut(part) {
                    call.status = if is_error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    };
                }
            }
        }

        match role {
            Role::User => {
                if has_text && !has_tool_result {
                    finalize(&mut pending, messages);
                }
            }
            Role::Assistant => {
                if has_text && !has_tool_call {
                    finalize(&mut pending, messages);
                }
                for part_index in 0..messages[message_index].parts.len() {
                    let Some(Part::ToolCall(call)) = messages[message_index].parts.get(part_index)
                    else {
                        continue;
                    };
                    if is_question_tool_name(&call.name)
                        || matches!(
                            call.status,
                            ToolCallStatus::Failed | ToolCallStatus::Completed
                        )
                        || call.call_id.is_empty()
                    {
                        continue;
                    }
                    let call_id = call.call_id.clone();
                    if let Some(Part::ToolCall(call)) =
                        messages[message_index].parts.get_mut(part_index)
                    {
                        call.status = ToolCallStatus::Running;
                    }
                    pending.push((call_id, (message_index, part_index)));
                }
            }
            _ => {}
        }
    }
}

fn finalize(pending: &mut Vec<(String, (usize, usize))>, messages: &mut [Message]) {
    for (_, (msg, part)) in pending.drain(..) {
        if let Some(Part::ToolCall(call)) = messages[msg].parts.get_mut(part)
            && matches!(
                call.status,
                ToolCallStatus::Running | ToolCallStatus::Pending
            )
        {
            call.status = ToolCallStatus::Completed;
        }
    }
}
