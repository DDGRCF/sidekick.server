//! Claude stream-json 驱动：流式增量、消息提交、工具结果、权限控制请求与用量。
#![forbid(unsafe_code)]

use sidekick_core::frames::{Part, Role, RuntimeMode, ToolCallStatus};
use sidekick_core::runtime::DriverEvent;
use sidekick_core::runtime::claude::ClaudeDriver;
use sidekick_core::runtime::driver::Driver;

type TResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn control_lines_carry_expected_shapes() -> TResult {
    let initialize: serde_json::Value =
        serde_json::from_str(&ClaudeDriver::initialize_line("req-1"))?;
    assert_eq!(initialize["type"], "control_request");
    assert_eq!(initialize["request_id"], "req-1");
    assert_eq!(initialize["request"]["subtype"], "initialize");

    assert!(
        ClaudeDriver::permission_mode_line("req-2", RuntimeMode::ApprovalRequired).is_none(),
        "审批模式不需要切换"
    );
    let bypass: serde_json::Value = serde_json::from_str(
        &ClaudeDriver::permission_mode_line("req-3", RuntimeMode::FullAccess)
            .ok_or("缺少切换行")?,
    )?;
    assert_eq!(bypass["request"]["mode"], "bypassPermissions");

    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    let prompt: serde_json::Value = serde_json::from_str(&driver.prompt_line("hello"))?;
    assert_eq!(prompt["type"], "user");
    assert_eq!(prompt["message"]["content"][0]["text"], "hello");

    let interrupt: serde_json::Value =
        serde_json::from_str(&ClaudeDriver::interrupt_line("req-4"))?;
    assert_eq!(interrupt["request"]["subtype"], "interrupt");
    Ok(())
}

#[test]
fn stream_deltas_build_drafts_and_assistant_commits_message() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    let start = r#"{"type":"stream_event","event":{"type":"message_start"}}"#;
    assert!(
        driver
            .on_line(start)
            .iter()
            .any(|event| matches!(event, DriverEvent::Draft(draft) if draft.active))
    );

    let text_delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}}"#;
    let events = driver.on_line(text_delta);
    let draft = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Draft(draft) => Some(draft.clone()),
            _ => None,
        })
        .ok_or("缺少草稿")?;
    assert_eq!(draft.text, "hi");

    let thinking_delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"why"}}}"#;
    let events = driver.on_line(thinking_delta);
    let draft = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Draft(draft) => Some(draft.clone()),
            _ => None,
        })
        .ok_or("缺少思考草稿")?;
    assert_eq!(draft.thinking, "why");
    assert_eq!(draft.text, "hi");

    let assistant = r#"{"type":"assistant","session_id":"sess-1","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"hi"}]}}"#;
    let events = driver.on_line(assistant);
    assert_eq!(driver.session_id(), "sess-1");
    assert_eq!(driver.model(), "claude-sonnet-4-6");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::Draft(draft) if !draft.active)),
        "提交后必须发 inactive 草稿"
    );
    let message = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少提交消息")?;
    assert_eq!(message.role, Role::Assistant);
    match &message.parts[0] {
        Part::Text(text) => assert_eq!(text.text, "hi"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn tool_use_and_tool_result_become_paired_messages() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    let assistant = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu_1","name":"read","input":{"file":"a.go"}}]}}"#;
    let events = driver.on_line(assistant);
    let call = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) if message.role == Role::Assistant => {
                Some(message.clone())
            }
            _ => None,
        })
        .ok_or("缺少工具调用消息")?;
    match &call.parts[0] {
        Part::ToolCall(tool_call) => {
            assert_eq!(tool_call.call_id, "tu_1");
            assert_eq!(tool_call.name, "read");
            assert_eq!(tool_call.status, ToolCallStatus::Running);
            assert!(tool_call.input_json.contains("a.go"));
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }

    let user = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":[{"type":"text","text":"package main"}],"is_error":false}]}}"#;
    let events = driver.on_line(user);
    let result = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) if message.role == Role::Tool => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少工具结果消息")?;
    match &result.parts[0] {
        Part::ToolResult(tool_result) => {
            assert_eq!(tool_result.call_id, "tu_1");
            assert_eq!(tool_result.output, "package main");
            assert!(!tool_result.is_error);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn permission_control_request_round_trips() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    let request = r#"{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"bash"}}"#;
    let events = driver.on_line(request);
    let runtime_request = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Request(request) => Some(request.clone()),
            _ => None,
        })
        .ok_or("缺少运行时请求")?;
    assert_eq!(runtime_request.request_id, "perm-1");
    assert_eq!(runtime_request.title, "是否允许使用该工具？");
    assert_eq!(driver.pending_controls().len(), 1);

    let response: serde_json::Value = serde_json::from_str(
        &driver
            .control_response_line("perm-1", "allow")
            .ok_or("缺少响应行")?,
    )?;
    assert_eq!(response["type"], "control_response");
    assert_eq!(response["response"]["request_id"], "perm-1");
    assert_eq!(response["response"]["response"]["behavior"], "allow");

    // 未知请求必须返回 None，而不是伪造响应。
    assert!(driver.control_response_line("nope", "allow").is_none());
    driver.forget_control("perm-1");
    assert!(driver.pending_controls().is_empty());
    Ok(())
}

#[test]
fn result_line_reports_usage_and_ends_turn() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    let result = r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25,"usage":{"input_tokens":100,"output_tokens":20,"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}"#;
    let events = driver.on_line(result);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::Config(config) if !config.is_running))
    );
    assert_eq!(driver.usage().total(), 128);
    assert_eq!(driver.cost_usd(), Some(0.25));

    let failed = r#"{"type":"result","is_error":true,"result":"boom"}"#;
    let events = driver.on_line(failed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::Error(message) if message == "boom"))
    );
    Ok(())
}

#[test]
fn control_response_lines_are_recognised_by_request_id() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    assert_eq!(
        driver.response_key(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-9"}}"#
        ),
        Some("req-9".to_owned())
    );
    assert!(
        driver
            .response_key(r#"{"type":"assistant","message":{"role":"assistant"}}"#)
            .is_none()
    );
    Ok(())
}
