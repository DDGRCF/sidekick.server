//! 连接独占请求水位与会话订阅，断开时统一释放。
use super::{
    ErrorCode, Frame, FrameBody, RemoteHandler, RemoteReceive, RemoteSubscription, ack_frame, lock,
};
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// 屏幕轮询间隔：屏幕是渲染态，无需逐行推送。
const SCREEN_POLL: Duration = Duration::from_millis(120);

/// PTY 轮询间隔：原始字节流需要更低的延迟。
const PTY_POLL: Duration = Duration::from_millis(20);

/// 单条 STREAM_PTY 订阅。
struct PtySubscription {
    session_id: String,
    last_at: Option<Instant>,
}

/// 单条 STREAM_SCREEN 订阅：按内容哈希去重并递增 revision。
struct ScreenSubscription {
    session_id: String,
    last_hash: Option<u64>,
    revision: u64,
    last_at: Option<Instant>,
}
/// 单条远端连接的协议 actor。
///
/// 请求处理与事件取出由同一个 owner 串行调用；网络层据此只需使用一个写循环，
/// 不应为每条订阅另起 WebSocket 写线程。
pub struct RemoteConnection {
    handler: Arc<RemoteHandler>,
    peer_id: String,
    subscriptions: VecDeque<RemoteSubscription>,
    screens: VecDeque<ScreenSubscription>,
    ptys: VecDeque<PtySubscription>,
    /// 异步慢请求的已完成响应（读循环转成写帧）。
    outbox: VecDeque<Frame>,
    last_request: u64,
    rig_cursor: Option<u64>,
    preview: super::preview::Preview,
    preview_wait: Option<(u64, crate::frames::DesktopPreviewRequest, Instant)>,
}

impl RemoteConnection {
    /// 为一个已认证的 peer 建立连接级协议状态。
    pub fn new(handler: Arc<RemoteHandler>, peer_id: impl Into<String>) -> Self {
        let connection_peer_id = format!(
            "{}#{}",
            peer_id.into(),
            NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed)
        );
        Self {
            handler,
            peer_id: connection_peer_id,
            subscriptions: VecDeque::new(),
            screens: VecDeque::new(),
            ptys: VecDeque::new(),
            outbox: VecDeque::new(),
            last_request: 0,
            rig_cursor: None,
            preview: super::preview::Preview::default(),
            preview_wait: None,
        }
    }

    // 仅在固定公钥验证通过后绑定，旧设备被重新配对时不继承共享授权。
    pub(crate) fn bind_preview(&mut self, path: &std::path::Path, id: &str, pin: &[u8]) {
        self.preview.bind(path, id, pin);
    }

    /// 处理一条请求；Subscribe 在此连接内安装，Unsubscribe 在此连接内释放。
    pub fn process_request(&mut self, request: Frame) -> Option<Frame> {
        if let Err(error) = self.handler.validate_request_frame(&request) {
            return Some(*error);
        }
        if request.id != 0 {
            if request.id <= self.last_request {
                return Some(self.handler.error(
                    request.id,
                    ErrorCode::InvalidArgument,
                    "request id must increase",
                ));
            }
            self.last_request = request.id;
        }
        let body = request.body.as_ref()?;
        let ready = self.handler.supports_chat_identity(&self.peer_id);
        if matches!(body, FrameBody::Hello(_)) == ready {
            return Some(self.handler.error(
                request.id,
                ErrorCode::InvalidArgument,
                "expected exactly one initial Hello",
            ));
        }
        if let FrameBody::Hello(h) = body
            && h.capabilities.iter().any(|c| c == "rig_alerts_v1")
        {
            self.rig_cursor = Some(0);
        }
        match body {
            FrameBody::DesktopPreview(req) => {
                self.preview.2 = self.handler.dispatcher().map(|d| d.ready.clone());
                self.preview_reply(request.id, req, true)
            }
            FrameBody::Subscribe(subscribe) => {
                let reply_to = request.id;
                let plan = crate::bridge::remote_logic::plan_subscribe(&subscribe.streams);
                if plan.want_pty {
                    if let Err(error) = self.handler.open_pty(&subscribe.session_id) {
                        return Some(self.handler.error(reply_to, error.code(), error.message()));
                    }
                    self.ptys
                        .retain(|sub| sub.session_id != subscribe.session_id);
                    self.ptys.push_back(PtySubscription {
                        session_id: subscribe.session_id.clone(),
                        last_at: None,
                    });
                }
                if plan.want_screen {
                    self.screens
                        .retain(|sub| sub.session_id != subscribe.session_id);
                    self.screens.push_back(ScreenSubscription {
                        session_id: subscribe.session_id.clone(),
                        last_hash: None,
                        revision: 0,
                        last_at: None,
                    });
                }
                // 交互进程没有 RPC 消息句柄。结构化历史仍可按 conversation 分页。
                if plan.want_pty || (!plan.want_messages && !plan.want_notify) {
                    return Some(ack_frame(reply_to, self.handler.next_event_id()));
                }
                let existing = self
                    .subscriptions
                    .iter()
                    .find(|s| s.session_id == subscribe.session_id);
                match self.handler.subscribe(&self.peer_id, subscribe, existing) {
                    Ok(subscription) => {
                        if let Some(dispatcher) = self.handler.dispatcher() {
                            subscription
                                .subscription
                                .wake_relay(dispatcher.ready.clone());
                        }
                        self.subscriptions
                            .retain(|s| s.session_id != subscribe.session_id);
                        self.subscriptions.push_back(subscription);
                        Some(ack_frame(reply_to, self.handler.next_event_id()))
                    }
                    Err(error) => Some(self.handler.error(reply_to, error.code(), error.message())),
                }
            }
            FrameBody::Unsubscribe(unsubscribe) => {
                self.subscriptions
                    .retain(|s| s.session_id != unsubscribe.session_id);
                self.screens
                    .retain(|sub| sub.session_id != unsubscribe.session_id);
                self.ptys
                    .retain(|sub| sub.session_id != unsubscribe.session_id);
                self.handler.close_pty(&unsubscribe.session_id);
                Some(ack_frame(request.id, self.handler.next_event_id()))
            }
            _ => {
                if crate::bridge::remote_handler::dispatch::is_slow(body)
                    && let Some(dispatcher) = self.handler.dispatcher()
                {
                    let reply_to = request.id;
                    return match dispatcher.submit(&self.peer_id, request) {
                        Ok(()) => None,
                        Err(error) => {
                            Some(self.handler.error(reply_to, error.code(), error.message()))
                        }
                    };
                }
                self.handler.process(&self.peer_id, request)
            }
        }
    }

    /// 连接实例键（`peer_id#N`），用于匹配异步结果与取消。
    pub fn instance(&self) -> &str {
        &self.peer_id
    }

    /// 读循环把分发器结果放回本连接的出站队列。
    pub fn push_response(&mut self, frame: Frame) {
        self.outbox.push_back(frame);
    }

    pub(crate) fn preview_deadline(&self) -> Option<Instant> {
        self.preview_wait.as_ref().map(|v| v.2)
    }

    // 每个连接仅保留一次等待，不占用分发线程。工作进程通知或截止时间唤醒。
    fn preview_reply(
        &mut self,
        id: u64,
        req: &crate::frames::DesktopPreviewRequest,
        defer: bool,
    ) -> Option<Frame> {
        Some(
            match self.preview.request(req, &self.handler.preview_busy) {
                Ok(res)
                    if defer
                        && req.action == "wait"
                        && res.ice.is_empty()
                        && matches!(res.state.as_str(), "waiting" | "connecting")
                        && self.preview_wait.is_none() =>
                {
                    self.preview_wait =
                        Some((id, req.clone(), Instant::now() + Duration::from_secs(3)));
                    return None;
                }
                Ok(res) => super::reply_frame(
                    id,
                    self.handler.next_event_id(),
                    FrameBody::DesktopPreviewResp(res),
                ),
                Err(reason) => self.handler.error(id, ErrorCode::Unavailable, reason),
            },
        )
    }

    pub(crate) fn samples_terminal(&self) -> bool {
        !self.screens.is_empty() || !self.ptys.is_empty()
    }

    /// 轮询 PTY 订阅：读到数据即发 `PtyOutput`，读失败丢弃该订阅。
    fn next_pty_frame(&mut self) -> Result<Option<Frame>, &'static str> {
        if self.ptys.is_empty() {
            return Ok(None);
        }
        let now = Instant::now();
        for _ in 0..self.ptys.len() {
            let Some(mut sub) = self.ptys.pop_front() else {
                break;
            };
            if sub
                .last_at
                .is_some_and(|at| now.duration_since(at) < PTY_POLL)
            {
                self.ptys.push_back(sub);
                continue;
            }
            sub.last_at = Some(now);
            let session_id = sub.session_id.clone();
            self.ptys.push_back(sub);
            match self.handler.read_pty(&session_id, 64 * 1024) {
                Ok(Some((data, cols, rows))) => {
                    let mut event = crate::frames::SessionEvent {
                        session_id,
                        event_seq: 0,
                        kind: Some(crate::frames::SessionEventKind::PtyOutput(
                            crate::frames::PtyOutput {
                                data,
                                cols,
                                rows,
                                attached_locally: false,
                                reset: false,
                            },
                        )),
                    };
                    let stamped = {
                        let mut tracker = lock(&self.handler.sequence_tracker);
                        tracker.stamp_event(&self.peer_id, &mut event)
                    };
                    if !matches!(stamped, crate::bridge::remote_logic::EventStamp::Emitted) {
                        return Err("peer capability changed during subscription");
                    }
                    let frame = crate::bridge::remote_frames::event_frame(event);
                    frame
                        .validate_v3()
                        .map_err(|_| "internal pty event is missing V3 identity fields")?;
                    return Ok(Some(frame));
                }
                Ok(None) => {}
                Err(_) => {
                    self.ptys.retain(|item| item.session_id != session_id);
                }
            }
        }
        Ok(None)
    }

    /// 轮询屏幕订阅：内容未变化不重复发送，revision 单调递增。
    fn next_screen_frame(&mut self) -> Result<Option<Frame>, &'static str> {
        if self.screens.is_empty() {
            return Ok(None);
        }
        let now = Instant::now();
        for _ in 0..self.screens.len() {
            let Some(mut sub) = self.screens.pop_front() else {
                break;
            };
            let due = sub
                .last_at
                .is_none_or(|at| now.duration_since(at) >= SCREEN_POLL);
            if !due {
                self.screens.push_back(sub);
                continue;
            }
            sub.last_at = Some(now);
            let Some(mut screen) = self.handler.capture_screen(&sub.session_id) else {
                self.screens.push_back(sub);
                continue;
            };
            let hash = crate::bridge::remote_logic::fnv64(&screen.ansi);
            if sub.last_hash == Some(hash) {
                self.screens.push_back(sub);
                continue;
            }
            sub.last_hash = Some(hash);
            sub.revision += 1;
            screen.revision = sub.revision;
            let session_id = sub.session_id.clone();
            self.screens.push_back(sub);
            let mut event = crate::frames::SessionEvent {
                session_id,
                event_seq: 0,
                kind: Some(crate::frames::SessionEventKind::Screen(screen)),
            };
            let stamped = {
                let mut tracker = lock(&self.handler.sequence_tracker);
                tracker.stamp_event(&self.peer_id, &mut event)
            };
            if !matches!(stamped, crate::bridge::remote_logic::EventStamp::Emitted) {
                return Err("peer capability changed during subscription");
            }
            let frame = crate::bridge::remote_frames::event_frame(event);
            frame
                .validate_v3()
                .map_err(|_| "internal screen event is missing V3 identity fields")?;
            return Ok(Some(frame));
        }
        Ok(None)
    }

    /// 从已安装订阅中公平轮询下一条事件；超时返回 `None`。
    pub fn next_event(&mut self, timeout: Duration) -> Result<Option<Frame>, &'static str> {
        if self
            .preview_deadline()
            .is_some_and(|end| self.preview.changed() || Instant::now() >= end)
            && let Some((id, req, _)) = self.preview_wait.take()
        {
            return Ok(self.preview_reply(id, &req, false));
        }
        if let Some(frame) = self.outbox.pop_front() {
            return Ok(Some(frame));
        }
        if let Some(cursor) = &mut self.rig_cursor
            && self.handler.supports_chat_identity(&self.peer_id)
            && let Some(alert) = self.handler.rig.feed.next(cursor)
        {
            return Ok(Some(crate::bridge::remote_frames::reply_frame(
                0,
                0,
                FrameBody::RigResp(crate::frames::RigResponse {
                    alert: Some(Box::new(alert)),
                    ..Default::default()
                }),
            )));
        }
        if let Some(frame) = self.next_pty_frame()? {
            return Ok(Some(frame));
        }
        if let Some(frame) = self.next_screen_frame()? {
            return Ok(Some(frame));
        }
        let deadline = Instant::now().checked_add(timeout);
        loop {
            if self.subscriptions.is_empty() {
                return Ok(None);
            }
            // 一轮只访问每个订阅一次，不为每帧复制整张会话表。
            for _ in 0..self.subscriptions.len() {
                let Some(subscription) = self.subscriptions.pop_front() else {
                    break;
                };
                let result = subscription.recv_timeout(Duration::ZERO);
                match result {
                    RemoteReceive::Closed => continue,
                    RemoteReceive::InvalidEvent(error) => return Err(error),
                    RemoteReceive::Frame(frame) => {
                        self.subscriptions.push_back(subscription);
                        return Ok(Some(*frame));
                    }
                    RemoteReceive::Timeout => self.subscriptions.push_back(subscription),
                }
            }
            let remaining = deadline
                .map(|end| end.saturating_duration_since(Instant::now()))
                .unwrap_or(timeout);
            if timeout.is_zero() || remaining.is_zero() {
                return Ok(None);
            }
            let Some(front) = self.subscriptions.front() else {
                return Ok(None);
            };
            let wait = if self.subscriptions.len() == 1 {
                remaining
            } else {
                remaining.min(Duration::from_millis(25))
            };
            match front.recv_timeout(wait) {
                RemoteReceive::Timeout => self.subscriptions.rotate_left(1),
                RemoteReceive::Frame(frame) => {
                    self.subscriptions.rotate_left(1);
                    return Ok(Some(*frame));
                }
                RemoteReceive::Closed => {
                    self.subscriptions.pop_front();
                }
                RemoteReceive::InvalidEvent(error) => {
                    self.subscriptions.pop_front();
                    return Err(error);
                }
            }
        }
    }
}

impl Drop for RemoteConnection {
    fn drop(&mut self) {
        for sub in &self.ptys {
            self.handler.close_pty(&sub.session_id);
        }
        if let Some(dispatcher) = self.handler.dispatcher() {
            dispatcher.cancel_instance(self.instance());
        }
        self.handler.disconnect_peer(&self.peer_id);
    }
}
