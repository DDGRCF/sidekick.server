//! 慢请求分发：不阻塞读循环、队满、超时与断连取消。
#![forbid(unsafe_code)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sidekick_core::bridge::remote_handler::{Dispatcher, RemoteConnection, RemoteHandler};
use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::frames::{
    ErrorCode, Frame, FrameBody, GetMessagesRequest, GetMessagesRequestCursor, Hello, Message,
    MessageAnchor, Part, ProtocolVersion, Role, TextPart,
};
use sidekick_core::history::AnchoredPage;
use sidekick_core::local_rpc::{
    AgentBackend, HistoryBackend, LocalError, SessionBackend, TerminalBackend, WorkspaceBackend,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

/// 可阻塞的历史后端，模拟磁盘解析或启动握手。
struct BlockingBackend {
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl BlockingBackend {
    fn new() -> Self {
        Self {
            gate: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn release(&self) {
        let (lock, condvar) = &*self.gate;
        if let Ok(mut open) = lock.lock() {
            *open = true;
            condvar.notify_all();
        }
    }
}

impl SessionBackend for BlockingBackend {}
impl HistoryBackend for BlockingBackend {
    fn get_messages_page_anchored(
        &self,
        _tool: &str,
        conv: &str,
        _after: u64,
        _before: u64,
        _limit: u32,
        _anchor: Option<&sidekick_core::history::MessageAnchor>,
    ) -> Result<AnchoredPage, LocalError> {
        let (lock, condvar) = &*self.gate;
        let mut open = lock.lock().map_err(|_| LocalError::internal("gate"))?;
        while !*open && conv != "ready" {
            let (next, timed) = condvar
                .wait_timeout(open, Duration::from_secs(5))
                .map_err(|_| LocalError::internal("gate"))?;
            open = next;
            if timed.timed_out() {
                return Err(LocalError::internal("blocking backend timed out"));
            }
        }
        Ok(AnchoredPage {
            messages: vec![Message {
                seq: 1,
                id: "m1".to_owned(),
                role: Role::User,
                parts: vec![Part::Text(TextPart {
                    text: "slow".to_owned(),
                })],
                ..Default::default()
            }],
            has_more: false,
            latest_seq: 1,
            rewritten: false,
        })
    }
}
impl AgentBackend for BlockingBackend {}
impl TerminalBackend for BlockingBackend {}
impl WorkspaceBackend for BlockingBackend {}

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

fn slow_request(id: u64) -> Frame {
    slow_request_conv(id, "conv-1")
}

fn slow_request_conv(id: u64, conversation: &str) -> Frame {
    frame(
        id,
        FrameBody::GetMessages(GetMessagesRequest {
            tool: "codex".to_owned(),
            conversation_id: conversation.to_owned(),
            limit: 20,
            cursor: Some(GetMessagesRequestCursor::AfterSeq(1)),
            anchor: Some(Box::new(MessageAnchor {
                seq: 1,
                message_id: "m1".to_owned(),
            })),
        }),
    )
}

fn wait_for_response(
    conn: &mut RemoteConnection,
    dispatcher: &Dispatcher,
    timeout: Duration,
) -> Option<Frame> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for frame in dispatcher.drain(conn.instance(), Instant::now()) {
            conn.push_response(frame);
        }
        if let Ok(Some(frame)) = conn.next_event(Duration::from_millis(10)) {
            return Some(frame);
        }
    }
    None
}

#[test]
fn slow_request_does_not_block_other_peers() -> TResult {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let dispatcher = handler.ensure_dispatcher();
    let mut slow = RemoteConnection::new(Arc::clone(&handler), "peer-1");
    assert!(slow.process_request(hello()).is_some());

    let started = Instant::now();
    assert!(
        slow.process_request(slow_request(2)).is_none(),
        "慢请求必须异步返回"
    );
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "提交慢请求不能等待后端"
    );

    // 阻塞期间另一对端仍能完成 Hello（读循环不被占住）。
    let mut fast = RemoteConnection::new(handler, "peer-2");
    let quick = Instant::now();
    let reply = fast.process_request(hello()).ok_or("对端 Hello 被阻塞")?;
    assert!(quick.elapsed() < Duration::from_millis(200));
    assert!(matches!(reply.body, Some(FrameBody::Hello(_))));

    backend.release();
    let response = wait_for_response(&mut slow, &dispatcher, Duration::from_secs(3))
        .ok_or("缺少慢请求响应")?;
    assert_eq!(response.reply_to, 2);
    match response.body {
        Some(FrameBody::Messages(page)) => {
            assert_eq!(page.messages.len(), 1);
            assert_eq!(page.reset_reason, sidekick_core::frames::ResetReason::None);
        }
        other => return Err(format!("期望 Messages，得到 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn queue_overflow_returns_unavailable() -> TResult {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend));
    handler.ensure_dispatcher();
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    // 队列上限 16 条（含执行中）：提交到第 17 条时立即得到 UNAVAILABLE。
    let mut accepted = 0u64;
    let mut overflow = None;
    for id in 2..2 + 32 {
        match conn.process_request(slow_request(id)) {
            None => accepted += 1,
            Some(frame) => {
                overflow = Some(frame);
                break;
            }
        }
    }
    assert_eq!(accepted, 16, "队列必须准确限制在 16 条");
    let overflow = overflow.ok_or("队满必须同步返回错误帧")?;
    match overflow.body {
        Some(FrameBody::Error(error)) => {
            assert_eq!(error.code, ErrorCode::Unavailable);
            assert!(error.message.contains("queue full"), "{}", error.message);
        }
        other => return Err(format!("期望 Error 帧，得到 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn timed_out_request_yields_timed_out_frame() -> TResult {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let dispatcher =
        Dispatcher::start_with_timeout(Arc::clone(&handler), Some(Duration::from_millis(50)));
    assert!(handler.install_dispatcher(Arc::clone(&dispatcher)));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    assert!(conn.process_request(slow_request(2)).is_none());
    // 等过预算后 drain：返回 TIMED_OUT，且不等待后端完成。
    std::thread::sleep(Duration::from_millis(80));
    let frames = dispatcher.drain(conn.instance(), Instant::now());
    assert_eq!(frames.len(), 1);
    let expired = frames.into_iter().next().ok_or("缺少超时帧")?;
    assert_eq!(expired.reply_to, 2);
    match expired.body {
        Some(FrameBody::Error(error)) => {
            assert_eq!(error.code, ErrorCode::TimedOut);
        }
        other => return Err(format!("期望 Error(TimedOut)，得到 {other:?}").into()),
    }
    assert_eq!(dispatcher.in_flight(), 0, "超时后必须释放占位");
    backend.release();
    Ok(())
}

#[test]
fn cancelled_instance_drops_results() -> TResult {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let dispatcher = handler.ensure_dispatcher();
    let mut conn = RemoteConnection::new(Arc::clone(&handler), "peer-1");
    assert!(conn.process_request(hello()).is_some());
    assert!(conn.process_request(slow_request(2)).is_none());
    assert_eq!(dispatcher.in_flight(), 1);
    dispatcher.cancel_instance(conn.instance());
    assert_eq!(dispatcher.in_flight(), 0);
    backend.release();
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        dispatcher.drain(conn.instance(), Instant::now()).is_empty(),
        "已取消实例的结果不能回送"
    );
    // 新连接（新实例键）不受旧结果影响。
    let mut fresh = RemoteConnection::new(handler, "peer-1");
    assert!(fresh.process_request(hello()).is_some());
    Ok(())
}

/// 记录并发峰值的历史后端：用于验证同会话串行、跨会话并行。
struct ConcurrencyBackend {
    active: Mutex<usize>,
    peak: Mutex<usize>,
}

impl ConcurrencyBackend {
    fn new() -> Self {
        Self {
            active: Mutex::new(0),
            peak: Mutex::new(0),
        }
    }

    fn peak(&self) -> usize {
        self.peak.lock().map(|peak| *peak).unwrap_or(0)
    }
}

impl SessionBackend for ConcurrencyBackend {}
impl HistoryBackend for ConcurrencyBackend {
    fn get_messages_page_anchored(
        &self,
        _tool: &str,
        _conv: &str,
        _after: u64,
        _before: u64,
        _limit: u32,
        _anchor: Option<&sidekick_core::history::MessageAnchor>,
    ) -> Result<AnchoredPage, LocalError> {
        let current = {
            let mut active = self
                .active
                .lock()
                .map_err(|_| LocalError::internal("active"))?;
            *active += 1;
            *active
        };
        if let Ok(mut peak) = self.peak.lock()
            && current > *peak
        {
            *peak = current;
        }
        std::thread::sleep(Duration::from_millis(120));
        if let Ok(mut active) = self.active.lock() {
            *active = active.saturating_sub(1);
        }
        Ok(AnchoredPage {
            messages: Vec::new(),
            has_more: false,
            latest_seq: 0,
            rewritten: false,
        })
    }
}
impl AgentBackend for ConcurrencyBackend {}
impl TerminalBackend for ConcurrencyBackend {}
impl WorkspaceBackend for ConcurrencyBackend {}

fn drain_until(conn: &mut RemoteConnection, dispatcher: &Dispatcher, total: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got = 0usize;
    while Instant::now() < deadline && got < total {
        for _ in dispatcher.drain(conn.instance(), Instant::now()) {
            got += 1;
        }
        let _ = conn.next_event(Duration::from_millis(5));
    }
    got
}

#[test]
fn same_conversation_slow_requests_are_serialized() -> TResult {
    let backend = Arc::new(ConcurrencyBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let dispatcher = handler.ensure_dispatcher();
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    assert!(
        conn.process_request(slow_request_conv(2, "conv-1"))
            .is_none()
    );
    assert!(
        conn.process_request(slow_request_conv(3, "conv-1"))
            .is_none()
    );
    assert_eq!(
        drain_until(&mut conn, &dispatcher, 2),
        2,
        "两个响应都要回送"
    );
    assert_eq!(backend.peak(), 1, "同会话慢操作必须串行");
    Ok(())
}

#[test]
fn different_conversations_run_in_parallel() -> TResult {
    let backend = Arc::new(ConcurrencyBackend::new());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let dispatcher = handler.ensure_dispatcher();
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    assert!(
        conn.process_request(slow_request_conv(2, "conv-a"))
            .is_none()
    );
    assert!(
        conn.process_request(slow_request_conv(3, "conv-b"))
            .is_none()
    );
    assert_eq!(drain_until(&mut conn, &dispatcher, 2), 2);
    assert!(
        backend.peak() >= 2,
        "不同会话应能并行，实际峰值 {}",
        backend.peak()
    );
    Ok(())
}

#[test]
fn dropping_connection_releases_slow_request_capacity() {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("test", backend.clone()));
    let dispatcher = handler.ensure_dispatcher();
    let mut conn = RemoteConnection::new(handler, "peer");
    assert!(conn.process_request(hello()).is_some());
    assert!(conn.process_request(slow_request(2)).is_none());
    drop(conn);
    backend.release();
    assert_eq!(
        dispatcher.in_flight(),
        0,
        "断线不能占用下一次进入会话的请求额度"
    );
}

#[test]
fn queued_history_does_not_starve_other_conversations() -> TResult {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("test", backend.clone()));
    let dispatcher = handler.ensure_dispatcher();
    let mut conn = RemoteConnection::new(handler, "peer");
    assert!(conn.process_request(hello()).is_some());
    for id in 2..=7 {
        assert!(conn.process_request(slow_request(id)).is_none());
    }
    assert!(
        conn.process_request(slow_request_conv(8, "ready"))
            .is_none()
    );
    let first = wait_for_response(&mut conn, &dispatcher, Duration::from_secs(1));
    backend.release();
    assert_eq!(
        first.map(|f| f.reply_to),
        Some(8),
        "独立会话不应等待前一会话解锁"
    );
    Ok(())
}

#[test]
fn dispatcher_does_not_pin_handler_or_backend() {
    let backend = Arc::new(BlockingBackend::new());
    let handler = Arc::new(RemoteHandler::new("test", backend.clone()));
    let weak = Arc::downgrade(&handler);
    handler.ensure_dispatcher();
    drop(handler);
    assert!(weak.upgrade().is_none());
    assert_eq!(Arc::strong_count(&backend), 1);
}
