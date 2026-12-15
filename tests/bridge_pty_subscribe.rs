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
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-pty-sub-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let cwd = dir.to_string_lossy().into_owned();
    let sid = sidekick_core::sid::generate_sid(
        "codex",
        &cwd,
        &std::env::var("HOME").unwrap_or_default(),
        &cwd,
        Some("12345678"),
    )
    .map_err(|error| format!("sid: {error}"))?;
    sidekick_core::state::save(
        &state_dir,
        &sidekick_core::state::Record {
            key: sid.clone(),
            tool: "codex".to_owned(),
            cwd,
            instance_id: "12345678".to_owned(),
            ..Default::default()
        },
    )?;
    let config = BridgeConfig {
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec!["codex".to_owned()],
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
