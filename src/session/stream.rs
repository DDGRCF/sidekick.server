//! 对端事件序号与草稿状态。
use super::{
    CodecError, Frame, FrameBody, Message, Part, Role, SessionEvent, SessionEventKind,
    StreamingDraft,
};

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
