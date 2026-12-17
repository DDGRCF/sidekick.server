//! 会话压缩状态与令牌统计。
use super::{Part, Role, SingleSession, StreamingDraft, SystemEventPart, lock};

impl SingleSession {
    /// 当前是否正在压缩上下文。
    pub fn is_compact_active(&self) -> bool {
        lock(&self.inner).compact_active
    }

    /// 记录压缩前的 token 数（只在首次有效值上写，避免被压缩后的值覆盖）。
    pub fn set_compact_before_tokens(&self, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let mut inner = lock(&self.inner);
        if inner.compact_active && inner.compact_before_tokens == 0 {
            inner.compact_before_tokens = tokens;
        }
    }

    /// 开始压缩：写一条 `compact_started` 系统事件并置 running。
    ///
    /// # Errors
    /// 会话已关闭返回 `CompactError::Closed`；已有压缩或回合在跑返回
    /// `CompactError::Busy`（与基线 `ErrCompactBusy` 同文案）。
    pub fn begin_compact(
        &self,
        model: &str,
        instructions: &str,
    ) -> Result<(u64, String), crate::session::compact::CompactError> {
        use crate::session::compact::{COMPACT_STARTED_TITLE, CompactError, truncate_runes};
        let trimmed_instructions = instructions.trim().to_owned();
        let compact_id = {
            let mut inner = lock(&self.inner);
            if inner.closed {
                return Err(CompactError::Closed);
            }
            if inner.compact_active || inner.config.is_running {
                return Err(CompactError::Busy);
            }
            let before = inner
                .config
                .context_usage
                .as_ref()
                .map(|usage| usage.used_tokens)
                .unwrap_or(0);
            inner.id_counter += 1;
            let id = format!("compact-{}", inner.id_counter);
            inner.compact_active = true;
            inner.compact_id = id.clone();
            inner.compact_before_tokens = before;
            inner.compact_instructions = trimmed_instructions.clone();
            id
        };
        let event = Part::SystemEvent(SystemEventPart {
            kind: "compact_started".to_owned(),
            title: COMPACT_STARTED_TITLE.to_owned(),
            detail: truncate_runes(&trimmed_instructions, 48),
            is_error: false,
        });
        let seq = self
            .append_message(Role::System, &compact_id, model, vec![event], 0)
            .map(|message| message.seq)
            .unwrap_or(0);
        {
            let mut inner = lock(&self.inner);
            if inner.compact_id == compact_id {
                inner.compact_seq = seq;
            }
        }
        self.set_running(true, 0);
        Ok((seq, compact_id))
    }

    /// 结束压缩：把 `compact_started` 事件改写成完成/失败事件并清空草稿。
    pub fn finish_compact(&self, model: &str, error_message: &str, after_tokens: u64) {
        use crate::session::compact::{
            COMPACT_COMPLETED_TITLE, COMPACT_FAILED_TITLE, compact_completed_detail,
        };
        let (seq, compact_id, before, instructions) = {
            let mut inner = lock(&self.inner);
            if !inner.compact_active {
                return;
            }
            let state = (
                inner.compact_seq,
                inner.compact_id.clone(),
                inner.compact_before_tokens,
                inner.compact_instructions.clone(),
            );
            inner.compact_active = false;
            inner.compact_seq = 0;
            inner.compact_id.clear();
            inner.compact_before_tokens = 0;
            inner.compact_instructions.clear();
            state
        };
        let event = if !error_message.trim().is_empty() {
            SystemEventPart {
                kind: "compact_failed".to_owned(),
                title: COMPACT_FAILED_TITLE.to_owned(),
                detail: error_message.trim().to_owned(),
                is_error: true,
            }
        } else {
            SystemEventPart {
                kind: "compact_completed".to_owned(),
                title: COMPACT_COMPLETED_TITLE.to_owned(),
                detail: compact_completed_detail(before, after_tokens, &instructions),
                is_error: false,
            }
        };
        let part = Part::SystemEvent(event);
        if seq > 0 {
            let _ = self.update_message(seq, Role::System, &compact_id, model, vec![part], 0);
        } else {
            let _ = self.append_message(Role::System, &compact_id, model, vec![part], 0);
        }
        self.update_draft_coalesced(
            StreamingDraft {
                active: false,
                model: model.to_owned(),
                ..Default::default()
            },
            0,
        );
        self.flush_draft_now();
        self.set_running(false, 0);
    }
}
