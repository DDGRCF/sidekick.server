//! 原生 Agent 会话：握手、事件落地、提示编码、关闭与进程退出收尾。
#![forbid(unsafe_code)]

use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sidekick_core::frames::{
    Part, Role, RuntimeRequest, SessionClosed, SessionConfig, SlashCommand, StreamingDraft,
};
use sidekick_core::runtime::driver::Driver;
use sidekick_core::runtime::{
    AgentSession, ChildProcess, DriverEvent, LaunchSpec, RuntimeError, text_message,
};
use sidekick_core::session::SubscriptionRecv;

type TResult = Result<(), Box<dyn std::error::Error>>;
const NOW: i64 = 1_700_000_000_000;

/// 记录写入内容的假进程。
#[derive(Clone, Default)]
struct RecordingChild {
    written: Arc<Mutex<Vec<String>>>,
    killed: Arc<Mutex<bool>>,
}

impl RecordingChild {
    fn lines(&self) -> Vec<String> {
        match self.written.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => Vec::new(),
        }
    }

    fn killed(&self) -> bool {
        self.killed.lock().map(|guard| *guard).unwrap_or(false)
    }
}

impl ChildProcess for RecordingChild {
    fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
        match self.written.lock() {
            Ok(mut guard) => {
                guard.push(line.to_owned());
                Ok(())
            }
            Err(_) => Err(RuntimeError::Closed),
        }
    }

    fn kill(&mut self) -> Result<(), RuntimeError> {
        if let Ok(mut guard) = self.killed.lock() {
            *guard = true;
        }
        Ok(())
    }
}

/// 逐行回放的假驱动：每行是一个前缀 + 文本，便于断言协议映射。
#[derive(Default)]
struct FakeDriver;

impl Driver for FakeDriver {
    fn handshake(&mut self) -> Option<String> {
        Some("hello".to_owned())
    }

    fn on_text(&mut self, line: &str) -> Vec<DriverEvent> {
        let Some((kind, rest)) = line.split_once(' ') else {
            return Vec::new();
        };
        match kind {
            "msg" => vec![DriverEvent::Message(Box::new(text_message(
                "m1",
                Role::Assistant,
                rest,
                "fake-1",
                NOW,
            )))],
            "draft" => vec![DriverEvent::Draft(Box::new(StreamingDraft {
                active: true,
                text: rest.to_owned(),
                ..Default::default()
            }))],
            "config" => vec![DriverEvent::Config(Box::new(SessionConfig {
                is_running: rest == "running",
                ..Default::default()
            }))],
            "ask" => vec![DriverEvent::Request(Box::new(RuntimeRequest {
                request_id: rest.to_owned(),
                title: "approve?".to_owned(),
                ..Default::default()
            }))],
            "answered" => vec![DriverEvent::Request(Box::new(RuntimeRequest {
                request_id: rest.to_owned(),
                resolved: true,
                ..Default::default()
            }))],
            "reset" => vec![DriverEvent::Reset],
            "boom" => vec![DriverEvent::Error(rest.to_owned())],
            "bye" => vec![DriverEvent::Closed(Box::new(SessionClosed {
                reason: rest.to_owned(),
            }))],
            _ => Vec::new(),
        }
    }

    fn encode_prompt(&mut self, text: &str) -> Option<String> {
        Some(format!("prompt {text}"))
    }

    fn encode_interrupt(&mut self) -> Option<String> {
        Some("interrupt".to_owned())
    }

    fn encode_close(&mut self) -> Option<String> {
        Some("close".to_owned())
    }
}

fn spec(resume: &str, seed: Vec<sidekick_core::frames::Message>) -> LaunchSpec {
    LaunchSpec {
        sid: "fake abc 12345678".to_owned(),
        tool: "fake".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        instance_id: "12345678".to_owned(),
        resume_conversation: resume.to_owned(),
        initial_messages: seed,
        now_ms: NOW,
    }
}

fn start(script: &str, child: RecordingChild) -> Arc<AgentSession> {
    let output: Box<dyn std::io::BufRead + Send> =
        Box::new(Cursor::new(script.as_bytes().to_vec()));
    AgentSession::start(
        spec("", Vec::new()),
        Box::new(FakeDriver),
        Box::new(child),
        output,
    )
}

fn wait_closed(agent: &Arc<AgentSession>) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if agent.is_closed() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err("等待会话关闭超时".into())
}

#[test]
fn receives_scripted_events_into_session_state() -> TResult {
    let child = RecordingChild::default();
    let agent = start(
        "msg hello\nconfig running\ndraft partial\nmsg done\nbye script-end\n",
        child.clone(),
    );
    wait_closed(&agent)?;
    // 握手帧必须写出。
    assert_eq!(child.lines().first().map(String::as_str), Some("hello"));

    let session = agent.session();
    let messages = session.messages(0, 10);
    assert_eq!(messages.len(), 2, "msgs={messages:?}");
    assert_eq!(messages[0].seq, 1);
    assert_eq!(messages[0].role, Role::Assistant);
    assert_eq!(messages[1].seq, 2);
    assert!(session.is_closed(), "脚本结束时必须落终态");
    Ok(())
}

#[test]
fn prompts_interrupts_and_close_write_expected_lines() -> TResult {
    let child = RecordingChild::default();
    // 脚本立即 EOF：会话会在读线程里关闭，测试前先复用写出路径。
    let output: Box<dyn std::io::BufRead + Send> = Box::new(Cursor::new(Vec::new()));
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(FakeDriver),
        Box::new(child.clone()),
        output,
    );
    // EOF 会关闭会话：这里直接验证关闭后的错误语义。
    wait_closed(&agent)?;
    assert!(matches!(agent.send_prompt("hi"), Err(RuntimeError::Closed)));
    assert!(matches!(agent.interrupt(), Err(RuntimeError::Closed)));

    // 再用一个不 EOF 的脚本验证正常写入。
    let child2 = RecordingChild::default();
    let (reader, writer) = std::io::pipe()?;
    let output: Box<dyn std::io::BufRead + Send> = Box::new(std::io::BufReader::new(reader));
    let agent2 = AgentSession::start(
        spec("", Vec::new()),
        Box::new(FakeDriver),
        Box::new(child2.clone()),
        output,
    );
    agent2.send_prompt("first")?;
    agent2.interrupt()?;
    agent2.close("user closed");
    let lines = child2.lines();
    assert_eq!(lines[0], "hello");
    assert!(lines.iter().any(|line| line == "prompt first"));
    assert!(lines.iter().any(|line| line == "interrupt"));
    assert!(lines.iter().any(|line| line == "close"));
    assert!(child2.killed(), "close 必须 kill 子进程");
    drop(writer);
    Ok(())
}

#[test]
fn requests_are_opened_and_resolved() -> TResult {
    // 脚本：打开请求 -> 解决请求 -> 退出。
    let script = "ask req-1\nanswered req-1\n";
    let child = RecordingChild::default();
    let (reader, writer) = std::io::pipe()?;
    let output: Box<dyn std::io::BufRead + Send> = Box::new(std::io::BufReader::new(reader));
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(FakeDriver),
        Box::new(child),
        output,
    );
    let session = agent.session();
    let subscription = session.subscribe_window(0, 0, false);
    // 脚本由测试线程按需推进。
    use std::io::Write;
    let mut writer = writer;
    writer.write_all(script.as_bytes())?;
    writer.flush()?;
    drop(writer);

    // 会话可能已经关闭，但订阅队列里的事件仍可取出：一直读到队列结束。
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_request = 0;
    while Instant::now() < deadline && saw_request < 2 {
        match subscription.recv_timeout(Duration::from_millis(50)) {
            SubscriptionRecv::Event(sidekick_core::session::Event::Request(_)) => saw_request += 1,
            SubscriptionRecv::Event(_) => {}
            SubscriptionRecv::Timeout => {}
            SubscriptionRecv::Closed => break,
        }
    }
    assert!(saw_request >= 2, "请求与解决都应广播: {saw_request}");
    assert!(
        session.pending_requests().is_empty(),
        "解决后不应残留待决请求"
    );
    drop(agent);
    Ok(())
}

#[test]
fn driver_error_closes_session_and_kills_child() -> TResult {
    let child = RecordingChild::default();
    let agent = start("boom driver exploded\n", child.clone());
    wait_closed(&agent)?;
    assert!(child.killed(), "驱动错误必须回收进程");
    Ok(())
}

#[test]
fn oversized_line_closes_session() -> TResult {
    // 超过 16 MiB 的单行必须关闭会话而不是无限吃内存。
    let mut script = String::from("msg ");
    script.push_str(&"x".repeat(sidekick_core::runtime::MAX_LINE_BYTES + 16));
    script.push('\n');
    let child = RecordingChild::default();
    let agent = start(&script, child.clone());
    wait_closed(&agent)?;
    assert!(child.killed());
    Ok(())
}

#[test]
fn seeded_history_is_visible_before_any_event() -> TResult {
    let seed = vec![text_message("seed-1", Role::User, "resume me", "", NOW)];
    let output: Box<dyn std::io::BufRead + Send> = Box::new(Cursor::new(Vec::new()));
    let child = RecordingChild::default();
    let agent = AgentSession::start(
        spec("conv-1", seed),
        Box::new(FakeDriver),
        Box::new(child),
        output,
    );
    let session = agent.session();
    let messages = session.messages(0, 10);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].seq, 1);
    assert_eq!(
        session.conversation_id(),
        "conv-1",
        "恢复的会话 id 必须绑定"
    );
    wait_closed(&agent)?;
    Ok(())
}

#[test]
fn parts_are_preserved_for_message_events() -> TResult {
    let script = "msg preserve me\n";
    let child = RecordingChild::default();
    let agent = start(script, child);
    wait_closed(&agent)?;
    let messages = agent.session().messages(0, 10);
    assert_eq!(messages.len(), 1);
    match &messages[0].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "preserve me"),
        other => return Err(format!("期望文本部件: {other:?}").into()),
    }
    Ok(())
}

/// 支持 JSON-RPC 响应的假驱动：`req <id>` 行被识别为响应。
struct RpcDriver;

impl Driver for RpcDriver {
    fn response_id(&self, value: &serde_json::Value) -> Option<String> {
        if value.get("result").is_none() && value.get("error").is_none() {
            return None;
        }
        value
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .map(|id| id.to_string())
    }

    fn on_text(&mut self, line: &str) -> Vec<DriverEvent> {
        if line.contains("msg") {
            return vec![DriverEvent::Message(Box::new(text_message(
                "m",
                Role::Assistant,
                line,
                "",
                NOW,
            )))];
        }
        Vec::new()
    }

    fn encode_prompt(&mut self, text: &str) -> Option<String> {
        Some(text.to_owned())
    }
}

#[test]
fn rpc_request_resolves_from_response_line() -> TResult {
    let (reader, writer) = std::io::pipe()?;
    let output: Box<dyn std::io::BufRead + Send> = Box::new(std::io::BufReader::new(reader));
    let child = RecordingChild::default();
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(RpcDriver),
        Box::new(child.clone()),
        output,
    );
    let id = agent.next_request_id();
    assert_eq!(id, 1, "首个请求 id 为 1");
    let request_line = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize"}}"#);

    let requester = {
        let agent = Arc::clone(&agent);
        std::thread::spawn(move || agent.rpc_request(&request_line, id, Duration::from_secs(2)))
    };
    // 等请求写入后回响应。
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && child.lines().is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    use std::io::Write;
    let mut writer = writer;
    writer.write_all(
        format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"ok\":true}}}}\n").as_bytes(),
    )?;
    writer.flush()?;

    let value = requester.join().map_err(|_| "请求线程 panic")??;
    assert_eq!(
        value.get("result").and_then(|result| result.get("ok")),
        Some(&serde_json::Value::Bool(true))
    );
    drop(writer);
    agent.close("done");
    Ok(())
}

#[test]
fn rpc_request_times_out_and_closed_session_rejects() -> TResult {
    let (reader, writer) = std::io::pipe()?;
    let output: Box<dyn std::io::BufRead + Send> = Box::new(std::io::BufReader::new(reader));
    let child = RecordingChild::default();
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(RpcDriver),
        Box::new(child),
        output,
    );
    let id = agent.next_request_id();
    let result = agent.rpc_request("{\"id\":1}", id, Duration::from_millis(50));
    match result {
        Err(RuntimeError::TimedOut(message)) => assert!(message.contains("超时"), "{message}"),
        other => return Err(format!("期望超时错误，实际 {other:?}").into()),
    }
    agent.close("done");
    assert!(matches!(
        agent.rpc_request("{\"id\":2}", 2, Duration::from_millis(50)),
        Err(RuntimeError::Closed)
    ));
    drop(writer);
    Ok(())
}

#[test]
fn pending_requests_fail_when_process_exits() -> TResult {
    let (reader, writer) = std::io::pipe()?;
    let output: Box<dyn std::io::BufRead + Send> = Box::new(std::io::BufReader::new(reader));
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(RpcDriver),
        Box::new(RecordingChild::default()),
        output,
    );
    let id = agent.next_request_id();
    let requester = {
        let agent = Arc::clone(&agent);
        std::thread::spawn(move || agent.rpc_request("{\"id\":1}", id, Duration::from_secs(10)))
    };
    // 不写响应，直接关闭管道模拟进程退出。
    std::thread::sleep(Duration::from_millis(50));
    drop(writer);
    let result = requester.join().map_err(|_| "请求线程 panic")?;
    match result {
        Err(RuntimeError::Unsupported(message)) => {
            assert!(message.contains("进程已退出"), "{message}");
        }
        other => return Err(format!("期望进程退出错误，实际 {other:?}").into()),
    }
    Ok(())
}

/// 需要请求 id 的驱动必须由编排层发送提示，直接 send_prompt 要被拒绝。
struct OrchestratedOnlyDriver;

impl Driver for OrchestratedOnlyDriver {
    fn on_text(&mut self, _line: &str) -> Vec<DriverEvent> {
        Vec::new()
    }

    fn encode_prompt(&mut self, _text: &str) -> Option<String> {
        None
    }
}

#[test]
fn orchestrated_driver_rejects_direct_prompt() -> TResult {
    let (reader, writer) = std::io::pipe()?;
    let output: Box<dyn std::io::BufRead + Send> = Box::new(std::io::BufReader::new(reader));
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(OrchestratedOnlyDriver),
        Box::new(RecordingChild::default()),
        output,
    );
    match agent.send_prompt("hi") {
        Err(RuntimeError::Unsupported(message)) => {
            assert!(message.contains("编排层"), "{message}");
        }
        other => return Err(format!("期望 Unsupported，实际 {other:?}").into()),
    }
    drop(writer);
    agent.close("done");
    Ok(())
}

#[test]
fn resumed_output_continues_seed_sequence() -> TResult {
    let seed = vec![text_message("seed-1", Role::User, "resume", "", NOW)];
    let agent = AgentSession::start(
        spec("conv-1", seed),
        Box::new(FakeDriver),
        Box::new(RecordingChild::default()),
        Box::new(Cursor::new(b"msg new reply\n")),
    );
    wait_closed(&agent)?;
    let (page, more, latest) = agent.session().messages_page(1, 0, 20);
    assert_eq!((page.len(), more, latest), (1, false, 2));
    assert_eq!(page[0].seq, 2);
    assert_eq!(page[0].conversation_id, "conv-1");
    Ok(())
}

#[test]
fn commands_catalog_replaces_and_clears() -> TResult {
    let agent = start("", RecordingChild::default());
    assert!(agent.commands_snapshot().is_empty());
    agent.apply(
        vec![DriverEvent::Commands(vec![
            SlashCommand {
                name: "compact".to_owned(),
                description: "压缩上下文".to_owned(),
                ..Default::default()
            },
            SlashCommand {
                name: "btw".to_owned(),
                ..Default::default()
            },
        ])],
        NOW,
    );
    let snapshot = agent.commands_snapshot();
    assert_eq!(snapshot.len(), 2);
    assert_eq!(snapshot[0].name, "compact");
    // 整体替换：新声明为空也要清空旧目录（不能残留已失效命令）。
    agent.apply(vec![DriverEvent::Commands(Vec::new())], NOW);
    assert!(agent.commands_snapshot().is_empty());
    agent.close("done");
    Ok(())
}

#[test]
fn context_survives_turn_config_and_preserves_session_capabilities() -> TResult {
    let (reader, _writer) = std::io::pipe()?;
    let agent = AgentSession::start(
        spec("", Vec::new()),
        Box::new(FakeDriver),
        Box::new(RecordingChild::default()),
        Box::new(std::io::BufReader::new(reader)),
    );
    agent.apply(
        vec![
            DriverEvent::Context(Box::new(sidekick_core::frames::ContextUsage {
                used_tokens: 100,
                max_tokens: 1000,
                percent: 10,
                ..Default::default()
            })),
            DriverEvent::Config(Box::new(SessionConfig {
                is_running: true,
                ..Default::default()
            })),
        ],
        NOW,
    );
    let running = agent.session().config();
    assert!(running.is_running && running.supports_interrupt);
    assert_eq!(running.turn_started_unix_ms, NOW);
    agent.apply(vec![DriverEvent::Config(Box::default())], NOW + 1);
    let idle = agent.session().config();
    assert_eq!(idle.session_id, "fake abc 12345678");
    assert_eq!(
        idle.context_usage.ok_or("轮次结束丢失用量")?.used_tokens,
        100
    );
    assert!(!idle.is_running);
    agent.close("done");
    Ok(())
}

#[test]
fn acp_window_and_count_can_arrive_in_either_order() -> TResult {
    let (reader, _writer) = std::io::pipe()?;
    let mut launch = spec("", Vec::new());
    launch.tool = "devin".into();
    let agent = AgentSession::start(
        launch,
        Box::new(FakeDriver),
        Box::new(RecordingChild::default()),
        Box::new(std::io::BufReader::new(reader)),
    );
    for (used, window, percent) in [(1200, 0, -1), (0, 12000, 10), (2400, 0, 20), (0, 12000, 20)] {
        agent.apply(
            vec![DriverEvent::Context(Box::new(
                sidekick_core::frames::ContextUsage {
                    used_tokens: used,
                    max_tokens: window,
                    percent: sidekick_core::session::compute_context_percent(used, window),
                    ..Default::default()
                },
            ))],
            NOW,
        );
        let context = agent
            .session()
            .config()
            .context_usage
            .ok_or("missing context")?;
        assert_eq!(context.percent, percent);
    }
    agent.close("done");
    Ok(())
}
