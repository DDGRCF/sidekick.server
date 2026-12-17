//! STREAM_SCREEN 订阅：快照、内容去重、revision 递增与退订。
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sidekick_core::bridge::remote_handler::{RemoteConnection, RemoteHandler};
use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::frames::{
    Frame, FrameBody, Hello, ProtocolVersion, Screen, SessionEventKind, Stream, SubscribeRequest,
    UnsubscribeRequest,
};
use sidekick_core::local_rpc::{
    AgentBackend, HistoryBackend, LocalError, SessionBackend, TerminalBackend, WorkspaceBackend,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

struct ScreenBackend {
    ansi: Mutex<String>,
    captures: Mutex<u32>,
}

impl ScreenBackend {
    fn new() -> Self {
        Self {
            ansi: Mutex::new("one".to_owned()),
            captures: Mutex::new(0),
        }
    }

    fn set(&self, text: &str) {
        if let Ok(mut ansi) = self.ansi.lock() {
            *ansi = text.to_owned();
        }
    }
}

impl SessionBackend for ScreenBackend {}
impl HistoryBackend for ScreenBackend {}
impl AgentBackend for ScreenBackend {}
impl TerminalBackend for ScreenBackend {
    fn capture_screen(&self, _id: &str, _lines: i64) -> Result<Screen, LocalError> {
        if let Ok(mut count) = self.captures.lock() {
            *count += 1;
        }
        let ansi = self
            .ansi
            .lock()
            .map_err(|_| LocalError::internal("ansi"))?
            .clone();
        Ok(Screen {
            revision: 0,
            cols: 80,
            rows: 24,
            ansi: ansi.into_bytes(),
            cursor_row: 1,
            cursor_col: 2,
        })
    }
}
impl WorkspaceBackend for ScreenBackend {}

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

fn subscribe(id: u64) -> Frame {
    frame(
        id,
        FrameBody::Subscribe(SubscribeRequest {
            session_id: "s1".to_owned(),
            streams: vec![Stream::Screen],
            after_seq: 0,
            initial_tail_limit: 100,
        }),
    )
}

fn event_screen(payload: &Option<Frame>) -> Result<Option<Screen>, Box<dyn std::error::Error>> {
    let Some(frame) = payload else {
        return Ok(None);
    };
    match frame.body.as_ref() {
        Some(FrameBody::Event(event)) => match event.kind.as_ref() {
            Some(SessionEventKind::Screen(screen)) => Ok(Some(screen.clone())),
            other => Err(format!("期望 Screen 事件，得到 {other:?}").into()),
        },
        other => Err(format!("期望 Event 帧，得到 {other:?}").into()),
    }
}

#[test]
fn screen_subscription_dedupes_and_bumps_revision() -> TResult {
    let backend = Arc::new(ScreenBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());

    // 订阅只有 Screen 流：直接 Ack，不装消息订阅。
    let ack = conn.process_request(subscribe(2)).ok_or("缺少 Ack")?;
    assert!(matches!(ack.body, Some(FrameBody::Ack(_))));

    let first = event_screen(&conn.next_event(Duration::ZERO).map_err(|e| e.to_string())?)?
        .ok_or("首帧缺失")?;
    assert_eq!(first.revision, 1);
    assert_eq!(first.ansi, b"one");
    assert_eq!(first.cols, 80);

    // 立即再取：轮询间隔未到且内容未变 → 无事件。
    assert!(
        event_screen(&conn.next_event(Duration::ZERO).map_err(|e| e.to_string())?)?.is_none(),
        "轮询间隔内不能重复推送"
    );
    std::thread::sleep(Duration::from_millis(140));
    assert!(
        event_screen(&conn.next_event(Duration::ZERO).map_err(|e| e.to_string())?)?.is_none(),
        "内容未变化不能重复推送"
    );

    // 内容变化 → 新 revision。
    backend.set("two");
    std::thread::sleep(Duration::from_millis(140));
    let second = event_screen(&conn.next_event(Duration::ZERO).map_err(|e| e.to_string())?)?
        .ok_or("内容变化后应有事件")?;
    assert_eq!(second.revision, 2);
    assert_eq!(second.ansi, b"two");

    // 退订后不再产生屏幕事件。
    let ack = conn
        .process_request(frame(
            3,
            FrameBody::Unsubscribe(UnsubscribeRequest {
                session_id: "s1".to_owned(),
            }),
        ))
        .ok_or("缺少退订 Ack")?;
    assert!(matches!(ack.body, Some(FrameBody::Ack(_))));
    backend.set("three");
    std::thread::sleep(Duration::from_millis(140));
    assert!(
        event_screen(&conn.next_event(Duration::ZERO).map_err(|e| e.to_string())?)?.is_none(),
        "退订后不能再推送"
    );
    Ok(())
}
