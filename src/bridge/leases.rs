//! 会话归属解析（对照基线 `leases.go`）。
//!
//! 归属是决策时的实时推导，不存租约表：先看原生 RPC 会话，再看复用器会话
//! （只通过 SID 精确匹配持久化的会话绑定，绝不靠最近活动猜测）。

use crate::frames::{Backend, Conversation, Session};
use crate::mux::Session as MuxSession;
use crate::runtime::local_thinking::canonical_tool;
use crate::state::Record;

/// 一个活的会话归属者。
#[derive(Clone, Debug, PartialEq)]
pub struct ConversationOwner {
    /// 归属会话的协议表示。
    pub session: Session,
    /// 宿主后端。
    pub backend: Backend,
}

/// 从复用器会话与状态记录解析 `(tool, conv)` 的归属者。
///
/// - `conv_id` 为空直接返回 `None`。
/// - `tool` 归一化后用于过滤状态记录（空则不过滤）。
/// - 死掉的 pane（进程退出但会话保留）会被跳过。
pub fn find_mux_conversation_owner(
    tool: &str,
    conv_id: &str,
    records: &[Record],
    sessions: &[MuxSession],
) -> Option<ConversationOwner> {
    if conv_id.is_empty() {
        return None;
    }
    let canonical = canonical_tool(tool);
    let mut conv_sid = std::collections::BTreeMap::new();
    for record in records {
        let Some(conversation) = &record.conversation else {
            continue;
        };
        if conversation.id.is_empty() {
            continue;
        }
        if !canonical.is_empty() && canonical_tool(&record.tool) != canonical {
            continue;
        }
        conv_sid.insert(record.key.clone(), conversation.id.clone());
    }
    if conv_sid.is_empty() {
        return None;
    }
    for session in sessions {
        if conv_sid.get(&session.id).map(String::as_str) != Some(conv_id) {
            continue;
        }
        if session.dead {
            continue;
        }
        let mut proto = Session {
            id: session.id.clone(),
            tool: session.tool.clone(),
            cwd: session.cwd.clone(),
            instance_id: session.instance_id.clone(),
            backend: session.backend,
            live: true,
            attached_locally: session.attached_locally,
            last_activity_unix_ms: session.last_activity_unix_ms,
            conversation: Some(Box::new(Conversation {
                id: conv_id.to_owned(),
                provider: canonical.clone(),
                resumable: true,
            })),
            ..Default::default()
        };
        if let Some(record) = records.iter().find(|record| record.key == session.id) {
            proto.cwd = record.cwd.clone();
            proto.title = record.title.clone();
        }
        return Some(ConversationOwner {
            session: proto,
            backend: session.backend,
        });
    }
    None
}

/// 原生 RPC 会话直接作为归属者（最强行：代理进程在握手中自己上报了会话 id）。
pub fn rpc_owner(session: Session) -> ConversationOwner {
    ConversationOwner {
        backend: Backend::Rpc,
        session,
    }
}
