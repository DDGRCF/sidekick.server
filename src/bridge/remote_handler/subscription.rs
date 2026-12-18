//! 单会话订阅的事件转换与配额释放。
use super::{Frame, lock};
use crate::frames::{SessionEvent, SessionEventKind};
use crate::local_rpc::RpcSessionHandle;
use crate::session::{Event, Subscription, SubscriptionRecv};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
/// 从远端订阅读取的结果。
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteReceive {
    /// 收到一帧已盖章的 V3 会话事件。
    Frame(Box<Frame>),
    /// 在指定期限内没有事件。
    Timeout,
    /// 订阅已取消、会话已关闭或底层流已结束。
    Closed,
    /// 内部事件不满足 V3 身份字段，传输层应记录并结束该订阅。
    InvalidEvent(&'static str),
}

/// 单个远端会话订阅。断开连接或丢弃对象会自动取消底层订阅。
pub struct RemoteSubscription {
    pub(super) backend: Arc<dyn crate::local_rpc::LocalBackend>,
    pub(super) cwd: String,
    pub(super) session_id: String,
    pub(super) handle: Arc<dyn RpcSessionHandle>,
    pub(super) subscription: Subscription,
    pub(super) tracker: Arc<Mutex<crate::bridge::remote_logic::ChatSeqTracker>>,
    pub(super) peer_id: String,
    pub(super) notify_only: bool,
    pub(super) permit: Arc<SubscriptionPermit>,
}

impl RemoteSubscription {
    /// 读取下一条事件，并区分帧、超时、关闭与身份字段错误。
    pub fn recv_timeout(&self, timeout: Duration) -> RemoteReceive {
        let deadline = Instant::now().checked_add(timeout);
        loop {
            let remaining = deadline
                .map(|end| end.saturating_duration_since(Instant::now()))
                .unwrap_or(timeout);
            let received = if timeout.is_zero() {
                self.subscription.try_recv()
            } else if remaining.is_zero() {
                return RemoteReceive::Timeout;
            } else {
                self.subscription.recv_timeout(remaining)
            };
            match received {
                SubscriptionRecv::Event(event) => match self.event_frame(event) {
                    Ok(Some(frame)) => return RemoteReceive::Frame(Box::new(frame)),
                    Ok(None) => continue,
                    Err(message) => return RemoteReceive::InvalidEvent(message),
                },
                SubscriptionRecv::Timeout => return RemoteReceive::Timeout,
                SubscriptionRecv::Closed => return RemoteReceive::Closed,
            }
        }
    }

    fn event_frame(&self, event: Event) -> Result<Option<Frame>, &'static str> {
        if self.notify_only && matches!(event, Event::Draft(_)) {
            return Ok(None);
        }
        let kind = match event {
            Event::Message(message) => SessionEventKind::Message(message),
            Event::Draft(mut draft) => {
                let mut tracker = lock(&self.tracker);
                // 尾窗可能只有工具结果，按订阅时的用户消息补齐轮次。
                tracker.advance_turn_seq(
                    &self.peer_id,
                    &self.session_id,
                    self.subscription.snapshot_user_seq,
                );
                tracker.stamp_draft(&self.peer_id, &self.session_id, &mut draft);
                SessionEventKind::Draft(draft)
            }
            Event::Config(config) => SessionEventKind::ConfigUpdated(*config),
            Event::Request(request) => SessionEventKind::RuntimeRequest(request),
            Event::Updated(session) => SessionEventKind::Updated(*session),
            Event::Closed(closed) => SessionEventKind::Closed(closed),
            Event::Reset => SessionEventKind::Reset(true),
        };
        let mut event = SessionEvent {
            session_id: self.session_id.clone(),
            event_seq: 0,
            kind: Some(kind),
        };
        if let Some(SessionEventKind::Message(message)) = &mut event.kind {
            if message.conversation_id.is_empty() {
                message.conversation_id = self.handle.conversation_id();
            }
            if !self.notify_only {
                self.backend.attach_files(&self.cwd, message);
            }
        }
        let mut tracker = lock(&self.tracker);
        if !matches!(
            tracker.stamp_event(&self.peer_id, &mut event),
            crate::bridge::remote_logic::EventStamp::Emitted
        ) {
            return Err("peer capability changed during subscription");
        }
        let frame = crate::bridge::remote_frames::event_frame(event);
        frame
            .validate_v3()
            .map_err(|_| "internal event is missing required V3 identity fields")?;
        Ok(Some(frame))
    }
}

pub(super) struct SubscriptionPermit(pub(super) Arc<AtomicUsize>);

impl Drop for SubscriptionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}
