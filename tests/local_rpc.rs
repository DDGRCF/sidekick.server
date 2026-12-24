//! 本地 Unix socket RPC: status/list/history/messages、rpc_*、权限与断线释放。
#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sidekick_core::frames::*;
use sidekick_core::local_rpc::{
    AgentBackend, ControlRequest, ControlResponse, HistoryBackend, LocalBackend, LocalError,
    RpcSessionHandle, SessionBackend, SessionRpcHandle, SocketServer, TerminalBackend,
    WorkspaceBackend, call_socket, message_anchor, parse_keys, tool_output,
};
use sidekick_core::session::{SessionSpec, SingleSession};

type TResult = Result<(), Box<dyn std::error::Error>>;
const NOW: i64 = 1_700_000_000_000;

fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_owned(),
    })
}

struct FakeBackend {
    session: Arc<SingleSession>,
    history: Vec<HistoryEntry>,
    sent_prompts: Arc<Mutex<Vec<String>>>,
    stopped: Arc<Mutex<Vec<String>>>,
    takeover_error: Option<String>,
    start_error: Option<String>,
}

impl FakeBackend {
    fn new() -> Self {
        let session = Arc::new(SingleSession::new(
            SessionSpec {
                sid: "pi abc".to_owned(),
                tool: "pi".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                instance_id: String::new(),
                conversation_id: "conv-1".to_owned(),
                title: String::new(),
                runtime_mode: RuntimeMode::ApprovalRequired,
                state_dir: None,
            },
            NOW,
        ));
        for i in 1..=5u64 {
            let role = if i % 2 == 1 {
                Role::User
            } else {
                Role::Assistant
            };
            let _ = session.append_message(role, "", "", vec![text_part(&format!("msg{i}"))], NOW);
        }
        Self {
            session,
            history: vec![HistoryEntry {
                conversation: Some(Box::new(Conversation {
                    id: "conv-1".to_owned(),
                    provider: "pi".to_owned(),
                    resumable: true,
                })),
                tool: "pi".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                title: "t".to_owned(),
                created_unix_ms: 1,
                updated_unix_ms: 2,
                message_count: 5,
                preview: "msg5".to_owned(),
                session_id: "pi abc".to_owned(),
                parent_id: "source".into(),
                relation: sidekick_core::frames::HistoryRelation::Fork,
            }],
            sent_prompts: Arc::new(Mutex::new(Vec::new())),
            stopped: Arc::new(Mutex::new(Vec::new())),
            takeover_error: None,
            start_error: None,
        }
    }
}

impl SessionBackend for FakeBackend {
    fn status_fields(&self) -> Vec<(String, serde_json::Value)> {
        vec![
            ("workspaces".to_owned(), serde_json::json!(["/tmp/ws"])),
            ("tools".to_owned(), serde_json::json!(["pi"])),
        ]
    }
    fn list_sessions(&self) -> Result<Vec<Session>, LocalError> {
        Ok(vec![self.session.proto_session()])
    }
    fn rpc_session(&self, id: &str) -> Option<Arc<dyn RpcSessionHandle>> {
        if id == "pi abc" {
            Some(Arc::new(SessionRpcHandle::new(Arc::clone(&self.session))))
        } else {
            None
        }
    }
    fn send_prompt_to(&self, id: &str, _conv: &str, text: &str) -> Result<(), LocalError> {
        if id != "pi abc" {
            return Err(LocalError::not_found("session unavailable"));
        }
        let mut guard = self
            .sent_prompts
            .lock()
            .map_err(|_| LocalError::internal("lock poisoned"))?;
        guard.push(text.to_owned());
        Ok(())
    }
    fn stop_session(&self, id: &str) -> Result<(), LocalError> {
        let mut guard = self
            .stopped
            .lock()
            .map_err(|_| LocalError::internal("lock poisoned"))?;
        guard.push(id.to_owned());
        Ok(())
    }
    fn takeover(&self, _server: &str, _id: &str, _conv: &str) -> Result<(), LocalError> {
        match &self.takeover_error {
            Some(msg) => Err(LocalError::internal(msg.clone())),
            None => Ok(()),
        }
    }
    fn start_session(
        &self,
        _tool: &str,
        _cwd: &str,
        _resume: &str,
        _instance: &str,
    ) -> Result<Session, LocalError> {
        match &self.start_error {
            Some(msg) => Err(LocalError::invalid(msg.clone())),
            None => Ok(self.session.proto_session()),
        }
    }
}
impl HistoryBackend for FakeBackend {
    fn list_history(
        &self,
        tool: &str,
        _cwd: &str,
        limit: u32,
    ) -> Result<Vec<HistoryEntry>, LocalError> {
        let mut out: Vec<HistoryEntry> = self
            .history
            .iter()
            .filter(|e| tool.is_empty() || e.tool == tool)
            .cloned()
            .collect();
        if limit > 0 {
            out.truncate(limit as usize);
        }
        Ok(out)
    }
    fn get_messages(
        &self,
        _tool: &str,
        conv: &str,
        after: u64,
        limit: u32,
    ) -> Result<(Vec<Message>, bool), LocalError> {
        if conv != "conv-1" {
            return Err(LocalError::not_found("conversation not found"));
        }
        let (msgs, more, _) = self.session.messages_page(after, 0, limit);
        Ok((msgs, more))
    }
}
impl AgentBackend for FakeBackend {}
impl TerminalBackend for FakeBackend {}
impl WorkspaceBackend for FakeBackend {}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sk-p2-test-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok();
    dir
}

// SocketServer 需要能从测试侧 close: 返回 Arc 的启动辅助
fn start_server(
    backend: Arc<FakeBackend>,
    sock: &Path,
) -> Result<Arc<SocketServer>, Box<dyn std::error::Error>> {
    let server = Arc::new(SocketServer::new(backend, sock.to_path_buf(), None));
    let handle = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = handle.listen_and_serve();
    });
    wait_for_socket(sock)?;
    Ok(server)
}

fn wait_for_socket(sock: &Path) -> TResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if UnixStream::connect(sock).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(format!("socket never appeared: {}", sock.display()).into())
}

#[test]
fn status_list_history_messages_unknown_and_bad_json() -> TResult {
    let dir = temp_dir("basic");
    let sock = dir.join("sub").join("bridge.sock");
    let backend = Arc::new(FakeBackend::new());
    let server = start_server(Arc::clone(&backend), &sock)?;

    let st = call_socket(
        &sock,
        &ControlRequest {
            cmd: "status".to_owned(),
            ..Default::default()
        },
    )?;
    assert!(st.ok, "status failed: {st:?}");
    let status = st.status.ok_or("missing status")?;
    assert!(status.get("pid").is_some(), "status={status:?}");
    assert_eq!(
        status.get("socket").and_then(|v| v.as_str()),
        Some(sock.to_str().ok_or("sock path")?)
    );
    assert_eq!(
        status.get("workspaces"),
        Some(&serde_json::json!(["/tmp/ws"])),
        "status={status:?}"
    );

    for cmd in ["sessions", "list"] {
        let resp = call_socket(
            &sock,
            &ControlRequest {
                cmd: cmd.to_owned(),
                ..Default::default()
            },
        )?;
        assert!(
            resp.ok && resp.sessions.len() == 1,
            "cmd={cmd} resp={resp:?}"
        );
        assert_eq!(resp.sessions[0].id, "pi abc");
    }

    let hist = call_socket(
        &sock,
        &ControlRequest {
            cmd: "history".to_owned(),
            tool: "pi".to_owned(),
            limit: 0,
            ..Default::default()
        },
    )?;
    assert!(hist.ok && hist.history.len() == 1, "history={hist:?}");

    let msgs = call_socket(
        &sock,
        &ControlRequest {
            cmd: "messages".to_owned(),
            conv: "conv-1".to_owned(),
            after: 3,
            limit: 1,
            ..Default::default()
        },
    )?;
    assert!(
        msgs.ok && msgs.messages.len() == 1 && msgs.has_more,
        "msgs={msgs:?}"
    );
    assert_eq!(msgs.messages[0].seq, 4);

    let unknown = call_socket(
        &sock,
        &ControlRequest {
            cmd: "nope".to_owned(),
            ..Default::default()
        },
    )?;
    assert!(!unknown.ok);
    assert_eq!(unknown.code, "INVALID_ARGUMENT");
    assert_eq!(unknown.error, "unknown cmd: nope");

    // 非法 JSON 返回 INVALID_ARGUMENT 且同一连接可继续用
    let conn = UnixStream::connect(&sock)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut writer = conn.try_clone()?;
    writer.write_all(b"not json\n")?;
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let bad: serde_json::Value = serde_json::from_str(line.trim())?;
    assert_eq!(
        bad.get("ok"),
        Some(&serde_json::Value::Bool(false)),
        "bad={bad}"
    );
    assert_eq!(
        bad.get("code").and_then(|v| v.as_str()),
        Some("INVALID_ARGUMENT")
    );
    let mut writer2 = reader.get_ref().try_clone()?;
    writer2.write_all(b"{\"cmd\":\"status\"}\n")?;
    let mut line2 = String::new();
    reader.read_line(&mut line2)?;
    let okv: serde_json::Value = serde_json::from_str(line2.trim())?;
    assert_eq!(okv.get("ok"), Some(&serde_json::Value::Bool(true)));

    server.close();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn socket_permissions_active_and_stale() -> TResult {
    let dir = temp_dir("perm");
    let created_dir = dir.join("newdir");
    let sock = created_dir.join("bridge.sock");
    let backend = Arc::new(FakeBackend::new());
    let server1 = start_server(Arc::clone(&backend), &sock)?;
    let meta = std::fs::metadata(&sock)?;
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o600,
        "socket 权限须 0600"
    );
    let dir_meta = std::fs::metadata(&created_dir)?;
    assert_eq!(
        dir_meta.permissions().mode() & 0o777,
        0o700,
        "新建目录须 0700"
    );

    // 第二个监听者应被拒绝(已有活跃 socket)
    let server2 = Arc::new(SocketServer::new(
        Arc::clone(&backend) as Arc<dyn LocalBackend>,
        sock.clone(),
        None,
    ));
    let err = server2.listen_and_serve();
    assert!(err.is_err(), "重复绑定活跃 socket 应失败, got {err:?}");

    server1.close();
    // Close 后 socket 文件应被移除
    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!sock.exists(), "close 后应移除 socket 文件");

    // 陈旧普通文件路径可被重新绑定(probe 连接失败后移除)
    std::fs::write(&sock, b"stale")?;
    let server3 = start_server(Arc::clone(&backend), &sock)?;
    let resp = call_socket(
        &sock,
        &ControlRequest {
            cmd: "status".to_owned(),
            ..Default::default()
        },
    )?;
    assert!(resp.ok);
    server3.close();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn rpc_guards_and_result_anchor() -> TResult {
    let backend = Arc::new(FakeBackend::new());
    let server = Arc::new(SocketServer::new(
        Arc::clone(&backend) as Arc<dyn LocalBackend>,
        PathBuf::from("/unused.sock"),
        None,
    ));

    // rpc_list 只返回 live
    let listed = server.dispatch(ControlRequest {
        cmd: "rpc_list".to_owned(),
        ..Default::default()
    });
    assert!(listed.ok && listed.sessions.len() == 1, "listed={listed:?}");

    // rpc_send: 会话存在但 conv 不匹配 -> 拒绝
    let stale = server.dispatch(ControlRequest {
        cmd: "rpc_send".to_owned(),
        id: "pi abc".to_owned(),
        conv: "stale".to_owned(),
        text: "hello".to_owned(),
        ..Default::default()
    });
    assert!(!stale.ok, "stale conv 不应被接受: {stale:?}");

    // rpc_send: 空文本拒绝
    let empty = server.dispatch(ControlRequest {
        cmd: "rpc_send".to_owned(),
        id: "pi abc".to_owned(),
        conv: "conv-1".to_owned(),
        text: "   ".to_owned(),
        ..Default::default()
    });
    assert!(
        !empty.ok && empty.error.contains("Reopen"),
        "empty={empty:?}"
    );

    // rpc_send 合法
    let good = server.dispatch(ControlRequest {
        cmd: "rpc_send".to_owned(),
        id: "pi abc".to_owned(),
        conv: "conv-1".to_owned(),
        text: "real prompt".to_owned(),
        ..Default::default()
    });
    assert!(good.ok, "good={good:?}");

    // rpc_result 工具结果与锚点
    let session = Arc::clone(&backend.session);
    let mut result_text = String::new();
    for _ in 0..90 {
        result_text.push_str("错误");
    }
    let result_msg = session
        .append_message(
            Role::Tool,
            "",
            "",
            vec![Part::ToolResult(ToolResultPart {
                call_id: "c9".to_owned(),
                output: result_text.clone(),
                is_error: true,
                truncated: false,
            })],
            NOW,
        )
        .ok_or("append result failed")?;
    let anchor = message_anchor(&result_msg);
    let ok_resp = server.dispatch(ControlRequest {
        cmd: "rpc_result".to_owned(),
        id: "pi abc".to_owned(),
        conv: "conv-1".to_owned(),
        after: result_msg.seq,
        anchor: anchor.clone(),
        ..Default::default()
    });
    assert!(ok_resp.ok, "rpc_result={ok_resp:?}");
    let status = ok_resp.status.ok_or("missing status")?;
    assert_eq!(
        status.get("output").and_then(|v| v.as_str()),
        Some(format!("Failed · {result_text}").as_str())
    );

    // 同长度改写后锚点变化 -> History changed
    let mut rewritten = result_msg.clone();
    if let Some(Part::ToolResult(r)) = rewritten.parts.first_mut() {
        r.output = "别的输出".repeat(90);
    }
    assert_ne!(message_anchor(&rewritten), anchor, "同长度改写锚点必须变化");
    let bad_anchor = server.dispatch(ControlRequest {
        cmd: "rpc_result".to_owned(),
        id: "pi abc".to_owned(),
        conv: "conv-1".to_owned(),
        after: result_msg.seq,
        anchor: "old".to_owned(),
        ..Default::default()
    });
    assert!(
        !bad_anchor.ok && bad_anchor.error == "History changed",
        "bad={bad_anchor:?}"
    );

    // after=0 -> Session unavailable
    let zero_after = server.dispatch(ControlRequest {
        cmd: "rpc_result".to_owned(),
        id: "pi abc".to_owned(),
        conv: "conv-1".to_owned(),
        after: 0,
        ..Default::default()
    });
    assert!(!zero_after.ok && zero_after.error == "Session unavailable");

    // tool_output 截断在字符边界
    let long = ToolResultPart {
        call_id: "x".to_owned(),
        output: "错误".repeat(200),
        is_error: false,
        truncated: true,
    };
    let out = tool_output(&long, 320);
    assert!(out.starts_with("Completed · "), "out={out:?}");
    assert!(
        out.ends_with(" … [truncated]") || out.ends_with("[truncated]"),
        "out={out:?}"
    );
    assert!(!out.contains('\u{fffd}'), "不得切断 UTF-8: {out:?}");

    Ok(())
}

#[test]
fn handoff_gate_excludes_input() -> TResult {
    let backend = Arc::new(FakeBackend::new());
    let server = Arc::new(SocketServer::new(
        Arc::clone(&backend) as Arc<dyn LocalBackend>,
        PathBuf::from("/unused.sock"),
        None,
    ));
    let end_input = server.reserve_rpc("pi abc", false)?;
    // 输入进行时不能移交
    assert!(server.reserve_rpc("pi abc", true).is_err());
    drop(end_input);
    let _end_handoff = server.reserve_rpc("pi abc", true)?;
    // 移交时 rpc_send 被拒且错误含移交语义
    let resp = server.dispatch(ControlRequest {
        cmd: "rpc_send".to_owned(),
        id: "pi abc".to_owned(),
        conv: "conv-1".to_owned(),
        text: "hi".to_owned(),
        ..Default::default()
    });
    assert!(!resp.ok && resp.error.contains("移交"), "resp={resp:?}");
    // 其他会话不受影响
    let other = server.reserve_rpc("other", false)?;
    drop(other);
    Ok(())
}

#[test]
fn parse_keys_aliases() -> TResult {
    let keys = parse_keys(&[
        "enter".to_owned(),
        "KEY_CTRL_C".to_owned(),
        "esc".to_owned(),
        "btab".to_owned(),
        "c-d".to_owned(),
    ])?;
    assert_eq!(
        keys,
        vec![
            Key::Enter,
            Key::CtrlC,
            Key::Escape,
            Key::ShiftTab,
            Key::CtrlD
        ]
    );
    assert!(parse_keys(&["unknown-key".to_owned()]).is_err());
    Ok(())
}

#[test]
fn rpc_watch_disconnect_releases_subscription() -> TResult {
    let dir = temp_dir("watch");
    let sock = dir.join("bridge.sock");
    let backend = Arc::new(FakeBackend::new());
    let server = start_server(Arc::clone(&backend), &sock)?;
    backend.session.update_draft_coalesced(
        StreamingDraft {
            active: true,
            text: "partial".to_owned(),
            ..Default::default()
        },
        NOW,
    );
    backend.session.flush_draft_now();

    let mut conn = UnixStream::connect(&sock)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    conn.write_all(b"{\"cmd\":\"rpc_watch\",\"id\":\"pi abc\"}\n")?;
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let ack: serde_json::Value = serde_json::from_str(line.trim())?;
    assert_eq!(
        ack.get("ok"),
        Some(&serde_json::Value::Bool(true)),
        "ack={ack}"
    );
    assert_eq!(
        ack.pointer("/session/id").and_then(|v| v.as_str()),
        Some("pi abc"),
        "ack={ack}"
    );
    // 下一帧应含 draft partial 的快照(尾窗回放内)
    let mut saw_partial = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_partial && Instant::now() < deadline {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let frame: serde_json::Value = serde_json::from_str(line.trim())?;
        if frame.get("text").and_then(|v| v.as_str()) == Some("partial") {
            saw_partial = true;
        }
        if frame.get("draft") == Some(&serde_json::Value::Bool(true)) && saw_partial {
            break;
        }
    }
    assert!(saw_partial, "应收到 partial 草稿帧");
    drop(reader);
    // 断开后订阅被释放且会话仍存活
    let deadline = Instant::now() + Duration::from_secs(5);
    while backend.session.subscriber_count() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(backend.session.subscriber_count(), 0, "空闲订阅不得泄漏");
    assert!(!backend.session.is_closed(), "断开观察不得关闭 RPC 会话");
    let stale = server.dispatch(ControlRequest {
        cmd: "rpc_send".to_owned(),
        id: "pi abc".to_owned(),
        conv: "stale".to_owned(),
        text: "test".to_owned(),
        ..Default::default()
    });
    assert!(!stale.ok);
    server.close();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn rpc_watch_anchor_reset_and_live_frame() -> TResult {
    let dir = temp_dir("anchor");
    let sock = dir.join("bridge.sock");
    let backend = Arc::new(FakeBackend::new());
    let server = start_server(Arc::clone(&backend), &sock)?;
    // 追加 seq=6 的工具结果消息作为锚点目标
    let target = backend
        .session
        .append_message(
            Role::Tool,
            "",
            "",
            vec![Part::ToolResult(ToolResultPart {
                call_id: "c1".to_owned(),
                output: "错误".repeat(90),
                is_error: true,
                truncated: false,
            })],
            NOW,
        )
        .ok_or("append failed")?;
    assert_eq!(target.seq, 6);
    let anchor = message_anchor(&target);

    // 锚点错误 -> reset=true 且从头回放(尾窗), 最终应见到 seq=6 的 Failed 帧
    let mut conn = UnixStream::connect(&sock)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req = "{\"cmd\":\"rpc_watch\",\"id\":\"pi abc\",\"conv\":\"conv-1\",\"after\":6,\"anchor\":\"old\"}\n";
    conn.write_all(req.as_bytes())?;
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let ack: serde_json::Value = serde_json::from_str(line.trim())?;
    assert_eq!(
        ack.get("reset"),
        Some(&serde_json::Value::Bool(true)),
        "ack={ack}"
    );
    let mut saw_failed_6 = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_failed_6 && Instant::now() < deadline {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let frame: serde_json::Value = serde_json::from_str(line.trim())?;
        if frame.get("seq").and_then(|v| v.as_u64()) == Some(6)
            && frame.get("result") == Some(&serde_json::Value::Bool(true))
            && frame
                .get("text")
                .and_then(|v| v.as_str())
                .map(|t| t.starts_with("Failed"))
                .unwrap_or(false)
        {
            saw_failed_6 = true;
        }
    }
    assert!(saw_failed_6, "reset 后应回放锚点消息");
    drop(reader);

    // 锚点正确 -> reset 省略/false, 之后实时消息帧 seq=7
    let mut conn2 = UnixStream::connect(&sock)?;
    conn2.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req2 = format!(
        "{{\"cmd\":\"rpc_watch\",\"id\":\"pi abc\",\"conv\":\"conv-1\",\"after\":6,\"anchor\":\"{anchor}\"}}\n"
    );
    conn2.write_all(req2.as_bytes())?;
    let mut reader2 = BufReader::new(conn2);
    line.clear();
    reader2.read_line(&mut line)?;
    let ack2: serde_json::Value = serde_json::from_str(line.trim())?;
    assert_ne!(
        ack2.get("reset"),
        Some(&serde_json::Value::Bool(true)),
        "正确锚点不应 reset: {ack2}"
    );
    backend
        .session
        .append_message(Role::Assistant, "", "", vec![text_part("live7")], NOW);
    let mut saw_live = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_live && Instant::now() < deadline {
        line.clear();
        if reader2.read_line(&mut line)? == 0 {
            break;
        }
        let frame: serde_json::Value = serde_json::from_str(line.trim())?;
        if frame.get("seq").and_then(|v| v.as_u64()) == Some(7)
            && frame.get("text").and_then(|v| v.as_str()) == Some("live7")
        {
            saw_live = true;
        }
    }
    assert!(saw_live, "应收到实时帧 seq=7");
    server.close();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = anchor;
    Ok(())
}

#[test]
fn stop_empty_id_triggers_on_stop_and_stop_session_records() -> TResult {
    let called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&called);
    let backend = Arc::new(FakeBackend::new());
    let server = Arc::new(SocketServer::new_with_on_stop(
        Arc::clone(&backend) as Arc<dyn LocalBackend>,
        PathBuf::from("/unused.sock"),
        Some(Arc::new(move || {
            flag.store(true, Ordering::SeqCst);
        })),
    ));
    let resp = server.dispatch(ControlRequest {
        cmd: "stop".to_owned(),
        ..Default::default()
    });
    assert!(
        resp.ok,
        "empty stop should ok by invoking on_stop: {resp:?}"
    );
    assert!(called.load(Ordering::SeqCst), "on_stop 应被触发");
    let resp2 = server.dispatch(ControlRequest {
        cmd: "stop".to_owned(),
        id: "pi abc".to_owned(),
        ..Default::default()
    });
    assert!(resp2.ok, "stop session={resp2:?}");
    let stopped = backend.stopped.lock();
    match stopped {
        Ok(guard) => assert_eq!(guard.as_slice(), ["pi abc"]),
        Err(_) => return Err("lock poisoned".into()),
    }
    let _resp: ControlResponse = resp2;
    Ok(())
}

#[test]
fn oversized_request_line_is_rejected_without_buffering() -> TResult {
    // 与 socket.go 的 scanner 上限一致：4 MiB。超限必须报错并断开，
    // 不能在内存里攒完整行（BufRead::read_line 本身无上限）。
    const LIMIT: usize = 4 * 1024 * 1024;
    let dir = temp_dir("bigline");
    let sock = dir.join("bridge.sock");
    let backend = Arc::new(FakeBackend::new());
    let server = start_server(Arc::clone(&backend), &sock)?;
    let conn = UnixStream::connect(&sock)?;
    conn.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut writer = conn.try_clone()?;
    let payload = vec![b'a'; LIMIT + 4096];
    let writer_thread = std::thread::spawn(move || {
        // 服务端读满上限后即断开，剩余字节写失败属预期。
        let _ = writer.write_all(&payload);
        let _ = writer.write_all(b"\n");
    });
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let resp: serde_json::Value = serde_json::from_str(line.trim())?;
    assert_eq!(
        resp.get("ok"),
        Some(&serde_json::Value::Bool(false)),
        "resp={resp}"
    );
    assert_eq!(
        resp.get("error").and_then(|v| v.as_str()),
        Some("request line too large"),
        "resp={resp}"
    );
    let _ = writer_thread.join();
    server.close();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn public_cli_uses_same_guarded_socket_for_flags_and_json() -> TResult {
    let dir = temp_dir("public-cli");
    let sock = dir.join("private/bridge.sock");
    let backend = Arc::new(FakeBackend::new());
    let server = start_server(Arc::clone(&backend), &sock)?;
    let call =
        |args: &[&str], stdin: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let mut argv = args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
            argv.extend(["--socket".into(), sock.to_string_lossy().into_owned()]);
            let mut out = Vec::new();
            let ok = sidekick_core::cli::run_control(&argv, &mut stdin.as_bytes(), &mut out);
            let frame: serde_json::Value = serde_json::from_slice(&out)?;
            assert_eq!(frame["ok"], ok);
            Ok(frame)
        };
    assert_eq!(call(&["status"], "")?["status"]["local_api"], 1);
    assert_eq!(
        call(&["sessions", "--tool", "codex"], "")?["sessions"],
        serde_json::json!([])
    );
    assert_eq!(
        call(&["session", "--id", "pi abc"], "")?["session"]["conversation"]["id"],
        "conv-1"
    );
    assert_eq!(
        call(&["session", "--id", "missing"], "")?["code"],
        "ERROR_CODE_NOT_FOUND"
    );
    assert_eq!(
        call(
            &["send", "--id", "pi abc", "--conv", "conv-1", "--stdin"],
            "一\n二"
        )?["ok"],
        true
    );
    assert_eq!(
        call(
            &["call"],
            r#"{"cmd":"send","id":"pi abc","conv":"wrong","text":"bad"}"#
        )?["ok"],
        false
    );
    assert_eq!(
        call(
            &["call"],
            r#"{"cmd":"interrupt","id":"pi abc","conv":"wrong"}"#
        )?["code"],
        "ERROR_CODE_NOT_FOUND"
    );
    assert_eq!(
        call(&["config", "--id", "pi abc", "--conv", "conv-1"], "")?["config"]["is_running"],
        false
    );
    assert_eq!(call(&["call"], r#"{"cmd":"stop"}"#)?["ok"], false);
    assert!(backend.stopped.lock().map_err(|_| "lock")?.is_empty());
    assert_eq!(
        *backend.sent_prompts.lock().map_err(|_| "lock")?,
        ["一\n二"]
    );
    server.close();
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
