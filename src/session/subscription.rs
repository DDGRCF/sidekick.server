//! 订阅事件的共享存储、背压与消费端取消。
use super::{
    Arc, AtomicBool, Condvar, Duration, Event, Mutex, Ordering, SUBSCRIBER_BYTES_BUDGET,
    SUBSCRIBER_QUEUE_HARD_LIMIT, SUBSCRIBER_QUEUE_SOFT_LIMIT, StreamingDraft, VecDeque,
    event_bytes, lock,
};
// 发布时只估算一次大小。各订阅者共享事件，出队后才取得可盖戳的独占副本。
#[derive(Clone)]
pub(super) struct QueuedEvent {
    event: Arc<Event>,
    bytes: usize,
}

impl From<Event> for QueuedEvent {
    fn from(event: Event) -> Self {
        Self {
            bytes: event_bytes(&event),
            event: Arc::new(event),
        }
    }
}

struct SubState {
    queue: VecDeque<QueuedEvent>,
    bytes: usize,
    closed: bool,
    dropped: u64,
}

pub(super) struct SubscriberInner {
    pub(super) notify_only: bool,
    state: Mutex<SubState>,
    relay: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    ready: Condvar,
    cancelled: AtomicBool,
    finished: AtomicBool,
}

impl SubscriberInner {
    pub(super) fn new(notify_only: bool) -> Self {
        Self {
            notify_only,
            state: Mutex::new(SubState {
                queue: VecDeque::new(),
                bytes: 0,
                closed: false,
                dropped: 0,
            }),
            relay: Default::default(),
            ready: Condvar::new(),
            cancelled: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        !self.cancelled.load(Ordering::SeqCst) && !self.finished.load(Ordering::SeqCst)
    }

    pub(super) fn push(&self, ev: impl Into<QueuedEvent>) {
        let ev = ev.into();
        if self.notify_only {
            match ev.event.as_ref() {
                Event::Message(_) => return,
                Event::Draft(draft) => {
                    self.enqueue(
                        Event::Draft(StreamingDraft {
                            active: draft.active,
                            status: draft.status.clone(),
                            ..Default::default()
                        })
                        .into(),
                        false,
                    );
                    return;
                }
                _ => {}
            }
        }
        self.enqueue(ev, false);
    }

    pub(super) fn push_snapshot(&self, ev: Event) {
        self.enqueue(ev.into(), true);
    }

    pub(super) fn enqueue(&self, ev: QueuedEvent, snapshot: bool) {
        let mut state = lock(&self.state);
        if state.closed || self.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let mut replace = false;
        if !snapshot && let Event::Draft(draft) = ev.event.as_ref() {
            // 保留首帧和最新帧，不跨越消息、轮次、状态切换或结束帧。
            let same = |e: &QueuedEvent| {
                matches!(e.event.as_ref(),Event::Draft(last)
                if last.active && last.turn_id==draft.turn_id && last.model==draft.model
                && last.status==draft.status && last.text.is_empty()==draft.text.is_empty()
                && last.thinking.is_empty()==draft.thinking.is_empty())
            };
            replace = (draft.active
                && state.queue.len() >= 2
                && state.queue.iter().rev().take(2).all(same))
                || (draft.active
                    && state.queue.len() >= 32
                    && state.queue.back().is_some_and(same));
            if !replace && state.queue.len() >= SUBSCRIBER_QUEUE_SOFT_LIMIT && draft.active {
                state.dropped += 1;
                return;
            }
        }
        let previous = if replace {
            state.queue.back().map_or(0, |e| e.bytes)
        } else {
            0
        };
        let next = state
            .bytes
            .saturating_sub(previous)
            .saturating_add(ev.bytes);
        let full = !snapshot && !replace && state.queue.len() >= SUBSCRIBER_QUEUE_HARD_LIMIT;
        if (next > SUBSCRIBER_BYTES_BUDGET || full) && !ev.event.is_terminal() {
            state.dropped += 1;
            if !matches!(
                state.queue.back().map(|e| e.event.as_ref()),
                Some(Event::Reset)
            ) {
                let reset = QueuedEvent::from(Event::Reset);
                state.bytes = state.bytes.saturating_add(reset.bytes);
                state.queue.push_back(reset);
            }
        } else {
            if replace {
                state.queue.pop_back();
            }
            state.bytes = next;
            state.queue.push_back(ev);
        }
        drop(state);
        self.ready.notify_one();
        if let Some(relay) = self.relay.get() {
            relay.notify_one();
        }
    }

    fn pop_wait(&self) -> Option<Event> {
        let mut state = lock(&self.state);
        loop {
            if let Some(ev) = state.queue.pop_front() {
                state.bytes = state.bytes.saturating_sub(ev.bytes);
                drop(state);
                return Some(Arc::unwrap_or_clone(ev.event));
            }
            if state.closed || self.cancelled.load(Ordering::SeqCst) {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// 带超时的读取：发布端关闭且排空后返回 None。
    fn pop_timeout(&self, timeout: Duration) -> Option<Event> {
        let deadline = std::time::Instant::now().checked_add(timeout);
        let mut state = lock(&self.state);
        loop {
            if let Some(ev) = state.queue.pop_front() {
                state.bytes = state.bytes.saturating_sub(ev.bytes);
                drop(state);
                return Some(Arc::unwrap_or_clone(ev.event));
            }
            if state.closed || self.cancelled.load(Ordering::SeqCst) {
                return None;
            }
            if timeout.is_zero() {
                return None;
            }
            let wait = deadline.map(|end| end.saturating_duration_since(std::time::Instant::now()));
            if wait.is_some_and(|remaining| remaining.is_zero()) {
                return None;
            }
            state = match wait {
                Some(remaining) => {
                    self.ready
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0
                }
                None => self
                    .ready
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            };
        }
    }

    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        drop(state);
        self.ready.notify_all();
        if let Some(relay) = self.relay.get() {
            relay.notify_one();
        }
    }

    fn cancel(&self) {
        let mut state = lock(&self.state);
        self.cancelled.store(true, Ordering::SeqCst);
        let pending = std::mem::take(&mut state.queue);
        state.bytes = 0;
        drop(state);
        drop(pending);
        self.ready.notify_all();
        if let Some(relay) = self.relay.get() {
            relay.notify_one();
        }
    }

    pub(super) fn stats(&self) -> (usize, u64) {
        let state = lock(&self.state);
        (state.queue.len(), state.dropped)
    }

    pub(super) fn queue_bytes(&self) -> usize {
        lock(&self.state).bytes
    }

    fn is_closed(&self) -> bool {
        let state = lock(&self.state);
        state.closed || self.cancelled.load(Ordering::SeqCst)
    }
}

/// 订阅句柄：直接读取会话队列（无中转线程），丢弃即取消订阅。
pub struct Subscription {
    pub(crate) snapshot_user_seq: u64,
    pub(super) inner: Arc<SubscriberInner>,
}

/// `recv_timeout` 的结果。
#[derive(Clone, Debug, PartialEq)]
pub enum SubscriptionRecv {
    /// 收到事件。
    Event(Event),
    /// 超时内无事件（订阅仍存活）。
    Timeout,
    /// 发布端已关闭且队列排空。
    Closed,
}

impl Subscription {
    // 注册前的快照由当前请求返回后的首次 drain 消费。只有一个网络写者。
    pub(crate) fn wake_relay(&self, relay: Arc<tokio::sync::Notify>) {
        let _ = self.inner.relay.set(relay);
    }

    /// 阻塞读取下一事件；发布端关闭且排空后返回 None。
    pub fn recv(&self) -> Option<Event> {
        self.inner.pop_wait()
    }

    /// 在 `timeout` 内读取；区分超时与终态关闭（测试与 watch 循环用）。
    pub fn recv_timeout(&self, timeout: Duration) -> SubscriptionRecv {
        match self.inner.pop_timeout(timeout) {
            Some(ev) => SubscriptionRecv::Event(ev),
            None if self.inner.is_closed() => SubscriptionRecv::Closed,
            None => SubscriptionRecv::Timeout,
        }
    }

    /// 非阻塞读取。
    pub fn try_recv(&self) -> SubscriptionRecv {
        self.recv_timeout(Duration::ZERO)
    }

    /// 等待队列长度（drain 线程与通道之外的积压）。
    pub fn queue_len(&self) -> usize {
        self.inner.stats().0
    }

    /// 因背压被丢弃的事件数（只统计草稿软丢弃与硬上限丢弃）。
    pub fn dropped_events(&self) -> u64 {
        self.inner.stats().1
    }

    /// 本订阅是否已结束（关闭或取消）。
    pub fn is_finished(&self) -> bool {
        !self.inner.is_active()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.inner.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        Message, Part, Role, RuntimeRequest, SESSION_MESSAGE_COUNT_LIMIT, SessionSpec,
        SingleSession,
    };

    fn queue_snapshot(inner: &SubscriberInner) -> Vec<Event> {
        lock(&inner.state)
            .queue
            .iter()
            .map(|e| e.event.as_ref().clone())
            .collect()
    }

    #[test]
    fn notify_and_overloaded_queue_mirror_go() {
        let sub = SubscriberInner::new(true);
        sub.push(Event::Message(Message {
            seq: 1,
            ..Default::default()
        }));
        sub.push(Event::Draft(StreamingDraft {
            active: true,
            text: "large".to_owned(),
            status: "busy".to_owned(),
            ..Default::default()
        }));
        sub.push(Event::Request(RuntimeRequest::default()));
        let queue = queue_snapshot(&sub);
        assert_eq!(queue.len(), 2, "notify 队列应只剩草稿与请求: {queue:?}");
        assert!(
            matches!(&queue[0], Event::Draft(_)),
            "expected draft as first queued event: {queue:?}"
        );
        if let Event::Draft(draft) = &queue[0] {
            assert!(draft.text.is_empty(), "notify 草稿不得保留正文");
            assert_eq!(draft.status, "busy");
        }
    }

    #[test]
    fn subscriber_queue_keeps_terminal_draft() {
        let sub = SubscriberInner::new(false);
        {
            let mut state = lock(&sub.state);
            for i in 0..SUBSCRIBER_QUEUE_SOFT_LIMIT {
                state.queue.push_back(
                    Event::Message(Message {
                        seq: i as u64 + 1,
                        ..Default::default()
                    })
                    .into(),
                );
            }
            assert!(!state.queue.is_empty());
            if let Some(back) = state.queue.back_mut() {
                *back = Event::Draft(StreamingDraft {
                    active: true,
                    turn_id: "7".to_owned(),
                    revision: 3,
                    ..Default::default()
                })
                .into();
            }
        }
        sub.push(Event::Draft(StreamingDraft {
            active: false,
            turn_id: "7".to_owned(),
            revision: 4,
            ..Default::default()
        }));
        let queue = queue_snapshot(&sub);
        assert!(
            matches!(queue.last(), Some(Event::Draft(draft)) if !draft.active),
            "终态草稿必须保留在队尾: {:?}",
            queue.last()
        );
        assert_eq!(sub.stats().1, 0, "终态草稿不得计入 dropped");
    }

    #[test]
    fn subscriber_hard_bound_drops_with_reset_and_keeps_terminal() {
        let sub = SubscriberInner::new(false);
        for i in 0..(SUBSCRIBER_QUEUE_HARD_LIMIT + 5) {
            sub.push(Event::Message(Message {
                seq: i as u64 + 1,
                ..Default::default()
            }));
        }
        let (len, dropped) = sub.stats();
        assert_eq!(
            len,
            SUBSCRIBER_QUEUE_HARD_LIMIT + 1,
            "硬上限后追加一个 Reset"
        );
        assert!(dropped >= 5, "硬上限丢弃须计数");
        let queue = queue_snapshot(&sub);
        assert_eq!(
            queue.iter().filter(|ev| matches!(ev, Event::Reset)).count(),
            1,
            "Reset 必须去重: {:?}",
            queue.last()
        );
        assert!(
            matches!(queue.last(), Some(Event::Reset)),
            "Reset 必须在队尾，消费者据此重拉快照"
        );
        sub.push(Event::Closed(crate::frames::SessionClosed {
            reason: "done".to_owned(),
        }));
        assert_eq!(
            sub.stats().0,
            SUBSCRIBER_QUEUE_HARD_LIMIT + 2,
            "终态必须入队"
        );
        assert!(
            matches!(queue_snapshot(&sub).last(), Some(Event::Closed(_))),
            "Closed 排在 Reset 之后"
        );
    }

    #[test]
    fn draft_replacement_charges_new_size_and_releases_it() {
        let sub = SubscriberInner::new(false);
        for _ in 0..31 {
            sub.push(Event::Reset);
        }
        let draft = |size| {
            Event::Draft(StreamingDraft {
                active: true,
                text: "x".repeat(size),
                ..Default::default()
            })
        };
        sub.push(draft(20));
        sub.push(draft(1024));
        assert_eq!(sub.queue_bytes(), 31 * 16 + event_bytes(&draft(1024)));
        sub.push(draft(SUBSCRIBER_BYTES_BUDGET));
        assert_eq!(sub.stats(), (33, 1));
        for _ in 0..33 {
            assert!(sub.pop_timeout(Duration::ZERO).is_some());
        }
        assert_eq!(sub.queue_bytes(), 0);
    }

    #[test]
    fn live_subscribers_share_events_until_dequeue() -> Result<(), Box<dyn std::error::Error>> {
        let session = SingleSession::new(SessionSpec::default(), 0);
        let a = session.subscribe_window(0, 1, false);
        let b = session.subscribe_window(0, 1, false);
        session.append_message(
            Role::User,
            "id",
            "",
            vec![Part::Text(crate::frames::TextPart {
                text: "test".to_owned(),
            })],
            0,
        );
        let left = lock(&a.inner.state);
        let right = lock(&b.inner.state);
        assert!(Arc::ptr_eq(
            &left.queue.back().ok_or("missing event")?.event,
            &right.queue.back().ok_or("missing event")?.event
        ));
        Ok(())
    }

    #[test]
    fn runtime_budget_requests_history_without_renumbering() {
        let s = SingleSession::new(SessionSpec::default(), 0);
        let mut seed = vec![
            Message {
                role: Role::Assistant,
                ..Default::default()
            };
            SESSION_MESSAGE_COUNT_LIMIT
        ];
        seed[SESSION_MESSAGE_COUNT_LIMIT - 2].role = Role::User;
        s.seed_messages(seed, 0);
        let sub = s.subscribe_window(SESSION_MESSAGE_COUNT_LIMIT as u64, 1, false);
        s.apply_runtime_message(
            Message {
                role: Role::User,
                parts: vec![Part::Text(crate::frames::TextPart {
                    text: "next".into(),
                })],
                ..Default::default()
            },
            1,
        );
        assert!(s.history_only());
        assert_eq!(s.latest_user_seq(), SESSION_MESSAGE_COUNT_LIMIT as u64 - 1);
        let resumed = s.subscribe_window(0, 1, false);
        assert_eq!(resumed.snapshot_user_seq, s.latest_user_seq());
        assert!(
            queue_snapshot(&resumed.inner)
                .iter()
                .any(|e| matches!(e, Event::Reset))
        );
        assert_eq!(
            s.memory_usage().message_bytes,
            0,
            "历史分页已接管，不再持有整段正文"
        );
        assert_eq!(s.latest_seq(), SESSION_MESSAGE_COUNT_LIMIT as u64);
        assert!(matches!(
            queue_snapshot(&sub.inner).last(),
            Some(Event::Reset)
        ));
    }

    #[test]
    fn adjacent_drafts_replace_before_queue_saturation() {
        let sub = SubscriberInner::new(false);
        let push = |body: &str, turn: &str| {
            sub.push(Event::Draft(StreamingDraft {
                text: body.into(),
                turn_id: turn.into(),
                active: true,
                status: "typing".into(),
                ..Default::default()
            }))
        };
        push("a", "1");
        push("ab", "1");
        push("abc", "1");
        sub.push(Event::Message(Message::default()));
        push("abcd", "1");
        push("x", "2");
        let events = queue_snapshot(&sub);
        assert_eq!(events.len(), 5);
        assert!(matches!(&events[0],Event::Draft(d) if d.text=="a"));
        assert!(matches!(&events[2], Event::Message(_)));
        assert!(matches!(&events[1],Event::Draft(d) if d.text=="abc"));
        sub.cancel();
        assert_eq!(sub.queue_bytes(), 0);
    }

    #[test]
    fn slow_reader_keeps_two_of_thirty_growing_snapshots() {
        let sub = SubscriberInner::new(false);
        let draft = |kb: usize| {
            Event::Draft(StreamingDraft {
                active: true,
                text: "x".repeat(kb * 1024usize),
                ..Default::default()
            })
        };
        for kb in 1usize..=30 {
            sub.push(draft(kb));
        }
        assert_eq!(sub.stats(), (2, 0));
        assert_eq!(
            sub.queue_bytes(),
            event_bytes(&draft(1)) + event_bytes(&draft(30))
        );
        assert!(
            matches!(sub.pop_timeout(Duration::ZERO),Some(Event::Draft(d)) if d.text.len()==1024)
        );
        assert!(
            matches!(sub.pop_timeout(Duration::ZERO),Some(Event::Draft(d)) if d.text.len()==30*1024)
        );
    }

    #[test]
    fn completed_draft_releases_body_after_broadcast() {
        let s = SingleSession::new(SessionSpec::default(), 0);
        let sub = s.subscribe_window(0, 1, false);
        s.publish_draft(
            StreamingDraft {
                text: "x".repeat(65536),
                active: false,
                ..Default::default()
            },
            1,
        );
        assert!(
            matches!(queue_snapshot(&sub.inner).last(),Some(Event::Draft(d)) if !d.active && d.text.len()==65536)
        );
        assert_eq!(s.memory_usage().draft_bytes, 0);
    }
}
