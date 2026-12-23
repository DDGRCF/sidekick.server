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
    assert_eq!(resume["params"]["excludeTurns"], true);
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
        driver.response_key(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#),
        Some("5".to_owned())
    );
    // 错误响应也算响应。
    assert_eq!(
        driver.response_key(r#"{"jsonrpc":"2.0","id":6,"error":{"message":"x"}}"#),
        Some("6".to_owned())
    );
    // 通知与服务端请求都不是响应。
    assert!(
        driver
            .response_key(r#"{"method":"turn/started","params":{}}"#)
            .is_none()
    );
    assert!(
        driver
            .response_key(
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

/// 把写入转成通道的假进程，测试线程据此生成响应。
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
        sid: "codex abc 12345678".to_owned(),
        tool: "codex".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        instance_id: "12345678".to_owned(),
        resume_conversation: String::new(),
        initial_messages: Vec::new(),
        now_ms: 1_700_000_000_000,
    }
}

/// 起一个会话并返回（会话, 请求通道, 脚本写端）。
fn boot(resume: &str) -> TResult2 {
    boot_observed(resume, None)
}

fn boot_observed(
    resume: &str,
    observer: Option<std::sync::mpsc::Sender<serde_json::Value>>,
) -> TResult2 {
    let (reader, mut writer) = std::io::pipe()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let mut spec = launch();
    spec.resume_conversation = resume.to_owned();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        use std::io::Write;
        while let Ok(line) = receiver.recv() {
            let Some(value) = serde_json::from_str::<serde_json::Value>(&line).ok() else {
                continue;
            };
            let method = value["method"].as_str().unwrap_or("").to_owned();
            let id = value["id"].clone();
            if let Some(tx) = &observer
                && matches!(
                    method.as_str(),
                    "thread/compact/start" | "turn/start" | "turn/interrupt"
                )
            {
                tx.send(value.clone()).map_err(|err| err.to_string())?;
            }
            let reply = match method.as_str() {
                "account/rateLimits/read" if value["params"]["threadId"] == "thr-new" => Some(serde_json::json!({"id":id,"result":{"rateLimits":{"primary":{"usedPercent":18,"windowDurationMins":300}}}}).to_string()),
                "account/read" if value["params"]["refreshToken"] == false => Some(serde_json::json!({"id":id,"result":{"account":{"planType":"pro"}}}).to_string()),
                "initialize" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}"
                )),
                "thread/start" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"thread\":{{\"id\":\"thr-new\",\"model\":\"gpt-5-codex\"}}}}}}"
                )),
                "thread/resume" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"thread\":{{\"id\":\"thr-resume\"}}}}}}"
                )),
                "thread/compact/start" | "turn/start" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}"
                )),
                "turn/interrupt" => Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}"
                )),
                _ => None,
            };
            if let Some(reply) = reply {
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .map_err(|err| err.to_string())?;
            }
            if method == "turn/start" {
                writer
                    .write_all(
                        b"{\"method\":\"turn/started\",\"params\":{\"turn\":{\"id\":\"turn-9\"}}}\n",
                    )
                    .map_err(|err| err.to_string())?;
            }
            writer.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    });
    let child = ChannelChild { sender };
    let session = sidekick_core::runtime::codex::CodexSession::start(
        spec,
        Box::new(child),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_secs(2),
    )?;
    Ok((session, responder))
}

type TResult2 = Result<
    (
        std::sync::Arc<sidekick_core::runtime::codex::CodexSession>,
        std::thread::JoinHandle<Result<(), String>>,
    ),
    Box<dyn std::error::Error>,
>;

#[test]
fn session_orchestrates_handshake_and_turns() -> TResult {
    use sidekick_core::session::SubscriptionRecv;
    use std::time::{Duration, Instant};
    let (tx, rx) = std::sync::mpsc::channel();
    let (session, responder) = boot_observed("", Some(tx))?;
    let agent = session.agent();
    let sub = agent.session().subscribe_window(0, 100, false);
    assert_eq!(session.thread_id(), "thr-new");
    session.send_prompt("do something")?;
    let rows = session.agent().session().messages(0, 0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].role, Role::User);
    assert_eq!(rows[0].conversation_id, "thr-new");
    assert!(matches!(&rows[0].parts[0],Part::Text(t) if t.text=="do something"));
    // 提示词确认即可置 running，空响应的轮次编号要等 turn/started 通知。
    let deadline = Instant::now() + Duration::from_secs(2);
    let remaining = || deadline.saturating_duration_since(Instant::now());
    assert_eq!(rx.recv_timeout(remaining())?["method"], "turn/start");
    while !agent.with_driver(|d| {
        d.as_any_mut()
            .and_then(|d| d.downcast_mut::<CodexDriver>())
            .is_some_and(|d| d.turn_id() == "turn-9")
    }) {
        if remaining().is_zero()
            || !matches!(sub.recv_timeout(remaining()), SubscriptionRecv::Event(_))
        {
            return Err("未收到 turn-9 的启动通知".into());
        }
    }
    assert!(agent.session().config().is_running);
    session.interrupt()?;
    let interrupt = rx.recv_timeout(remaining())?;
    assert_eq!(interrupt["method"], "turn/interrupt");
    assert_eq!(interrupt["params"]["turnId"], "turn-9");
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn session_resume_uses_thread_resume() -> TResult {
    let (session, responder) = boot("thr-resume")?;
    assert_eq!(session.thread_id(), "thr-resume");
    session.close("done");
    drop(responder);
    Ok(())
}

#[test]
fn session_fails_when_child_closed() -> TResult {
    let (reader, _writer) = std::io::pipe()?;
    let result = sidekick_core::runtime::codex::CodexSession::start(
        launch(),
        Box::new(ChannelChildClosed),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_millis(200),
    );
    match result {
        Err(sidekick_core::runtime::RuntimeError::Startup(_)) => {}
        Err(other) => return Err(format!("期望握手失败，实际 {other}").into()),
        Ok(_) => return Err("握手必须失败".into()),
    }
    Ok(())
}

/// 总是返回 Closed 的假进程（模拟进程已退出）。
struct ChannelChildClosed;

impl sidekick_core::runtime::ChildProcess for ChannelChildClosed {
    fn write_line(&mut self, _line: &str) -> Result<(), sidekick_core::runtime::RuntimeError> {
        Err(sidekick_core::runtime::RuntimeError::Closed)
    }

    fn kill(&mut self) -> Result<(), sidekick_core::runtime::RuntimeError> {
        Ok(())
    }
}

#[test]
fn context_uses_last_request_and_skips_other_threads() {
    let mut driver = driver();
    let line = r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr-1","tokenUsage":{"modelContextWindow":10000,"total":{"totalTokens":90000},"last":{"totalTokens":2500,"inputTokens":2300,"cachedInputTokens":2000,"outputTokens":200}}}}"#;
    assert!(driver.on_line(&line.replace("thr-1", "thr-2")).is_empty());
    assert!(
        matches!(driver.on_line(line).as_slice(),[DriverEvent::Context(u)] if u.used_tokens==2500 && u.percent==25 && u.cache_read_tokens==2000)
    );
}

#[test]
fn compact_command_waits_for_native_completion() -> TResult {
    use std::time::Duration;
    let (tx, rx) = std::sync::mpsc::channel();
    let (session, _responder) = boot_observed("", Some(tx))?;
    session.send_prompt("/compact")?;
    let agent = session.agent();
    assert!(agent.session().is_compact_active(), "必须触发原生压缩");
    let start = rx.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(start["method"], "thread/compact/start");
    assert_eq!(start["params"]["threadId"], "thr-new");
    let notify = |method: &str, thread: &str, turn: &str| {
        let value = serde_json::json!({"method":method,"params":{"threadId":thread,"turn":{"id":turn,"status":"completed"}}});
        let events = agent.with_driver(|d| d.on_json(value, 0));
        agent.apply(events, 0);
    };
    session.send_prompt("one")?;
    notify("turn/started", "thr-new", "c");
    for method in ["item/started", "item/completed"] {
        let item = serde_json::json!({"method":method,"params":{
            "threadId":"thr-new","turnId":"c","item":{"type":"contextCompaction","id":"native-c"}
        }});
        let events = agent.with_driver(|d| d.on_json(item, 0));
        assert!(
            events.is_empty(),
            "手动压缩已有进度行，不能再产生工具或草稿"
        );
    }
    notify("thread/compacted", "thr-new", "c");
    notify("turn/completed", "other", "c");
    notify("turn/completed", "thr-new", "stale");
    session.send_prompt("two")?;
    assert!(rx.try_recv().is_err(), "压缩途中不能发送 turn/start");
    notify("turn/completed", "thr-new", "c");
    let request = rx.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(request["method"], "turn/start");
    assert_eq!(request["params"]["threadId"], "thr-new");
    assert_eq!(
        request["params"]["input"],
        serde_json::json!([{"type":"text","text":"one"},{"type":"text","text":"two"}])
    );
    let sub = agent.session().subscribe_window(0, 100, false);
    let mut users = 0;
    while users < 2 {
        use sidekick_core::session::{Event, SubscriptionRecv};
        let SubscriptionRecv::Event(ev) = sub.recv_timeout(Duration::from_secs(2)) else {
            return Err("未提交待发消息".into());
        };
        if matches!(ev,Event::Message(m) if m.role==Role::User) {
            users += 1;
        }
    }
    assert_eq!(agent.session().messages(0, 0).len(), 3);
    session.close("done");
    Ok(())
}

#[test]
fn automatic_compaction_remains_visible_without_manual_progress() {
    let mut driver = driver();
    let start = serde_json::json!({"method":"item/started","params":{
        "threadId":"thr-1","item":{"type":"contextCompaction","id":"auto"}
    }});
    let events = driver.on_json(start, 0);
    assert!(events.iter().any(|event| matches!(event,
        DriverEvent::Message(msg) if matches!(&msg.parts[0], Part::ToolCall(call) if call.name == "contextCompaction")
    )));
}

#[test]
fn live_usage_and_quota_are_independent_and_survive_wire_roundtrip() -> TResult {
    use sidekick_core::frames::SessionConfig;
    let (session, _responder) = boot("")?;
    let agent = session.agent();
    let mut driver = driver();
    for (ms, line) in [
        (
            20,
            r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"planType":"plus","primary":{"windowDurationMins":300,"usedPercent":12,"resetsAt":100},"secondary":{"windowDurationMins":10080,"usedPercent":75}}}}"#,
        ),
        (
            21,
            r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr-1","tokenUsage":{"last":{"totalTokens":300},"modelContextWindow":1000}}}"#,
        ),
        (
            22,
            r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr-1","tokenUsage":{"last":{"inputTokens":350,"outputTokens":50}}}}"#,
        ),
        (
            19,
            r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"planType":"old"}}}"#,
        ),
    ] {
        agent.apply(driver.on_json(serde_json::from_str(line)?, ms), ms);
    }
    let cfg = SessionConfig::decode(&agent.session().config().encode())?;
    let quota = cfg.quota.ok_or("缺少额度")?;
    assert_eq!(quota.plan, "plus");
    assert_eq!(quota.windows.len(), 2);
    assert_eq!(quota.windows[0].resets_at_unix_sec, 100);
    assert_eq!(quota.windows[1].used_percent, 75);
    assert_eq!(cfg.context_usage.ok_or("缺少上下文")?.percent, 40);
    session.close("done");
    Ok(())
}

#[test]
fn silent_completion_closes_original_call_once() -> TResult {
    let (session, _responder) = boot("")?;
    let agent = session.agent();
    let mut driver = driver();
    let start = r#"{"method":"item/started","params":{"item":{"id":"c","type":"commandExecution","command":"true"}}}"#;
    let done = r#"{"method":"item/completed","params":{"item":{"id":"c","type":"commandExecution","exitCode":0,"aggregatedOutput":""}}}"#;
    for line in [start, done, done] {
        agent.apply(driver.on_line(line), 1);
    }
    let messages = agent.session().messages(0, 10);
    assert_eq!(messages.len(), 2);
    assert!(
        matches!(&messages[0].parts[0],Part::ToolCall(call) if call.status == ToolCallStatus::Completed)
    );
    assert!(matches!(&messages[1].parts[0],Part::ToolResult(result) if !result.is_error));
    session.close("done");
    Ok(())
}

#[test]
fn cold_account_read_uses_thread_and_fills_missing_plan() -> TResult {
    let (session, _responder) = boot("")?;
    let info = sidekick_core::runtime::codex::read_account_quota(&session.agent(), 123)
        .ok_or("missing quota")?;
    assert_eq!(info.plan, "pro");
    assert_eq!(info.windows[0].used_percent, 18);
    assert_eq!(info.updated_unix_ms, 123);
    session.close("done");
    Ok(())
}

#[test]
fn completed_turn_commits_orphan_deltas_once() -> TResult {
    let mut driver = driver();
    driver.on_line(r#"{"method":"turn/started","params":{"turn":{"id":"t"}}}"#);
    driver.on_line(
        r#"{"method":"item/agentMessage/delta","params":{"itemId":"m","delta":"已回答"}}"#,
    );
    let done = r#"{"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}"#;
    let events = driver.on_line(done);
    assert!(events.iter().any(|event| matches!(event, DriverEvent::Message(m) if matches!(m.parts.as_slice(),[Part::Text(text)] if text.text=="已回答"))));
    assert!(
        !driver
            .on_line(done)
            .iter()
            .any(|event| matches!(event, DriverEvent::Message(_)))
    );
    Ok(())
}

#[test]
fn late_and_foreign_items_never_duplicate_or_replace_the_answer() -> TResult {
    let mut driver = driver();
    driver.on_line(r#"{"method":"turn/started","params":{"turn":{"id":"t"}}}"#);
    driver
        .on_line(r#"{"method":"item/agentMessage/delta","params":{"itemId":"m","delta":"final"}}"#);
    for event in [
        r#"{"method":"turn/completed","params":{"turn":{"id":"other","status":"completed"}}}"#,
        r#"{"method":"item/agentMessage/delta","params":{"threadId":"other","delta":"foreign"}}"#,
    ] {
        assert!(driver.on_line(event).is_empty());
    }
    let events = driver.on_line(
        r#"{"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}"#,
    );
    assert!(events.iter().any(|e|matches!(e,DriverEvent::Message(m) if matches!(m.parts.as_slice(),[Part::Text(t)] if t.text=="final"))));
    assert!(driver.on_line(r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m","text":"final"}}}"#).is_empty());
    driver.on_line(r#"{"method":"turn/started","params":{"turn":{"id":"next"}}}"#);
    driver.on_line(
        r#"{"method":"item/agentMessage/delta","params":{"itemId":"n","delta":"partial"}}"#,
    );
    let interrupted = driver.on_line(
        r#"{"method":"turn/completed","params":{"turn":{"id":"next","status":"interrupted"}}}"#,
    );
    assert!(
        !interrupted
            .iter()
            .any(|e| matches!(e, DriverEvent::Message(_)))
    );
    Ok(())
}

#[test]
fn rejected_initialize_stops_before_thread_creation() -> TResult {
    use sidekick_core::runtime::{ChildProcess, RuntimeError, codex::CodexSession};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Reject(std::io::PipeWriter, Arc<AtomicUsize>);
    impl ChildProcess for Reject {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            use std::io::Write;
            self.1.fetch_add(1, Ordering::Relaxed);
            let request: serde_json::Value =
                serde_json::from_str(line).map_err(|_| RuntimeError::Closed)?;
            let response = serde_json::json!({"id":request["id"],"error":{"message":"rejected"}});
            writeln!(self.0, "{response}").map_err(|_| RuntimeError::Closed)
        }
        fn kill(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }
    }
    let (reader, writer) = std::io::pipe()?;
    let sent = Arc::new(AtomicUsize::new(0));
    let result = CodexSession::start(
        launch(),
        Box::new(Reject(writer, sent.clone())),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_secs(2),
    );
    assert!(matches!(result, Err(RuntimeError::Startup(_))));
    assert_eq!(
        sent.load(Ordering::Relaxed),
        1,
        "初始化被拒绝后禁止发起新线程"
    );
    Ok(())
}

#[test]
fn missing_rollout_reports_resume_without_disclosing_error_body() -> TResult {
    use sidekick_core::runtime::{ChildProcess, RuntimeError, codex::CodexSession};
    struct Missing(std::io::PipeWriter);
    impl ChildProcess for Missing {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            use std::io::Write;
            let req: serde_json::Value =
                serde_json::from_str(line).map_err(|_| RuntimeError::Closed)?;
            let reply = match req["method"].as_str() {
                Some("initialize") => serde_json::json!({"id":req["id"],"result":{}}),
                Some("initialized") => return Ok(()),
                Some("thread/resume") => {
                    serde_json::json!({"id":req["id"],"error":{"code":-32600,"message":"no rollout found for thread id hidden-id /private/test"}})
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
    let mut spec = launch();
    spec.resume_conversation = "hidden-id".to_owned();
    let Err(error) = CodexSession::start(
        spec,
        Box::new(Missing(writer)),
        Box::new(std::io::BufReader::new(reader)),
        RuntimeMode::ApprovalRequired,
        std::time::Duration::from_secs(2),
    ) else {
        return Err("恢复失败不能创建新会话".into());
    };
    let text = error.to_string();
    assert!(
        text.contains("恢复") && text.contains("未找到") && text.contains("-32600"),
        "{text}"
    );
    assert!(!text.contains("hidden-id") && !text.contains("/private"));
    Ok(())
}

#[test]
fn questions_keep_deadlines_and_nonblocking_mode() -> TResult {
    let mut driver = driver();
    let events = driver.on_json(
        serde_json::json!({"id":71,"method":"item/tool/requestUserInput",
            "params":{"autoResolutionMs":5000,"isBlocking":false,"questions":[]}}),
        1000,
    );
    let Some(DriverEvent::Request(req)) = events.get(1) else {
        return Err("missing request".into());
    };
    let detail: serde_json::Value = serde_json::from_str(&req.detail)?;
    assert_eq!(detail["sidekickDeadlineMs"], 6000);
    assert_eq!(detail["isBlocking"], false);
    Ok(())
}

#[test]
fn late_items_do_not_restart_a_finished_turn() {
    let mut driver = driver();
    driver.on_json(
        serde_json::json!({"method":"turn/started","params":{"turn":{"id":"done"}}}),
        1,
    );
    driver.on_json(
        serde_json::json!({"method":"turn/completed","params":{"turn":{"id":"done"}}}),
        2,
    );
    let events=driver.on_json(serde_json::json!({"method":"item/started","params":{"turnId":"done","item":{"type":"commandExecution","id":"late"}}}),3);
    assert!(events.is_empty(), "late tool must not revive a draft");
}

#[test]
fn child_state_is_separate_from_parent_tool_lifetime() {
    let mut driver = driver();
    let item = serde_json::json!({"type":"collabAgentToolCall","id":"a","tool":"spawnAgent","receiverThreadIds":["kid"],"agentsStates":{"kid":{"status":"running","message":"private"}}});
    let events = driver.on_json(
        serde_json::json!({"method":"item/completed","params":{"item":item}}),
        1,
    );
    assert!(events.iter().any(|e|matches!(e,DriverEvent::Message(m) if matches!(m.parts.first(),Some(Part::ToolResult(t)) if t.output.contains("running") && !t.output.contains("private")))));
    let child = serde_json::json!({"type":"subAgentActivity","id":"b","agentThreadId":"kid","kind":"completed"});
    let events = driver.on_json(
        serde_json::json!({"method":"item/completed","params":{"item":child}}),
        2,
    );
    assert!(matches!(events.as_slice(), [DriverEvent::Message(_)]));
}

#[test]
fn native_title_and_final_answer_survive_progress_messages() -> TResult {
    let (session, _responder) = boot("")?;
    let agent = session.agent();
    let mut d = driver();
    for line in [
        r#"{"method":"thread/name/updated","params":{"threadId":"thr-1","threadName":"原生标题"}}"#,
        r#"{"method":"thread/name/updated","params":{"threadId":"other","threadName":"错误标题"}}"#,
        r#"{"method":"item/completed","params":{"item":{"id":"1","type":"agentMessage","phase":"final_answer","text":"已修复"}}}"#,
        r#"{"method":"item/completed","params":{"item":{"id":"2","type":"agentMessage","phase":"commentary","text":"正在验证"}}}"#,
    ] {
        agent.apply(d.on_line(line), 1);
    }
    let row = agent.session().proto_session();
    assert_eq!(row.title, "原生标题");
    assert_eq!(row.last_reply_preview, "已修复");
    session.close("done");
    Ok(())
}
