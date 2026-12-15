//! 连接独占请求水位与会话订阅，断开时统一释放。
use super::{
    ErrorCode, Frame, FrameBody, RemoteHandler, RemoteReceive, RemoteSubscription, ack_frame,
};
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);
/// 单条远端连接的协议 actor。
///
/// 请求处理与事件取出由同一个 owner 串行调用；网络层据此只需使用一个写循环，
/// 不应为每条订阅另起 WebSocket 写线程。
pub struct RemoteConnection {
    handler: Arc<RemoteHandler>,
    peer_id: String,
    subscriptions: VecDeque<RemoteSubscription>,
    /// 异步慢请求的已完成响应（读循环转成写帧）。
    outbox: VecDeque<Frame>,
    last_request: u64,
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
            outbox: VecDeque::new(),
            last_request: 0,
        }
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
        match body {
            FrameBody::Subscribe(subscribe) => {
                let reply_to = request.id;
                let existing = self
                    .subscriptions
                    .iter()
                    .find(|s| s.session_id == subscribe.session_id);
                match self.handler.subscribe(&self.peer_id, subscribe, existing) {
                    Ok(subscription) => {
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
                Some(ack_frame(request.id, self.handler.next_event_id()))
            }
            _ => {
                if crate::bridge::remote_handler::dispatch::is_slow(body)
                    && let Some(dispatcher) = self.handler.dispatcher()
                {
                    return match dispatcher.submit(&self.peer_id, request.clone()) {
                        Ok(()) => None,
                        Err(error) => Some(self.handler.error(
                            request.id,
                            error.code(),
                            error.message(),
                        )),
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

    pub(crate) fn has_subscriptions(&self) -> bool {
        !self.subscriptions.is_empty()
    }

    /// 从已安装订阅中公平轮询下一条事件；超时返回 `None`。
    pub fn next_event(&mut self, timeout: Duration) -> Result<Option<Frame>, &'static str> {
        if let Some(frame) = self.outbox.pop_front() {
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
        self.handler.disconnect_peer(&self.peer_id);
    }
}
