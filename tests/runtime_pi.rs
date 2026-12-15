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

    // message_end → 提交助手消息。
    writeln!(
        writer,
        r#"{{"type":"message_end","message":{{"id":"m1","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"hello"}}]}}}}"#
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
        for _ in 0..3 {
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
    let config = session.agent().session().config();
    assert_eq!(config.model, "openai/gpt-5");
    assert_eq!(config.thinking_level, "high");
    assert_eq!(
        config.available_thinking_levels,
        vec!["off".to_owned(), "low".to_owned(), "high".to_owned()]
    );
    assert_eq!(config.available_models.len(), 1);
    assert_eq!(config.available_models[0].provider, "openai");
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
