//! 结构化草稿状态机（对照基线 `streaming_draft.go`）。
//!
//! 只接受结构化信号（`Frame_Input` 与 agentstream 适配器），**绝不**碰原始
//! PTY/tmux 屏幕文本。职责：抑制重复草稿、抑制与已提交回复等价的草稿、
//! UI 斜杠命令不开草稿、草稿快照只在变化时广播。

use sha2::{Digest, Sha256};

use crate::bridge::prose_tail::collapse_space;
use crate::frames::{InteractiveDialog, Message, Part, Role, StreamingDraft};

/// 一次草稿快照（用于去重比较）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftSnapshot {
    /// 是否活动。
    pub active: bool,
    /// 正文。
    pub text: String,
    /// 思考内容。
    pub thinking: String,
    /// 状态文案。
    pub status: String,
}

/// 消息的确定性 protobuf 摘要（去重/落库用）。
pub fn message_proto_digest(message: &Message) -> [u8; 32] {
    Sha256::digest(message.encode()).into()
}

/// 弹窗的确定性 protobuf 摘要。
pub fn dialog_proto_digest(dialog: &InteractiveDialog) -> [u8; 32] {
    Sha256::digest(dialog.encode()).into()
}

/// 只取文本片段，用空行连接。
pub fn extract_message_plain_text(message: &Message) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in &message.parts {
        if let Part::Text(text) = part {
            let trimmed = text.text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_owned());
            }
        }
    }
    parts.join("\n\n")
}

const QUESTION_TOOLS: [&str; 3] = ["ask_user_question", "askuserquestion", "ask_question"];

fn tool_call_names(message: &Message) -> Vec<String> {
    message
        .parts
        .iter()
        .filter_map(|part| match part {
            Part::ToolCall(call) => Some(call.name.trim().to_lowercase()),
            _ => None,
        })
        .collect()
}

/// 是否包含交互式提问工具调用（等待用户输入）。
pub fn has_interactive_question_tool_call(message: &Message) -> bool {
    tool_call_names(message)
        .iter()
        .any(|name| QUESTION_TOOLS.contains(&name.as_str()))
}

/// 是否包含除提问之外的任何工具调用。
pub fn has_non_question_tool_call(message: &Message) -> bool {
    tool_call_names(message)
        .iter()
        .any(|name| !QUESTION_TOOLS.contains(&name.as_str()))
}

/// UI 斜杠命令：打开二级弹窗或跑本地命令，不会产生助手正文。
pub fn is_interactive_slash_command(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    let command = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();
    matches!(
        command.as_str(),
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

/// 单次 Chat 订阅的草稿状态。
#[derive(Debug, Default)]
pub struct LiveStreamState {
    want_draft: bool,
    tool: String,
    model: String,
    committed_tail: String,
    last_draft: DraftSnapshot,
}

impl LiveStreamState {
    /// 新建状态；`want_draft` 表示对端订阅了草稿事件。
    pub fn new(want_draft: bool) -> Self {
        Self {
            want_draft,
            ..Default::default()
        }
    }

    /// 设置是否广播草稿。
    pub fn set_want_draft(&mut self, want_draft: bool) {
        self.want_draft = want_draft;
    }

    /// 是否广播草稿。
    pub fn want_draft(&self) -> bool {
        self.want_draft
    }

    /// 当前活动模型（未设置时回落到工具名）。
    pub fn active_model(&self) -> String {
        if self.model.is_empty() {
            self.tool.clone()
        } else {
            self.model.clone()
        }
    }

    /// 新一轮用户提问开始：清空已提交尾部并广播「思考中…」草稿。
    ///
    /// 返回 `Some(draft)` 表示应广播；`None` 表示无需广播（UI 命令或内容未变）。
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

    /// 应用 agentstream 适配器发来的结构化草稿。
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
        // 与已提交的助手回复等价的活动草稿是重复的。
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
            text: next.text.clone(),
            thinking: next.thinking.clone(),
            status: next.status.clone(),
            model: self.active_model(),
            ..Default::default()
        })
    }

    /// 已提交消息落库：更新已提交尾部，并在轮次结束时关掉草稿。
    ///
    /// 返回 `Some(draft)` 表示要广播「结束」草稿。
    pub fn on_committed_message(&mut self, message: &Message) -> Option<StreamingDraft> {
        if !message.model.is_empty() {
            self.model = message.model.clone();
        }
        if message.role == Role::User {
            self.committed_tail.clear();
            return None;
        }
        if message.role != Role::Assistant {
            return None;
        }
        let text = extract_message_plain_text(message);
        let has_tool = has_non_question_tool_call(message);
        let has_question = has_interactive_question_tool_call(message);
        if !text.is_empty() && !has_tool {
            self.committed_tail = text.clone();
        }
        // 只有轮次真正结束（末条正文且无待处理工具调用，或交互提问等输入）
        // 才关闭活动草稿。
        let concluding = has_question || (!text.is_empty() && !has_tool);
        if concluding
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
        None
    }
}
