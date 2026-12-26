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

    assert_eq!(
        ClaudeDriver::permission_mode(RuntimeMode::ApprovalRequired),
        Some("default")
    );
    assert_eq!(
        ClaudeDriver::permission_mode(RuntimeMode::Auto),
        Some("auto")
    );
    assert_eq!(
        ClaudeDriver::permission_mode(RuntimeMode::AutoAcceptEdits),
        Some("acceptEdits")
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

/// 把写入转成通道的假进程。
struct ChannelChild {
    sender: std::sync::mpsc::Sender<String>,
}

impl sidekick_core::runtime::ChildProcess for ChannelChild {
    fn write_line(&mut self, line: &str) -> Result<(), sidekick_core::runtime::RuntimeError> {
        self.sender
            .send(line.to_owned())
            .map_err(|_| sidekick_core::runtime::RuntimeError::Closed)
    }

    fn kill(&mut self) -> Result<(), sidekick_core::runtime::RuntimeError> {
        Ok(())
    }
}

fn launch() -> sidekick_core::runtime::LaunchSpec {
    sidekick_core::runtime::LaunchSpec {
        sid: "claude abc 12345678".to_owned(),
        tool: "claude".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        instance_id: "12345678".to_owned(),
        resume_conversation: String::new(),
        initial_messages: Vec::new(),
        now_ms: 1_700_000_000_000,
    }
}

#[test]
fn claude_session_sends_prompt_and_reports_usage() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let mut completion = writer.try_clone()?;
    let (sent, seen) = std::sync::mpsc::channel();
    // 只回 initialize 与 interrupt 的控制响应，其余（user 行）不需要响应。
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        while let Ok(line) = receiver.recv() {
            let Some(value) = serde_json::from_str::<serde_json::Value>(&line).ok() else {
                continue;
            };
            if value["type"] == "user" {
                sent.send(value["message"]["content"][0]["text"].clone())
                    .map_err(|_| "closed")?;
            }
            if value["type"] == "control_request" {
                let request_id = value["request_id"].as_str().unwrap_or("").to_owned();
                writer
                    .write_all(
                        format!(
                            "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"{request_id}\"}}}}\n"
                        )
                        .as_bytes(),
                    )
                    .map_err(|err| err.to_string())?;
                writer.flush().map_err(|err| err.to_string())?;
            }
        }
        Ok(())
    });
    let session = sidekick_core::runtime::claude::ClaudeSession::start(
        sidekick_core::runtime::LaunchSpec {
            resume_conversation: "resume-c".into(),
            ..launch()
        },
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_secs(2),
    )?;
    session.send_prompt("hello")?;
    let rows = session.agent().session().messages(0, 0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].role, Role::User);
    assert_eq!(rows[0].conversation_id, "resume-c");
    let wait = std::time::Duration::from_secs(2);
    assert_eq!(seen.recv_timeout(wait)?, "hello");
    session.queue_prompt("later")?;
    session.queue_prompt("last")?;
    for expected in ["later", "last"] {
        assert!(seen.try_recv().is_err(), "轮末前不得写入");
        std::io::Write::write_all(
            &mut completion,
            b"{\"type\":\"result\",\"subtype\":\"success\"}\n",
        )?;
        assert_eq!(seen.recv_timeout(wait)?, expected);
    }
    session.interrupt()?;
    assert_eq!(session.usage().total(), 0, "还没收到 result 行");
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn claude_session_respond_rejects_unknown_request() -> TResult {
    let (reader, writer) = std::io::pipe()?;
    let (sender, _receiver) = std::sync::mpsc::channel::<String>();
    let session = sidekick_core::runtime::claude::ClaudeSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_millis(50),
    )?;
    match session.respond("nope", "allow") {
        Err(sidekick_core::runtime::RuntimeError::Unsupported(message)) => {
            assert!(message.contains("nope"), "{message}");
        }
        other => return Err(format!("期望 Unsupported，实际 {other:?}").into()),
    }
    session.close("done");
    drop(writer);
    Ok(())
}

#[test]
fn claude_initialize_commands_populate_catalog() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        while let Ok(line) = receiver.recv() {
            let Some(value) = serde_json::from_str::<serde_json::Value>(&line).ok() else {
                continue;
            };
            if value["type"] != "control_request" {
                continue;
            }
            let request_id = value["request_id"].as_str().unwrap_or("").to_owned();
            let subtype = value["request"]["subtype"].as_str().unwrap_or("");
            let extra = if subtype == "initialize" {
                ",\"response\":{\"current_permission_mode\":\"acceptEdits\",\"commands\":[{\"name\":\"/compact\",\"description\":\"压缩上下文\"},{\"name\":\"bad name\"}]}"
            } else {
                ""
            };
            writeln!(
                writer,
                "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"{request_id}\"{extra}}}}}"
            )
            .map_err(|err| err.to_string())?;
            writer.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    });
    let session = sidekick_core::runtime::claude::ClaudeSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_secs(2),
    )?;
    let cfg = session.agent().session().config();
    assert_eq!(cfg.runtime_mode, RuntimeMode::AutoAcceptEdits);
    assert!(
        !cfg.supported_runtime_modes
            .contains(&RuntimeMode::FullAccess)
    );
    let commands = session.agent().commands_snapshot();
    assert_eq!(commands.len(), 1, "非法名称必须被过滤");
    assert_eq!(commands[0].name, "compact");
    assert_eq!(commands[0].description, "压缩上下文");
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn context_counts_cached_input_once_and_ignores_turn_total() {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    driver.on_line(r#"{"type":"assistant","message":{"model":"a","usage":{"input_tokens":100,"cache_read_input_tokens":380,"cache_creation_input_tokens":20,"output_tokens":50}}}"#);
    let events=driver.on_line(r#"{"type":"result","usage":{"input_tokens":9999},"modelUsage":{"a":{"contextWindow":2000}}}"#);
    assert!(events.iter().any(|event|matches!(event,DriverEvent::Context(u) if u.percent==25 && u.used_tokens==500 && u.output_tokens==50)));
}

#[test]
fn claude_reports_model_before_the_turn_finishes() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    for (line, model) in [
        (r#"{"type":"system","subtype":"init","model":"one"}"#, "one"),
        (
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"model":"two"}}}"#,
            "two",
        ),
    ] {
        assert!(
            driver
                .on_line(line)
                .iter()
                .any(|event| matches!(event,DriverEvent::Options(cfg) if cfg.model==model))
        );
    }
    Ok(())
}

#[test]
fn cancelled_question_is_resolved_once() {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    driver.on_json(
        serde_json::json!({"type":"control_request","request_id":"ask",
            "request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion"}}),
        1,
    );
    let cancel = serde_json::json!({"type":"control_cancel_request","request_id":"ask"});
    let events = driver.on_json(cancel.clone(), 2);
    assert!(matches!(events.first(), Some(DriverEvent::Request(r)) if r.resolved));
    assert!(driver.on_json(cancel, 3).is_empty());
}

#[test]
fn detached_task_notifications_do_not_restart_parent() -> TResult {
    let mut driver = ClaudeDriver::new(RuntimeMode::ApprovalRequired);
    for (kind, status) in [
        ("task_started", "running"),
        ("task_progress", "running"),
        ("task_notification", "failed"),
    ] {
        let events = driver.on_json(
            serde_json::json!({
                "type":"system","subtype":kind,"task_id":"a1","tool_use_id":"call",
                "status":status,"summary":"private-result","session_id":"parent"
            }),
            123,
        );
        let [DriverEvent::Message(message)] = events.as_slice() else {
            return Err("任务通知应只更新任务，不改变主会话".into());
        };
        let [Part::ToolCall(call)] = message.parts.as_slice() else {
            return Err("缺少任务快照".into());
        };
        assert_eq!(call.name, "background_task_state");
        let data: serde_json::Value = serde_json::from_str(&call.input_json)?;
        assert_eq!(data["taskId"], "a1");
        assert_eq!(data["callId"], "call");
        assert_eq!(data["state"], status);
        assert!(!call.input_json.contains("private-result"));
    }
    Ok(())
}
