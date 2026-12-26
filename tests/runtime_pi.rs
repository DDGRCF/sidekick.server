//! Pi/OMP RPC 驱动：事件翻译、提示/中断写入与 UI 请求。
#![forbid(unsafe_code)]

use std::io::Write;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use sidekick_core::frames::{Role, RuntimeRequestKind, ToolCallStatus};
use sidekick_core::runtime::pi::PiSession;
use sidekick_core::runtime::{ChildProcess, LaunchSpec, RuntimeError};

type TResult = Result<(), Box<dyn std::error::Error>>;

struct ChannelChild {
    sender: Sender<String>,
}

impl ChildProcess for ChannelChild {
    fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
        self.sender
            .send(line.to_owned())
            .map_err(|_| RuntimeError::Closed)
    }

    fn kill(&mut self) -> Result<(), RuntimeError> {
        Ok(())
    }
}

fn launch() -> LaunchSpec {
    LaunchSpec {
        sid: "pi abc 12345678".to_owned(),
        tool: "pi".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        instance_id: "12345678".to_owned(),
        resume_conversation: String::new(),
        initial_messages: Vec::new(),
        now_ms: 1_700_000_000_000,
    }
}

fn wait_for(mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn pi_events_update_session_state() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let session = PiSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_millis(50),
    );

    // agent_start → running，草稿开始。
    writeln!(writer, r#"{{"type":"agent_start"}}"#)?;
    writer.flush()?;
    assert!(
        wait_for(|| session.agent().session().config().is_running),
        "agent_start 应置 running"
    );

    // message_start + text_delta → 草稿累积。
    writeln!(
        writer,
        r#"{{"type":"message_start","message":{{"role":"assistant","model":"gpt-5"}}}}"#
    )?;
    writeln!(
        writer,
        r#"{{"type":"message_update","message":{{"type":"text_delta","delta":"hello"}}}}"#
    )?;
    writer.flush()?;
    assert!(
        wait_for(|| session
            .agent()
            .session()
            .current_draft()
            .is_some_and(|draft| draft.text == "hello")),
        "文本增量应进入草稿"
    );

    assert_eq!(
        session.agent().session().config().model,
        "gpt-5",
        "首段草稿到达时已知模型"
    );
    // message_end → 提交助手消息。
    writeln!(
        writer,
        r#"{{"type":"message_end","message":{{"id":"m1","role":"assistant","model":"gpt-5","usage":{{"input":40,"output":3,"cacheRead":7,"totalTokens":50}},"content":[{{"type":"text","text":"hello"}}]}}}}"#
    )?;
    writeln!(writer, r#"{{"type":"agent_end"}}"#)?;
    writer.flush()?;
    assert!(
        wait_for(|| {
            session
            .agent()
            .session()
            .messages(0, 10)
            .iter()
            .any(|message| message.role == Role::Assistant
                && message
                    .parts
                    .iter()
                    .any(|part| matches!(part, sidekick_core::frames::Part::Text(text) if text.text == "hello")))
        }),
        "message_end 应提交助手消息"
    );
    assert!(
        wait_for(|| !session.agent().session().config().is_running),
        "agent_end 应清除 running"
    );
    let cfg = session.agent().session().config();
    let usage = cfg.context_usage.ok_or("Pi 结束后用量丢失")?;
    assert_eq!(
        (usage.used_tokens, usage.percent, usage.cache_read_tokens),
        (50, -1, 7)
    );
    session.close("done");
    drop(writer);
    drop(receiver);
    Ok(())
}

#[test]
fn pi_writes_prompt_interrupt_and_parses_commands_and_ui() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let session = PiSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_millis(50),
    );

    // 启动时的 discovery 请求先于业务行到达，按类型跳过。
    fn next_of(receiver: &std::sync::mpsc::Receiver<String>, kind: &str) -> serde_json::Value {
        loop {
            let Ok(line) = receiver.recv_timeout(Duration::from_secs(2)) else {
                return serde_json::Value::Null;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if value["type"] == kind {
                return value;
            }
        }
    }

    session.send_prompt("hi")?;
    let value = next_of(&receiver, "prompt");
    assert_eq!(value["type"], "prompt");
    assert_eq!(value["message"], "hi");
    assert_eq!(value["streamingBehavior"], "steer");
    session.queue_prompt("later")?;
    let queued = next_of(&receiver, "prompt");
    assert_eq!(queued["streamingBehavior"], "followUp");
    assert_eq!(queued["message"], "later");

    session.interrupt()?;
    let value = next_of(&receiver, "abort");
    assert_eq!(value["type"], "abort");

    // 命令目录与审批请求。
    writeln!(
        writer,
        r#"{{"type":"available_commands_update","commands":[{{"name":"/compact","description":"压缩"}},{{"name":"bad name"}}]}}"#
    )?;
    writeln!(
        writer,
        r#"{{"type":"extension_ui_request","id":"ui-1","method":"confirm","toolName":"edit"}}"#
    )?;
    writer.flush()?;
    assert!(
        wait_for(|| session
            .agent()
            .commands_snapshot()
            .iter()
            .any(|command| command.name == "compact")),
        "命令目录应更新且过滤非法名称"
    );
    assert!(
        wait_for(|| session
            .agent()
            .session()
            .pending_requests()
            .iter()
            .any(|request| request.request_id == "ui-1"
                && request.kind == RuntimeRequestKind::Approval)),
        "confirm 应成为审批请求"
    );
    writeln!(
        writer,
        r#"{{"type":"extension_ui_request","id":"limited","method":"input","timeout":150}}"#
    )?;
    let state = session.agent().session();
    assert!(wait_for(|| state.pending_requests().len() == 2));
    assert!(wait_for(|| state.pending_requests().len() == 1));
    assert_eq!(state.pending_requests()[0].request_id, "ui-1");
    session.close("done");
    drop(writer);
    drop(receiver);
    Ok(())
}

#[test]
fn pi_message_end_parses_tool_call_parts() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, _receiver) = std::sync::mpsc::channel::<String>();
    let session = PiSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_millis(50),
    );
    writeln!(writer, r#"{{"type":"agent_start"}}"#)?;
    writeln!(
        writer,
        r#"{{"type":"message_end","message":{{"id":"m2","role":"assistant","content":[{{"type":"toolCall","id":"call-1","name":"edit","arguments":{{"path":"a.rs"}}}}]}}}}"#
    )?;
    writer.flush()?;
    assert!(
        wait_for(|| session
            .agent()
            .session()
            .messages(0, 10)
            .iter()
            .any(|message| message.parts.iter().any(|part| matches!(
                part,
                sidekick_core::frames::Part::ToolCall(call)
                    if call.call_id == "call-1"
                        && call.name == "edit"
                        && call.status == ToolCallStatus::Completed
            )))),
        "toolCall 块应转成工具调用部件"
    );
    session.close("done");
    drop(writer);
    Ok(())
}

#[test]
fn pi_discovery_populates_models_levels_and_conversation() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    // responder：按命令类型回 response（id 用请求里的 id）。
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        for _ in 0..5 {
            let Ok(line) = receiver.recv_timeout(Duration::from_secs(2)) else {
                break;
            };
            let value: serde_json::Value =
                serde_json::from_str(&line).map_err(|error| error.to_string())?;
            let id = value["id"].clone();
            let command = value["type"].as_str().unwrap_or("");
            let data = match command {
                "get_available_thinking_levels" => {
                    r#"{"levels":["off","low","high"]}"#.to_owned()
                }
                "get_session_stats" => r#"{"tokens":{"total":50000},"contextUsage":{"tokens":2500,"contextWindow":10000}}"#.to_owned(),
                "get_available_models" => {
                    r#"{"models":[{"id":"gpt-5","name":"GPT-5","provider":"openai","reasoning":true,"thinking":{"efforts":["low","high"]}}]}"#.to_owned()
                }
                "get_state" => {
                    r#"{"sessionId":"pi-sess-1","model":{"id":"gpt-5","provider":"openai"},"thinkingLevel":"high"}"#.to_owned()
                }
                _ => "{}".to_owned(),
            };
            writeln!(
                writer,
                "{{\"type\":\"response\",\"id\":{id},\"success\":true,\"data\":{data}}}"
            )
            .map_err(|error| error.to_string())?;
            writer.flush().map_err(|error| error.to_string())?;
        }
        Ok(())
    });
    let session = PiSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_secs(2),
    );
    let state = session.agent().session();
    let sub = state.subscribe_window(0, 100, false);
    let until = Instant::now() + Duration::from_secs(2);
    while state.config().available_models.is_empty() && Instant::now() < until {
        let _ = sub.recv_timeout(until.saturating_duration_since(Instant::now()));
    }
    let config = state.config();
    let usage = config.context_usage.as_ref().ok_or("Pi 未恢复上下文")?;
    assert_eq!(
        (usage.used_tokens, usage.max_tokens, usage.percent),
        (2500, 10000, 25)
    );
    assert_eq!(config.model, "openai/gpt-5");
    assert_eq!(config.thinking_level, "high");
    assert_eq!(
        config.available_thinking_levels,
        vec!["off".to_owned(), "low".to_owned(), "high".to_owned()]
    );
    assert_eq!(config.available_models.len(), 1);
    assert_eq!(config.available_models[0].provider, "openai");
    assert_eq!(config.available_models[0].id, config.model);
    assert!(config.available_models[0].current);
    assert_eq!(
        session.agent().session().conversation_id(),
        "pi-sess-1",
        "get_state 的 sessionId 应绑定为对话"
    );
    session.close("done");
    responder
        .join()
        .map_err(|_| "responder panicked")?
        .map_err(|error| error.into())
}

#[test]
fn pi_user_commit_and_assistant_delta() {
    use sidekick_core::runtime::{DriverEvent, driver::Driver, pi::PiDriver};
    let mut driver = PiDriver::new();
    let events = driver
        .on_line(r#"{"type":"message_end","message":{"role":"user","id":"u1","content":"hello"}}"#);
    assert!(
        matches!(events.as_slice(),[DriverEvent::Message(m)] if m.id=="u1" && m.role==sidekick_core::frames::Role::User)
    );
    let events=driver.on_line(r#"{"type":"message_update","message":{"role":"assistant"},"assistantMessageEvent":{"type":"text_delta","delta":"ok"}}"#);
    assert!(matches!(events.as_slice(),[DriverEvent::Draft(d)] if d.text=="ok"));
}

#[test]
fn rapid_pi_deltas_preserve_body_and_reset_between_messages() {
    use sidekick_core::runtime::{DriverEvent, driver::Driver, pi::PiDriver};
    let mut driver = PiDriver::new();
    let chunk = serde_json::json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"字"}});
    let mut emitted = 0;
    for ms in 0..100 {
        let events = driver.on_json(chunk.clone(), ms);
        if let [DriverEvent::Draft(draft)] = events.as_slice() {
            emitted += 1;
            assert_eq!(draft.text, "字".repeat(ms as usize + 1));
        }
    }
    assert_eq!(emitted, 3);
    let end=driver.on_json(serde_json::json!({"type":"message_end","message":{"role":"assistant","content":"字".repeat(100)}}),100);
    assert!(
        matches!(end.as_slice(),[DriverEvent::Draft(d),DriverEvent::Message(_)] if !d.active && d.text=="字".repeat(100))
    );
    assert!(matches!(driver.on_json(chunk,101).as_slice(),[DriverEvent::Draft(d)] if d.text=="字"));
}

#[test]
fn pi_dsml_is_unexecuted_text_not_a_tool() {
    use sidekick_core::frames::Part;
    use sidekick_core::runtime::{DriverEvent, driver::Driver, pi::PiDriver};
    let mut driver = PiDriver::new();
    let raw = "开始\n<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"write\">\n<｜DSML｜parameter name=\"content\" string=\"true\"><svg/></｜DSML｜parameter></｜DSML｜invoke></｜DSML｜function_calls>\n结束";
    for delta in [
        "开始\n<｜DS",
        "ML｜function_calls>\n<｜DSML｜invoke name=\"write\">",
    ] {
        let events = driver.on_json(serde_json::json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":delta}}),i64::MIN);
        assert!(matches!(events.as_slice(),[DriverEvent::Draft(d)] if !d.text.contains("｜DS")));
    }
    let events = driver.on_json(
        serde_json::json!({"type":"message_end","message":{"role":"assistant","content":raw}}),
        100,
    );
    assert!(
        matches!(events.as_slice(),[DriverEvent::Draft(_),DriverEvent::Message(m)] if matches!(m.parts.as_slice(),[Part::Text(t)] if t.text.starts_with("开始") && t.text.ends_with("结束") && t.text.contains("未执行") && t.text.contains("<svg/>") && !t.text.contains("DSML")))
    );
}

#[test]
fn pi_burst_reaches_subscriber_before_message_end() -> TResult {
    use sidekick_core::session::{Event, SubscriptionRecv};
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let session = PiSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_millis(50),
    );
    let sub = session.agent().session().subscribe_window(0, 100, false);
    for delta in ["第", "一", "段"] {
        writeln!(
            writer,
            "{}",
            serde_json::json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":delta}})
        )?;
    }
    let until = Instant::now() + Duration::from_secs(1);
    while let SubscriptionRecv::Event(event) =
        sub.recv_timeout(until.saturating_duration_since(Instant::now()))
    {
        if matches!(event,Event::Draft(d) if d.active && d.text=="第一段") {
            return Ok(());
        }
    }
    Err("模型停顿后，订阅者没有收到完整的短句".into())
}

#[test]
fn native_compact_batches_or_reports_unsent_input() -> TResult {
    use sidekick_core::frames::Part;
    use sidekick_core::session::{Event, SubscriptionRecv};
    for status in ["success", "failed", "stopped"] {
        let (reader, mut writer) = std::io::pipe()?;
        let (sender, rx) = std::sync::mpsc::channel();
        let session = PiSession::start(
            launch(),
            Box::new(ChannelChild { sender }),
            Box::new(std::io::BufReader::new(reader)),
            Duration::ZERO,
        );
        let agent = session.agent();
        let state = agent.session();
        assert!(agent.compact("keep plan")?.0);
        let req: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(2))?)?;
        assert_eq!(req["type"], "compact");
        assert_eq!(req["customInstructions"], "keep plan");
        assert!(!agent.compact("duplicate")?.0);
        session.send_prompt("first")?;
        assert!(matches!(
            session.send_prompt(&"x".repeat(256 * 1024)),
            Err(RuntimeError::QueueUnavailable)
        ));
        session.send_prompt("second")?;
        assert_eq!(state.messages(0, 0).len(), 1);
        assert!(rx.try_recv().is_err());
        if status == "stopped" {
            session.interrupt()?;
            assert!(rx.recv_timeout(Duration::from_secs(2))?.contains("abort"));
        }
        let sub = state.subscribe_window(0, 100, false);
        writeln!(
            writer,
            "{}",
            serde_json::json!({"type":"response","id":req["id"],"command":"compact","success":status!="failed"})
        )?;
        if status == "success" {
            let prompt: serde_json::Value =
                serde_json::from_str(&rx.recv_timeout(Duration::from_secs(2))?)?;
            assert_eq!(prompt["message"], "first\n\nsecond");
            assert_eq!(prompt["type"], "prompt");
            writeln!(
                writer,
                "{}",
                serde_json::json!({"type":"response","id":prompt["id"],"success":true})
            )?;
            assert!(
                matches!(&state.messages(0,0)[0].parts[0],Part::SystemEvent(e) if e.kind=="compact_completed")
            );
            writeln!(
                writer,
                "{}",
                serde_json::json!({"type":"message_end","message":{"role":"user","content":prompt["message"]}})
            )?;
            let mut users = 0;
            while users < 2 {
                let SubscriptionRecv::Event(ev) = sub.recv_timeout(Duration::from_secs(2)) else {
                    return Err("用户回显未拆分".into());
                };
                if matches!(ev,Event::Message(m) if m.role==Role::User) {
                    users += 1;
                }
            }
        } else {
            loop {
                let SubscriptionRecv::Event(ev) = sub.recv_timeout(Duration::from_secs(2)) else {
                    return Err("缺少未发送提示".into());
                };
                if matches!(ev,Event::Message(m) if matches!(&m.parts[0],Part::SystemEvent(e) if e.is_error && e.title.contains("未发送")))
                {
                    break;
                }
            }
        }
        let rows = state.messages(0, 0);
        assert!(matches!(&rows[2].parts[0],Part::Text(t) if t.text=="second"));
        assert!(rx.try_recv().is_err(), "禁止自动重发");
        session.close("done");
    }
    Ok(())
}

#[test]
fn blank_session_is_ready_before_catalog_ack() -> TResult {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, rx) = std::sync::mpsc::channel::<String>();
    let init = std::thread::spawn(move || {
        PiSession::start(
            launch(),
            Box::new(ChannelChild { sender }),
            Box::new(std::io::BufReader::new(reader)),
            Duration::from_secs(5),
        )
    });
    let read = || -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_str(
            &rx.recv_timeout(Duration::from_secs(2))?,
        )?)
    };
    let state = read()?;
    assert_eq!(state["type"], "get_state");
    writeln!(
        writer,
        "{}",
        serde_json::json!({"type":"response","success":true,"id":state["id"],"data":{"sessionId":"empty","messageCount":0,"model":{"id":"one","contextWindow":8192}}})
    )?;
    let levels = read()?;
    assert_eq!(levels["type"], "get_available_thinking_levels");
    let session = init.join().map_err(|_| "startup failed")?;
    assert_eq!(session.agent().session().conversation_id(), "empty");
    session.send_prompt("first")?;
    assert_eq!(read()?["type"], "prompt");
    session.close("done");
    Ok(())
}

#[test]
fn pi_extension_ui_only_dialogs_need_answers() -> TResult {
    use serde_json::json;
    use sidekick_core::frames::{
        RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeAnswers,
    };
    use sidekick_core::runtime::{DriverEvent, driver::Driver, pi::PiDriver};
    let mut driver = PiDriver::new();
    for method in [
        "notify",
        "setStatus",
        "setWidget",
        "setTitle",
        "set_editor_text",
    ] {
        assert!(
            driver
                .on_json(
                    json!({"type":"extension_ui_request","method":method,"id":"n"}),
                    1
                )
                .is_empty()
        );
    }
    for method in ["select", "input", "editor"] {
        let mut request =
            json!({"type":"extension_ui_request","id":"q","title":"Choose","method":method});
        if method == "select" {
            request["options"] = json!(["A", "AB"]);
        }
        request["timeout"] = json!(10000);
        let events = driver.on_json(request, 2);
        let Some(DriverEvent::Request(pending)) = events.last() else {
            return Err("missing question".into());
        };
        assert_eq!(pending.questions.len(), 1);
        let detail: serde_json::Value = serde_json::from_str(&pending.detail)?;
        assert_eq!(detail["sidekickDeadlineMs"], 10002);
        assert_eq!(pending.questions[0].allow_custom_answer, method != "select");
        let mut answer = RuntimeAnswer {
            question_id: "q".into(),
            ..Default::default()
        };
        if method == "select" {
            assert_eq!(pending.questions[0].options[1].id, "AB");
            answer.selected_values.push("AB".into());
        } else {
            answer.custom_text = "AB".into();
        }
        let line = driver
            .encode_response(
                pending,
                &Reply::Answers(RuntimeAnswers {
                    items: vec![answer],
                }),
            )
            .ok_or("missing response")?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line)?,
            json!({"type":"extension_ui_response","id":"q","value":"AB"})
        );
    }
    Ok(())
}

#[test]
fn delegated_tools_wait_for_execution_end() {
    use sidekick_core::frames::Part;
    use sidekick_core::runtime::{DriverEvent, driver::Driver, pi::PiDriver};
    let mut driver = PiDriver::new();
    let start=driver.on_line(r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"a","name":"subagent","arguments":{}}]}}"#);
    assert!(start.iter().any(|e|matches!(e,DriverEvent::Message(m) if matches!(&m.parts[..],[Part::ToolCall(c)] if c.status==ToolCallStatus::Running))));
    let end = driver.on_line(
        r#"{"type":"tool_execution_end","toolName":"subagent","toolCallId":"a","isError":true}"#,
    );
    assert!(end.iter().any(|e|matches!(e,DriverEvent::Message(m) if matches!(&m.parts[..],[Part::ToolResult(r)] if r.call_id=="a"&&r.is_error))));
}

#[test]
fn pi_turn_errors_keep_reader_alive_until_eof() -> TResult {
    use sidekick_core::frames::Part;
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, _rx) = std::sync::mpsc::channel();
    let session = PiSession::start(
        launch(),
        Box::new(ChannelChild { sender }),
        Box::new(std::io::BufReader::new(reader)),
        Duration::from_millis(50),
    );
    let state = session.agent().session();
    for line in [
        r#"{"type":"agent_start"}"#,
        r#"{"type":"message_end","message":{"role":"assistant","stopReason":"aborted","errorMessage":"Aborted","content":[{"type":"text","text":"partial"}]}}"#,
        r#"{"type":"agent_end"}"#,
        r#"{"type":"response","command":"prompt","success":false,"error":"busy"}"#,
        r#"{"type":"agent_start"}"#,
        r#"{"type":"message_end","message":{"role":"assistant","errorMessage":"timeout"}}"#,
        r#"{"type":"agent_end"}"#,
        r#"{"type":"agent_start"}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"next"}]}}"#,
        r#"{"type":"agent_end"}"#,
    ] {
        writeln!(writer, "{line}")?;
    }
    assert!(wait_for(|| state.is_closed()
        || state.messages(0, 10).iter().any(
            |m| matches!(&m.parts[..], [Part::Text(t)] if t.text == "next")
        )));
    assert!(!state.is_closed(), "单轮错误不应关闭 Pi 会话");
    assert!(wait_for(|| !state.config().is_running));
    let messages = state.messages(0, 10);
    assert!(
        messages
            .iter()
            .any(|m| matches!(&m.parts[..], [Part::Text(t)] if t.text == "partial"))
    );
    assert_eq!(
        messages
            .iter()
            .filter(|m| matches!(&m.parts[..], [Part::SystemEvent(e)] if e.is_error))
            .count(),
        2
    );
    drop(writer);
    assert!(wait_for(|| state.is_closed()), "真实 EOF 应关闭会话");
    Ok(())
}
