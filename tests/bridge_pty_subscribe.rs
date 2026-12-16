//! STREAM_PTY：打开 PTY、写入、读到输出、resize 与退订关闭。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use sidekick_core::bridge::remote_handler::{RemoteConnection, RemoteHandler};
use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{
    Frame, FrameBody, Hello, ProtocolVersion, PtyResizeRequest, PtyWriteRequest, SessionEventKind,
    Stream, SubscribeRequest, UnsubscribeRequest,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    conn: RemoteConnection,
    sid: String,
    base: std::path::PathBuf,
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    fixture_for("")
}

fn fixture_for(socket: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-pty-sub-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let cwd = dir.to_string_lossy().into_owned();
    let tool = if socket.is_empty() { "shell" } else { "codex" };
    let sid = sidekick_core::sid::generate_sid(
        tool,
        &cwd,
        &std::env::var("HOME").unwrap_or_default(),
        &cwd,
        Some("12345678"),
    )
    .map_err(|error| format!("sid: {error}"))?;
    if socket.is_empty() {
        sidekick_core::state::save(
            &state_dir,
            &sidekick_core::state::Record {
                key: sid.clone(),
                tool: tool.to_owned(),
                cwd,
                instance_id: "12345678".to_owned(),
                ..Default::default()
            },
        )?;
    }
    let config = BridgeConfig {
        tmux_socket: socket.to_owned(),
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec![tool.to_owned()],
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let service = Arc::new(BridgeService::new(config).map_err(|error| format!("config: {error}"))?);
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", service));
    let conn = RemoteConnection::new(handler, "peer-1");
    Ok(Fixture { conn, sid, base })
}

fn frame(id: u64, body: FrameBody) -> Frame {
    Frame {
        version: ProtocolVersion::V3,
        id,
        reply_to: 0,
        body: Some(body),
    }
}

fn hello() -> Frame {
    frame(
        1,
        FrameBody::Hello(Hello {
            agent: "sidekick-android/0.1.0".to_owned(),
            capabilities: vec![CHAT_IDENTITY_CAP.to_owned()],
            ..Default::default()
        }),
    )
}

fn pty_output(frame: &Frame) -> Option<&[u8]> {
    match frame.body.as_ref() {
        Some(FrameBody::Event(event)) => match event.kind.as_ref() {
            Some(SessionEventKind::PtyOutput(output)) => Some(&output.data),
            _ => None,
        },
        _ => None,
    }
}

fn wait_output(conn: &mut RemoteConnection, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(frame)) = conn.next_event(Duration::from_millis(20))
            && let Some(data) = pty_output(&frame)
        {
            return Some(data.to_vec());
        }
    }
    None
}

#[test]
fn pty_subscription_streams_output_and_closes() -> TResult {
    let mut fixture = fixture()?;
    assert!(fixture.conn.process_request(hello()).is_some());
    let ack = fixture
        .conn
        .process_request(frame(
            2,
            FrameBody::Subscribe(SubscribeRequest {
                session_id: fixture.sid.clone(),
                streams: vec![Stream::Pty],
                after_seq: 0,
                initial_tail_limit: 0,
            }),
        ))
        .ok_or("缺少 PTY 订阅 Ack")?;
    match ack.body {
        Some(FrameBody::Ack(_)) => {}
        other => return Err(format!("期望 Ack，得到 {other:?}").into()),
    }

    // 写入命令并读到回显/输出。
    let write = fixture
        .conn
        .process_request(frame(
            3,
            FrameBody::PtyWrite(PtyWriteRequest {
                session_id: fixture.sid.clone(),
                data: b"echo pty-hello\n".to_vec(),
            }),
        ))
        .ok_or("缺少写入 Ack")?;
    assert!(matches!(write.body, Some(FrameBody::Ack(_))));
    let output = wait_output(&mut fixture.conn, Duration::from_secs(3)).ok_or("未收到 PTY 输出")?;
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("pty-hello"),
        "PTY 输出应包含命令结果: {text:?}"
    );

    // 尺寸调整 → Ack。
    let resize = fixture
        .conn
        .process_request(frame(
            4,
            FrameBody::PtyResize(PtyResizeRequest {
                session_id: fixture.sid.clone(),
                cols: 100,
                rows: 30,
                force: true,
            }),
        ))
        .ok_or("缺少 resize Ack")?;
    assert!(matches!(resize.body, Some(FrameBody::Ack(_))));

    // 退订后不再有输出。
    let unsubscribe = fixture
        .conn
        .process_request(frame(
            5,
            FrameBody::Unsubscribe(UnsubscribeRequest {
                session_id: fixture.sid.clone(),
            }),
        ))
        .ok_or("缺少退订 Ack")?;
    assert!(matches!(unsubscribe.body, Some(FrameBody::Ack(_))));
    assert!(
        wait_output(&mut fixture.conn, Duration::from_millis(300)).is_none(),
        "退订后不能再推送 PTY 输出"
    );
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}

#[test]
fn mixed_subscription_attaches_existing_tmux_without_state() -> TResult {
    use std::process::Command;
    let socket = format!("sk-pty-check-{}", std::process::id());
    let mut fixture = fixture_for(&socket)?;
    let mut tmux = Command::new("tmux");
    let status = tmux
        .args(["-L", &socket, "new-session", "-d", "-s", &fixture.sid, "-c"])
        .arg(fixture.base.join("ws"))
        .args(["/bin/sh", "-c", "printf 'ATTACHED_OK'; exec cat"])
        .status()?;
    assert!(status.success(), "应能创建隔离 tmux");
    struct Cleanup<'a>(&'a str);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", self.0, "kill-server"])
                .status();
        }
    }
    let _cleanup = Cleanup(&socket);
    let result = (|| -> TResult {
        fixture.conn.process_request(hello()).ok_or("Hello")?;
        for id in [2, 5] {
            let ack = fixture
                .conn
                .process_request(frame(
                    id,
                    FrameBody::Subscribe(SubscribeRequest {
                        session_id: fixture.sid.clone(),
                        streams: vec![Stream::Pty, Stream::Messages],
                        ..Default::default()
                    }),
                ))
                .ok_or("无终端订阅响应")?;
            assert!(
                matches!(ack.body, Some(FrameBody::Ack(_))),
                "终端订阅失败 {:?}",
                ack.body
            );
            let mut received = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !received.windows(11).any(|s| s == b"ATTACHED_OK") {
                received.extend(
                    wait_output(
                        &mut fixture.conn,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .ok_or("未挂到目标终端")?,
                );
            }
            let _ = fixture.conn.next_event(Duration::from_millis(50))?;
            let ack = fixture
                .conn
                .process_request(frame(
                    id + 1,
                    FrameBody::PtyWrite(PtyWriteRequest {
                        session_id: fixture.sid.clone(),
                        data: b"probe\r".to_vec(),
                    }),
                ))
                .ok_or("无输入响应")?;
            assert!(matches!(ack.body, Some(FrameBody::Ack(_))));
            let mut response = Vec::new();
            while !response.windows(5).any(|s| s == b"probe") {
                response.extend(
                    wait_output(
                        &mut fixture.conn,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .ok_or("未收到按键回显")?,
                );
            }
            fixture
                .conn
                .process_request(frame(
                    id + 2,
                    FrameBody::Unsubscribe(UnsubscribeRequest {
                        session_id: fixture.sid.clone(),
                    }),
                ))
                .ok_or("退订失败")?;
        }
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&fixture.base);
    result
}
