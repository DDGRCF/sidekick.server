//! GetMessages 历史锚点：改写判定、尾窗恢复与缺锚点拒绝。
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sidekick_core::bridge::remote_handler::RemoteConnection;
use sidekick_core::bridge::remote_handler::RemoteHandler;
use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::frames::{
    ErrorCode, Frame, FrameBody, GetMessagesRequest, GetMessagesRequestCursor, Hello, Message,
    MessageAnchor, Part, ProtocolVersion, ResetReason, Role, TextPart,
};
use sidekick_core::history::{AnchoredPage, anchor_matches, paginate, tail_window};
use sidekick_core::local_rpc::{
    AgentBackend, HistoryBackend, LocalError, SessionBackend, TerminalBackend, WorkspaceBackend,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

struct ChainBackend {
    messages: Mutex<Vec<Message>>,
}

impl ChainBackend {
    fn with_chain(count: usize, prefix: &str) -> Self {
        let messages = (1..=count)
            .map(|index| Message {
                seq: index as u64,
                id: format!("{prefix}{index}"),
                role: Role::User,
                parts: vec![Part::Text(TextPart {
                    text: format!("msg {index}"),
                })],
                ..Default::default()
            })
            .collect();
        Self {
            messages: Mutex::new(messages),
        }
    }

    fn replace(&self, count: usize, prefix: &str) {
        let messages: Vec<Message> = (1..=count)
            .map(|index| Message {
                seq: index as u64,
                id: format!("{prefix}{index}"),
                role: Role::User,
                parts: vec![Part::Text(TextPart {
                    text: format!("msg {index}"),
                })],
                ..Default::default()
            })
            .collect();
        if let Ok(mut guard) = self.messages.lock() {
            *guard = messages;
        }
    }
}

impl SessionBackend for ChainBackend {}
impl HistoryBackend for ChainBackend {
    fn get_messages_page_anchored(
        &self,
        _tool: &str,
        _conv: &str,
        after: u64,
        before: u64,
        limit: u32,
        anchor: Option<&sidekick_core::history::MessageAnchor>,
    ) -> Result<AnchoredPage, LocalError> {
        let guard = self
            .messages
            .lock()
            .map_err(|_| LocalError::internal("lock poisoned"))?;
        let messages = &guard;
        let latest_seq = messages.last().map_or(0, |message| message.seq);
        if let Some(anchor) = anchor
            && !anchor_matches(messages, anchor)
        {
            let (tail, has_more) = tail_window(messages, limit);
            return Ok(AnchoredPage {
                messages: tail,
                has_more,
                latest_seq,
                rewritten: true,
            });
        }
        let (page, more) = paginate(messages, after, before, limit);
        Ok(AnchoredPage {
            messages: page,
            has_more: more,
            latest_seq,
            rewritten: false,
        })
    }
}
impl AgentBackend for ChainBackend {}
impl TerminalBackend for ChainBackend {}
impl WorkspaceBackend for ChainBackend {}

fn frame(id: u64, body: FrameBody) -> Frame {
    Frame {
        version: ProtocolVersion::V3,
        id,
        reply_to: 0,
        body: Some(body),
    }
}

fn hello_frame() -> Frame {
    frame(
        1,
        FrameBody::Hello(Hello {
            agent: "sidekick-android/0.1.0".to_owned(),
            capabilities: vec![CHAT_IDENTITY_CAP.to_owned()],
            ..Default::default()
        }),
    )
}

fn get_messages(
    id: u64,
    cursor: GetMessagesRequestCursor,
    limit: u32,
    anchor: Option<MessageAnchor>,
) -> Frame {
    frame(
        id,
        FrameBody::GetMessages(GetMessagesRequest {
            tool: "codex".to_owned(),
            conversation_id: "conv-1".to_owned(),
            limit,
            cursor: Some(cursor),
            anchor: anchor.map(Box::new),
        }),
    )
}

fn response_body(response: Option<Frame>) -> Result<Frame, Box<dyn std::error::Error>> {
    response.ok_or_else(|| "缺少响应帧".into())
}

fn messages_of(
    response: Frame,
) -> Result<sidekick_core::frames::GetMessagesResponse, Box<dyn std::error::Error>> {
    match response.body {
        Some(FrameBody::Messages(response)) => Ok(response),
        Some(other) => Err(format!("期望 Messages，得到 {other:?}").into()),
        None => Err("响应缺 body".into()),
    }
}

#[test]
fn rewrite_returns_tail_window_and_reset_reason() -> TResult {
    let backend = Arc::new(ChainBackend::with_chain(550, "m"));
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut connection = RemoteConnection::new(handler, "peer-1");
    assert!(connection.process_request(hello_frame()).is_some());

    // 等长替换（550→550，id 变化）后，带旧锚点的分页请求返回 HISTORY_REWRITE 与尾窗。
    backend.replace(550, "r");
    let stale = MessageAnchor {
        seq: 550,
        message_id: "m550".to_owned(),
    };
    let response = messages_of(response_body(connection.process_request(get_messages(
        2,
        GetMessagesRequestCursor::AfterSeq(10),
        20,
        Some(stale.clone()),
    )))?)?;
    assert_eq!(response.reset_reason, ResetReason::HistoryRewrite);
    assert_eq!(response.latest_seq, 550);
    assert!(response.has_more);
    assert_eq!(response.messages.len(), 20);
    assert_eq!(
        (
            response.messages.first().map(|m| m.seq),
            response.messages.last().map(|m| m.seq)
        ),
        (Some(531), Some(550))
    );
    assert!(
        response
            .messages
            .iter()
            .all(|m| m.conversation_id == "conv-1"),
        "响应消息必须盖 conversation_id"
    );

    // 全新协议：缺锚点或空锚点直接拒绝（InvalidArgument），不静默拼旧链。
    for (offset, invalid) in [
        None,
        Some(MessageAnchor {
            seq: 0,
            message_id: String::new(),
        }),
        Some(MessageAnchor {
            seq: 10,
            message_id: String::new(),
        }),
    ]
    .into_iter()
    .enumerate()
    {
        let error = response_body(connection.process_request(get_messages(
            3 + offset as u64,
            GetMessagesRequestCursor::AfterSeq(10),
            20,
            invalid,
        )))?;
        match error.body {
            Some(FrameBody::Error(body)) => {
                assert_eq!(body.code, ErrorCode::InvalidArgument);
                assert!(body.message.contains("anchor"), "{}", body.message);
            }
            other => return Err(format!("期望 Error 帧，得到 {other:?}").into()),
        }
    }

    // 匹配锚点（替换后的 r550）+ after=550 → 空页且不误报。
    let current = MessageAnchor {
        seq: 550,
        message_id: "r550".to_owned(),
    };
    let caught_up = messages_of(response_body(connection.process_request(get_messages(
        6,
        GetMessagesRequestCursor::AfterSeq(550),
        20,
        Some(current.clone()),
    )))?)?;
    assert_eq!(caught_up.reset_reason, ResetReason::None);
    assert!(caught_up.messages.is_empty());
    assert_eq!(caught_up.latest_seq, 550);

    // 普通追加 550→551：锚点仍在，只返回新增一条。
    backend.replace(551, "r");
    let appended = messages_of(response_body(connection.process_request(get_messages(
        7,
        GetMessagesRequestCursor::AfterSeq(550),
        20,
        Some(current),
    )))?)?;
    assert_eq!(appended.reset_reason, ResetReason::None);
    assert_eq!(appended.messages.len(), 1);
    assert_eq!(appended.messages[0].seq, 551);
    assert_eq!(appended.latest_seq, 551);
    Ok(())
}

#[test]
fn cursor_ahead_with_matching_anchor_reports_cursor_ahead() -> TResult {
    let backend = Arc::new(ChainBackend::with_chain(10, "m"));
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend));
    let mut connection = RemoteConnection::new(handler, "peer-1");
    assert!(connection.process_request(hello_frame()).is_some());
    // 锚点匹配当前链（seq=10），但游标超前 → CURSOR_AHEAD，而不是改写。
    let response = messages_of(response_body(connection.process_request(get_messages(
        2,
        GetMessagesRequestCursor::AfterSeq(99),
        20,
        Some(MessageAnchor {
            seq: 10,
            message_id: "m10".to_owned(),
        }),
    )))?)?;
    assert_eq!(response.reset_reason, ResetReason::CursorAhead);
    assert!(response.messages.is_empty());
    assert_eq!(response.latest_seq, 10);
    assert!(!response.has_more);
    Ok(())
}

#[test]
fn initial_tail_bootstraps_without_anchor() -> TResult {
    let backend = Arc::new(ChainBackend::with_chain(550, "m"));
    let handler = Arc::new(RemoteHandler::new("test", backend));
    let mut connection = RemoteConnection::new(handler, "phone");
    assert!(connection.process_request(hello_frame()).is_some());
    let page = messages_of(response_body(connection.process_request(get_messages(
        2,
        GetMessagesRequestCursor::BeforeSeq(0),
        20,
        None,
    )))?)?;
    assert_eq!(page.latest_seq, 550);
    assert_eq!(page.messages.first().map(|m| m.seq), Some(531));
    assert_eq!(page.reset_reason, ResetReason::None);
    Ok(())
}
