//! Pi 扩展问答、Codex 原生问答和异步提问共享工具调用标识，回放时无需猜测用户文本。
use crate::frames::{Part, RuntimeRequest, ToolCallPart, ToolCallStatus, ToolResultPart};
use serde_json::{Value, json};

pub(crate) const ASYNC: &str = "codex-async-";

pub(crate) fn async_questions(item: &Value) -> Option<(String, Value)> {
    let id = item["id"].as_str().filter(|s| !s.is_empty())?;
    let questions: Vec<_> = item["questions"]
        .as_array()?
        .iter()
        .enumerate()
        .filter_map(|(i, q)| {
            let title = q["title"].as_str()?.trim();
            if title.is_empty() {
                return None;
            }
            let options: Vec<_> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| json!({"label":s}))
                .collect();
            Some(json!({"id":format!("q{}",i+1),"question":title,"options":options,"isOther":true}))
        })
        .collect();
    (!questions.is_empty()).then(|| (format!("{ASYNC}{id}"), json!({"questions":questions})))
}

pub(crate) fn call(id: &str, input: &Value) -> Part {
    Part::ToolCall(ToolCallPart {
        call_id: id.into(),
        name: "request_user_input".into(),
        input_json: json!({"questions":input["questions"]}).to_string(),
        status: ToolCallStatus::Completed,
    })
}

pub(crate) fn result(id: &str, output: String) -> Part {
    Part::ToolResult(ToolResultPart {
        call_id: id.into(),
        output,
        ..Default::default()
    })
}

pub(crate) fn async_input(req: &RuntimeRequest, answers: &Value) -> String {
    let questions: Vec<_> = req
        .questions
        .iter()
        .map(|q| json!({"id":q.id,"question":q.question}))
        .collect();
    json!({"sidekick_answer_v1":req.request_id,"questions":questions,"answers":answers}).to_string()
}

// 只还原带明确来源的单文本消息，普通用户原文与附件始终保留。
pub(crate) fn replay(parts: &[Part], previous: &[crate::frames::Message]) -> Option<Part> {
    let [Part::Text(text)] = parts else {
        return None;
    };
    if !text.text.starts_with('{') || !text.text.contains("\"sidekick_answer_v1\"") {
        return None;
    }
    let data: Value = serde_json::from_str(&text.text).ok()?;
    let id = data["sidekick_answer_v1"].as_str()?;
    let answers = data["answers"].as_object()?;
    if !id.starts_with(ASYNC) || answers.is_empty() {
        return None;
    }
    let found = previous
        .iter()
        .rev()
        .flat_map(|m| &m.parts)
        .find(|p| match p {
            Part::ToolCall(c) => c.call_id == id && c.name == "request_user_input",
            Part::ToolResult(r) => r.call_id == id,
            _ => false,
        })?;
    matches!(found, Part::ToolCall(_)).then(|| result(id, json!({"answers":answers}).to_string()))
}
