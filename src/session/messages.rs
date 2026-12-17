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
