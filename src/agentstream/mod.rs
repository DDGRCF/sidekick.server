//! 把各 Agent 的原生结构化事件翻译成统一的聊天消息/草稿（对照基线 `internal/agentstream`）。
//!
//! 严格只看结构化协议与转录，绝不读 PTY/tmux 屏幕文本。

pub mod adapters;
pub mod translator;

pub use translator::{
    extract_tool_draft_target, format_running_tool_status, infer_draft_details,
    message_has_interactive_question, message_has_non_question_tool_call, message_has_text,
};
