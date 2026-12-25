//! 工作线程测试使用合成模型响应。回环网络和真实 SSE 解码另由 rig_provider 测试。
use rig_core::{
    completion::CompletionResponse,
    message::{AssistantContent, Origin, ToolCall, ToolFunction, ToolName},
};
use serde_json::{Value, json};
use std::time::Duration;

pub(in crate::bridge::remote_handler::rig) fn response(
    choice: Vec<AssistantContent>,
) -> CompletionResponse {
    CompletionResponse::new(
        choice,
        Default::default(),
        Origin::new("fixture", "test", "test"),
        Value::Null,
    )
}
pub(in crate::bridge::remote_handler::rig) fn tool(
    id: &str,
    name: &str,
    args: Value,
) -> Option<AssistantContent> {
    Some(AssistantContent::ToolCall(ToolCall::from_wire(
        id,
        ToolFunction::new(ToolName::new(name).ok()?, args),
    )))
}
pub(in crate::bridge::remote_handler::rig) fn text(content: &str) -> CompletionResponse {
    response(vec![AssistantContent::text(content)])
}

pub(in crate::bridge::remote_handler::rig) fn send(
    _selected: &str,
    body: &crate::bridge::rig_provider::Prompt,
    timeout: Duration,
    cancelled: &impl Fn() -> bool,
    update: &mut impl FnMut(&str),
) -> crate::bridge::rig_provider::Reply {
    use crate::bridge::rig_provider::Failure;
    if cancelled() {
        return Err(Failure::Cancelled);
    }
    if timeout.is_zero() {
        return Err(Failure::Timeout);
    }
    let query = body
        .input
        .get("dialogue")
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().rev().find(|r| r[0] == "user"))
        .and_then(|r| r[1].as_str())
        .unwrap_or_default();
    if let Some(status) = query.strip_prefix("synthetic-status-") {
        return crate::bridge::rig_provider::tests::status_reply(
            body,
            status.parse().map_err(|_| Failure::Invalid)?,
            update,
            cancelled,
        );
    }
    if query == "synthetic-loopback" {
        return crate::bridge::rig_provider::tests::read_then_reply(body, update, cancelled);
    }

    simulated(body).ok_or(Failure::Invalid)
}

fn simulated(body: &crate::bridge::rig_provider::Prompt) -> Option<CompletionResponse> {
    let input = &body.input;
    if input["operation"] == "verify_delivery" {
        assert!(body.tools.is_empty() && body.history.is_empty());
        return Some(text(match input["reply"].as_str()? {
            "fresh reply" | "delivered" => "ACCEPT",
            "only half complete" => "REWORK",
            _ => "BLOCKED",
        }));
    }
    let history = &body.history;
    let data = json!([
        input,
        history
            .iter()
            .map(std::sync::Arc::as_ref)
            .collect::<Vec<_>>()
    ])
    .to_string();
    if ["hidden-marker", "outside.md", "credentials.json"]
        .iter()
        .any(|v| data.contains(v))
    {
        return None;
    }
    let text = |s: &str| Some(text(s));
    let object = |value: Value| text(&value.to_string());
    let call = |name: &str, args: Value| {
        Some(response(vec![tool(
            &format!("test-{}-{}", input["tasks_left"], history.len()),
            name,
            args,
        )?]))
    };
    if input.is_string() {
        assert!(body.tools.is_empty());
        if data.contains("bad-summary") {
            return object(json!({"task":{"tool":"pi","instruction":"inspect"}}));
        }
        return text(if data.contains("prior-note") {
            "## Goal\nupdated note"
        } else {
            "## Goal\nsynthetic summary"
        });
    }
    let operation = input["operation"].as_str()?;
    if operation == "suggest" {
        return object(json!({"suggestions":["检查结果？","检查结果？"," "]}));
    }
    if operation == "reflect_memory" {
        if data.contains("synthetic-recheck") {
            if input["searches"].as_array()?.is_empty() {
                return object(json!({"tool_call":{"name":"recall","query":"Atlas"}}));
            }
            return object(json!({"reply":"checked via memory loop","citations":[1]}));
        }
        return object(json!({"reply":"grounded in synthetic evidence","citations":[1]}));
    }
    let query = input["dialogue"]
        .as_array()?
        .iter()
        .rev()
        .find(|row| row[0] == "user")?[1]
        .as_str()?;
    let last = history.last().and_then(|g| match g.as_ref() {
        rig_core::message::Message::User { content } => content.first()?.as_tool_result(),
        _ => None,
    });
    if query == "synthetic-discovery" {
        assert!(input.get("selected_skill").is_none());
        if input.get("available_skills").is_none() {
            return text("no index");
        }
        if data.contains("second-page") {
            return text("loaded both pages");
        }
        if data.contains("\"next_offset\":8192") {
            return call("read_skill", json!({"skill":"sample","offset":8192}));
        }
        if last.is_some_and(|row| row.name.as_str() == "list_skills") {
            return call("read_skill", json!({"skill":"sample"}));
        }
        return call("list_skills", json!({}));
    }
    if query == "synthetic-skill" {
        return text(
            if input["selected_skill"]
                .to_string()
                .contains("skill-body-marker")
            {
                "skill applied"
            } else {
                "no skill"
            },
        );
    }
    if query.starts_with("synthetic-retain") {
        return call(
            "propose_memory",
            json!({"reply":"review","facts":[{"fact_type":"world","text":"prefer Rust"},{"fact_type":"observation","text":"Orion uses Atlas CI","source_fact_ids":input["memory_source_ids"]},{"fact_type":"observation","text":"invented","source_fact_ids":["missing","foreign"]}]}),
        );
    }
    if query == "synthetic-preference" {
        return call(
            "propose_memory",
            json!({"reply":"review","facts":[{"fact_type":"world","text":query}]}),
        );
    }
    if query == "synthetic-guidance" {
        return text("redirected");
    }
    if matches!(query, "synthetic-write" | "synthetic-command") {
        if let Some(row) = last {
            return text(if row.is_error { "declined" } else { "complete" });
        }
        return if query == "synthetic-command" {
            call("shell", json!({"command":"printf synthetic"}))
        } else {
            call("write", json!({"path":"note.md","content":"synthetic"}))
        };
    }
    if query == "synthetic-spin" {
        return call("list_agents", json!({}));
    }
    let delegate = |reply: &str| {
        call(
            "delegate",
            json!({"reply":reply,"task":{"tool":"pi","instruction":"inspect"}}),
        )
    };
    if operation == "reflect" {
        if query == "synthetic-loop" {
            if input["tasks_left"] == 1 {
                return text("已补查");
            }
            if data.contains("report-evidence") {
                return delegate("已核对产物，补查遗漏");
            }
            if data.contains("report.md") {
                return call("read_artifact", json!({"artifact":0}));
            }
            if last.is_some_and(|row| row.name.as_str() == "list_agents") {
                return call("read_conversation", json!({"agent":0}));
            }
            return call("list_agents", json!({}));
        }
        if data.contains("independent") && data.contains("sid-pi") {
            return text("已独立");
        }
        return None;
    }
    delegate("检查")
}
