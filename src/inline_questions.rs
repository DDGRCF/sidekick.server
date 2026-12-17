//! Pi 扩展问答、Codex 原生问答和异步提问共享工具调用标识，回放时无需猜测用户文本。
use crate::frames::{
    Message, Part, Role, RuntimeRequest, ToolCallPart, ToolCallStatus, ToolResultPart,
};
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

// rollout 中异步提问也可能以函数调用保存。把调用编号统一到实时事件的命名空间。
pub(crate) fn async_function(name: &str, id: &str, arguments: &str) -> Option<Part> {
    if !matches!(
        name,
        "request_user_input_async" | "functions.request_user_input_async"
    ) || id.is_empty()
    {
        return None;
    }
    let mut input: Value = serde_json::from_str(arguments).ok()?;
    input
        .as_object_mut()?
        .insert("id".into(), Value::String(id.into()));
    let (key, questions) = async_questions(&input)?;
    Some(call(&key, &questions))
}

fn previous_part<'a>(previous: &'a [Message], id: &str) -> Option<&'a Part> {
    previous
        .iter()
        .rev()
        .flat_map(|m| m.parts.iter().rev())
        .find(|p| match p {
            Part::ToolCall(c) => c.call_id == id && c.name == "request_user_input",
            Part::ToolResult(r) => r.call_id == id,
            _ => false,
        })
}

// 只有完整的内部信封才能在缺失原问题时重建问答。普通 JSON、混合内容与附件原样保留。
fn complete_envelope(data: &Value) -> bool {
    let (Some(fields), Some(questions), Some(answers)) = (
        data.as_object(),
        data["questions"].as_array(),
        data["answers"].as_object(),
    ) else {
        return false;
    };
    fields.len() == 3
        && !questions.is_empty()
        && questions.len() == answers.len()
        && questions.iter().enumerate().all(|(i, q)| {
            let key = format!("q{}", i + 1);
            q.as_object().is_some_and(|o| o.len() == 2)
                && q["id"] == key
                && q["question"].as_str().is_some_and(|s| !s.trim().is_empty())
                && answers.get(&key).is_some_and(|a| {
                    a.as_object().is_some_and(|o| o.len() == 1)
                        && a["answers"]
                            .as_array()
                            .is_some_and(|xs| !xs.is_empty() && xs.iter().all(Value::is_string))
                })
        })
}

// 返回是否保留本行。异步提交回执不代表用户已作答，重复投递也不占消息序号。
pub(crate) fn replay(message: &mut Message, previous: &[Message]) -> bool {
    if let [Part::ToolResult(receipt)] = message.parts.as_slice()
        && receipt.output.len() < 256
        && receipt.output.contains("accepted")
        && serde_json::from_str::<Value>(&receipt.output)
            .is_ok_and(|v| v == json!({"accepted":true}))
        && previous_part(previous, &format!("{ASYNC}{}", receipt.call_id)).is_some()
    {
        return false;
    }
    let [Part::Text(text)] = message.parts.as_slice() else {
        return true;
    };
    if message.role != Role::User
        || !text.text.starts_with('{')
        || !text.text.contains("\"sidekick_answer_v1\"")
    {
        return true;
    }
    let Ok(data) = serde_json::from_str::<Value>(&text.text) else {
        return true;
    };
    let Some(id) = data["sidekick_answer_v1"]
        .as_str()
        .filter(|s| s.starts_with(ASYNC) && s.len() > ASYNC.len())
    else {
        return true;
    };
    if !complete_envelope(&data) {
        return true;
    }
    let output = json!({"answers":data["answers"]}).to_string();
    match previous_part(previous, id) {
        Some(Part::ToolResult(existing)) => return existing.output != output,
        Some(Part::ToolCall(_)) => {
            message.role = Role::Tool;
            message.parts = vec![result(id, output)];
        }
        _ => {
            message.role = Role::Assistant;
            message.parts = vec![call(id, &data), result(id, output)];
        }
    }
    true
}
