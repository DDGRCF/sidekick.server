//! Codex app-server 驱动：握手请求行、通知翻译、审批往返与响应识别。
#![forbid(unsafe_code)]

use sidekick_core::frames::{Part, Role, RuntimeMode, ToolCallStatus};
use sidekick_core::runtime::DriverEvent;
use sidekick_core::runtime::codex::CodexDriver;
use sidekick_core::runtime::driver::Driver;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn driver() -> CodexDriver {
    let mut driver = CodexDriver::new(RuntimeMode::ApprovalRequired);
    driver.set_thread_id("thr-1");
    driver
}

#[test]
fn handshake_lines_carry_expected_methods() -> TResult {
    let initialize: serde_json::Value = serde_json::from_str(&CodexDriver::initialize_line(7))?;
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(initialize["id"], 7);
    assert_eq!(initialize["params"]["clientInfo"]["name"], "sidekick");

    let initialized: serde_json::Value = serde_json::from_str(&CodexDriver::initialized_line())?;
    assert_eq!(initialized["method"], "initialized");
    assert!(initialized.get("id").is_none(), "通知不能带 id");

    let start: serde_json::Value =
        serde_json::from_str(&CodexDriver::thread_start_line(8, "/tmp/ws"))?;
    assert_eq!(start["method"], "thread/start");
    assert_eq!(start["params"]["cwd"], "/tmp/ws");

    let resume: serde_json::Value =
        serde_json::from_str(&CodexDriver::thread_resume_line(9, "thr-9"))?;
    assert_eq!(resume["method"], "thread/resume");
    assert_eq!(resume["params"]["threadId"], "thr-9");
    Ok(())
}

#[test]
fn thread_response_sets_thread_and_model() -> TResult {
    let mut driver = CodexDriver::new(RuntimeMode::ApprovalRequired);
    let value: serde_json::Value = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":1,"result":{"thread":{"id":"thr-42","model":"gpt-5-codex"}}}"#,
    )?;
    assert_eq!(
        driver.apply_thread_response(&value).as_deref(),
        Some("thr-42")
    );
    assert_eq!(driver.thread_id(), "thr-42");
    assert_eq!(driver.model(), "gpt-5-codex");

    // 缺 thread.id 时必须返回 None（基线的恢复失败不新建会话）。
    let missing: serde_json::Value = serde_json::from_str(r#"{"result":{"thread":{}}}"#)?;
    assert!(driver.apply_thread_response(&missing).is_none());
    Ok(())
}

#[test]
fn streaming_deltas_become_drafts_and_commit_message() -> TResult {
    let mut driver = driver();
    let started: serde_json::Value =
        serde_json::from_str(r#"{"method":"turn/started","params":{"turn":{"id":"turn-1"}}}"#)?;
    let events = driver.on_line(&started.to_string());
    assert_eq!(driver.turn_id(), "turn-1");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::Config(_)))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::Draft(draft) if draft.active))
    );

    let delta: serde_json::Value =
        serde_json::from_str(r#"{"method":"item/agentMessage/delta","params":{"delta":"hello"}}"#)?;
    let events = driver.on_line(&delta.to_string());
    let draft = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Draft(draft) => Some(draft.clone()),
            _ => None,
        })
        .ok_or("缺少草稿事件")?;
    assert_eq!(draft.text, "hello");
    assert!(draft.active);

    let thinking: serde_json::Value = serde_json::from_str(
        r#"{"method":"item/reasoning/summaryTextDelta","params":{"delta":"why"}}"#,
    )?;
    let events = driver.on_line(&thinking.to_string());
    let draft = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Draft(draft) => Some(draft.clone()),
            _ => None,
        })
        .ok_or("缺少思考草稿")?;
    assert_eq!(draft.thinking, "why");
    assert_eq!(draft.text, "hello");

    let completed: serde_json::Value = serde_json::from_str(
        r#"{"method":"item/completed","params":{"item":{"id":"i1","type":"agentMessage","text":"hello"}}}"#,
    )?;
    let events = driver.on_line(&completed.to_string());
    let has_inactive = events
        .iter()
        .any(|event| matches!(event, DriverEvent::Draft(draft) if !draft.active));
    assert!(has_inactive, "提交前必须发 inactive 草稿: {events:?}");
    let message = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少提交消息")?;
    assert_eq!(message.role, Role::Assistant);
    match &message.parts[0] {
        Part::Text(text) => assert_eq!(text.text, "hello"),
        other => return Err(format!("期望文本部件: {other:?}").into()),
    }

    let done: serde_json::Value =
        serde_json::from_str(r#"{"method":"turn/completed","params":{}}"#)?;
    let events = driver.on_line(&done.to_string());
    assert!(driver.turn_id().is_empty());
    assert!(
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::Config(config) if !config.is_running))
    );
    Ok(())
}

#[test]
fn tool_items_become_call_and_result_messages() -> TResult {
    let mut driver = driver();
    let started: serde_json::Value = serde_json::from_str(
        r#"{"method":"item/started","params":{"item":{"id":"call-1","type":"commandExecution","command":"cargo test","cwd":"/tmp/ws"}}}"#,
    )?;
    let events = driver.on_line(&started.to_string());
    let message = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少工具调用消息")?;
    match &message.parts[0] {
        Part::ToolCall(call) => {
            assert_eq!(call.name, "shell");
            assert_eq!(call.status, ToolCallStatus::Running);
            assert!(
                call.input_json.contains("cargo test"),
                "{}",
                call.input_json
            );
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }

    let completed: serde_json::Value = serde_json::from_str(
        r#"{"method":"item/completed","params":{"item":{"id":"call-1","type":"commandExecution","aggregatedOutput":"ok"}}}"#,
    )?;
    let events = driver.on_line(&completed.to_string());
    let message = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少工具结果消息")?;
    assert_eq!(message.role, Role::Tool);
    match &message.parts[0] {
        Part::ToolResult(result) => {
            assert_eq!(result.call_id, "call-1");
            assert_eq!(result.output, "ok");
            assert!(!result.is_error);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn server_request_becomes_runtime_request_and_round_trips() -> TResult {
    let mut driver = driver();
    let request: serde_json::Value = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":21,"method":"item/commandExecution/requestApproval","params":{"command":"rm -rf /"}}"#,
    )?;
    let events = driver.on_line(&request.to_string());
    let runtime_request = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Request(request) => Some(request.clone()),
            _ => None,
        })
        .ok_or("缺少运行时请求")?;
    assert!(!runtime_request.resolved);
    assert_eq!(runtime_request.title, "是否执行该命令？");
    assert_eq!(driver.server_requests().len(), 1);

    // 回复必须带回原始 JSON-RPC id。
    let line = driver
        .respond_line(&runtime_request.request_id, "approved")
        .ok_or("缺少响应行")?;
    let value: serde_json::Value = serde_json::from_str(&line)?;
    assert_eq!(value["id"], 21);
    assert_eq!(value["result"]["decision"], "approved");

    // serverRequest/resolved 通知要把请求标记为已解决。
    let resolved: serde_json::Value =
        serde_json::from_str(r#"{"method":"serverRequest/resolved","params":{"requestId":21}}"#)?;
    let events = driver.on_line(&resolved.to_string());
    let resolved_request = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Request(request) => Some(request.clone()),
            _ => None,
        })
        .ok_or("缺少已解决事件")?;
    assert!(resolved_request.resolved);
    assert!(driver.server_requests().is_empty());
    Ok(())
}

#[test]
fn response_identification_separates_responses_from_requests() -> TResult {
    let mut driver = driver();
    // 响应行：带 result 与 id。
    assert_eq!(
        driver.response_id(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#),
        Some(5)
    );
    // 错误响应也算响应。
    assert_eq!(
        driver.response_id(r#"{"jsonrpc":"2.0","id":6,"error":{"message":"x"}}"#),
        Some(6)
    );
    // 通知与服务端请求都不是响应。
    assert!(
        driver
            .response_id(r#"{"method":"turn/started","params":{}}"#)
            .is_none()
    );
    assert!(
        driver
            .response_id(
                r#"{"jsonrpc":"2.0","id":7,"method":"item/commandExecution/requestApproval"}"#
            )
            .is_none()
    );
    Ok(())
}

#[test]
fn turn_start_and_interrupt_lines_use_thread_and_turn() -> TResult {
    let mut driver = driver();
    let line: serde_json::Value = serde_json::from_str(&driver.turn_start_line(11, "hi there"))?;
    assert_eq!(line["method"], "turn/start");
    assert_eq!(line["params"]["threadId"], "thr-1");
    assert_eq!(line["params"]["input"][0]["text"], "hi there");
    assert!(driver.interrupt_line(12).is_none(), "没有轮次时不能中断");

    let started: serde_json::Value =
        serde_json::from_str(r#"{"method":"turn/started","params":{"turn":{"id":"turn-2"}}}"#)?;
    driver.on_line(&started.to_string());
    let interrupt: serde_json::Value =
        serde_json::from_str(&driver.interrupt_line(13).ok_or("缺少中断行")?)?;
    assert_eq!(interrupt["method"], "turn/interrupt");
    assert_eq!(interrupt["params"]["turnId"], "turn-2");
    Ok(())
}
