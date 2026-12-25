//! 历史装载、运行时消息合并和分页查询。
use super::{
    Event, Frame, FrameBody, Message, Part, Role, SESSION_MESSAGE_BYTES_BUDGET,
    SESSION_MESSAGE_COUNT_LIMIT, SingleSession, ToolCallPart, after_index, append_locked,
    emit_locked, finish_call_locked, lock, message_bytes, message_reply_preview,
    normalize_session_limit, replace_locked, require_history, with_parts,
};

impl SingleSession {
    /// 仅当当前无消息时灌入初始历史（seq 按顺序重排 1..），并广播各消息。
    /// 已有消息时整体忽略（基线 seedMessages 守卫）。
    pub fn seed_messages(&self, seed: Vec<Message>, now_ms: i64) {
        self.seed_from(seed, 1, now_ms);
    }

    pub(crate) fn seed_from(&self, mut seed: Vec<Message>, first: u64, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.history_cursor.is_some() || !inner.messages.is_empty() {
            return;
        }
        if seed.len() > SESSION_MESSAGE_COUNT_LIMIT {
            require_history(&mut inner);
            return;
        }
        let mut total = 0usize;
        for (i, message) in seed.iter_mut().enumerate() {
            message.seq = first + i as u64;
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
            super::first_request(&mut inner, message);
            let preview = message_reply_preview(message, 180);
            if !preview.is_empty() {
                inner.reply_seq = message.seq;
                inner.last_reply_preview = preview;
            }
        }
        inner.message_bytes = total;
        inner.messages = seed;
        for index in 0..inner.messages.len() {
            super::publish_message(&mut inner, index);
        }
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
        append_locked(&mut inner, role, id, model, parts, now_ms, true).cloned()
    }

    /// Agent 单工具快照按当前轮次合并。只在同一会话锁下查找和更新。
    pub(crate) fn apply_runtime_message(&self, message: Message, now_ms: i64) {
        self.apply_message(message, now_ms, true);
    }

    /// 按提供方的消息阶段决定是否刷新列表预览。
    pub(crate) fn apply_message(&self, mut message: Message, now_ms: i64, include_preview: bool) {
        let mut inner = lock(&self.inner);
        if inner.closed || message.parts.is_empty() {
            return;
        }
        if inner.history_cursor.is_some() {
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
                let parts = match (old.parts.as_slice(), message.parts.as_slice()) {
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
                        Some(vec![Part::ToolCall(merged)])
                    }
                    ([Part::ToolResult(existing)], [Part::ToolResult(update)])
                        if existing.call_id == update.call_id =>
                    {
                        Some(std::mem::take(&mut message.parts))
                    }
                    _ => None,
                };
                if let Some(parts) = parts {
                    if old.parts == parts {
                        return;
                    }

                    let updated = with_parts(old, parts);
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
            include_preview,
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
        if inner.closed || parts.is_empty() {
            return None;
        }
        let index = inner.messages.binary_search_by_key(&seq, |m| m.seq).ok()?;
        let current = &inner.messages[index];
        if !id.is_empty() && !current.id.is_empty() && current.id != id {
            return append_locked(&mut inner, role, id, model, parts, now_ms, true).cloned();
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
        let updated = replace_locked(&mut inner, index, current, now_ms).cloned()?;
        let preview = message_reply_preview(&updated, 180);
        if !preview.is_empty() {
            inner.reply_seq = seq;
            inner.last_reply_preview = preview;
        } else if inner.reply_seq == seq {
            inner.reply_seq = 0;
            inner.last_reply_preview.clear();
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
        let index = inner.messages.binary_search_by_key(&seq, |m| m.seq).ok()?;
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
        replace_locked(&mut inner, index, updated, now_ms).cloned()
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
            return (
                messages,
                has_more || inner.messages.first().is_some_and(|m| m.seq > 1),
                latest_seq,
                true,
            );
        }
        let (messages, has_more, latest) =
            session_page(&inner.messages, after_seq, before_seq, limit);
        (messages, has_more, latest, false)
    }

    /// 按 seq 取单条消息（锚点校验用）。
    pub fn message_by_seq(&self, seq: u64) -> Option<Message> {
        let inner = lock(&self.inner);
        let index = inner.messages.binary_search_by_key(&seq, |m| m.seq).ok()?;
        Some(inner.messages[index].clone())
    }

    // 仅从磁盘取活动窗口之前的页。验证交界消息，避免把改写后的历史拼到当前会话。
    pub(crate) fn prefix_page(
        &self,
        snapshot: &[Message],
        after: u64,
        before: u64,
        limit: u32,
        anchor: Option<&crate::history::MessageAnchor>,
    ) -> (Vec<Message>, bool, u64, bool) {
        let first = self.first_seq();
        let end = snapshot.partition_point(|m| m.seq < first);
        if snapshot.get(end).is_none_or(|m| {
            m.seq != first
                || self
                    .message_by_seq(first)
                    .is_none_or(|live| live.id != m.id)
        }) || anchor.is_some_and(|a| {
            if a.seq >= first {
                self.message_by_seq(a.seq)
                    .is_none_or(|m| m.id != a.message_id)
            } else {
                !crate::history::anchor_matches(snapshot, a)
            }
        }) {
            let (page, more, latest) = self.messages_page(0, 0, limit);
            return (page, more, latest, true);
        }
        if before == 0 && after == first - 1 {
            let (page, more, latest) = self.messages_page(after, 0, limit);
            return (page, more, latest, false);
        }
        let (page, more, _) = session_page(&snapshot[..end], after, before, limit);
        (page, more || before == 0, self.latest_seq(), false)
    }

    pub(crate) fn first_seq(&self) -> u64 {
        lock(&self.inner).messages.first().map_or(1, |m| m.seq)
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
        return (
            messages[start..end].to_vec(),
            start > start_bound || messages[0].seq > after_seq.saturating_add(1),
            latest,
        );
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
    (
        messages[start..n].to_vec(),
        start > 0 || messages[0].seq > 1,
        latest,
    )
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

#[cfg(test)]
mod resume_tests {
    use super::*;
    #[test]
    fn runtime_moves_message_parts_into_history() {
        let s = SingleSession::new(crate::session::SessionSpec::default(), 0);
        let _notify = s.subscribe_window(0, 0, true);
        for text in ["first", "updated"] {
            let parts = vec![Part::ToolResult(crate::frames::ToolResultPart {
                call_id: "call".into(),
                output: text.into(),
                ..Default::default()
            })];
            let ptr = parts.as_ptr();
            s.apply_runtime_message(
                Message {
                    id: "tool".into(),
                    role: Role::Tool,
                    parts,
                    ..Default::default()
                },
                1,
            );
            let inner = lock(&s.inner);
            assert_eq!(inner.messages.len(), 1);
            assert_eq!(
                inner.messages[0].parts.as_ptr(),
                ptr,
                "应直接保留传入的工具结果"
            );
        }
    }

    #[test]
    fn resumed_tail_keeps_sequence_and_pages_across_boundary() {
        let s = SingleSession::new(crate::session::SessionSpec::default(), 0);
        let mut history: Vec<_> = (1..=6)
            .map(|seq| Message {
                seq,
                id: seq.to_string(),
                ..Message::default()
            })
            .collect();
        s.seed_from(history[4..].to_vec(), 5, 0);
        assert!(s.messages_page(0, 0, 10).1);
        let parts = vec![Part::Text(crate::frames::TextPart {
            text: "test".into(),
        })];
        assert!(
            s.update_message(5, Role::User, "5", "", parts.clone(), 0)
                .is_some()
        );
        assert!(s.message_by_seq(4).is_none());
        assert_eq!(
            s.append_message(Role::User, "7", "", parts, 0)
                .map(|m| m.seq),
            Some(7)
        );
        let (page, more, latest, reset) = s.prefix_page(&history, 0, 5, 10, None);
        assert_eq!(page, history[..4]);
        assert_eq!((more, latest, reset), (false, 7, false));
        let (page, more, _, _) = s.prefix_page(&history, 3, 0, 10, None);
        assert_eq!(page, history[3..4]);
        assert!(more);
        let anchor = crate::history::MessageAnchor {
            seq: 4,
            message_id: "4".into(),
        };
        let (page, more, _, reset) = s.prefix_page(&history, 4, 0, 10, Some(&anchor));
        assert_eq!(page.first().map(|m| m.seq), Some(5));
        assert!(!more && !reset);
        history[4].id.clear();
        assert!(s.prefix_page(&history, 0, 5, 10, None).3);
    }
}
