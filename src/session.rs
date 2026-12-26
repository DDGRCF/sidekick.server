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

mod messages;
pub use messages::{event_seq_gap, merge_tool_call, page_is_reset, paginate_messages_before};
mod preview;
pub use preview::message_reply_preview;
mod stream;
pub use stream::{LiveStreamState, PeerSessionSequencer, is_interactive_slash_command};
pub mod compact;
mod compaction;
mod requests;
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

/// 上下文占用百分比；上限未知返回 -1。
pub fn compute_context_percent(used: u64, limit: u64) -> i32 {
    if limit == 0 {
        return -1;
    }
    (used as f64 * 100.0 / limit as f64)
        .round()
        .clamp(0.0, 100.0) as i32
}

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
    message.encoded_len().saturating_add(96)
}

/// 单个事件的估算字节（用于订阅队列预算）。
fn event_bytes(event: &Event) -> usize {
    match event {
        Event::Message(message) => message_bytes(message),
        Event::Draft(draft) => draft.encoded_len().saturating_add(64),
        Event::Config(config) => config.encoded_len().saturating_add(32),
        Event::Request(request) => request.encoded_len().saturating_add(32),
        Event::Updated(session) => session.encoded_len().saturating_add(32),
        Event::Closed(closed) => closed.encoded_len().saturating_add(16),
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

mod subscription;
use subscription::{QueuedEvent, SubscriberInner};
pub use subscription::{Subscription, SubscriptionRecv};

// 历史分页接管后仅保留序号，防止重新从 1 开始或将草稿绑定到旧轮次。
struct HistoryCursor {
    latest: u64,
    user: u64,
}

impl Inner {
    // 仅缓存本会话按精确模型编号观察到的容量，绝不跨模型移用用量。
    fn switch_model(&mut self, model: &str) {
        let cfg = &mut self.config;
        if !cfg.model.is_empty() {
            if let Some(usage) = cfg.context_usage.as_ref()
                && usage.max_tokens > 0
                && self.windows.len() < 64
                && cfg.model.len() <= 256
            {
                self.windows.insert(cfg.model.clone(), usage.max_tokens);
            }
            cfg.context_usage = self.windows.get(model).map(|&max_tokens| {
                Box::new(crate::frames::ContextUsage {
                    max_tokens,
                    percent: -1,
                    ..Default::default()
                })
            });
        }
        if matches!(self.tool.as_str(), "pi" | "omp") {
            cfg.quota = None;
        }
        cfg.model = model.into();
        for item in &mut cfg.available_models {
            item.current = item.id == model;
        }
    }
}

struct Inner {
    sid: String,
    tool: String,
    cwd: String,
    instance_id: String,
    conversation_id: String,
    title: String,
    explicit_title: bool,
    state_dir: Option<PathBuf>,
    closed: bool,
    stopping: bool,
    last_activity_ms: i64,
    activity_since_ms: i64,
    turn_started_ms: i64,
    windows: std::collections::HashMap<String, u64>,
    config: SessionConfig,
    draft: Option<StreamingDraft>,
    draft_dirty: bool,
    messages: Vec<Message>,
    message_bytes: usize,
    history_cursor: Option<HistoryCursor>,
    last_reply_preview: String,
    reply_seq: u64,
    settled_runs: u64,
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

fn persist_locked(inner: &Inner) -> Result<(), state::StateError> {
    let Some(dir) = &inner.state_dir else {
        return Ok(());
    };
    let conversation = if inner.conversation_id.is_empty() {
        None
    } else {
        Some(crate::state::Conversation {
            id: inner.conversation_id.clone(),
            provider: inner.tool.clone(),
            resumable: inner.tool != "docklet-ui",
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
    state::save(dir, &record)
}

/// 同一时刻的会话进度，供派工方核对本次执行的回执。
pub struct AgentProgress {
    /// 当前运行或等待状态。
    pub activity: crate::frames::SessionActivity,
    /// 消息尾序号，发送前作为本次派工的下界。
    pub latest: u64,
    /// 最近一次有效回复的序号，不含草稿、进度和工具事件。
    pub reply_seq: u64,
    /// 最近一条消息是否明确报告该轮失败或取消。
    pub turn_error: bool,
    /// 忙转闲次数，用于检测两次轮询之间结束的无正文执行。
    pub settled_runs: u64,
    /// 仅提供有界的回复预览。
    pub preview: String,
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

// 只有通知订阅时无需复制正文和思考缓冲。每类订阅最多构建一次共享事件。
fn broadcast_draft(inner: &mut Inner) {
    let Some(draft) = inner.draft.as_ref() else {
        return;
    };
    inner.subscribers.retain(|sub| sub.is_active());
    let mut full = None;
    let mut notification = None;
    for sub in &inner.subscribers {
        let ev = if sub.notify_only {
            notification.get_or_insert_with(|| {
                QueuedEvent::from(Event::Draft(StreamingDraft {
                    active: draft.active,
                    status: draft.status.clone(),
                    ..Default::default()
                }))
            })
        } else {
            full.get_or_insert_with(|| QueuedEvent::from(Event::Draft(draft.clone())))
        };
        sub.enqueue(ev.clone(), false);
    }
}

fn flush_pending_draft_locked(inner: &mut Inner) {
    if !inner.draft_dirty {
        return;
    }
    inner.draft_dirty = false;
    broadcast_draft(inner);
}

// 超限后保留原序号游标，释放正文，通知订阅者改走历史分页。
fn user_seq(inner: &Inner) -> u64 {
    inner.history_cursor.as_ref().map_or_else(
        || {
            inner
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map_or(0, |m| m.seq)
        },
        |cursor| cursor.user,
    )
}

fn require_history(inner: &mut Inner) {
    if inner.history_cursor.is_some() {
        return;
    }
    inner.history_cursor = Some(HistoryCursor {
        latest: inner.messages.last().map_or(0, |m| m.seq),
        user: user_seq(inner),
    });
    inner.messages = Vec::new();
    inner.message_bytes = 0;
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
) -> Option<&Message> {
    let bytes = inner
        .message_bytes
        .saturating_sub(message_bytes(&inner.messages[index]))
        .saturating_add(message_bytes(&updated));
    if bytes > SESSION_MESSAGE_BYTES_BUDGET {
        return None;
    }
    inner.messages[index] = updated;
    inner.message_bytes = bytes;
    inner.last_activity_ms = now_ms;
    flush_pending_draft_locked(inner);
    publish_message(inner, index);
    Some(&inner.messages[index])
}

fn first_request(inner: &mut Inner, message: &Message) {
    if message.role != Role::User
        || inner.explicit_title
        || inner.title != default_title(&inner.tool, &inner.cwd)
    {
        return;
    }
    for part in &message.parts {
        if let Part::Text(text) = part {
            let title = crate::history::request_title(&text.text);
            if !title.is_empty() {
                inner.title = title;
                return;
            }
        }
    }
}

// 历史拥有原始正文。仅在有正文订阅时额外生成一份共享事件。
fn publish_message(inner: &mut Inner, index: usize) {
    if inner
        .subscribers
        .iter()
        .any(|sub| !sub.notify_only && sub.is_active())
    {
        emit_locked(inner, Event::Message(inner.messages[index].clone()));
    }
}

fn append_locked<'a>(
    inner: &'a mut Inner,
    role: Role,
    id: &str,
    model: &str,
    parts: Vec<Part>,
    now_ms: i64,
    include_preview: bool,
) -> Option<&'a Message> {
    if inner.history_cursor.is_some() || parts.is_empty() {
        return None;
    }
    inner.last_activity_ms = now_ms;
    let seq = inner.messages.last().map_or(1, |m| m.seq + 1);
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
    first_request(inner, &message);
    if include_preview {
        let preview = message_reply_preview(&message, 180);
        if !preview.is_empty() {
            inner.reply_seq = seq;
            inner.last_reply_preview = preview;
        }
    }
    inner.message_bytes = inner.message_bytes.saturating_add(bytes);
    let index = inner.messages.len();
    inner.messages.push(message);
    flush_pending_draft_locked(inner);
    publish_message(inner, index);
    inner.messages.last()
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
        let title = if spec.title.trim().is_empty() {
            default_title(&spec.tool, &spec.cwd)
        } else {
            spec.title.clone()
        };
        let config = SessionConfig {
            session_id: spec.sid.clone(),
            runtime_mode: spec.runtime_mode,
            // 驱动确认原生能力后再开放切换。
            supported_runtime_modes: Vec::new(),
            supports_steer: matches!(spec.tool.as_str(), "codex" | "pi" | "omp"),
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
                explicit_title: !spec.title.trim().is_empty(),
                state_dir: spec.state_dir,
                closed: false,
                stopping: false,
                last_activity_ms: now_ms,
                activity_since_ms: now_ms,
                turn_started_ms: 0,
                windows: Default::default(),
                config,
                draft: None,
                draft_dirty: false,
                messages: Vec::new(),
                message_bytes: 0,
                history_cursor: None,
                last_reply_preview: String::new(),
                reply_seq: 0,
                settled_runs: 0,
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
        lock(&self.inner).history_cursor.is_some()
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

    /// 多供应商快照整份替换，不继承旧套餐。与模型切换共用锁，拒绝迟到的请求。
    pub(crate) fn replace_model_quota(&self, model: &str, quota: Option<crate::frames::QuotaInfo>) {
        let mut inner = lock(&self.inner);
        if inner.closed
            || inner.config.model != model
            || inner.config.quota.as_deref() == quota.as_ref()
        {
            return;
        }
        inner.config.quota = quota.map(Box::new);
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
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

    pub(crate) fn agent_progress(&self, conversation: &str) -> Option<AgentProgress> {
        let inner = lock(&self.inner);
        if inner.closed || inner.conversation_id != conversation || inner.history_cursor.is_some() {
            return None;
        }
        Some(AgentProgress {
            activity: activity_locked(&inner).0,
            latest: inner.messages.last().map_or(0, |m| m.seq),
            reply_seq: inner.reply_seq,
            settled_runs:inner.settled_runs,
            turn_error:inner.messages.last().is_some_and(|m|m.parts.iter().any(|p|matches!(p,crate::frames::Part::SystemEvent(ev) if matches!(ev.kind.as_str(),"turn_error"|"turn_aborted")))),
            preview: inner.last_reply_preview.clone(),
        })
    }

    /// 最新消息 seq（无消息时 0）。
    pub fn latest_seq(&self) -> u64 {
        let inner = lock(&self.inner);
        inner.history_cursor.as_ref().map_or_else(
            || inner.messages.last().map_or(0, |m| m.seq),
            |cursor| cursor.latest,
        )
    }

    /// 最新用户消息 seq（草稿轮次戳用；无时 0）。
    pub fn latest_user_seq(&self) -> u64 {
        user_seq(&lock(&self.inner))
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

    // 模型目录读取期间可能已有原生更新，必须在同一把锁内复核。
    pub(crate) fn seed_window(&self, model: &str, window: u64) {
        let mut inner = lock(&self.inner);
        if inner.closed
            || inner.config.model != model
            || inner
                .config
                .context_usage
                .as_ref()
                .is_some_and(|u| u.max_tokens > 0 || window == 0)
        {
            return;
        }
        let usage = inner.config.context_usage.get_or_insert_with(Box::default);
        usage.max_tokens = window;
        usage.percent = if usage.used_tokens == 0 {
            -1
        } else {
            compute_context_percent(usage.used_tokens, window)
        };
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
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
            usage.percent = compute_context_percent(usage.used_tokens, usage.max_tokens);
        }
        // ACP 的窗口和计数可能来自不同通知，尤其是恢复后迟到的零占位。
        if matches!(
            inner.tool.as_str(),
            "opencode" | "devin" | "grok" | "antigravity"
        ) && usage.used_tokens == 0
            && let Some(current) = inner.config.context_usage.as_ref()
            && current.used_tokens > 0
        {
            let size = usage.max_tokens;
            usage.clone_from(current);
            if size > 0 {
                usage.max_tokens = size;
                usage.percent = compute_context_percent(usage.used_tokens, size);
            }
        }
        if usage.max_tokens == 0
            && matches!(
                inner.tool.as_str(),
                "codex" | "opencode" | "devin" | "grok" | "antigravity"
            )
            && let Some(current) = inner.config.context_usage.as_ref()
        {
            usage.max_tokens = current.max_tokens;
            usage.percent = compute_context_percent(usage.used_tokens, usage.max_tokens);
        }
        if inner.config.context_usage.as_ref() == Some(&usage) {
            return;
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
        let before = inner.config.clone();
        if !options.model.is_empty() && before.model != options.model {
            inner.switch_model(&options.model);
            if let Some(mut usage) = options.context_usage {
                if usage.max_tokens == 0
                    && let Some(known) = &inner.config.context_usage
                {
                    usage.max_tokens = known.max_tokens;
                    usage.percent = compute_context_percent(usage.used_tokens, usage.max_tokens);
                }
                inner.config.context_usage = Some(usage);
            }
            if !before.model.is_empty() {
                inner.config.available_thinking_levels.clear();
                inner.config.thinking_level.clear();
            }
        }
        let cfg = &mut inner.config;
        cfg.supports_steer |= options.supports_steer;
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
            if model.current && !cfg.available_thinking_levels.is_empty() {
                model.reasoning = true;
            }
        }
        if *cfg != before {
            let snapshot = cfg.clone();
            emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
        }
    }

    // CLI 的补充目录不能覆盖 ACP 原生选项，也不能把列表第一项当作当前模型。
    pub(crate) fn fill_missing_models(&self, mut models: Vec<crate::frames::ModelOption>) {
        let mut inner = lock(&self.inner);
        if inner.closed || !inner.config.available_models.is_empty() || models.is_empty() {
            return;
        }
        // 旧式 set_model 使用带档位的完整 ID。只允许精确匹配当前模型与档位。
        if !inner.config.model.is_empty()
            && !inner.config.thinking_level.is_empty()
            && !models.iter().any(|m| m.id == inner.config.model)
            && let Some(selected) = models.iter().find(|m| {
                m.current
                    && m.id == format!("{}-{}", inner.config.model, inner.config.thinking_level)
            })
        {
            inner.config.model.clone_from(&selected.id);
        }
        for model in &mut models {
            model.current = model.id == inner.config.model;
            model.reasoning = model.current && !inner.config.available_thinking_levels.is_empty();
        }
        inner.config.available_models = models;
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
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
    pub(crate) fn configure(&self, model: &str, thinking: &str, now_ms: i64) -> SessionConfig {
        let mut inner = lock(&self.inner);
        if !model.is_empty() && inner.config.model != model {
            inner.switch_model(model);
            let cfg = &mut inner.config;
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
        }
        let cfg = &mut inner.config;
        if !thinking.is_empty() {
            cfg.thinking_level = thinking.to_owned();
        }
        let snapshot = cfg.clone();
        inner.last_activity_ms = now_ms;
        emit_locked(&mut inner, Event::Config(Box::new(snapshot.clone())));
        snapshot
    }

    /// 仅发布原生进程确认的权限，保留并发收到的用量、模型和活动状态。
    pub(crate) fn publish_access(&self, mode: RuntimeMode, modes: &[RuntimeMode]) {
        let mut inner = lock(&self.inner);
        if inner.closed
            || (inner.config.runtime_mode == mode && inner.config.supported_runtime_modes == modes)
        {
            return;
        }
        inner.config.runtime_mode = mode;
        inner.config.supported_runtime_modes = modes.to_vec();
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
    }

    /// 整体替换配置并向订阅者广播 Config 事件。
    pub fn update_config(&self, mut config: SessionConfig, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if matches!(inner.tool.as_str(), "pi" | "omp") && inner.config.model != config.model {
            config.quota = None;
        }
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
        // 进程可能在管道写入和状态更新之间退出，关闭后不再接受迟到的运行状态。
        if inner.closed {
            return;
        }
        inner.last_activity_ms = now_ms;
        let changed = !model.is_empty() && model != inner.config.model;
        if changed {
            inner.switch_model(model);
        }
        if inner.config.is_running == running {
            if changed {
                let snapshot = inner.config.clone();
                emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
            }
            return;
        }
        inner.activity_since_ms = now_ms;
        if !running {
            inner.settled_runs = inner.settled_runs.saturating_add(1);
        }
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
            if inner.history_cursor.is_some() {
                emit_locked(&mut inner, Event::Reset);
            }
            let updated = proto_session_locked(&inner);
            emit_locked(&mut inner, Event::Updated(Box::new(updated)));
        }
        let snapshot = inner.config.clone();
        emit_locked(&mut inner, Event::Config(Box::new(snapshot)));
    }

    /// 驱动握手完成后才接入磁盘，立即保存握手阶段已经确认的会话编号。
    pub(crate) fn bind_storage(&self, dir: PathBuf) -> Result<(), state::StateError> {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return Err(state::StateError::Invalid("session already closed"));
        }
        inner.state_dir = Some(dir);
        if let Err(error) = persist_locked(&inner) {
            inner.state_dir = None;
            return Err(error);
        }
        Ok(())
    }

    /// 只采纳本会话的原生标题，保留用户在启动时指定的名称。
    pub(crate) fn set_native_title(&self, name: &str) {
        let name = crate::history::preview(name);
        let mut inner = lock(&self.inner);
        if inner.closed || inner.explicit_title || name.is_empty() || name == inner.title {
            return;
        }
        inner.title = name;
        // 只改当前绑定的标题，保留已保存的分支来源等字段。
        if let Some(dir) = &inner.state_dir
            && let Some(mut record) = state::read(dir, &inner.sid)
            && record
                .conversation
                .as_ref()
                .is_some_and(|c| c.id == inner.conversation_id)
        {
            record.title.clone_from(&inner.title);
            if state::save(dir, &record).is_err() {
                eprintln!("[session] could not persist native title");
            }
        }
        let updated = proto_session_locked(&inner);
        emit_locked(&mut inner, Event::Updated(Box::new(updated)));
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
        if !inner.conversation_id.is_empty() {
            if !inner.explicit_title {
                inner.title = default_title(&inner.tool, &inner.cwd);
            }
            inner.last_reply_preview.clear();
            inner.reply_seq = 0;
        }
        inner.conversation_id = conversation_id.to_owned();
        if persist_locked(&inner).is_err() {
            eprintln!("[session] could not persist session binding");
        }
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
                // ACP 只有在途 prompt 可以恢复草稿。空闲快照不能在 Config
                // 之后再发旧的 active=true，普通订阅和通知订阅使用同一条件。
                let draft = inner.draft.as_ref().filter(|d| {
                    d.active
                        && (inner.config.is_running
                            || !matches!(
                                inner.tool.as_str(),
                                "antigravity" | "agy" | "opencode" | "devin" | "grok"
                            ))
                });
                if !notify_only {
                    let messages = &inner.messages;
                    snapshot_user_seq = user_seq(&inner);
                    let mut start = after_index(messages, after_seq);
                    let reset = inner.history_cursor.is_some()
                        || after_seq > 0
                            && (after_seq > messages.last().map_or(0, |m| m.seq)
                                || messages
                                    .first()
                                    .is_some_and(|m| m.seq > after_seq.saturating_add(1))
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
                    if let Some(draft) = draft {
                        sub_inner.push_snapshot(Event::Draft(draft.clone()));
                    }
                    for request in inner.pending.clone() {
                        sub_inner.push_snapshot(Event::Request(request));
                    }
                } else if let Some(draft) = draft {
                    sub_inner.push_snapshot(Event::Draft(StreamingDraft {
                        active: true,
                        status: draft.status.clone(),
                        ..Default::default()
                    }));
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
        if persist_locked(&inner).is_err() {
            eprintln!("[session] could not persist session binding");
        }
    }
}

#[test]
fn switching_back_restores_only_this_models_window() -> Result<(), &'static str> {
    let s = SingleSession::new(SessionSpec::default(), 0);
    s.configure("supported", "", 0);
    s.update_context(
        Box::new(crate::frames::ContextUsage {
            used_tokens: 100,
            max_tokens: 1000,
            percent: 10,
            ..Default::default()
        }),
        false,
    );
    assert!(s.configure("unknown", "", 1).context_usage.is_none());
    let usage = s
        .configure("supported", "", 2)
        .context_usage
        .ok_or("capacity lost")?;
    assert_eq!(
        (usage.max_tokens, usage.used_tokens, usage.percent),
        (1000, 0, -1)
    );
    Ok(())
}

#[test]
fn switching_provider_discards_previous_quota() {
    for tool in ["omp", "pi"] {
        let session = SingleSession::new(
            SessionSpec {
                tool: tool.into(),
                ..Default::default()
            },
            1,
        );
        session.configure("anthropic/a", "", 2);
        session.set_quota(crate::frames::QuotaInfo {
            plan: "max".into(),
            updated_unix_ms: 3,
            ..Default::default()
        });
        assert!(
            session.configure("openai-codex/b", "", 4).quota.is_none(),
            "{tool} kept the old plan"
        );
        session.replace_model_quota("anthropic/a", Some(crate::frames::QuotaInfo::default()));
        assert!(session.config().quota.is_none());
    }
}
