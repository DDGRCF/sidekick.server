//! ACP 驱动：会话更新翻译、工具调用/结果、权限选项映射与请求行。
#![forbid(unsafe_code)]

use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::runtime::DriverEvent;
use sidekick_core::runtime::acp::{AcpDriver, AcpSpec};
use sidekick_core::runtime::driver::Driver;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn driver() -> AcpDriver {
    let mut driver = AcpDriver::new(AcpSpec::OPENCODE);
    driver.set_session_id("ses_1");
    driver
}

#[test]
fn acp_specs_match_baseline_commands() {
    assert_eq!(AcpSpec::OPENCODE.binary, "opencode");
    assert_eq!(AcpSpec::OPENCODE.args, &["acp"]);
    assert_eq!(AcpSpec::ANTIGRAVITY.binary, "agy");
    const { assert!(AcpSpec::ANTIGRAVITY.send_initialized) };
    assert_eq!(AcpSpec::DEVIN.binary, "devin");
    assert_eq!(AcpSpec::GROK.args, &["agent", "stdio"]);
    const { assert!(AcpSpec::GROK.authenticate) };
    assert!(
        AcpSpec::for_tool("agy").is_some(),
        "agy 是 antigravity 的别名"
    );
    assert!(AcpSpec::for_tool("codex").is_none(), "codex 不走 ACP");
}

#[test]
fn handshake_lines_have_expected_shapes() -> TResult {
    let initialize: serde_json::Value = serde_json::from_str(&AcpDriver::initialize_line("1"))?;
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(initialize["params"]["protocolVersion"], 1);
    assert_eq!(initialize["params"]["clientInfo"]["name"], "sidekick");

    let authenticate: serde_json::Value = serde_json::from_str(&AcpDriver::authenticate_line("2"))?;
    assert_eq!(authenticate["method"], "authenticate");
    assert_eq!(authenticate["params"]["methodId"], "cached_token");

    let initialized: serde_json::Value = serde_json::from_str(&AcpDriver::initialized_line())?;
    assert!(initialized.get("id").is_none(), "通知不能带 id");

    let new: serde_json::Value =
        serde_json::from_str(&AcpDriver::session_new_line("3", "/tmp/ws"))?;
    assert_eq!(new["method"], "session/new");
    assert_eq!(new["params"]["cwd"], "/tmp/ws");

    let load: serde_json::Value =
        serde_json::from_str(&AcpDriver::session_load_line("4", "ses_9", "/tmp/ws"))?;
    assert_eq!(load["method"], "session/load");
    assert_eq!(load["params"]["sessionId"], "ses_9");
    Ok(())
}

#[test]
fn session_response_and_prompt_lines() -> TResult {
    let mut driver = AcpDriver::new(AcpSpec::OPENCODE);
    let value: serde_json::Value =
        serde_json::from_str(r#"{"id":"1","result":{"sessionId":"ses_42","model":"gpt-5"}}"#)?;
    assert_eq!(
        driver.apply_session_response(&value).as_deref(),
        Some("ses_42")
    );
    assert_eq!(driver.session_id(), "ses_42");
    assert_eq!(driver.model(), "gpt-5");

    let prompt: serde_json::Value = serde_json::from_str(&driver.prompt_line("7", "hi"))?;
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(prompt["params"]["sessionId"], "ses_42");
    assert_eq!(prompt["params"]["prompt"][0]["text"], "hi");

    let cancel: serde_json::Value = serde_json::from_str(&driver.cancel_line())?;
    assert_eq!(cancel["method"], "session/cancel");
    assert_eq!(cancel["params"]["sessionId"], "ses_42");
    Ok(())
}

#[test]
fn agent_chunks_build_drafts_and_tool_updates_become_messages() -> TResult {
    let mut driver = driver();
    let thought = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}}}"#;
    let events = driver.on_line(thought);
    let draft = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Draft(draft) => Some(draft.clone()),
            _ => None,
        })
        .ok_or("缺少思考草稿")?;
    assert_eq!(draft.thinking, "thinking");

    let message = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":[{"type":"text","text":"hello"}]}}}"#;
    let events = driver.on_line(message);
    let draft = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Draft(draft) => Some(draft.clone()),
            _ => None,
        })
        .ok_or("缺少正文草稿")?;
    assert_eq!(draft.text, "hello");
    assert_eq!(draft.thinking, "thinking");

    let tool_call = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"bash","rawInput":{"command":"ls"}}}}"#;
    let events = driver.on_line(tool_call);
    let call = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少工具调用消息")?;
    match &call.parts[0] {
        Part::ToolCall(tool) => {
            assert_eq!(tool.call_id, "call-1");
            assert_eq!(tool.name, "bash");
            assert_eq!(tool.status, ToolCallStatus::Running);
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }

    let tool_done = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","rawOutput":{"text":"a.txt"}}}}"#;
    let events = driver.on_line(tool_done);
    let result = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Message(message) if message.role == Role::Tool => Some(message.clone()),
            _ => None,
        })
        .ok_or("缺少工具结果消息")?;
    match &result.parts[0] {
        Part::ToolResult(tool) => {
            assert_eq!(tool.call_id, "call-1");
            assert_eq!(tool.output, "a.txt");
            assert!(!tool.is_error);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn permission_request_maps_options_and_replies_with_option_id() -> TResult {
    let mut driver = driver();
    let request = r#"{"jsonrpc":"2.0","id":"perm-7","method":"session/request_permission","params":{"toolCall":{"title":"run bash"},"options":[{"optionId":"opt-allow","name":"Allow once","kind":"allow_once"},{"optionId":"opt-always","name":"Always","kind":"allow_always"},{"optionId":"opt-no","name":"Deny","kind":"reject_once"}]}}"#;
    let events = driver.on_line(request);
    let runtime_request = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Request(request) => Some(request.clone()),
            _ => None,
        })
        .ok_or("缺少权限请求")?;
    assert_eq!(runtime_request.title, "run bash");
    assert_eq!(runtime_request.approval_options.len(), 3);
    let ids: Vec<&str> = runtime_request
        .approval_options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    assert_eq!(ids, vec!["accept", "acceptAlways", "decline"]);
    let request_id = runtime_request.request_id.clone();

    let reply: serde_json::Value = serde_json::from_str(
        &driver
            .permission_response_line(&request_id, "acceptAlways")
            .ok_or("缺少权限响应")?,
    )?;
    assert_eq!(reply["id"], "perm-7");
    assert_eq!(reply["result"]["outcome"]["optionId"], "opt-always");
    assert_eq!(reply["result"]["outcome"]["outcome"], "selected");

    // 未知决策在有多选项时必须拒绝，不能瞎猜。
    assert!(
        driver
            .permission_response_line(&request_id, "not-a-decision")
            .is_none()
    );
    driver.forget_permission(&request_id);
    assert!(driver.pending_permissions().is_empty());
    Ok(())
}

#[test]
fn usage_update_and_response_identification() -> TResult {
    let mut driver = driver();
    let usage = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"usage_update","used":1234,"size":200000}}}"#;
    let events = driver.on_line(usage);
    assert!(
        matches!(events.as_slice(), [DriverEvent::Context(u)] if u.used_tokens==1234 && u.max_tokens==200000 && u.percent==1)
    );
    let missing=driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"usage_update","size":200000}}}"#);
    assert!(missing.is_empty(), "未报告用量不能覆盖已有值");
    assert_eq!(driver.usage(), Some((1234, 200000)));

    assert_eq!(
        driver.response_key(r#"{"jsonrpc":"2.0","id":"resp-1","result":{}}"#),
        Some("resp-1".to_owned())
    );
    assert!(
        driver
            .response_key(r#"{"jsonrpc":"2.0","id":"req-1","method":"session/request_permission"}"#)
            .is_none(),
        "服务端请求不是响应"
    );
    Ok(())
}

/// 把写入转成通道的假进程，测试线程据此产生响应。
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

fn launch(resume: &str) -> sidekick_core::runtime::LaunchSpec {
    sidekick_core::runtime::LaunchSpec {
        sid: "opencode abc 12345678".to_owned(),
        tool: "opencode".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        instance_id: "12345678".to_owned(),
        resume_conversation: resume.to_owned(),
        initial_messages: Vec::new(),
        now_ms: 1_700_000_000_000,
    }
}

/// 启动 ACP 会话的结果：会话句柄 + responder 线程。
type AcpBoot = (
    std::sync::Arc<sidekick_core::runtime::acp::AcpSession>,
    std::thread::JoinHandle<Result<(), String>>,
);

/// 启动 ACP 会话；responder 线程按方法名回响应。
fn boot_acp(resume: &str) -> Result<AcpBoot, Box<dyn std::error::Error>> {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        while let Ok(line) = receiver.recv() {
            let Some(value) = serde_json::from_str::<serde_json::Value>(&line).ok() else {
                continue;
            };
            let method = value["method"].as_str().unwrap_or("").to_owned();
            let id = value["id"].clone();
            if method == "session/load" {
                let replay = r#"{"method":"session/update","params":{"sessionId":"ses-resumed","update":{"sessionUpdate":"tool_call","toolCallId":"replayed","title":"edit"}}}"#;
                writeln!(writer, "{replay}").map_err(|err| err.to_string())?;
                for used in [1200, 0] {
                    let event = serde_json::json!({"method":"session/update","params":{"sessionId":"ses-resumed","update":{"sessionUpdate":"usage_update","used":used,"size":12000}}});
                    writeln!(writer, "{event}").map_err(|err| err.to_string())?;
                }
            }
            let reply = match method.as_str() {
                "initialize" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":1}}}}"
                )),
                "session/new" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessionId\":\"ses-new\",\"model\":\"gpt-5\",\"usage\":{{\"size\":32000}}}}}}"
                )),
                "session/load" => Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{
                    "models":{"currentModelId":"gemini-high"},
                    "configOptions":[
                        {"id":"model","category":"model","currentValue":"gemini","options":[{"value":"one","name":"One"},{"value":"gemini","name":"Gemini"}]},
                        {"id":"thought_level","currentValue":"high","options":[{"value":"high"},{"value":"low"}]}
                    ]
                }}).to_string()),
                "session/prompt" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"stopReason\":\"end_turn\"}}}}"
                )),
                _ => None,
            };
            if let Some(reply) = reply {
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .map_err(|err| err.to_string())?;
            }
            writer.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    });
    let session = sidekick_core::runtime::acp::AcpSession::start(
        launch(resume),
        AcpSpec::OPENCODE,
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        std::time::Duration::from_secs(2),
    )?;
    Ok((session, responder))
}

#[test]
fn acp_session_orchestrates_session_new_and_prompt() -> TResult {
    let (session, responder) = boot_acp("")?;
    assert_eq!(session.session_id(), "ses-new");
    assert_eq!(session.agent().session().config().model, "gpt-5");
    let ctx = session
        .agent()
        .session()
        .config()
        .context_usage
        .ok_or("window missing")?;
    assert_eq!(
        (ctx.used_tokens, ctx.max_tokens, ctx.percent),
        (0, 32000, -1)
    );
    session.send_prompt("do it")?;
    // 本轮结束后必须落「未在运行」。
    assert!(!session.agent().session().config().is_running);
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn acp_session_resume_uses_session_load() -> TResult {
    let (session, responder) = boot_acp("ses-resumed")?;
    assert_eq!(session.session_id(), "ses-resumed");
    let config = session.agent().session().config();
    assert_eq!(config.model, "gemini");
    assert_eq!(config.thinking_level, "high");
    assert_eq!(config.available_thinking_levels, ["high", "low"]);
    assert_eq!(config.available_models.len(), 2);
    assert!(config.available_models[1].current);
    assert!(config.available_models[1].reasoning);
    let usage = session
        .agent()
        .session()
        .config()
        .context_usage
        .ok_or("恢复丢失用量")?;
    assert_eq!((usage.used_tokens, usage.percent), (1200, 10));
    assert_eq!(
        session.agent().session().latest_seq(),
        0,
        "加载回放不能产生新的工具消息"
    );
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn acp_session_respond_requires_known_request() -> TResult {
    let (session, responder) = boot_acp("")?;
    match session.respond("missing", "accept") {
        Err(sidekick_core::runtime::RuntimeError::Unsupported(message)) => {
            assert!(message.contains("missing"), "{message}");
        }
        other => return Err(format!("期望 Unsupported，实际 {other:?}").into()),
    }
    session.close("done");
    drop(responder);
    Ok(())
}

/// 握手会回复，但 `session/prompt` 永不回复：验证超时不等于「输入未送达」。
fn boot_acp_quiet(timeout: std::time::Duration) -> Result<AcpBoot, Box<dyn std::error::Error>> {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        while let Ok(line) = receiver.recv() {
            let Some(value) = serde_json::from_str::<serde_json::Value>(&line).ok() else {
                continue;
            };
            let method = value["method"].as_str().unwrap_or("").to_owned();
            let id = value["id"].clone();
            let reply = match method.as_str() {
                "initialize" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":1}}}}"
                )),
                "session/new" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessionId\":\"ses-new\"}}}}"
                )),
                "session/load" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessionId\":\"ses-resumed\"}}}}"
                )),
                _ => None,
            };
            if let Some(reply) = reply {
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .map_err(|err| err.to_string())?;
            }
            writer.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    });
    let session = sidekick_core::runtime::acp::AcpSession::start(
        launch(""),
        AcpSpec::OPENCODE,
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        timeout,
    )?;
    Ok((session, responder))
}

#[test]
fn acp_prompt_without_completion_times_out_without_fake_delivery() -> TResult {
    let (session, responder) = boot_acp_quiet(std::time::Duration::from_millis(200))?;
    match session.send_prompt("do it") {
        Err(sidekick_core::runtime::RuntimeError::TimedOut(message)) => {
            assert!(message.contains("超时"), "{message}");
        }
        other => return Err(format!("期望 TimedOut，实际 {other:?}").into()),
    }
    // 超时只说明没有完成响应：不能伪造助手消息或断言输入未送达。
    assert_eq!(
        session.agent().session().latest_seq(),
        0,
        "超时轮次不能提交完成消息"
    );
    assert!(!session.agent().session().config().is_running);
    // 迟到响应不影响已结束的轮次：再提交一轮仍然被拒绝写入（驱动没有在途轮次）。
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn acp_interrupt_after_submit_leaves_delivery_unknown() -> TResult {
    let (session, responder) = boot_acp_quiet(std::time::Duration::from_millis(200))?;
    session.submit_prompt("do it")?;
    session.interrupt()?;
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert_eq!(
        session.agent().session().latest_seq(),
        0,
        "中断后未完成轮次不得提交消息"
    );
    // 轮次保留到对应响应或进程关闭：中断后不能立刻提交新轮次。
    match session.submit_prompt("again") {
        Err(sidekick_core::runtime::RuntimeError::Unsupported(message)) => {
            assert!(message.contains("in progress"), "{message}");
        }
        other => return Err(format!("期望 Unsupported(turn in progress)，实际 {other:?}").into()),
    }
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn acp_available_commands_update_populates_catalog() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        while let Ok(line) = receiver.recv() {
            let Some(value) = serde_json::from_str::<serde_json::Value>(&line).ok() else {
                continue;
            };
            let method = value["method"].as_str().unwrap_or("").to_owned();
            let id = value["id"].clone();
            let reply = match method.as_str() {
                "initialize" => {
                    let notice = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "ses-new",
                            "update": {
                                "sessionUpdate": "available_commands_update",
                                "availableCommands": [
                                    {"name": "/compact", "description": "压缩上下文"},
                                    {"name": "bad name"},
                                    {"name": ""}
                                ]
                            }
                        }
                    });
                    writeln!(writer, "{notice}").map_err(|err| err.to_string())?;
                    Some(format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":1}}}}"
                    ))
                }
                "session/new" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessionId\":\"ses-new\"}}}}"
                )),
                _ => None,
            };
            if let Some(reply) = reply {
                writeln!(writer, "{reply}").map_err(|err| err.to_string())?;
            }
            writer.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    });
    let session = sidekick_core::runtime::acp::AcpSession::start(
        launch(""),
        AcpSpec::OPENCODE,
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        std::time::Duration::from_secs(2),
    )?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline && session.agent().commands_snapshot().is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let commands = session.agent().commands_snapshot();
    assert_eq!(commands.len(), 1, "非法名称必须被过滤");
    assert_eq!(commands[0].name, "compact");
    assert_eq!(commands[0].description, "压缩上下文");
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn acp_config_options_and_updates_report_the_actual_model() -> TResult {
    for spec in [
        AcpSpec::ANTIGRAVITY,
        AcpSpec::OPENCODE,
        AcpSpec::GROK,
        AcpSpec::DEVIN,
    ] {
        let mut driver = AcpDriver::new(spec);
        driver.apply_session_response(&serde_json::json!({"result":{
            "sessionId":"s","models":{"currentModelId":"gemini-high"},
            "configOptions":[{"category":"model","id":"model","currentValue":"gemini","options":[{"name":"Gemini","value":"gemini"}]}]
        }}));
        assert_eq!(driver.model(), "gemini", "{}", spec.tool);
        driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","currentValue":"next"}]}}}"#);
        assert_eq!(driver.model(), "next");
    }
    Ok(())
}

#[test]
fn agy_context_keeps_the_reported_window_when_only_usage_changes() -> TResult {
    let mut driver = AcpDriver::new(AcpSpec::ANTIGRAVITY);
    driver.apply_session_response(
        &serde_json::json!({"result":{"sessionId":"s","models":{"currentModelId":"gemini-high"}}}),
    );
    assert_eq!(driver.model(), "gemini-high");
    for (update, expected) in [
        (serde_json::json!({"used":100}), (100, 1_000_000)),
        (serde_json::json!({"used":200,"size":50000}), (200, 50000)),
        (serde_json::json!({"used":300}), (300, 50000)),
    ] {
        let mut data = update;
        data["sessionUpdate"] = "usage_update".into();
        driver.on_line(
            &serde_json::json!({"method":"session/update","params":{"update":data}}).to_string(),
        );
        assert_eq!(driver.usage(), Some(expected));
    }
    Ok(())
}

#[test]
fn grok_model_notification_refreshes_the_catalog() -> TResult {
    let mut driver = AcpDriver::new(AcpSpec::GROK);
    let events=driver.on_line(r#"{"method":"_x.ai/models/update","params":{"currentModelId":"one","availableModels":[{"modelId":"one","name":"One"}]}}"#);
    assert!(
        matches!(events.as_slice(),[DriverEvent::Options(cfg)] if cfg.model=="one" && cfg.available_models.len()==1)
    );
    Ok(())
}

#[test]
fn agy_new_session_rejection_preserves_stage_and_redacts_details() -> TResult {
    use sidekick_core::runtime::{ChildProcess, RuntimeError, acp::AcpSession};
    struct Reject(std::io::PipeWriter, bool);
    impl ChildProcess for Reject {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            use std::io::Write;
            let req: serde_json::Value =
                serde_json::from_str(line).map_err(|_| RuntimeError::Closed)?;
            let reply = match req["method"].as_str() {
                Some("initialize") => {
                    serde_json::json!({"id":req["id"],"result":{"protocolVersion":1}})
                }
                Some("initialized") => {
                    self.1 = true;
                    return Ok(());
                }
                Some("session/new") if self.1 => {
                    serde_json::json!({"id":req["id"],"error":{"code":-32000,"message":"Authentication required","data":{"path":"/private/secret"}}})
                }
                _ => return Err(RuntimeError::Closed),
            };
            writeln!(self.0, "{reply}").map_err(|_| RuntimeError::Closed)
        }
        fn kill(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }
    }
    let (reader, writer) = std::io::pipe()?;
    let Err(error) = AcpSession::start(
        launch(""),
        AcpSpec::ANTIGRAVITY,
        Box::new(Reject(writer, false)),
        Box::new(std::io::BufReader::new(reader)),
        std::time::Duration::from_secs(2),
    ) else {
        return Err("鉴权失败不能创建会话".into());
    };
    let text = error.to_string();
    assert!(
        text.contains("新建会话") && text.contains("登录") && text.contains("-32000"),
        "{text}"
    );
    assert!(!text.contains("secret"));
    Ok(())
}

#[test]
fn acp_first_window_and_partial_updates() {
    for spec in [
        AcpSpec::OPENCODE,
        AcpSpec::DEVIN,
        AcpSpec::GROK,
        AcpSpec::ANTIGRAVITY,
    ] {
        let mut driver = AcpDriver::new(spec);
        let events = driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"usage_update","size":40000}}}"#);
        assert!(
            matches!(events.as_slice(), [DriverEvent::Context(u)] if u.max_tokens == 40000 && u.percent == -1),
            "{spec:?}"
        );
        driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"usage_update","used":5000}}}"#);
        driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"usage_update","size":50000}}}"#);
        assert_eq!(driver.usage(), Some((5000, 50000)));
    }
}

#[test]
fn acp_followups_wait_for_matching_completion() -> TResult {
    for spec in [
        AcpSpec::ANTIGRAVITY,
        AcpSpec::OPENCODE,
        AcpSpec::DEVIN,
        AcpSpec::GROK,
    ] {
        check_followup_order(spec, false)?;
    }
    Ok(())
}

#[test]
fn acp_steering_is_advertised_only_with_native_support() -> TResult {
    check_followup_order(AcpSpec::ANTIGRAVITY, true)?;
    check_followup_order(AcpSpec::OPENCODE, true)
}

fn check_followup_order(spec: AcpSpec, native: bool) -> TResult {
    use std::io::Write;
    use std::time::Duration;
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, rx) = std::sync::mpsc::channel::<String>();
    let timeout = Duration::from_secs(3);
    let read = || -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_str(&rx.recv_timeout(timeout)?)?)
    };
    let boot = std::thread::spawn(move || {
        sidekick_core::runtime::acp::AcpSession::start(
            sidekick_core::runtime::LaunchSpec {
                tool: spec.tool.into(),
                sid: format!("{} abc 12345678", spec.tool),
                ..launch("")
            },
            spec,
            Box::new(ChannelChild { sender }),
            Box::new(std::io::BufReader::new(reader)),
            timeout,
        )
    });
    let mut init = serde_json::json!({"protocolVersion":1});
    if native {
        if spec == AcpSpec::ANTIGRAVITY {
            init["agentInfo"] = serde_json::json!({"name":"agy","version":"1.5.13"});
        } else {
            init["_meta"] = serde_json::json!({"steering":{"supported":true}});
        }
    }
    let mut handshake = vec![("initialize", init)];
    if spec.authenticate {
        handshake.push(("authenticate", serde_json::json!({})));
    }
    if spec.send_initialized {
        handshake.push(("initialized", serde_json::Value::Null));
    }
    handshake.push(("session/new", serde_json::json!({"sessionId":"test"})));
    for (method, result) in handshake {
        let request = read()?;
        assert_eq!(request["method"], method);
        if method == "initialize" {
            assert_eq!(
                request["params"]["clientCapabilities"]["elicitation"],
                serde_json::json!({"form":{}})
            );
        }
        if method == "initialized" {
            assert!(request.get("id").is_none());
            continue;
        }
        writeln!(
            writer,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result})
        )?;
    }
    let session = boot.join().map_err(|_| "boot failed")??;
    let sub = session.agent().session().subscribe_window(0, 0, false);
    session.submit_prompt("one")?;
    // 此时模拟进程还没返回任何事件，不能等模型输出后才开始计时。
    let started = session.agent().session().config();
    assert!(
        started.is_running,
        "{} 首次写入后应立即报告运行中",
        spec.tool
    );
    assert!(started.turn_started_unix_ms > 0);
    assert_eq!(started.supports_steer, native, "握手决定插话能力");
    loop {
        match sub.recv_timeout(timeout) {
            SubscriptionRecv::Event(Event::Config(cfg)) if cfg.is_running => {
                assert_eq!(cfg.turn_started_unix_ms, started.turn_started_unix_ms);
                break;
            }
            SubscriptionRecv::Event(_) => {}
            _ => return Err("未收到首次写入的运行状态".into()),
        }
    }
    assert_eq!(
        session.agent().session().latest_seq(),
        0,
        "写入不等于确认送达"
    );
    session.submit_prompt("two")?;
    assert_eq!(
        session.agent().session().config().turn_started_unix_ms,
        started.turn_started_unix_ms,
        "排队不能重置当前轮次计时"
    );
    session.submit_prompt("three")?;
    let expected = if native { 4 } else { 3 };
    for text in ["one", "two", "three"] {
        let request = read()?;
        assert_eq!(request["params"]["prompt"][0]["text"], text);
        assert!(
            matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
            "不能并发发出多个 prompt"
        );
        let done = serde_json::json!({"id":request["id"],"result":{"stopReason":"end_turn","usage":{"used":400,"size":4000}}});
        if native && text == "one" {
            session.submit_input("now", true)?;
            let steer = read()?;
            assert_eq!(steer["params"]["prompt"][0]["text"], "now");
            assert_ne!(steer["id"], request["id"]);
            let ack = serde_json::json!({"id":steer["id"],"result":{"outcome":"injected","stopReason":"end_turn"}});
            let (first, last) = if spec == AcpSpec::ANTIGRAVITY {
                assert_eq!(steer["method"], "session/prompt");
                (&done, &ack)
            } else {
                assert_eq!(steer["method"], "_session/steering");
                (&ack, &done)
            };
            writeln!(writer, "{first}")?;
            writeln!(writer, "{first}")?;
            let sync = serde_json::json!({"method":"session/update","params":{"sessionId":"test",
                "update":{"sessionUpdate":"usage_update","used":500,"size":4000}}});
            writeln!(writer, "{sync}")?;
            loop {
                match sub.recv_timeout(timeout) {
                    SubscriptionRecv::Event(Event::Config(cfg))
                        if cfg
                            .context_usage
                            .as_ref()
                            .is_some_and(|u| u.used_tokens == 500) =>
                    {
                        assert!(cfg.is_running);
                        break;
                    }
                    SubscriptionRecv::Event(_) => {}
                    _ => return Err("missing steering sync".into()),
                }
            }
            assert!(rx.try_recv().is_err(), "不能提前释放显式排队输入");
            writeln!(writer, "{last}")?;
        } else {
            writeln!(writer, "{done}")?;
            writeln!(writer, "{done}")?;
        }
    }
    use sidekick_core::session::{Event, SubscriptionRecv};
    loop {
        match sub.recv_timeout(timeout) {
            SubscriptionRecv::Event(Event::Config(cfg))
                if !cfg.is_running && session.agent().session().latest_seq() == expected =>
            {
                break;
            }
            SubscriptionRecv::Event(_) => {}
            _ => return Err("missing idle event".into()),
        }
    }
    assert_eq!(session.agent().session().latest_seq(), expected);
    assert!(!session.agent().session().config().is_running);
    let ctx = session
        .agent()
        .session()
        .config()
        .context_usage
        .ok_or("result usage")?;
    assert_eq!(ctx.percent, 10);
    // 模拟会话已经空闲，但 ACP 仍推送迟到的思考和工具通知。
    for update in [
        serde_json::json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"late"}}),
        serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"late","title":"edit"}),
        serde_json::json!({"sessionUpdate":"usage_update","used":800,"size":4000}),
    ] {
        let event = serde_json::json!({"method":"session/update","params":{"sessionId":"test","update":update}});
        writeln!(writer, "{event}")?;
    }
    // 以同一管道后续的用量回调作同步点，不能靠固定等待判定。
    loop {
        match sub.recv_timeout(timeout) {
            SubscriptionRecv::Event(Event::Config(cfg))
                if cfg.context_usage.as_ref().is_some_and(|u| u.percent == 20) =>
            {
                break;
            }
            SubscriptionRecv::Event(_) => {}
            _ => return Err("missing usage update after idle".into()),
        }
    }
    let state = session.agent().session();
    assert!(!state.config().is_running);
    assert!(
        state.current_draft().is_none(),
        "{} 空闲时迟到的更新不能复活草稿",
        spec.tool
    );
    let replay = state.subscribe_window(state.latest_seq(), 0, false);
    assert!(matches!(
        replay.try_recv(),
        SubscriptionRecv::Event(Event::Config(cfg)) if !cfg.is_running
    ));
    assert!(matches!(replay.try_recv(), SubscriptionRecv::Timeout));
    session.submit_prompt("next")?;
    let next = read()?;
    assert_eq!(next["params"]["prompt"][0]["text"], "next");
    let chunk = serde_json::json!({"method":"session/update","params":{"sessionId":"test",
        "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fresh"}}}});
    writeln!(writer, "{chunk}")?;
    loop {
        match replay.recv_timeout(timeout) {
            SubscriptionRecv::Event(Event::Draft(draft)) if draft.active => {
                assert_eq!(draft.text, "fresh");
                assert!(draft.thinking.is_empty());
                break;
            }
            SubscriptionRecv::Event(_) => {}
            _ => return Err("new prompt did not stream".into()),
        }
    }
    let form = serde_json::json!({"method":"elicitation/create","id":"active-form","params":{
        "sessionId":"test","message":"Pick","requestedSchema":{"type":"object","properties":{
            "answer":{"type":"string","enum":["one","two"]}
        }}
    }});
    writeln!(writer, "{form}")?;
    loop {
        match replay.recv_timeout(timeout) {
            SubscriptionRecv::Event(Event::Request(req)) if !req.resolved => break,
            SubscriptionRecv::Event(_) => {}
            _ => return Err("missing form before cancel".into()),
        }
    }
    session.interrupt()?;
    session.interrupt()?;
    assert_eq!(read()?["method"], "session/cancel");
    assert_eq!(
        read()?,
        serde_json::json!({"jsonrpc":"2.0","id":"active-form","result":{"action":"cancel"}})
    );
    assert!(rx.try_recv().is_err());
    assert!(state.pending_requests().is_empty());
    assert!(state.config().is_running, "停止回执前不能假定已结束");
    while let SubscriptionRecv::Event(_) = replay.try_recv() {}
    let cancelled = serde_json::json!({"id":next["id"],"result":{"stopReason":"cancelled"}});
    writeln!(writer, "{cancelled}")?;
    writeln!(writer, "{chunk}")?;
    let usage = serde_json::json!({"method":"session/update","params":{"sessionId":"test",
        "update":{"sessionUpdate":"usage_update","used":1200,"size":4000}}});
    writeln!(writer, "{usage}")?;
    loop {
        match replay.recv_timeout(timeout) {
            SubscriptionRecv::Event(Event::Config(cfg))
                if cfg.context_usage.as_ref().is_some_and(|u| u.percent == 30) =>
            {
                assert!(!cfg.is_running);
                break;
            }
            SubscriptionRecv::Event(Event::Draft(draft)) => {
                assert!(!draft.active)
            }
            SubscriptionRecv::Event(_) => {}
            _ => return Err("missing usage update after cancellation".into()),
        }
    }
    assert!(state.current_draft().is_none());
    session.close("test");
    session
        .agent()
        .session()
        .set_running(true, started.turn_started_unix_ms);
    assert!(
        !session.agent().session().config().is_running,
        "迟到的状态不能重新激活已关闭会话"
    );
    Ok(())
}

#[test]
fn opencode_queue_limits_and_cancel_return_unsent_text() -> TResult {
    let (session, responder) = boot_acp_quiet(std::time::Duration::from_secs(2))?;
    session.submit_prompt("active")?;
    session.submit_prompt("unsent")?;
    assert!(matches!(
        session.submit_prompt(&"x".repeat(256 * 1024)),
        Err(sidekick_core::runtime::RuntimeError::QueueUnavailable)
    ));
    session.interrupt()?;
    assert_eq!(session.agent().session().latest_seq(), 2, "原文和取消提示");
    session.close("done");
    assert_eq!(
        session.agent().session().latest_seq(),
        2,
        "关闭不能重复提交"
    );
    drop(responder);
    Ok(())
}

#[test]
fn agy_restore_keeps_last_model_when_load_only_returns_effort() -> TResult {
    use sidekick_core::runtime::acp::AcpSession;
    use std::io::Write;
    use std::time::Duration;
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, rx) = std::sync::mpsc::channel::<String>();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        for method in ["initialize", "initialized", "session/load"] {
            let line = rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|e| e.to_string())?;
            let req: serde_json::Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            assert_eq!(req["method"], method);
            if method == "initialize" {
                assert_eq!(
                    req["params"]["clientCapabilities"]["elicitation"],
                    serde_json::json!({"form":{}})
                );
            }
            if method == "initialized" {
                continue;
            }
            let result = if method == "initialize" {
                serde_json::json!({"protocolVersion":1})
            } else {
                serde_json::json!({"configOptions":[{"id":"thought_level","currentValue":"low","options":[{"value":"low"}]}]})
            };
            writeln!(
                writer,
                "{}",
                serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":result})
            )
            .map_err(|e| e.to_string())?;
        }
        let _ = rx.recv_timeout(Duration::from_secs(5));
        Ok(())
    });
    let mut spec = launch("saved");
    spec.tool = "antigravity".into();
    spec.initial_messages.push(sidekick_core::frames::Message {
        seq: 1,
        role: Role::Assistant,
        model: "gemini-4-neon-high".into(),
        ..Default::default()
    });
    let session = AcpSession::start(
        spec,
        AcpSpec::ANTIGRAVITY,
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_secs(3),
    )?;
    let cfg = session.agent().session().config();
    session.close("done");
    responder.join().map_err(|_| "responder")??;
    assert_eq!(cfg.model, "gemini-4-neon");
    assert_eq!(cfg.thinking_level, "low");
    Ok(())
}

#[test]
fn task_metadata_survives_descriptive_titles_for_acp_agents() {
    for spec in [
        AcpSpec::OPENCODE,
        AcpSpec::ANTIGRAVITY,
        AcpSpec::DEVIN,
        AcpSpec::GROK,
    ] {
        let mut driver = AcpDriver::new(spec);
        driver.set_session_id("test");
        let start=driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"x","title":"Explore src","rawInput":{"subagent_type":"explore"}}}}"#);
        assert!(start.iter().any(|e|matches!(e,DriverEvent::Message(m) if matches!(&m.parts[..],[Part::ToolCall(c)] if c.name=="subagent"))));
        let end=driver.on_line(r#"{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"x","title":"Done","status":"completed","rawOutput":{"metadata":{"sessionId":"kid","secret":"hidden"}}}}}"#);
        assert!(end.iter().any(|e|matches!(e,DriverEvent::Message(m) if matches!(&m.parts[..],[Part::ToolResult(r)] if r.output==r#"{"sessionId":"kid"}"#))));
    }
}

#[test]
fn agy_answers_form_using_original_rpc_id() -> TResult {
    use serde_json::json;
    use sidekick_core::frames::{
        RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeAnswers, RuntimeRequestKind,
    };
    let mut agy = AcpDriver::new(AcpSpec::ANTIGRAVITY);
    agy.set_session_id("ses_1");
    let form = json!({
        "jsonrpc":"2.0", "id":42, "method":"elicitation/create",
        "params":{"sessionId":"ses_1","mode":"form","message":"Choose",
            "requestedSchema":{"type":"object","properties":{
                "q1":{"type":"string","title":"Platform","oneOf":[
                    {"const":"1","title":"Android"},{"const":"2","title":"iOS"}]},
                "q1_other":{"type":"string","title":"Other"},
                "q2":{"type":"array","title":"Topics","items":{"anyOf":[
                    {"const":"a","title":"Style"},{"const":"b","title":"Layout"}]}},
                "q3":{"type":"string","title":"Comments"}
            }}
        }
    });
    let events = agy.on_line(&form.to_string());
    let req = events
        .iter()
        .find_map(|event| match event {
            DriverEvent::Request(request) => Some(request),
            _ => None,
        })
        .ok_or("missing Antigravity question card")?;
    assert_eq!(req.kind, RuntimeRequestKind::UserInput);
    assert_eq!(req.questions.len(), 3);
    assert_eq!(req.questions[0].options[0].label, "Android");
    assert!(req.questions[0].allow_custom_answer);
    assert!(req.questions[1].multi_select);
    let answers = Reply::Answers(RuntimeAnswers {
        items: vec![
            RuntimeAnswer {
                question_id: "q1".into(),
                selected_values: vec!["1".into()],
                ..Default::default()
            },
            RuntimeAnswer {
                question_id: "q2".into(),
                selected_values: vec!["a".into(), "b".into()],
                ..Default::default()
            },
            RuntimeAnswer {
                question_id: "q3".into(),
                custom_text: "OK".into(),
                ..Default::default()
            },
        ],
    });
    let line = agy
        .encode_response(req, &answers)
        .ok_or("missing response")?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line)?,
        json!({
            "jsonrpc":"2.0","id":42,"result":{"action":"accept","content":{"q1":"1","q2":["a","b"],"q3":"OK"}}
        })
    );
    agy.finish_response(&req.request_id);
    assert!(agy.encode_response(req, &answers).is_none());
    Ok(())
}

#[test]
fn agy_form_negotiation_freetext_and_cancel() -> TResult {
    use serde_json::{Value, json};
    use sidekick_core::frames::{
        RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeAnswers,
    };
    let init: Value = serde_json::from_str(&AcpDriver::initialize_line("1"))?;
    assert_eq!(
        init["params"]["clientCapabilities"]["elicitation"],
        json!({"form":{}})
    );
    let mut agy = AcpDriver::new(AcpSpec::ANTIGRAVITY);
    agy.set_session_id("current");
    let mut form = json!({"id":"7","method":"elicitation/create",
    "params":{"sessionId":"other","mode":"form","message":"Pick","requestedSchema":{
        "type":"object","properties":{"q1":{"type":"string","enum":["one","two"]},"q1_other":{"type":"string"}}
    }}});
    assert!(agy.on_line(&form.to_string()).is_empty());
    form["params"]["sessionId"] = json!("current");
    let events = agy.on_line(&form.to_string());
    let [DriverEvent::Request(req)] = events.as_slice() else {
        return Err("expected only a question".into());
    };
    let custom = Reply::Answers(RuntimeAnswers {
        items: vec![RuntimeAnswer {
            question_id: "q1".to_owned(),
            custom_text: "custom".to_owned(),
            ..Default::default()
        }],
    });
    let line = agy.encode_response(req, &custom).ok_or("custom")?;
    assert_eq!(
        serde_json::from_str::<Value>(&line)?,
        json!({"jsonrpc":"2.0","id":"7","result":{"action":"accept","content":{"q1_other":"custom"}}})
    );
    let line = agy
        .encode_response(req, &Reply::Cancel(Default::default()))
        .ok_or("cancel")?;
    assert_eq!(
        serde_json::from_str::<Value>(&line)?,
        json!({"jsonrpc":"2.0","id":"7","result":{"action":"cancel"}})
    );
    agy.finish_response(&req.request_id);
    form["params"]["mode"] = json!("url");
    assert!(matches!(
        agy.on_line(&form.to_string()).as_slice(),
        [DriverEvent::DeclineElicitation(_)]
    ));
    Ok(())
}

#[test]
fn agy_question_title_is_not_an_ordinary_command() {
    let mut agy = AcpDriver::new(AcpSpec::ANTIGRAVITY);
    for kind in ["tool_call", "tool_call_update"] {
        let events = agy.on_line(&serde_json::json!({"method":"session/update","params":{"update":{
            "sessionUpdate":kind,"toolCallId":"t","title":"Run ask_question","status":"in_progress",
            "rawInput":{"questions":[{"question":"Pick","options":["A","B"]}]}
        }}}).to_string());
        assert!(events.iter().any(|event| matches!(event,DriverEvent::Message(msg)
            if matches!(msg.parts.first(), Some(Part::ToolCall(call)) if call.name=="ask_question" && call.input_json.contains("options")))));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, DriverEvent::Request(_)))
        );
    }
}

#[test]
fn all_acp_agents_handle_choice_forms_separately_from_permissions() -> TResult {
    use serde_json::{Value, json};
    use sidekick_core::frames::{
        RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeAnswers,
    };
    for spec in [
        AcpSpec::OPENCODE,
        AcpSpec::ANTIGRAVITY,
        AcpSpec::DEVIN,
        AcpSpec::GROK,
    ] {
        let mut acp = AcpDriver::new(spec);
        acp.set_session_id("chat");
        let form = json!({"method":"elicitation/create","id":8,"params":{
            "sessionId":"chat","message":"Pick","requestedSchema":{"type":"object","properties":{
                "answer":{"type":"string","enum":["first","second"],"enumNames":["A","B"]}
            }}
        }});
        let events = acp.on_line(&form.to_string());
        let [DriverEvent::Request(req)] = events.as_slice() else {
            return Err(format!("{}: no question", spec.tool).into());
        };
        assert_eq!(req.questions[0].options[1].label, "B");
        assert!(acp.pending_permissions().is_empty());
        let answers = Reply::Answers(RuntimeAnswers {
            items: vec![RuntimeAnswer {
                question_id: "answer".into(),
                selected_values: vec!["second".into()],
                ..Default::default()
            }],
        });
        let line = acp.encode_response(req, &answers).ok_or("no answer")?;
        assert_eq!(
            serde_json::from_str::<Value>(&line)?,
            json!({"jsonrpc":"2.0","id":8,"result":{"action":"accept","content":{"answer":"second"}}})
        );
    }
    Ok(())
}

#[test]
fn acp_unresponsive_cancel_cannot_stay_running() -> TResult {
    use sidekick_core::session::{Event, SubscriptionRecv};
    use std::time::Duration;
    let (session, responder) = boot_acp_quiet(Duration::from_secs(2))?;
    let state = session.agent().session();
    let events = state.subscribe_window(0, 0, false);
    session.submit_prompt("active")?;
    session.interrupt()?;
    loop {
        match events.recv_timeout(Duration::from_secs(4)) {
            SubscriptionRecv::Event(Event::Closed(_)) => break,
            SubscriptionRecv::Event(_) => {}
            _ => return Err("ACP ignored cancel and stayed running".into()),
        }
    }
    assert!(!state.config().is_running);
    assert!(state.pending_requests().is_empty());
    responder.join().map_err(|_| "mock agent panicked")??;
    Ok(())
}

#[test]
fn native_title_is_scoped_to_acp_session() -> TResult {
    let (session, _responder) = boot_acp("")?;
    let mut d = driver();
    for (id, title) in [("ses_1", "修复预览"), ("other", "其他"), ("ses_1", " ")] {
        let event = serde_json::json!({"method":"session/update","params":{
            "sessionId":id,"update":{"sessionUpdate":"session_info_update","title":title}
        }});
        session.agent().apply(d.on_json(event, 1), 1);
    }
    assert_eq!(session.agent().session().proto_session().title, "修复预览");
    session.close("done");
    Ok(())
}
