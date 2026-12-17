//! `bridge/remote.go` 里不依赖存储与网络的逻辑：
//! 帧处理超时表、FNV-1a 摘要、订阅计划、聊天身份能力与会话事件序号盖章。

use std::collections::BTreeMap;
use std::time::Duration;

use crate::frames::{
    FrameBody, Message, Role, SessionEvent, SessionEventKind, Stream, StreamingDraft,
};

/// 要求对端在 Hello 中声明的聊天身份能力名。
pub const CHAT_IDENTITY_CAP: &str = crate::session::CHAT_IDENTITY_CAPABILITY;
/// 等待 Hello 就绪的最长时间（毫秒）。
pub const PEER_HELLO_WAIT_MS: u64 = 2000;
/// 等待旧订阅退出的最长时间（毫秒）。
pub const SUBSCRIBE_STOP_WAIT_MS: u64 = 2000;

/// 按帧类型决定处理超时（`Duration::ZERO` 表示不设超时，如 Subscribe）。
pub fn frame_timeout(body: Option<&FrameBody>) -> Duration {
    match body {
        None => Duration::ZERO,
        Some(FrameBody::Subscribe(_)) => Duration::ZERO,
        Some(
            FrameBody::AgentMaintenance(_)
            | FrameBody::StartSession(_)
            | FrameBody::HandoverSession(_)
            | FrameBody::CompactSession(_)
            | FrameBody::BtwQuery(_),
        ) => Duration::from_secs(120),
        Some(
            FrameBody::StopSession(_)
            | FrameBody::InterruptTurn(_)
            | FrameBody::SetSessionConfig(_)
            | FrameBody::GetSessionConfig(_)
            | FrameBody::GetAgentDefault(_)
            | FrameBody::SetAgentDefault(_)
            | FrameBody::ClearAgentDefault(_)
            | FrameBody::RespondRuntimeRequest(_)
            | FrameBody::Keys(_)
            | FrameBody::Presence(_)
            | FrameBody::Unsubscribe(_)
            | FrameBody::BrowseHostDirs(_)
            | FrameBody::AddWorkspace(_),
        ) => Duration::from_secs(15),
        Some(_) => Duration::from_secs(30),
    }
}

/// FNV-1a 64 位摘要（终端的帧间隔节流键用）。
pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 订阅请求的展开结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubscribePlan {
    /// 是否需要屏幕快照流。
    pub want_screen: bool,
    /// 是否需要消息流。
    pub want_messages: bool,
    /// 是否需要通知流。
    pub want_notify: bool,
    /// 是否需要原始 PTY 流。
    pub want_pty: bool,
    /// 仅后台通知模式（只要 notify，不要内容流）。
    pub notify_only: bool,
}

/// 展开 `SubscribeRequest.streams`（内容流优先：同时请求时按内容流处理）。
pub fn plan_subscribe(streams: &[Stream]) -> SubscribePlan {
    let mut plan = SubscribePlan::default();
    for stream in streams {
        match stream {
            Stream::Screen => plan.want_screen = true,
            Stream::Messages => plan.want_messages = true,
            Stream::Notify => plan.want_notify = true,
            Stream::Pty => plan.want_pty = true,
            _ => {}
        }
    }
    plan.notify_only =
        plan.want_notify && !plan.want_messages && !plan.want_screen && !plan.want_pty;
    plan
}

/// 每 `(peer, session)` 的事件序号、草稿修订号与回合 id。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatSeqState {
    /// 已发出的事件序号（单调递增）。
    pub event_seq: u64,
    /// 当前回合的草稿修订号。
    pub draft_rev: u64,
    /// 当前回合 id（字符串形式的用户消息 seq）。
    pub turn_id: String,
    // 临时轮次取自事件号，不能用来比较用户消息序号。
    user_seq: u64,
    conversation_id: String,
}

impl ChatSeqState {
    fn advance_user(&mut self, seq: u64) {
        if seq > self.user_seq {
            self.user_seq = seq;
            self.turn_id = seq.to_string();
            self.draft_rev = 0;
        }
    }

    fn clear_turn(&mut self) {
        self.turn_id.clear();
        self.user_seq = 0;
        self.draft_rev = 0;
    }
}

/// 发送事件前的盖章/拒绝结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventStamp {
    /// 已盖章，可发送。
    Emitted,
    /// 对端未声明聊天身份能力 → 拒绝发送。
    RefusedNoCapability,
    /// 用户消息缺少 conversation_id → 拒绝发送。
    RefusedUnstampedMessage,
}

/// 会话事件序号与草稿修订管理器（对应 `RemoteHandler` 的 `seqState`/`peerHello`）。
#[derive(Default)]
pub struct ChatSeqTracker {
    caps: BTreeMap<String, BTreeMap<String, bool>>,
    states: BTreeMap<(String, String), ChatSeqState>,
}

impl ChatSeqTracker {
    /// 新建空管理器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录某对端 Hello 声明的能力。
    pub fn record_hello(&mut self, peer_id: &str, caps: BTreeMap<String, bool>) {
        self.caps.insert(peer_id.to_owned(), caps);
    }

    /// 对端是否已声明聊天身份能力（未收到 Hello 时为假）。
    pub fn has_chat_identity(&self, peer_id: &str) -> bool {
        self.caps
            .get(peer_id)
            .and_then(|caps| caps.get(CHAT_IDENTITY_CAP))
            .copied()
            .unwrap_or(false)
    }

    /// 清理断开对端的能力与所有会话序号状态。
    pub fn forget_peer(&mut self, peer_id: &str) {
        self.caps.remove(peer_id);
        self.states.retain(|(owner, _), _| owner != peer_id);
    }

    /// 读取某 `(peer, session)` 的序号状态。
    pub fn state(&self, peer_id: &str, session_id: &str) -> Option<&ChatSeqState> {
        self.states
            .get(&(peer_id.to_owned(), session_id.to_owned()))
    }

    /// 推进回合 id（仅当 `seq` 更大时）并重置草稿修订。
    pub fn advance_turn_seq(&mut self, peer_id: &str, session_id: &str, seq: u64) {
        if seq == 0 {
            return;
        }
        let state = self
            .states
            .entry((peer_id.to_owned(), session_id.to_owned()))
            .or_default();
        state.advance_user(seq);
    }

    /// 绑定会话当前对话 id；变化时清空轮次（草稿修订归零），`event_seq` 保持连续。
    pub fn bind_conversation(&mut self, peer_id: &str, session_id: &str, conversation_id: String) {
        let state = self
            .states
            .entry((peer_id.to_owned(), session_id.to_owned()))
            .or_default();
        if state.conversation_id != conversation_id {
            state.clear_turn();
            state.conversation_id = conversation_id;
        }
    }

    /// 为草稿盖上修订号与回合 id（回合未开时用 `event_seq + 1` 占位）。
    pub fn stamp_draft(&mut self, peer_id: &str, session_id: &str, draft: &mut StreamingDraft) {
        let state = self
            .states
            .entry((peer_id.to_owned(), session_id.to_owned()))
            .or_default();
        if state.turn_id.is_empty() {
            state.turn_id = (state.event_seq + 1).to_string();
            state.draft_rev = 0;
        }
        state.draft_rev += 1;
        draft.revision = state.draft_rev;
        draft.turn_id = state.turn_id.clone();
    }

    /// 为事件盖章：递增 `event_seq`；用户消息开启新回合；`reset` 清空回合。
    pub fn stamp_event(&mut self, peer_id: &str, event: &mut SessionEvent) -> EventStamp {
        if !self.has_chat_identity(peer_id) {
            return EventStamp::RefusedNoCapability;
        }
        let key = (peer_id.to_owned(), event.session_id.clone());
        let state = self.states.entry(key).or_default();
        state.event_seq += 1;
        event.event_seq = state.event_seq;
        if let Some(SessionEventKind::Message(message)) = &event.kind
            && message.role == Role::User
        {
            state.advance_user(message.seq);
        }
        if matches!(event.kind, Some(SessionEventKind::Reset(_))) {
            state.clear_turn();
        }
        if let Some(SessionEventKind::Message(message)) = &event.kind
            && message.conversation_id.is_empty()
        {
            return EventStamp::RefusedUnstampedMessage;
        }
        EventStamp::Emitted
    }
}

/// 构造一条用户消息事件（测试与编排共用）。
pub fn user_message_event(session_id: &str, seq: u64, conversation_id: &str) -> SessionEvent {
    SessionEvent {
        session_id: session_id.to_owned(),
        event_seq: 0,
        kind: Some(SessionEventKind::Message(Message {
            seq,
            role: Role::User,
            conversation_id: conversation_id.to_owned(),
            ..Default::default()
        })),
    }
}
