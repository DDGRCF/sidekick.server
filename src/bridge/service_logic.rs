//! `bridge/service.go` 里与存储/网络无关的纯逻辑：
//! 会话去重与归属打分、从转录尾部推断活动状态、回复预览、工作区列表等。

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::frames::{
    Conversation, ErrorCode, Key, Message, Part, Role, Session, SessionActivity, ToolCallStatus,
    Workspace,
};
use crate::mux::MuxError;
use crate::runtime::local_thinking::canonical_tool;
use crate::state::events::NativeActivity;

/// 会话列表缓存 TTL（毫秒）。
pub const SESSIONS_LIST_CACHE_TTL_MS: u64 = 500;
/// 转录「仍在处理」的新鲜度窗口（毫秒）。
pub const TRANSCRIPT_WORKING_STALE_WINDOW_MS: i64 = 3 * 60 * 1000;

/// 带错误码的服务错误（对应基线 `bridge.Error`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceError {
    /// 协议错误码。
    pub code: ErrorCode,
    /// 错误文案。
    pub message: String,
}

impl ServiceError {
    /// 构造错误。
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServiceError {}

/// 把复用器错误映射为协议错误码。
pub fn map_mux_error(error: &MuxError) -> ServiceError {
    match error {
        MuxError::NotFound => ServiceError::new(ErrorCode::NotFound, error.to_string()),
        MuxError::Unsupported => ServiceError::new(ErrorCode::Unsupported, error.to_string()),
        MuxError::InvalidKey(_) => ServiceError::new(ErrorCode::InvalidArgument, error.to_string()),
        MuxError::Failed(_) => ServiceError::new(ErrorCode::Internal, error.to_string()),
    }
}

/// 工作区列表 → proto `Workspace`（名称为路径末段）。
pub fn proto_workspaces(workspaces: &[String]) -> Vec<Workspace> {
    workspaces
        .iter()
        .map(|cwd| Workspace {
            cwd: cwd.clone(),
            name: cwd
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(cwd)
                .to_owned(),
        })
        .collect()
}

fn regex_opt(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

static PREVIEW_CODE_FENCE: LazyLock<Option<Regex>> =
    LazyLock::new(|| regex_opt(r"(?m)^[ \t]*```[A-Za-z0-9_+-]*[ \t]*$"));
static PREVIEW_LINK: LazyLock<Option<Regex>> =
    LazyLock::new(|| regex_opt(r"!?\[([^\]]*)\]\([^)]+\)"));
static PREVIEW_INLINE_CODE: LazyLock<Option<Regex>> = LazyLock::new(|| regex_opt(r"`([^`]*)`"));
static PREVIEW_HEADING: LazyLock<Option<Regex>> =
    LazyLock::new(|| regex_opt(r"(?m)^[ \t]{0,3}#{1,6}[ \t]+"));
static PREVIEW_QUOTE: LazyLock<Option<Regex>> =
    LazyLock::new(|| regex_opt(r"(?m)^[ \t]{0,3}>[ \t]?"));
static PREVIEW_LIST: LazyLock<Option<Regex>> =
    LazyLock::new(|| regex_opt(r"(?m)^[ \t]{0,3}(?:[-*+]|[0-9]+\.)[ \t]+"));
static PREVIEW_SPACE: LazyLock<Option<Regex>> = LazyLock::new(|| regex_opt(r"[ \t\n\r]+"));

/// 从助手消息提取单行纯文本预览（对照基线 `runtime.MessageReplyPreview`）。
pub fn message_reply_preview(message: &Message, max_runes: usize) -> String {
    if message.role != Role::Assistant {
        return String::new();
    }
    let max_runes = if max_runes == 0 { 180 } else { max_runes };
    let mut raw_parts = Vec::new();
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
    let mut text = raw_parts.join("\n");
    if let Some(regex) = PREVIEW_CODE_FENCE.as_ref() {
        text = regex.replace_all(&text, " ").into_owned();
    }
    if let Some(regex) = PREVIEW_LINK.as_ref() {
        text = regex.replace_all(&text, "$1").into_owned();
    }
    if let Some(regex) = PREVIEW_INLINE_CODE.as_ref() {
        text = regex.replace_all(&text, "$1").into_owned();
    }
    if let Some(regex) = PREVIEW_HEADING.as_ref() {
        text = regex.replace_all(&text, "").into_owned();
    }
    if let Some(regex) = PREVIEW_QUOTE.as_ref() {
        text = regex.replace_all(&text, "").into_owned();
    }
    if let Some(regex) = PREVIEW_LIST.as_ref() {
        text = regex.replace_all(&text, "").into_owned();
    }
    text = text.replace("**", "").replace("__", "").replace("~~", "");
    if let Some(regex) = PREVIEW_SPACE.as_ref() {
        text = regex.replace_all(&text, " ").into_owned();
    }
    let text = text.trim().to_owned();
    if text.is_empty() {
        return String::new();
    }
    let runes: Vec<char> = text.chars().collect();
    if runes.len() <= max_runes {
        return text;
    }
    if max_runes <= 1 {
        return "…".to_owned();
    }
    let head: String = runes[..max_runes - 1].iter().collect();
    format!("{}…", head.trim())
}

/// 是否为「最终助手散文」消息（无工具调用且含非空文本）。
pub fn is_final_assistant_prose_message(message: &Message) -> bool {
    if message.role != Role::Assistant {
        return false;
    }
    let mut has_text = false;
    for part in &message.parts {
        match part {
            Part::ToolCall(_) => return false,
            Part::Text(text) if !text.text.trim().is_empty() => has_text = true,
            _ => {}
        }
    }
    has_text
}

/// 从最后一条消息推断活动状态与文案（新鲜度窗口 3 分钟）。
pub fn activity_from_last_message(message: &Message, now_ms: i64) -> (SessionActivity, String) {
    let fresh = message.created_unix_ms <= 0
        || now_ms.saturating_sub(message.created_unix_ms) <= TRANSCRIPT_WORKING_STALE_WINDOW_MS;
    match message.role {
        Role::User => {
            if !fresh {
                (SessionActivity::Idle, String::new())
            } else {
                (SessionActivity::Working, "思考中…".to_owned())
            }
        }
        Role::Tool => {
            if !fresh {
                (SessionActivity::Idle, String::new())
            } else {
                (SessionActivity::Working, "思考下一步…".to_owned())
            }
        }
        Role::Assistant => {
            let mut has_text = false;
            let mut has_thinking = false;
            for part in &message.parts {
                match part {
                    Part::ToolCall(tool_call) => {
                        let name = tool_call.name.trim().to_ascii_lowercase();
                        if name == "ask_user_question"
                            || name == "askuserquestion"
                            || name == "ask_question"
                        {
                            return (SessionActivity::WaitingInput, "等待你的选择".to_owned());
                        }
                        if tool_call.status == ToolCallStatus::Running
                            || tool_call.status == ToolCallStatus::Pending
                        {
                            if !fresh {
                                return (SessionActivity::Idle, String::new());
                            }
                            let trimmed = tool_call.name.trim();
                            if !trimmed.is_empty() {
                                return (SessionActivity::Working, format!("正在运行 {trimmed}…"));
                            }
                            return (SessionActivity::Working, "执行工具中…".to_owned());
                        }
                    }
                    Part::Text(text) if !text.text.trim().is_empty() => has_text = true,
                    Part::Thinking(thinking) if !thinking.text.trim().is_empty() => {
                        has_thinking = true;
                    }
                    _ => {}
                }
            }
            if !has_text && has_thinking && fresh {
                (SessionActivity::Working, "思考中…".to_owned())
            } else {
                (SessionActivity::Idle, String::new())
            }
        }
        _ => (SessionActivity::Unspecified, String::new()),
    }
}

/// 状态层活动枚举 → 协议层枚举（数值一一对应）。
pub fn state_to_session_activity(
    activity: crate::state::events::SessionActivity,
) -> SessionActivity {
    SessionActivity::from_value(activity.proto_value())
}

/// 用转录尾部状态细化会话的活动与回复预览（对照 `enrichActivityFromTranscript` 的状态分支）。
///
/// `existing_activity_since_ms` 传入会话当前的 `activity_since_unix_ms`。
pub fn apply_transcript_activity(
    session: &mut Session,
    activity: Option<&NativeActivity>,
    last: &Message,
    now_ms: i64,
) {
    let preview = message_reply_preview(last, 180);
    if !preview.is_empty() && session.last_reply_preview.trim().is_empty() {
        session.last_reply_preview = preview;
    }
    let (message_activity, message_status) = activity_from_last_message(last, now_ms);
    if message_activity == SessionActivity::Unspecified {
        return;
    }
    match activity {
        None => {
            if message_activity == SessionActivity::Working
                || message_activity == SessionActivity::WaitingInput
            {
                session.activity = message_activity;
                session.status_text = message_status;
                if session.activity_since_unix_ms == 0 {
                    session.activity_since_unix_ms = last.created_unix_ms;
                }
            }
        }
        Some(activity) if session.activity == SessionActivity::Working => {
            let final_prose_idle = message_activity == SessionActivity::Idle
                && is_final_assistant_prose_message(last)
                && (last.created_unix_ms > activity.updated_ms
                    || (session.status_text == "执行工具中…"
                        && last.created_unix_ms >= activity.updated_ms - 5000));
            if final_prose_idle {
                session.activity = SessionActivity::Idle;
                session.status_text.clear();
                if last.created_unix_ms > 0 {
                    session.activity_since_unix_ms = last.created_unix_ms;
                }
                return;
            }
            if message_activity == SessionActivity::WaitingInput
                && last.created_unix_ms >= activity.updated_ms
            {
                session.activity = message_activity;
                session.status_text = message_status;
                return;
            }
            if message_activity == SessionActivity::Working
                && !message_status.is_empty()
                && (session.status_text.is_empty()
                    || session.status_text == "正在处理…"
                    || session.status_text == "执行工具中…")
            {
                session.status_text = message_status;
            }
        }
        Some(activity) if session.activity == SessionActivity::Idle => {
            if last.created_unix_ms > activity.updated_ms
                && (message_activity == SessionActivity::Working
                    || message_activity == SessionActivity::WaitingInput)
            {
                session.activity = message_activity;
                session.status_text = message_status;
                session.activity_since_unix_ms = last.created_unix_ms;
            }
        }
        Some(_) => {}
    }
}

/// 会话归属打分：存活 > RPC 后端 > 本地附着 > 最近活动（4 秒粒度、限制在低 29 位）。
pub fn owner_score(session: &Session) -> i64 {
    let mut score: i64 = 0;
    if session.live {
        score += 1 << 50;
    }
    if session.backend == crate::frames::Backend::Rpc {
        score += 1 << 40;
    }
    if session.attached_locally {
        score += 1 << 30;
    }
    let activity = session.last_activity_unix_ms / 1000 / 4;
    if activity > 0 && activity < (1 << 29) {
        score += activity;
    }
    score
}

/// 同一会话（canonical tool + conversation id）只保留归属分最高的一条。
pub fn dedupe_conversation_sessions(sessions: Vec<Session>) -> Vec<Session> {
    let mut groups: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (index, session) in sessions.iter().enumerate() {
        let Some(conversation) = &session.conversation else {
            continue;
        };
        if conversation.id.is_empty() {
            continue;
        }
        let tool = if conversation.provider.is_empty() {
            session.tool.clone()
        } else {
            conversation.provider.clone()
        };
        let key = (canonical_tool(&tool), conversation.id.clone());
        groups.entry(key).or_default().push(index);
    }
    let mut drop_flags = vec![false; sessions.len()];
    for indices in groups.values() {
        if indices.len() < 2 {
            continue;
        }
        let mut owner = indices[0];
        for &index in &indices[1..] {
            if owner_score(&sessions[index]) > owner_score(&sessions[owner]) {
                owner = index;
            }
        }
        for &index in indices {
            if index != owner {
                drop_flags[index] = true;
            }
        }
    }
    sessions
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !drop_flags[*index])
        .map(|(_, session)| session)
        .collect()
}

/// 存活会话的 `tool:convId → sessionId` 映射。
pub fn live_conv_to_sid(sessions: &[Session]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for session in sessions {
        if !session.live {
            continue;
        }
        let Some(conversation) = &session.conversation else {
            continue;
        };
        if conversation.id.is_empty() {
            continue;
        }
        out.insert(
            format!("{}:{}", session.tool, conversation.id),
            session.id.clone(),
        );
    }
    out
}

/// 给没有会话 id 的消息盖上会话 id。
pub fn stamp_conversation(messages: &mut [Message], conv_id: &str) {
    for message in messages.iter_mut() {
        if message.conversation_id.is_empty() {
            message.conversation_id = conv_id.to_owned();
        }
    }
}

/// 按键枚举名（与 proto `Key.String()` 一致，未知值输出数字）。
pub fn key_name(key: Key) -> String {
    match key {
        Key::Unspecified => "KEY_UNSPECIFIED".to_owned(),
        Key::Enter => "KEY_ENTER".to_owned(),
        Key::Escape => "KEY_ESCAPE".to_owned(),
        Key::Tab => "KEY_TAB".to_owned(),
        Key::ShiftTab => "KEY_SHIFT_TAB".to_owned(),
        Key::Backspace => "KEY_BACKSPACE".to_owned(),
        Key::Up => "KEY_UP".to_owned(),
        Key::Down => "KEY_DOWN".to_owned(),
        Key::Left => "KEY_LEFT".to_owned(),
        Key::Right => "KEY_RIGHT".to_owned(),
        Key::CtrlC => "KEY_CTRL_C".to_owned(),
        Key::CtrlD => "KEY_CTRL_D".to_owned(),
        Key::Unknown(value) => value.to_string(),
    }
}

/// 按键名逗号拼接（审计明细用）。
pub fn keys_summary(keys: &[Key]) -> String {
    keys.iter()
        .map(|key| key_name(*key))
        .collect::<Vec<_>>()
        .join(",")
}

/// 会话恢复操作的去重键（并发 resume 只启动一次）。
pub fn resume_op_key(
    tool: &str,
    cwd: &str,
    resume_conv_id: &str,
    attach: bool,
    prefer_mux: bool,
) -> String {
    format!("{tool}|{cwd}|{resume_conv_id}|{attach}|{prefer_mux}")
}

/// 构造会话的会话指针（便于测试/组装）。
pub fn conversation(id: &str, provider: &str, resumable: bool) -> Conversation {
    Conversation {
        id: id.to_owned(),
        provider: provider.to_owned(),
        resumable,
    }
}
