//! 单会话事件状态机：消息序号、流式草稿、订阅快照与实时事件同序交接。
//!
//! 对照基线 `internal/runtime/proc.go` 的 `sessionBase`/`subscriber` 与
//! `internal/bridge/streaming_draft.go`、`remote.go` 的序号状态：
//! 一个会话只维护一条按 `Message.seq` 递增的主链；每个订阅者拥有独立的
//! 有界等待队列，发布者从不阻塞在慢订阅者上。订阅在会话锁内先登记再
//! 快照入队，实时事件只能排到快照之后。草稿合并采用确定性模型（状态翻转
//! 立即发、其余标脏待刷新，提交前先刷新），不依赖定时器线程。
//!
//! 序号分工：对端请求号（Frame.id）、持久消息序号（Message.seq）、
//! 每对端每会话事件号（SessionEvent.event_seq）、轮次（turn_id）、
//! 草稿版本（StreamingDraft.revision）互不混用。

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::frames::{
    CodecError, Frame, FrameBody, Message, Part, Role, RuntimeMode, RuntimeRequest,
    RuntimeRequestKind, SessionConfig, SessionEvent, SessionEventKind, StreamingDraft,
    SystemEventPart, ToolCallPart,
};
use crate::state;

/// 对端必须在 Hello 中声明的能力，缺失时拒绝订阅/事件（无无序号回退）。
pub const CHAT_IDENTITY_CAPABILITY: &str = "chat_identity_v2";
/// 订阅队列软上限：满时折叠同轮草稿、丢弃中间草稿（终态草稿保留）。
pub const SUBSCRIBER_QUEUE_SOFT_LIMIT: usize = 4096;
/// 订阅队列硬上限：满时标记滞后并丢弃非终态事件，靠 after_seq 重订阅恢复。
pub const SUBSCRIBER_QUEUE_HARD_LIMIT: usize = 16384;
/// 单会话保留消息条数上限：超限拒绝继续积压，不截断也不重新编号。
pub const SESSION_MESSAGE_COUNT_LIMIT: usize = 10_000;
/// 单会话保留消息字节预算（按 protobuf 编码估算，含固定开销）。
pub const SESSION_MESSAGE_BYTES_BUDGET: usize = 32 * 1024 * 1024;
/// 单个订阅队列的字节预算：超限丢弃非终态事件并补 `Reset`。
pub const SUBSCRIBER_BYTES_BUDGET: usize = 4 * 1024 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 会话层错误（在协议/本地 RPC 边界再转换成对应错误码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// 对端未声明 chat_identity_v2。
    ChatIdentityRequired,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChatIdentityRequired => {
                write!(f, "peer must announce {CHAT_IDENTITY_CAPABILITY}")
            }
        }
    }
}

impl std::error::Error for SessionError {}

/// 校验对端 Hello 能力声明是否包含强制的 chat identity 能力。
///
/// # Errors
/// 未声明 [`CHAT_IDENTITY_CAPABILITY`] 时返回 `ChatIdentityRequired`。
pub fn require_chat_identity(capabilities: &[String]) -> Result<(), SessionError> {
    if capabilities
        .iter()
        .any(|capability| capability == CHAT_IDENTITY_CAPABILITY)
    {
        Ok(())
    } else {
        Err(SessionError::ChatIdentityRequired)
    }
}

/// 订阅者收到的内部事件（尚未盖 event_seq/turn 戳，戳在对端发送层施加）。
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// 已提交消息（含工具调用/结果等部件）。
    Message(Message),
    /// 流式草稿增量。
    Draft(StreamingDraft),
    /// 会话配置快照。
    Config(Box<SessionConfig>),
    /// 阻塞式运行时请求（审批/提问）。
    Request(RuntimeRequest),
    /// 会话元数据变化。
    Updated(Box<crate::frames::Session>),
    /// 会话关闭（终态，排在所有先入队事件之后）。
    Closed(crate::frames::SessionClosed),
    /// 历史被重写，要求客户端丢弃该会话缓存并重拉。
    Reset,
}

impl Event {
    fn is_terminal(&self) -> bool {
        match self {
            Self::Closed(_) => true,
            Self::Draft(draft) => !draft.active,
            _ => false,
        }
    }
}

/// 单条消息的估算字节（protobuf 编码 + 固定开销）。
fn message_bytes(message: &Message) -> usize {
    message.encode().len().saturating_add(96)
}

/// 单个事件的估算字节（用于订阅队列预算）。
fn event_bytes(event: &Event) -> usize {
    match event {
        Event::Message(message) => message_bytes(message),
        Event::Draft(draft) => draft.encode().len().saturating_add(64),
        Event::Config(config) => config.encode().len().saturating_add(32),
        Event::Request(request) => request.encode().len().saturating_add(32),
        Event::Updated(session) => session.encode().len().saturating_add(32),
        Event::Closed(closed) => closed.encode().len().saturating_add(16),
        Event::Reset => 16,
    }
}

/// 会话内存占用快照（预算诊断与验收用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionMemory {
    /// 保留的消息条数。
    pub messages: usize,
    /// 保留消息的估算字节。
    pub message_bytes: usize,
    /// 草稿正文和思考缓冲已分配的容量。
    pub draft_bytes: usize,
    /// 活跃订阅数。
    pub subscribers: usize,
    /// 全部订阅队列的估算字节。
    pub subscriber_queue_bytes: usize,
    /// 订阅队列累计丢弃事件数。
    pub subscriber_dropped: u64,
}

/// 创建会话的输入（时间由调用方注入，不读取系统时钟）。
#[derive(Clone, Debug)]
pub struct SessionSpec {
    /// 会话 SID。
    pub sid: String,
    /// 工具名。
    pub tool: String,
    /// 工作目录。
    pub cwd: String,
    /// 实例号（可空）。
    pub instance_id: String,
    /// 供应商原生 conversation id（可空，之后可用 set_conversation_id 绑定）。
    pub conversation_id: String,
    /// 展示标题；为空时按基线规则 `<tool> · <cwd 末段>` 生成。
    pub title: String,
    /// 默认运行时模式；Unspecified 时按基线回退为 ApprovalRequired。
    pub runtime_mode: RuntimeMode,
    /// 可选状态目录；提供时在绑定会话与关闭时尽力持久化（失败不改变内存状态）。
    pub state_dir: Option<PathBuf>,
}

impl Default for SessionSpec {
    fn default() -> Self {
        Self {
            sid: String::new(),
            tool: String::new(),
            cwd: String::new(),
            instance_id: String::new(),
            conversation_id: String::new(),
            title: String::new(),
            runtime_mode: RuntimeMode::Unspecified,
            state_dir: None,
        }
    }
}

/// 输入确认令牌：仅代表“已受理”，不是最终提交。
/// 只有 [`SingleSession::commit_input`] 才会把用户消息写入主链。
#[derive(Clone, Debug)]
pub struct PendingInput {
    request_id: String,
    text: String,
    session_id: String,
}

impl PendingInput {
    /// 对端请求号（用于把确认与最终提交消息配对）。
    pub fn request_id(&self) -> &str {
        &self.request_id
    }
    /// 待提交的原文（不记录日志）。
    pub fn text(&self) -> &str {
        &self.text
    }
    /// 目标会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

// 发布时只估算一次大小。各订阅者共享事件，出队后才取得可盖戳的独占副本。
#[derive(Clone)]
struct QueuedEvent {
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

struct SubscriberInner {
    notify_only: bool,
    state: Mutex<SubState>,
    ready: Condvar,
    cancelled: AtomicBool,
    finished: AtomicBool,
}

impl SubscriberInner {
    fn new(notify_only: bool) -> Self {
        Self {
            notify_only,
            state: Mutex::new(SubState {
                queue: VecDeque::new(),
                bytes: 0,
                closed: false,
                dropped: 0,
            }),
            ready: Condvar::new(),
            cancelled: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        }
    }

    fn is_active(&self) -> bool {
        !self.cancelled.load(Ordering::SeqCst) && !self.finished.load(Ordering::SeqCst)
    }

    fn push(&self, ev: impl Into<QueuedEvent>) {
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

    fn push_snapshot(&self, ev: Event) {
        self.enqueue(ev.into(), true);
    }

    fn enqueue(&self, ev: QueuedEvent, snapshot: bool) {
        let mut state = lock(&self.state);
        if state.closed || self.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let mut replace = false;
        if !snapshot
            && state.queue.len() >= 32
            && let Event::Draft(draft) = ev.event.as_ref()
        {
            replace = matches!(state.queue.back().map(|e|e.event.as_ref()),
                Some(Event::Draft(last)) if last.active && last.turn_id==draft.turn_id);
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

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        drop(state);
        self.ready.notify_all();
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.ready.notify_all();
    }

    fn stats(&self) -> (usize, u64) {
        let state = lock(&self.state);
        (state.queue.len(), state.dropped)
    }

    fn queue_bytes(&self) -> usize {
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
    inner: Arc<SubscriberInner>,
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

struct Inner {
    sid: String,
    tool: String,
    cwd: String,
    instance_id: String,
    conversation_id: String,
    title: String,
    state_dir: Option<PathBuf>,
    closed: bool,
    stopping: bool,
    last_activity_ms: i64,
    activity_since_ms: i64,
    turn_started_ms: i64,
    config: SessionConfig,
    draft: Option<StreamingDraft>,
    draft_dirty: bool,
    messages: Vec<Message>,
    message_bytes: usize,
    history_only: bool,
    last_reply_preview: String,
    pending: Vec<RuntimeRequest>,
    approved_keys: Vec<String>,
    subscribers: Vec<Arc<SubscriberInner>>,
    compact_active: bool,
    compact_seq: u64,
    compact_id: String,
    compact_before_tokens: u64,
    compact_instructions: String,
    id_counter: u64,
}

/// 单会话事件状态机。内部以会话锁串行所有状态变化；克隆发送者请用 `Arc` 包裹。
pub struct SingleSession {
    inner: Mutex<Inner>,
}

fn default_title(tool: &str, cwd: &str) -> String {
    let base = cwd.rsplit('/').next().unwrap_or_default();
    if base.is_empty() || base == "." {
        tool.to_owned()
    } else {
        format!("{tool} · {base}")
    }
}

fn trim_is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

fn persist_locked(inner: &Inner) {
    let Some(dir) = &inner.state_dir else {
        return;
    };
    if inner.sid.is_empty() || inner.tool.is_empty() || inner.cwd.is_empty() {
        return;
    }
    let conversation = if inner.conversation_id.is_empty() {
        None
    } else {
        Some(crate::state::Conversation {
            id: inner.conversation_id.clone(),
            provider: inner.tool.clone(),
            resumable: true,
            data: Default::default(),
        })
    };
    let record = crate::state::Record {
        key: inner.sid.clone(),
        tool: inner.tool.clone(),
        cwd: inner.cwd.clone(),
        instance_id: inner.instance_id.clone(),
        title: inner.title.clone(),
        conversation,
        runtime_pid: 0,
        ..Default::default()
    };
    let _ = state::save(dir, &record);
}

fn activity_locked(inner: &Inner) -> (crate::frames::SessionActivity, String, i64) {
    use crate::frames::{RuntimeRequestKind, SessionActivity};
    for req in &inner.pending {
        if req.kind == RuntimeRequestKind::Approval {
            let title = req.title.trim();
            let text = if !title.is_empty() {
                title.to_owned()
            } else if !req.tool_name.trim().is_empty() {
                format!("申请执行 {}", req.tool_name.trim())
            } else {
                "等待审批".to_owned()
            };
            return (
                SessionActivity::WaitingApproval,
                text,
                inner.activity_since_ms,
            );
        }
    }
    for req in &inner.pending {
        if req.kind == RuntimeRequestKind::UserInput {
            let text = if !req.questions.is_empty() {
                format!("{} 个问题等待你的选择", req.questions.len())
            } else if !req.title.trim().is_empty() {
                req.title.trim().to_owned()
            } else {
                "等待你的选择".to_owned()
            };
            return (SessionActivity::WaitingInput, text, inner.activity_since_ms);
        }
    }
    if inner.config.is_running {
        let text = match &inner.draft {
            Some(draft) if draft.active && !draft.status.trim().is_empty() => {
                draft.status.trim().to_owned()
            }
            _ => "正在处理…".to_owned(),
        };
        return (SessionActivity::Working, text, inner.activity_since_ms);
    }
    (
        crate::frames::SessionActivity::Idle,
        String::new(),
        inner.last_activity_ms,
    )
}

fn proto_session_locked(inner: &Inner) -> crate::frames::Session {
    let conversation = if inner.conversation_id.is_empty() {
        None
    } else {
        Some(Box::new(crate::frames::Conversation {
            id: inner.conversation_id.clone(),
            provider: inner.tool.clone(),
            resumable: true,
        }))
    };
    let (activity, status_text, since_ms) = activity_locked(inner);
    crate::frames::Session {
        id: inner.sid.clone(),
        tool: inner.tool.clone(),
        cwd: inner.cwd.clone(),
        instance_id: inner.instance_id.clone(),
        title: inner.title.clone(),
        conversation,
        backend: crate::frames::Backend::Rpc,
        live: !inner.closed,
        attached_locally: false,
        last_activity_unix_ms: inner.last_activity_ms,
        activity,
        status_text,
        activity_since_unix_ms: since_ms,
        last_reply_preview: inner.last_reply_preview.clone(),
    }
}

fn emit_locked(inner: &mut Inner, ev: Event) {
    inner.subscribers.retain(|sub| sub.is_active());
    if let Some((last, rest)) = inner.subscribers.split_last() {
        let shared = QueuedEvent::from(ev);
        for sub in rest {
            sub.push(shared.clone());
        }
        last.push(shared);
    }
}

fn flush_pending_draft_locked(inner: &mut Inner) {
    if !inner.draft_dirty {
        return;
    }
    inner.draft_dirty = false;
    if let Some(draft) = inner.draft.clone() {
        emit_locked(inner, Event::Draft(draft));
    }
}

// 超限时不改写已有消息或序号。已有订阅者重新通过历史接口取分页。
fn require_history(inner: &mut Inner) {
    inner.history_only = true;
    flush_pending_draft_locked(inner);
    emit_locked(inner, Event::Reset);
}

fn with_parts(current: &Message, parts: Vec<Part>) -> Message {
    Message {
        parts,
        id: current.id.clone(),
        role: current.role,
        model: current.model.clone(),
        seq: current.seq,
        created_unix_ms: current.created_unix_ms,
        conversation_id: current.conversation_id.clone(),
    }
}

fn finish_call_locked(inner: &mut Inner, result: &crate::frames::ToolResultPart, now_ms: i64) {
    use crate::frames::ToolCallStatus::{Completed, Failed, Pending, Running};
    let Some((index, old)) = inner.messages.iter().enumerate().rev().find(|(_, msg)| {
        msg.conversation_id == inner.conversation_id
            && msg
                .parts
                .iter()
                .any(|part| matches!(part, Part::ToolCall(c) if c.call_id == result.call_id))
    }) else {
        return;
    };
    let mut updated = old.clone();
    for part in &mut updated.parts {
        if let Part::ToolCall(call) = part
            && call.call_id == result.call_id
            && matches!(call.status, Running | Pending)
        {
            call.status = if result.is_error { Failed } else { Completed };
        }
    }
    if updated != *old && replace_locked(inner, index, updated, now_ms).is_none() {
        require_history(inner);
    }
}

fn replace_locked(
    inner: &mut Inner,
    index: usize,
    updated: Message,
    now_ms: i64,
) -> Option<Message> {
    let bytes = inner
        .message_bytes
        .saturating_sub(message_bytes(&inner.messages[index]))
        .saturating_add(message_bytes(&updated));
    if bytes > SESSION_MESSAGE_BYTES_BUDGET {
        return None;
    }
    inner.messages[index] = updated.clone();
    inner.message_bytes = bytes;
    inner.last_activity_ms = now_ms;
    flush_pending_draft_locked(inner);
    if !inner.subscribers.is_empty() {
        emit_locked(inner, Event::Message(updated.clone()));
    }
    Some(updated)
}

fn append_locked(
    inner: &mut Inner,
    role: Role,
    id: &str,
    model: &str,
    parts: Vec<Part>,
    now_ms: i64,
) -> Option<Message> {
    if parts.is_empty() {
        return None;
    }
    inner.last_activity_ms = now_ms;
    let seq = inner.messages.len() as u64 + 1;
    let message_id = if id.is_empty() {
        format!("{}-{seq}", inner.tool)
    } else {
        id.to_owned()
    };
    let message = Message {
        seq,
        id: message_id,
        role,
        parts,
        created_unix_ms: now_ms,
        model: model.to_owned(),
        conversation_id: inner.conversation_id.clone(),
    };
    let bytes = message_bytes(&message);
    if inner.messages.len() >= SESSION_MESSAGE_COUNT_LIMIT
        || inner.message_bytes.saturating_add(bytes) > SESSION_MESSAGE_BYTES_BUDGET
    {
        return None;
    }
    let preview = message_reply_preview(&message, 180);
    if !preview.is_empty() {
        inner.last_reply_preview = preview;
    }
    inner.message_bytes = inner.message_bytes.saturating_add(bytes);
    inner.messages.push(message.clone());
    flush_pending_draft_locked(inner);
    if !inner.subscribers.is_empty() {
        emit_locked(inner, Event::Message(message.clone()));
    }
    Some(message)
}

fn after_index(messages: &[Message], seq: u64) -> usize {
    if seq == 0 {
        return 0;
    }
    messages.partition_point(|m| m.seq <= seq)
}

fn normalize_session_limit(limit: u32) -> u32 {
    if limit == 0 || limit > 500 {
        500
    } else {
        limit
    }
}

impl SingleSession {
    /// 按规格新建会话。`now_ms` 为注入时钟的当前毫秒（仅用于初始活动时间）。
    pub fn new(spec: SessionSpec, now_ms: i64) -> Self {
        let title = if spec.title.is_empty() {
            default_title(&spec.tool, &spec.cwd)
        } else {
            spec.title.clone()
        };
        let runtime_mode = if spec.runtime_mode == RuntimeMode::Unspecified {
            RuntimeMode::ApprovalRequired
        } else {
            spec.runtime_mode
        };
        let config = SessionConfig {
            session_id: spec.sid.clone(),
            runtime_mode,
            supported_runtime_modes: vec![
                RuntimeMode::ApprovalRequired,
                RuntimeMode::AutoAcceptEdits,
                RuntimeMode::Auto,
                RuntimeMode::FullAccess,
            ],
            supports_interrupt: true,
            ..Default::default()
        };
        Self {
            inner: Mutex::new(Inner {
                sid: spec.sid,
                tool: spec.tool,
                cwd: spec.cwd,
                instance_id: spec.instance_id,
                conversation_id: spec.conversation_id,
                title,
                state_dir: spec.state_dir,
                closed: false,
                stopping: false,
                last_activity_ms: now_ms,
                activity_since_ms: now_ms,
                turn_started_ms: 0,
                config,
                draft: None,
                draft_dirty: false,
                messages: Vec::new(),
                message_bytes: 0,
                history_only: false,
                last_reply_preview: String::new(),
                pending: Vec::new(),
                approved_keys: Vec::new(),
                subscribers: Vec::new(),
                compact_active: false,
                compact_seq: 0,
                compact_id: String::new(),
                compact_before_tokens: 0,
                compact_instructions: String::new(),
                id_counter: 0,
            }),
        }
    }

    /// 内存快照已停止增长，分页必须回到 Agent 自身的持久历史。
    pub(crate) fn history_only(&self) -> bool {
        lock(&self.inner).history_only
    }

    /// 当前内存占用（消息与订阅队列），用于预算诊断与验收。
    pub fn memory_usage(&self) -> SessionMemory {
        let mut inner = lock(&self.inner);
        inner.subscribers.retain(|sub| sub.is_active());
        let mut queue_bytes = 0usize;
        let mut dropped = 0u64;
        for sub in &inner.subscribers {
            queue_bytes = queue_bytes.saturating_add(sub.queue_bytes());
            dropped = dropped.saturating_add(sub.stats().1);
        }
        SessionMemory {
            messages: inner.messages.len(),
            message_bytes: inner.message_bytes,
            draft_bytes: inner.draft.as_ref().map_or(0, |d| {
                d.text.capacity().saturating_add(d.thinking.capacity())
            }),
            subscribers: inner.subscribers.len(),
            subscriber_queue_bytes: queue_bytes,
            subscriber_dropped: dropped,
        }
    }

    /// 会话 SID。
    pub fn sid(&self) -> String {
        lock(&self.inner).sid.clone()
    }

    /// 工具名。
    pub fn tool(&self) -> String {
        lock(&self.inner).tool.clone()
    }

    /// 工作目录。
    pub fn cwd(&self) -> String {
        lock(&self.inner).cwd.clone()
    }

    /// 当前绑定的 conversation id（未绑定为空串）。
    pub fn conversation_id(&self) -> String {
        lock(&self.inner).conversation_id.clone()
    }

    /// 是否已关闭（终态）。
    pub fn is_closed(&self) -> bool {
        lock(&self.inner).closed
    }

    /// 记录额度快照：只有更新的观测才覆盖，并广播配置事件。
    ///
    /// 迟到的旧快照（`updated_unix_ms` 更小）会被丢弃，避免面板被改回旧值。
    /// 返回是否真的写入。
    pub fn set_quota(&self, mut quota: crate::frames::QuotaInfo) -> bool {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return false;
        }
        if let Some(existing) = &inner.config.quota
            && existing.updated_unix_ms >= quota.updated_unix_ms
        {
            return false;
        }
        if let Some(existing) = &inner.config.quota {
            if quota.plan.is_empty() {
                quota.plan.clone_from(&existing.plan);
            }
            if quota.plan == existing.plan && quota.windows.is_empty() && quota.summary.is_empty() {
                // 仅有套餐的刷新不能清掉同一套餐已有的实时用量。
                return false;
            }
        }
        inner.config.quota = Some(Box::new(quota));
        let config = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(config)));
        true
    }

    /// 标记是否正在停止：停止期间的新激活草稿被丢弃（基线 stopping 语义）。
    pub fn set_stopping(&self, stopping: bool) {
        lock(&self.inner).stopping = stopping;
    }

    /// 最新消息 seq（无消息时 0）。
    pub fn latest_seq(&self) -> u64 {
        lock(&self.inner)
            .messages
            .last()
            .map(|m| m.seq)
            .unwrap_or(0)
    }

    /// 最新用户消息 seq（草稿轮次戳用；无时 0）。
    pub fn latest_user_seq(&self) -> u64 {
        let inner = lock(&self.inner);
        inner
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.seq)
            .unwrap_or(0)
    }

    /// 仍存活的订阅者数（顺带清理已结束者）。
    pub fn subscriber_count(&self) -> usize {
        let mut inner = lock(&self.inner);
        inner.subscribers.retain(|sub| sub.is_active());
        inner.subscribers.len()
    }

    /// 当前会话的 proto 视图快照。
    pub fn proto_session(&self) -> crate::frames::Session {
        proto_session_locked(&lock(&self.inner))
    }

    /// 当前配置快照（克隆）。
    pub fn config(&self) -> SessionConfig {
        lock(&self.inner).config.clone()
    }

    /// 恢复时仅补缺。OpenCode 可能只回传窗口和零占位，已校验的历史提供占用。
    pub(crate) fn update_context(&self, mut usage: Box<crate::frames::ContextUsage>, seed: bool) {
        let mut inner = lock(&self.inner);
        if inner.closed || inner.config.context_usage.as_ref() == Some(&usage) {
            return;
        }
        if seed && let Some(current) = inner.config.context_usage.as_ref() {
            if current.used_tokens != 0 || usage.used_tokens == 0 {
                return;
            }
            if current.max_tokens > 0 {
                usage.max_tokens = current.max_tokens;
            }
            usage.percent =
                crate::runtime::usage::compute_context_percent(usage.used_tokens, usage.max_tokens);
        }
        if usage.max_tokens == 0
            && inner.tool == "codex"
            && let Some(current) = inner.config.context_usage.as_ref()
        {
            usage.max_tokens = current.max_tokens;
            usage.percent =
                crate::runtime::usage::compute_context_percent(usage.used_tokens, usage.max_tokens);
        }
        inner.config.context_usage = Some(usage);
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
    }

    // 只合并协议实际提供的字段，不能用配置回包覆盖并发的额度、上下文或运行态。
    pub(crate) fn apply_options(&self, options: SessionConfig) {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return;
        }
        let cfg = &mut inner.config;
        let before = cfg.clone();
        if !options.model.is_empty() && cfg.model != options.model {
            if !cfg.model.is_empty() {
                cfg.context_usage = None;
            }
            cfg.model = options.model;
        }
        if !options.thinking_level.is_empty() {
            cfg.thinking_level = options.thinking_level;
        }
        if !options.available_models.is_empty() {
            cfg.available_models = options.available_models;
        }
        if !options.available_thinking_levels.is_empty() {
            cfg.available_thinking_levels = options.available_thinking_levels;
        }
        for model in &mut cfg.available_models {
            model.current = model.id == cfg.model;
        }
        if *cfg != before {
            let snapshot = cfg.clone();
            emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
        }
    }

    // 目录迟到时不能回写旧的运行状态、模型和上下文。
    pub(crate) fn update_catalog(
        &self,
        mut models: Vec<crate::frames::ModelOption>,
        levels: Vec<String>,
    ) {
        let mut inner = lock(&self.inner);
        if inner.closed || (models.is_empty() && levels.is_empty()) {
            return;
        }
        let cfg = &mut inner.config;
        if let Some(first) = models.first() {
            if cfg.model.is_empty() {
                cfg.model.clone_from(&first.id);
            }
            for option in &mut models {
                option.current = option.id == cfg.model;
            }
            cfg.available_models = models;
        }
        if !levels.is_empty() {
            cfg.available_thinking_levels = levels;
        }
        let snapshot = cfg.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
    }

    /// 配置写入与运行指标共用同一把锁，不能把读取后到达的指标覆盖掉。
    pub(crate) fn configure(
        &self,
        model: &str,
        thinking: &str,
        mode: RuntimeMode,
        now_ms: i64,
    ) -> SessionConfig {
        let mut inner = lock(&self.inner);
        let cfg = &mut inner.config;
        if !model.is_empty() && cfg.model != model {
            cfg.model = model.to_owned();
            for option in &mut cfg.available_models {
                option.current = option.id == model;
                if option.current {
                    cfg.available_thinking_levels
                        .clone_from(&option.thinking_levels);
                    if !option.thinking_levels.contains(&cfg.thinking_level) {
                        cfg.thinking_level.clear();
                    }
                }
            }
            cfg.context_usage = None;
        }
        if !thinking.is_empty() {
            cfg.thinking_level = thinking.to_owned();
        }
        if mode != RuntimeMode::Unspecified {
            cfg.runtime_mode = mode;
        }
        let snapshot = cfg.clone();
        inner.last_activity_ms = now_ms;
        emit_locked(&mut inner, Event::Config(Box::new(snapshot.clone())));
        snapshot
    }

    /// 整体替换配置并向订阅者广播 Config 事件。
    pub fn update_config(&self, config: SessionConfig, now_ms: i64) {
        let mut inner = lock(&self.inner);
        inner.config = config;
        inner.last_activity_ms = now_ms;
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
    }

    /// 设置运行状态：开始时只发 Config 并冻结轮次开始时间；结束时先发
    /// Updated 再发 Config（基线顺序）。重复设置同一状态不发事件。
    pub fn set_running(&self, running: bool, now_ms: i64) {
        self.update_activity(running, "", now_ms);
    }

    /// 驱动的轮次边界只修改活动字段，保留能力、用量及会话标识。
    pub(crate) fn update_activity(&self, running: bool, model: &str, now_ms: i64) {
        let mut inner = lock(&self.inner);
        inner.last_activity_ms = now_ms;
        let changed = !model.is_empty() && model != inner.config.model;
        if changed {
            inner.config.model = model.to_owned();
        }
        if inner.config.is_running == running {
            if changed {
                let snapshot = inner.config.clone();
                emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
            }
            return;
        }
        inner.activity_since_ms = now_ms;
        inner.config.is_running = running;
        if running {
            if inner.turn_started_ms == 0 {
                inner.turn_started_ms = now_ms;
            }
        } else {
            inner.turn_started_ms = 0;
        }
        inner.config.turn_started_unix_ms = inner.turn_started_ms;
        if !running {
            if inner.history_only {
                emit_locked(&mut inner, Event::Reset);
            }
            let updated = proto_session_locked(&inner);
            emit_locked(&mut inner, Event::Updated(Box::new(updated)));
        }
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
    }

    /// 绑定/切换 conversation id；空白或未变化不生效。变化时持久化并广播 Updated。
    pub fn set_conversation_id(&self, conversation_id: &str, _now_ms: i64) {
        if trim_is_blank(conversation_id) {
            return;
        }
        let mut inner = lock(&self.inner);
        if inner.conversation_id == conversation_id {
            return;
        }
        inner.conversation_id = conversation_id.to_owned();
        persist_locked(&inner);
        let updated = proto_session_locked(&inner);
        emit_locked(&mut inner, Event::Updated(Box::new(updated)));
    }

    /// 为工具批准缓存打标（运行时模式 FullAccess 时恒为真，见 `tool_approved`）。
    pub fn mark_tool_approved(&self, tool_name: &str) {
        let key = tool_name.trim().to_ascii_lowercase();
        let mut inner = lock(&self.inner);
        if !inner.approved_keys.contains(&key) {
            inner.approved_keys.push(key);
        }
    }

    /// 该工具是否已获本会话批准（FullAccess 或缓存命中）。
    pub fn tool_approved(&self, tool_name: &str) -> bool {
        let inner = lock(&self.inner);
        if inner.config.runtime_mode == RuntimeMode::FullAccess {
            return true;
        }
        let key = tool_name.trim().to_ascii_lowercase();
        inner.approved_keys.contains(&key)
    }

    /// 仅当当前无消息时灌入初始历史（seq 按顺序重排 1..），并广播各消息。
    /// 已有消息时整体忽略（基线 seedMessages 守卫）。
    pub fn seed_messages(&self, mut seed: Vec<Message>, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if !inner.messages.is_empty() {
            return;
        }
        if seed.len() > SESSION_MESSAGE_COUNT_LIMIT {
            require_history(&mut inner);
            return;
        }
        let mut total = 0usize;
        for (i, message) in seed.iter_mut().enumerate() {
            message.seq = i as u64 + 1;
            if message.conversation_id.is_empty() {
                message.conversation_id.clone_from(&inner.conversation_id);
            }
            if message.created_unix_ms == 0 {
                message.created_unix_ms = now_ms;
            }
            total = total.saturating_add(message_bytes(message));
            if total > SESSION_MESSAGE_BYTES_BUDGET {
                require_history(&mut inner);
                return;
            }
        }
        for message in &seed {
            let preview = message_reply_preview(message, 180);
            if !preview.is_empty() {
                inner.last_reply_preview = preview;
            }
            if !inner.subscribers.is_empty() {
                emit_locked(&mut inner, Event::Message(message.clone()));
            }
        }
        inner.message_bytes = total;
        inner.messages = seed;
    }

    /// 追加一条已提交消息并广播。`parts` 为空时返回 None 且不广播。
    /// 返回克隆（含分配的 seq 与 conversation 戳）。提交前先刷新待定草稿。
    pub fn append_message(
        &self,
        role: Role,
        id: &str,
        model: &str,
        parts: Vec<Part>,
        now_ms: i64,
    ) -> Option<Message> {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return None;
        }
        append_locked(&mut inner, role, id, model, parts, now_ms)
    }

    /// Agent 单工具快照按当前轮次合并。只在同一会话锁下查找和更新。
    pub(crate) fn apply_runtime_message(&self, message: Message, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.closed || message.parts.is_empty() {
            return;
        }
        if inner.history_only {
            if !inner.config.is_running {
                emit_locked(&mut inner, Event::Reset);
            }
            return;
        }
        // ACP 可先发部分输出，只有终态结果协议可以据此结束调用。
        if matches!(inner.tool.as_str(), "codex" | "claude") {
            for part in &message.parts {
                if let Part::ToolResult(result) = part
                    && !result.call_id.is_empty()
                {
                    finish_call_locked(&mut inner, result, now_ms);
                }
            }
        }
        if !message.id.is_empty()
            && matches!(
                message.parts.as_slice(),
                [Part::ToolCall(_) | Part::ToolResult(_)]
            )
        {
            let current = inner
                .messages
                .iter()
                .enumerate()
                .rev()
                .take_while(|(_, old)| {
                    old.role != Role::User && old.conversation_id == inner.conversation_id
                })
                .find(|(_, old)| old.id == message.id && old.role == message.role);
            if let Some((index, old)) = current {
                let part = match (old.parts.as_slice(), message.parts.as_slice()) {
                    ([Part::ToolCall(existing)], [Part::ToolCall(update)])
                        if existing.call_id == update.call_id =>
                    {
                        let mut merged = merge_tool_call(existing, update);
                        use crate::frames::ToolCallStatus::{Completed, Failed, Pending, Running};
                        if matches!(existing.status, Completed | Failed)
                            && matches!(merged.status, Pending | Running)
                        {
                            merged.status = existing.status;
                        }
                        Some(Part::ToolCall(merged))
                    }
                    ([Part::ToolResult(existing)], [Part::ToolResult(update)])
                        if existing.call_id == update.call_id =>
                    {
                        Some(Part::ToolResult(update.clone()))
                    }
                    _ => None,
                };
                if let Some(part) = part {
                    if old.parts.first() == Some(&part) {
                        return;
                    }

                    let updated = with_parts(old, vec![part]);
                    if replace_locked(&mut inner, index, updated, now_ms).is_none() {
                        require_history(&mut inner);
                    }
                    return;
                }
            }
        }
        if append_locked(
            &mut inner,
            message.role,
            &message.id,
            &message.model,
            message.parts,
            now_ms,
        )
        .is_none()
        {
            require_history(&mut inner);
        }
    }

    /// 就地改写 seq 指向的消息并广播。目标 id 与更新 id 都非空且不一致时
    /// 不改写历史，改为追加新消息（工具调用 id 跨轮复用的陈旧映射保护）。
    pub fn update_message(
        &self,
        seq: u64,
        role: Role,
        id: &str,
        model: &str,
        parts: Vec<Part>,
        now_ms: i64,
    ) -> Option<Message> {
        let mut inner = lock(&self.inner);
        if inner.closed || parts.is_empty() || seq == 0 || seq as usize > inner.messages.len() {
            return None;
        }
        let index = (seq - 1) as usize;
        let current = &inner.messages[index];
        if !id.is_empty() && !current.id.is_empty() && current.id != id {
            return append_locked(&mut inner, role, id, model, parts, now_ms);
        }
        let mut current = with_parts(current, parts);
        if !id.is_empty() {
            current.id = id.to_owned();
        }
        if !model.is_empty() {
            current.model = model.to_owned();
        }
        if role != Role::Unspecified {
            current.role = role;
        }
        if current.conversation_id.is_empty() {
            current.conversation_id.clone_from(&inner.conversation_id);
        }
        let updated = replace_locked(&mut inner, index, current, now_ms)?;
        let preview = message_reply_preview(&updated, 180);
        if !preview.is_empty() {
            inner.last_reply_preview = preview;
        }
        Some(updated)
    }

    /// 按 call_id 局部更新工具调用部件：缺省的 name/input_json/状态从
    /// 已有部件保留，避免工具 edit 开始→更新→结束时字段消失。
    /// 找不到目标时返回 None。
    pub fn apply_tool_call_update(
        &self,
        seq: u64,
        call_id: &str,
        update: ToolCallPart,
        now_ms: i64,
    ) -> Option<Message> {
        let mut inner = lock(&self.inner);
        if seq == 0 || seq as usize > inner.messages.len() {
            return None;
        }
        let index = (seq - 1) as usize;
        if inner.closed {
            return None;
        }
        let mut updated = inner.messages[index].clone();
        let mut found = false;
        for part in &mut updated.parts {
            if let Part::ToolCall(existing) = part
                && existing.call_id == call_id
            {
                *existing = merge_tool_call(existing, &update);
                found = true;
            }
        }
        if !found {
            return None;
        }
        updated.created_unix_ms = now_ms;
        replace_locked(&mut inner, index, updated, now_ms)
    }

    /// 正向增量读：seq > after_seq 起取至多 limit 条（0/>500 按 500）。
    pub fn messages(&self, after_seq: u64, limit: u32) -> Vec<Message> {
        let inner = lock(&self.inner);
        let limit = normalize_session_limit(limit) as usize;
        let start = after_index(&inner.messages, after_seq);
        inner.messages[start..]
            .iter()
            .take(limit)
            .cloned()
            .collect()
    }

    /// 分页读（运行时会话语义）：双零取尾页、after 正向增量、before 向后翻页
    /// 且下界仍受 after 约束。返回（页、has_more、latest_seq）；
    /// 追平（after==latest）返回空页与真实 latest，不误报 reset。
    pub fn messages_page(
        &self,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
    ) -> (Vec<Message>, bool, u64) {
        let inner = lock(&self.inner);
        session_page(&inner.messages, after_seq, before_seq, limit)
    }

    /// 分页读（带历史锚点校验）：锚点不匹配时判定历史改写，返回当前尾窗
    /// 与 `rewritten = true`，分页游标不再用于旧链。
    pub fn messages_page_anchored(
        &self,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
        anchor: Option<&crate::history::MessageAnchor>,
    ) -> (Vec<Message>, bool, u64, bool) {
        let inner = lock(&self.inner);
        let latest_seq = inner.messages.last().map_or(0, |message| message.seq);
        if let Some(anchor) = anchor
            && !crate::history::anchor_matches(&inner.messages, anchor)
        {
            let (messages, has_more) = crate::history::tail_window(&inner.messages, limit);
            return (messages, has_more, latest_seq, true);
        }
        let (messages, has_more, latest) =
            session_page(&inner.messages, after_seq, before_seq, limit);
        (messages, has_more, latest, false)
    }

    /// 按 seq 取单条消息（锚点校验用）。
    pub fn message_by_seq(&self, seq: u64) -> Option<Message> {
        let inner = lock(&self.inner);
        if seq == 0 || seq as usize > inner.messages.len() {
            return None;
        }
        let found = &inner.messages[(seq - 1) as usize];
        if found.seq == seq {
            Some(found.clone())
        } else {
            inner.messages.iter().find(|m| m.seq == seq).cloned()
        }
    }

    /// 待决运行时请求（插入顺序快照）。
    pub fn pending_requests(&self) -> Vec<RuntimeRequest> {
        lock(&self.inner).pending.clone()
    }

    pub(crate) fn pending_request(&self, id: &str) -> Option<RuntimeRequest> {
        lock(&self.inner)
            .pending
            .iter()
            .find(|r| r.request_id == id)
            .cloned()
    }

    /// 打开一个待决请求并广播；同 id 复开时替换内容但保留插入顺序。
    /// 草稿活跃时同步发出等待状态草稿（审批/输入文案）。
    pub fn open_request(&self, request: RuntimeRequest, now_ms: i64) {
        if request.request_id.is_empty() {
            return;
        }
        let mut inner = lock(&self.inner);
        if inner.closed {
            return;
        }
        let mut request = request;
        request.resolved = false;
        match inner
            .pending
            .iter_mut()
            .find(|r| r.request_id == request.request_id)
        {
            Some(slot) => *slot = request.clone(),
            None => inner.pending.push(request.clone()),
        }
        inner.activity_since_ms = now_ms;
        emit_locked(&mut inner, Event::Request(request.clone()));
        let draft_active = inner.draft.as_ref().is_some_and(|d| d.active);
        if draft_active {
            let status = if request.kind == RuntimeRequestKind::Approval {
                "等待审批…"
            } else {
                "等待输入…"
            };
            let changed = inner.draft.as_ref().is_some_and(|d| d.status != status);
            if changed {
                if let Some(draft) = &mut inner.draft {
                    draft.status = status.to_owned();
                }
                if let Some(draft) = inner.draft.clone() {
                    emit_locked(&mut inner, Event::Draft(draft));
                }
            }
        }
    }

    /// 解决待决请求并广播 resolved 副本；无剩余待决且仍在运行/草稿活跃时
    /// 发出“继续执行…”草稿。`pending` 中移除该条。
    pub fn resolve_request(&self, request_id: &str, now_ms: i64) {
        let mut inner = lock(&self.inner);
        let index = inner
            .pending
            .iter()
            .position(|r| r.request_id == request_id);
        let mut resolved = match index {
            Some(pos) => {
                let mut req = inner.pending.remove(pos);
                req.resolved = true;
                req
            }
            None => RuntimeRequest {
                request_id: request_id.to_owned(),
                resolved: true,
                ..Default::default()
            },
        };
        resolved.resolved = true;
        inner.activity_since_ms = now_ms;
        emit_locked(&mut inner, Event::Request(resolved));
        let running = inner.config.is_running;
        let draft_active = inner.draft.as_ref().is_some_and(|d| d.active);
        if inner.pending.is_empty() && (draft_active || running) {
            let draft = match &mut inner.draft {
                Some(draft) => {
                    draft.active = true;
                    draft.status = "继续执行…".to_owned();
                    draft.clone()
                }
                None => {
                    let draft = StreamingDraft {
                        active: true,
                        model: inner.config.model.clone(),
                        status: "继续执行…".to_owned(),
                        ..Default::default()
                    };
                    inner.draft = Some(draft.clone());
                    draft
                }
            };
            emit_locked(&mut inner, Event::Draft(draft));
        }
    }

    /// 驱动已合并同类增量，首段和终态直接可见，避免二次合并一直等到提交。
    pub(crate) fn publish_draft(&self, draft: StreamingDraft, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.closed || (draft.active && inner.stopping) {
            return;
        }
        inner.last_activity_ms = now_ms;
        inner.draft_dirty = false;
        if !inner.subscribers.is_empty() {
            emit_locked(&mut inner, Event::Draft(draft.clone()));
        }
        inner.draft = Some(draft);
    }

    /// 合并流式草稿：状态翻转（active 变化，或新激活且无正文/思考）立即广播；
    /// 其余只标脏，等待 `flush_draft_now` 或下一次提交前刷新。
    /// 已关闭或停止中的激活草稿被丢弃。
    pub fn update_draft_coalesced(&self, draft: StreamingDraft, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.closed || (draft.active && inner.stopping) {
            return;
        }
        let prev_active = inner.draft.as_ref().is_some_and(|d| d.active);
        inner.last_activity_ms = now_ms;
        if prev_active != draft.active
            || (draft.active && draft.text.is_empty() && draft.thinking.is_empty())
        {
            inner.draft_dirty = false;
            emit_locked(&mut inner, Event::Draft(draft.clone()));
        } else {
            inner.draft_dirty = true;
        }
        inner.draft = Some(draft);
    }

    /// 立即刷新当前草稿（即使未标脏，只要存在草稿就广播，基线语义）。
    pub fn flush_draft_now(&self) {
        let mut inner = lock(&self.inner);
        inner.draft_dirty = false;
        if let Some(draft) = inner.draft.clone() {
            emit_locked(&mut inner, Event::Draft(draft));
        }
    }

    /// 当前草稿快照（订阅快照与测试用）。
    pub fn current_draft(&self) -> Option<StreamingDraft> {
        lock(&self.inner).draft.clone()
    }

    /// 生成 `prefix-N` 形式的消息 id（基线 `nextID`）。
    pub fn next_id(&self, prefix: &str) -> String {
        let mut inner = lock(&self.inner);
        inner.id_counter += 1;
        format!("{prefix}-{}", inner.id_counter)
    }

    /// 当前是否正在压缩上下文。
    pub fn is_compact_active(&self) -> bool {
        lock(&self.inner).compact_active
    }

    /// 记录压缩前的 token 数（只在首次有效值上写，避免被压缩后的值覆盖）。
    pub fn set_compact_before_tokens(&self, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let mut inner = lock(&self.inner);
        if inner.compact_active && inner.compact_before_tokens == 0 {
            inner.compact_before_tokens = tokens;
        }
    }

    /// 开始压缩：写一条 `compact_started` 系统事件并置 running。
    ///
    /// # Errors
    /// 会话已关闭返回 `CompactError::Closed`；已有压缩或回合在跑返回
    /// `CompactError::Busy`（与基线 `ErrCompactBusy` 同文案）。
    pub fn begin_compact(
        &self,
        model: &str,
        instructions: &str,
    ) -> Result<(u64, String), crate::runtime::compact::CompactError> {
        use crate::runtime::compact::{COMPACT_STARTED_TITLE, CompactError, truncate_runes};
        let trimmed_instructions = instructions.trim().to_owned();
        let compact_id = {
            let mut inner = lock(&self.inner);
            if inner.closed {
                return Err(CompactError::Closed);
            }
            if inner.compact_active || inner.config.is_running {
                return Err(CompactError::Busy);
            }
            let before = inner
                .config
                .context_usage
                .as_ref()
                .map(|usage| usage.used_tokens)
                .unwrap_or(0);
            inner.id_counter += 1;
            let id = format!("compact-{}", inner.id_counter);
            inner.compact_active = true;
            inner.compact_id = id.clone();
            inner.compact_before_tokens = before;
            inner.compact_instructions = trimmed_instructions.clone();
            id
        };
        let event = Part::SystemEvent(SystemEventPart {
            kind: "compact_started".to_owned(),
            title: COMPACT_STARTED_TITLE.to_owned(),
            detail: truncate_runes(&trimmed_instructions, 48),
            is_error: false,
        });
        let seq = self
            .append_message(Role::System, &compact_id, model, vec![event], 0)
            .map(|message| message.seq)
            .unwrap_or(0);
        {
            let mut inner = lock(&self.inner);
            if inner.compact_id == compact_id {
                inner.compact_seq = seq;
            }
        }
        self.set_running(true, 0);
        Ok((seq, compact_id))
    }

    /// 结束压缩：把 `compact_started` 事件改写成完成/失败事件并清空草稿。
    pub fn finish_compact(&self, model: &str, error_message: &str, after_tokens: u64) {
        use crate::runtime::compact::{
            COMPACT_COMPLETED_TITLE, COMPACT_FAILED_TITLE, compact_completed_detail,
        };
        let (seq, compact_id, before, instructions) = {
            let mut inner = lock(&self.inner);
            if !inner.compact_active {
                return;
            }
            let state = (
                inner.compact_seq,
                inner.compact_id.clone(),
                inner.compact_before_tokens,
                inner.compact_instructions.clone(),
            );
            inner.compact_active = false;
            inner.compact_seq = 0;
            inner.compact_id.clear();
            inner.compact_before_tokens = 0;
            inner.compact_instructions.clear();
            state
        };
        let event = if !error_message.trim().is_empty() {
            SystemEventPart {
                kind: "compact_failed".to_owned(),
                title: COMPACT_FAILED_TITLE.to_owned(),
                detail: error_message.trim().to_owned(),
                is_error: true,
            }
        } else {
            SystemEventPart {
                kind: "compact_completed".to_owned(),
                title: COMPACT_COMPLETED_TITLE.to_owned(),
                detail: compact_completed_detail(before, after_tokens, &instructions),
                is_error: false,
            }
        };
        let part = Part::SystemEvent(event);
        if seq > 0 {
            let _ = self.update_message(seq, Role::System, &compact_id, model, vec![part], 0);
        } else {
            let _ = self.append_message(Role::System, &compact_id, model, vec![part], 0);
        }
        self.update_draft_coalesced(
            StreamingDraft {
                active: false,
                model: model.to_owned(),
                ..Default::default()
            },
            0,
        );
        self.flush_draft_now();
        self.set_running(false, 0);
    }

    /// 受理输入：只返回确认令牌，不写历史、不广播（确认≠提交）。
    /// 外部投递失败或结果不明时直接丢弃令牌即可，不会产生半条消息。
    pub fn begin_input(&self, request_id: &str, text: &str) -> PendingInput {
        let sid = self.sid();
        PendingInput {
            request_id: request_id.to_owned(),
            text: text.to_owned(),
            session_id: sid,
        }
    }

    /// 把已确认送达的输入提交为用户消息并广播；消息 id 取请求号
    /// （同文二次提交请求号不同，因此是两条独立消息）。
    pub fn commit_input(&self, pending: PendingInput, now_ms: i64) -> Option<Message> {
        self.append_message(
            Role::User,
            &pending.request_id,
            "",
            vec![Part::Text(crate::frames::TextPart { text: pending.text })],
            now_ms,
        )
    }

    /// 原子订阅：锁内登记订阅者后按窗口快照入队（Config→尾窗/增量消息→
    /// 活跃草稿→待决请求），此后实时事件排在快照之后，`initial_tail_limit`
    /// 在首屏或重置时生效，默认 100 条，最多 500 条。游标超前或缺口超过 500 条会重置。`notify_only` 时不回放消息且草稿剥离正文。
    /// 会话已关闭时返回立即关闭的订阅。
    pub fn subscribe_window(
        &self,
        after_seq: u64,
        initial_tail_limit: u32,
        notify_only: bool,
    ) -> Subscription {
        let sub_inner = Arc::new(SubscriberInner::new(notify_only));
        let mut snapshot_user_seq = 0;
        {
            let mut inner = lock(&self.inner);
            if inner.closed {
                sub_inner.close();
            } else {
                inner.subscribers.retain(|sub| sub.is_active());
                inner.subscribers.push(Arc::clone(&sub_inner));
                sub_inner.push_snapshot(Event::Config(Box::new(inner.config.clone())));
                if !notify_only {
                    let messages: &[Message] = if inner.history_only {
                        &[]
                    } else {
                        &inner.messages
                    };
                    snapshot_user_seq = messages
                        .iter()
                        .rev()
                        .find(|m| m.role == Role::User)
                        .map_or(0, |m| m.seq);
                    let mut start = after_index(messages, after_seq);
                    let reset = after_seq > 0
                        && (after_seq > messages.last().map_or(0, |m| m.seq)
                            || messages.len() - start > 500);
                    if reset {
                        sub_inner.push_snapshot(Event::Reset);
                    }
                    if after_seq == 0 || reset {
                        let tail = if initial_tail_limit == 0 {
                            100
                        } else {
                            initial_tail_limit.min(500)
                        };
                        start = messages.len().saturating_sub(tail as usize);
                    }
                    for message in &messages[start..] {
                        sub_inner.push_snapshot(Event::Message(message.clone()));
                    }
                    if let Some(draft) = &inner.draft
                        && draft.active
                    {
                        sub_inner.push_snapshot(Event::Draft(draft.clone()));
                    }
                    for request in inner.pending.clone() {
                        sub_inner.push_snapshot(Event::Request(request));
                    }
                } else if let Some(draft) = &inner.draft {
                    // notify 快照同样剥离草稿正文（push 路径会过滤，但快照要一致）
                    if draft.active {
                        sub_inner.push_snapshot(Event::Draft(StreamingDraft {
                            active: draft.active,
                            status: draft.status.clone(),
                            ..Default::default()
                        }));
                    }
                }
            }
        }
        Subscription {
            snapshot_user_seq,
            inner: sub_inner,
        }
    }

    /// 关闭会话（终态，幂等）：广播待决请求的 resolved 副本与 Closed，
    /// 各订阅队列排空后通道关闭。关闭后追加消息返回 None。
    pub fn close(&self, reason: &str, _now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return;
        }
        inner.closed = true;
        inner.config.is_running = false;
        inner.config.turn_started_unix_ms = 0;
        inner.turn_started_ms = 0;
        inner.draft_dirty = false;
        let pending = std::mem::take(&mut inner.pending);
        for mut req in pending {
            req.resolved = true;
            emit_locked(&mut inner, Event::Request(req));
        }
        emit_locked(
            &mut inner,
            Event::Closed(crate::frames::SessionClosed {
                reason: reason.to_owned(),
            }),
        );
        for sub in &inner.subscribers {
            sub.close();
        }
        inner.subscribers.clear();
        persist_locked(&inner);
    }
}

fn session_page(
    messages: &[Message],
    after_seq: u64,
    before_seq: u64,
    limit: u32,
) -> (Vec<Message>, bool, u64) {
    let limit = normalize_session_limit(limit) as usize;
    let n = messages.len();
    if n == 0 {
        return (Vec::new(), false, 0);
    }
    let latest = messages[n - 1].seq;
    if before_seq > 0 {
        let end = after_index(messages, before_seq.saturating_sub(1));
        let start_bound = after_index(messages, after_seq);
        if end <= start_bound {
            return (Vec::new(), false, latest);
        }
        let start = if end - start_bound > limit {
            end - limit
        } else {
            start_bound
        };
        return (messages[start..end].to_vec(), start > start_bound, latest);
    }
    if after_seq > 0 {
        let start = after_index(messages, after_seq);
        if start >= n {
            return (Vec::new(), false, latest);
        }
        let end = (start + limit).min(n);
        return (messages[start..end].to_vec(), end < n, latest);
    }
    let start = n.saturating_sub(limit);
    (messages[start..n].to_vec(), start > 0, latest)
}

/// 历史分页语义（对照 history.paginateMessagesBefore）：limit 0→100、>500→500；
/// before 非零或双零时取尾页（before 优先，after 被忽略），否则正向增量。
/// 返回（页（严格升序）、has_more）。
pub fn paginate_messages_before(
    messages: &[Message],
    after_seq: u64,
    before_seq: u64,
    limit: u32,
) -> (Vec<Message>, bool) {
    let limit = if limit == 0 {
        100
    } else if limit > 500 {
        500
    } else {
        limit
    } as usize;
    if before_seq != 0 || after_seq == 0 {
        let end = if before_seq != 0 {
            messages.partition_point(|m| m.seq < before_seq)
        } else {
            messages.len()
        };
        let start = end.saturating_sub(limit);
        return (messages[start..end].to_vec(), start > 0);
    }
    let start = after_index(messages, after_seq);
    let end = (start + limit).min(messages.len());
    (messages[start..end].to_vec(), end < messages.len())
}

/// GetMessages 的 reset 判定：请求游标已越过最新 seq 且返回空页。
pub fn page_is_reset(after_seq: u64, page: &[Message], latest_seq: u64) -> bool {
    after_seq > 0 && page.is_empty() && latest_seq < after_seq
}

/// 判断帧上的 event_seq 相对本端最后所见是否不连续（含旧代回滚）。
pub fn event_seq_gap(last_seen_event_seq: u64, frame: &Frame) -> bool {
    match &frame.body {
        Some(FrameBody::Event(event)) => event.event_seq != last_seen_event_seq.saturating_add(1),
        _ => false,
    }
}

/// 合并工具调用更新：更新中为空的 name/input_json 与未指定状态保留旧值。
pub fn merge_tool_call(existing: &ToolCallPart, update: &ToolCallPart) -> ToolCallPart {
    let mut merged = update.clone();
    if merged.call_id.is_empty() {
        merged.call_id = existing.call_id.clone();
    }
    if merged.name.is_empty() {
        merged.name = existing.name.clone();
    }
    if merged.input_json.is_empty() {
        merged.input_json = existing.input_json.clone();
    }
    if merged.status == crate::frames::ToolCallStatus::Unspecified {
        merged.status = existing.status;
    }
    merged
}

/// 从助手消息提取单行纯文本预览（基线 MessageReplyPreview 语义，无正则实现）。
/// 非助手消息返回空串；max_runes<=0 按 180 计。
pub fn message_reply_preview(message: &Message, max_runes: usize) -> String {
    if message.role != Role::Assistant {
        return String::new();
    }
    let limit = if max_runes == 0 { 180 } else { max_runes };
    let mut raw_parts: Vec<String> = Vec::new();
    for part in &message.parts {
        if let Part::Text(text) = part {
            let trimmed = text.text.trim();
            if !trimmed.is_empty() {
                raw_parts.push(trimmed.to_owned());
            }
        }
    }
    if raw_parts.is_empty() {
        return String::new();
    }
    let joined = raw_parts.join("\n");
    let without_fences = strip_code_fences(&joined);
    let without_links = replace_markdown_links(&without_fences);
    let without_inline = strip_inline_code(&without_links);
    let mut cleaned = String::new();
    for line in without_inline.lines() {
        cleaned.push_str(&strip_line_prefixes(line));
        cleaned.push('\n');
    }
    let emphasis_removed = cleaned
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "");
    let collapsed = emphasis_removed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed = collapsed.trim();
    if collapsed.is_empty() {
        return String::new();
    }
    let runes: Vec<char> = collapsed.chars().collect();
    if runes.len() <= limit {
        return collapsed.to_owned();
    }
    if limit <= 1 {
        return "…".to_owned();
    }
    let head: String = runes[..limit - 1].iter().collect();
    format!("{}…", head.trim_end())
}

fn strip_code_fences(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let is_fence = trimmed.starts_with("```")
            && trimmed[3..]
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '+' || c == '-');
        if is_fence {
            out.push(' ');
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn replace_markdown_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '!' || chars[i] == '[' {
            let start = if chars[i] == '!' { i + 1 } else { i };
            let close = if start < chars.len() && chars[start] == '[' {
                (start + 1..chars.len()).find(|&j| chars[j] == ']')
            } else {
                None
            };
            let end = match close {
                Some(close_pos) if close_pos + 1 < chars.len() && chars[close_pos + 1] == '(' => {
                    (close_pos + 2..chars.len()).find(|&j| chars[j] == ')')
                }
                _ => None,
            };
            if let (Some(close_pos), Some(end_pos)) = (close, end) {
                for c in &chars[start + 1..close_pos] {
                    out.push(*c);
                }
                i = end_pos + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn strip_inline_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_code = false;
    for c in text.chars() {
        if c == '`' {
            in_code = !in_code;
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_line_prefixes(line: &str) -> String {
    let mut rest = line;
    // 至多 3 个前导空格后判断行首标记（基线正则语义近似）。
    let mut spaces = 0usize;
    for c in rest.chars() {
        if c == ' ' && spaces < 3 {
            spaces += 1;
        } else {
            break;
        }
    }
    if spaces > 0 {
        rest = &rest[spaces..];
    }
    // heading: #{1,6} 后跟空白
    if let Some(stripped) = rest.strip_prefix('#') {
        let hashes = 1 + stripped.chars().take_while(|c| *c == '#').count();
        if hashes <= 6 {
            let after = &rest[hashes..];
            if after.starts_with(|c: char| c.is_whitespace()) {
                rest = after.trim_start();
                return rest.to_owned();
            }
        }
    }
    // quote: > 后可选一个空格
    if let Some(after) = rest.strip_prefix('>') {
        let after = after.strip_prefix(' ').unwrap_or(after);
        return after.to_owned();
    }
    // list: -/*/+ 或 数字. 后跟空白
    let bytes = rest.as_bytes();
    if !bytes.is_empty()
        && (bytes[0] == b'-' || bytes[0] == b'*' || bytes[0] == b'+')
        && bytes.len() > 1
        && (bytes[1] as char).is_whitespace()
    {
        return rest[1..].trim_start().to_owned();
    }
    let digit_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digit_len > 0 && rest[digit_len..].starts_with(". ") {
        return rest[digit_len + 2..].to_owned();
    }
    rest.to_owned()
}

/// 每 (对端, 会话) 的事件/草稿盖戳状态；跨重订阅保留，event_seq 不回退。
#[derive(Clone, Debug, Default)]
pub struct PeerSessionSequencer {
    event_seq: u64,
    draft_rev: u64,
    turn_id: String,
}

impl PeerSessionSequencer {
    /// 新建盖戳状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从既有状态续接（重订阅时由端点保留同一 sequencer，而非从零开始）。
    pub fn with_state(event_seq: u64, turn_id: &str, draft_rev: u64) -> Self {
        Self {
            event_seq,
            draft_rev,
            turn_id: turn_id.to_owned(),
        }
    }

    /// 当前已分配的最大 event_seq。
    pub fn event_seq(&self) -> u64 {
        self.event_seq
    }

    /// 为事件盖 event_seq 并推进轮次状态：用户消息以其消息 seq 开启新轮
    /// 并清零草稿版本；reset 事件清空轮次。
    pub fn apply_event(&mut self, event: &mut SessionEvent) {
        self.event_seq += 1;
        event.event_seq = self.event_seq;
        match &event.kind {
            Some(SessionEventKind::Message(message)) if message.role == Role::User => {
                self.turn_id = message.seq.to_string();
                self.draft_rev = 0;
            }
            Some(SessionEventKind::Reset(_)) => {
                self.turn_id.clear();
                self.draft_rev = 0;
            }
            _ => {}
        }
    }

    /// 为草稿盖 turn_id + 单调递增 revision。无打开轮次时以
    /// `(event_seq+1)` 作为临时轮次（基线语义），提交后真实 seq 会接替。
    pub fn stamp_draft(&mut self, draft: &mut StreamingDraft) {
        if self.turn_id.is_empty() {
            self.turn_id = (self.event_seq + 1).to_string();
            self.draft_rev = 0;
        }
        self.draft_rev = self.draft_rev.saturating_add(1);
        draft.revision = self.draft_rev;
        draft.turn_id = self.turn_id.clone();
    }

    /// 在用户输入触发思考草稿前先开轮（若轮次为空），避免草稿挂旧轮被丢弃。
    pub fn begin_turn(&mut self) {
        if self.turn_id.is_empty() {
            self.turn_id = (self.event_seq + 1).to_string();
            self.draft_rev = 0;
        }
    }

    /// 把现行用户消息 seq 提升为当前轮次（重订阅时跳过用户消息回放的补救）。
    pub fn advance_turn_seq(&mut self, seq: u64) {
        if seq == 0 {
            return;
        }
        let current: u64 = self.turn_id.parse().unwrap_or(0);
        if seq > current {
            self.turn_id = seq.to_string();
            self.draft_rev = 0;
        }
    }

    /// 构建载有草稿的 V2 事件帧（盖戳后递增 event_seq）。
    ///
    /// # Errors
    /// 不会失败（草稿在盖戳后必然完整）；保留 Result 与测试端点签名一致。
    pub fn draft_frame(
        &mut self,
        session_id: &str,
        mut draft: StreamingDraft,
    ) -> Result<Frame, CodecError> {
        self.stamp_draft(&mut draft);
        self.event_frame(SessionEvent {
            session_id: session_id.to_owned(),
            event_seq: 0,
            kind: Some(SessionEventKind::Draft(draft)),
        })
    }

    /// 构建 V2 事件帧：先盖 event_seq（消耗序号），再校验身份字段。
    /// Message 缺 conversation_id 时返回错误，调用方必须丢弃该帧
    /// （基线行为：序号已消耗、事件被拒绝）。
    ///
    /// # Errors
    /// Message 缺 conversation_id 时返回 [`CodecError::ConversationIdMissing`]。
    pub fn event_frame(&mut self, mut event: SessionEvent) -> Result<Frame, CodecError> {
        self.apply_event(&mut event);
        if let Some(SessionEventKind::Message(message)) = &event.kind
            && message.conversation_id.is_empty()
        {
            return Err(CodecError::ConversationIdMissing);
        }
        Ok(Frame {
            version: crate::frames::ProtocolVersion::V3,
            id: 0,
            reply_to: 0,
            body: Some(FrameBody::Event(event)),
        })
    }
}

#[derive(Clone, Default, PartialEq)]
struct DraftSnapshot {
    active: bool,
    text: String,
    thinking: String,
    status: String,
}

/// 远端聊天订阅的草稿协调状态（移植基线 liveStreamState）：
/// 只接受结构化草稿信号，提交后清草稿、抑制迟到同文草稿，
/// 交互斜杠命令不产生思考草稿，中间工具步不提前清草稿。
pub struct LiveStreamState {
    want_draft: bool,
    tool: String,
    model: String,
    committed_tail: String,
    last_draft: DraftSnapshot,
}

impl LiveStreamState {
    /// 新建：`want_draft` 为是否订阅结构化消息流；`tool` 为工具名兜底模型名。
    pub fn new(want_draft: bool, tool: &str) -> Self {
        Self {
            want_draft,
            tool: tool.to_owned(),
            model: String::new(),
            committed_tail: String::new(),
            last_draft: DraftSnapshot::default(),
        }
    }

    fn active_model(&self) -> String {
        if self.model.is_empty() {
            self.tool.clone()
        } else {
            self.model.clone()
        }
    }

    /// 用户提交新 prompt 时产生空的思考草稿（斜杠 UI 命令跳过）。
    /// 返回 Some 表示应发出该草稿。
    pub fn begin_prompt(&mut self, prompt: &str, tool: &str) -> Option<StreamingDraft> {
        if is_interactive_slash_command(prompt) {
            return None;
        }
        if !tool.is_empty() {
            self.tool = tool.to_owned();
        }
        self.committed_tail.clear();
        if !self.want_draft {
            return None;
        }
        let next = DraftSnapshot {
            active: true,
            status: "思考中…".to_owned(),
            ..Default::default()
        };
        if self.last_draft == next {
            return None;
        }
        self.last_draft = next;
        Some(StreamingDraft {
            active: true,
            status: "思考中…".to_owned(),
            model: self.active_model(),
            ..Default::default()
        })
    }

    /// 原生结构化草稿到达时去重/抑制后输出应发出的草稿。
    pub fn on_agent_draft(&mut self, draft: &StreamingDraft) -> Option<StreamingDraft> {
        if !self.want_draft {
            return None;
        }
        if !draft.model.is_empty() {
            self.model = draft.model.clone();
        }
        let mut next = DraftSnapshot {
            active: draft.active,
            text: draft.text.clone(),
            thinking: draft.thinking.clone(),
            status: draft.status.clone(),
        };
        if !next.active {
            next = DraftSnapshot::default();
        }
        if next.active
            && !next.text.is_empty()
            && !self.committed_tail.is_empty()
            && collapse_space(&self.committed_tail) == collapse_space(&next.text)
        {
            return None;
        }
        if next == self.last_draft {
            return None;
        }
        self.last_draft = next.clone();
        Some(StreamingDraft {
            active: next.active,
            text: next.text,
            thinking: next.thinking,
            status: next.status,
            model: self.active_model(),
            ..Default::default()
        })
    }

    /// 结构化消息提交后更新已提交尾巴；终态文本/提问工具调用才清草稿，
    /// 中间工具步保持草稿活跃。
    pub fn on_committed_message(&mut self, message: &Message) -> Option<StreamingDraft> {
        if !message.model.is_empty() {
            self.model = message.model.clone();
        }
        if message.role == Role::User {
            self.committed_tail.clear();
            return None;
        }
        if message.role == Role::Assistant {
            let txt = extract_message_plain_text(message);
            let has_tool = has_non_question_tool_call(message);
            let has_question = has_interactive_question_tool_call(message);
            if !txt.is_empty() && !has_tool {
                self.committed_tail = txt.clone();
            }
            let concludes = has_question || (!txt.is_empty() && !has_tool);
            if concludes
                && (self.last_draft.active
                    || !self.last_draft.text.is_empty()
                    || !self.last_draft.thinking.is_empty())
            {
                self.last_draft = DraftSnapshot::default();
                if self.want_draft {
                    return Some(StreamingDraft {
                        active: false,
                        model: self.active_model(),
                        ..Default::default()
                    });
                }
            }
        }
        None
    }
}

fn collapse_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_message_plain_text(message: &Message) -> String {
    let mut out: Vec<String> = Vec::new();
    for part in &message.parts {
        if let Part::Text(text) = part {
            let trimmed = text.text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    out.join("\n\n")
}

fn tool_call_name(part: &Part) -> Option<String> {
    match part {
        Part::ToolCall(call) => Some(call.name.trim().to_ascii_lowercase()),
        _ => None,
    }
}

fn has_interactive_question_tool_call(message: &Message) -> bool {
    message.parts.iter().any(|part| match tool_call_name(part) {
        Some(name) => {
            name == "ask_user_question" || name == "askuserquestion" || name == "ask_question"
        }
        None => false,
    })
}

fn has_non_question_tool_call(message: &Message) -> bool {
    message.parts.iter().any(|part| match tool_call_name(part) {
        Some(name) => {
            !(name == "ask_user_question" || name == "askuserquestion" || name == "ask_question")
        }
        None => false,
    })
}

/// 交互式 UI 斜杠命令（/model、/thinking 等）不开启助手草稿。
pub fn is_interactive_slash_command(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    let first = trimmed.split_whitespace().next().unwrap_or_default();
    matches!(
        first,
        "/model"
            | "/models"
            | "/thinking"
            | "/settings"
            | "/config"
            | "/theme"
            | "/resume"
            | "/session"
            | "/sessions"
            | "/tree"
            | "/login"
            | "/logout"
            | "/permissions"
            | "/approvals"
            | "/mcp"
            | "/skills"
            | "/agents"
            | "/help"
            | "/clear"
            | "/compact"
            | "/btw"
            | "/status"
            | "/cost"
            | "/fork"
            | "/quit"
            | "/exit"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
        s.seed_messages(vec![Message::default(); SESSION_MESSAGE_COUNT_LIMIT], 0);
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
        assert_eq!(s.latest_seq(), SESSION_MESSAGE_COUNT_LIMIT as u64);
        assert!(matches!(
            queue_snapshot(&sub.inner).last(),
            Some(Event::Reset)
        ));
    }
}
