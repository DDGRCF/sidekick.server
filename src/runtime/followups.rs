//! Codex 和 Claude 没有独立的排队输入通道。按会话持有，轮末只唤醒一个交接任务。
//! 读线程不能等待自己要转交的 RPC 响应。输入锁在工作线程里获取，先于队列锁。

use super::{AgentSession, RuntimeError, claude::ClaudeSession, codex::CodexSession, lock, usage};
use std::collections::VecDeque;
use std::sync::{Arc, Weak};

pub(crate) enum Target {
    Codex(Weak<CodexSession>),
    Claude(Weak<ClaudeSession>),
}

impl Target {
    fn write(self, text: &str) -> Result<(), RuntimeError> {
        match self {
            Self::Codex(s) => s.upgrade().ok_or(RuntimeError::Closed)?.send_now(text),
            Self::Claude(s) => s.upgrade().ok_or(RuntimeError::Closed)?.send_now(text),
        }
    }
}

impl AgentSession {
    pub(crate) fn queue_input(&self, text: &str, target: Target) -> Result<(), RuntimeError> {
        let _gate = lock(&self.input_gate);
        let mut queue = lock(&self.followups);
        if self.is_closed() || self.inner.is_compact_active() {
            return Err(RuntimeError::QueueUnavailable);
        }
        if queue.is_empty() && !self.inner.config().is_running {
            drop(queue);
            return target.write(text);
        }
        if queue.len() >= 16
            || text.len() > 256 * 1024 - queue.iter().map(|(s, _)| s.len()).sum::<usize>()
        {
            return Err(RuntimeError::QueueUnavailable);
        }
        queue.push_back((text.to_owned(), target));
        Ok(())
    }

    pub(crate) fn cancel_followups(&self) {
        let pending: VecDeque<_> = lock(&self.followups).drain(..).map(|(s, _)| s).collect();
        self.note_cancelled(pending, usage::unix_ms_now());
    }

    pub(super) fn advance_followups(self: &Arc<Self>) {
        if lock(&self.followups).is_empty() {
            return;
        }
        let agent = Arc::clone(self);
        if std::thread::Builder::new()
            .name("next-input".into())
            .spawn(move || {
                let _gate = lock(&agent.input_gate);
                if agent.is_closed() || agent.inner.config().is_running {
                    return;
                }
                let next = lock(&agent.followups).pop_front();
                if let Some((text, target)) = next
                    && target.write(&text).is_err()
                {
                    let now = usage::unix_ms_now();
                    agent.note_unknown(text, now);
                    agent.cancel_followups();
                }
            })
            .is_err()
        {
            self.cancel_followups();
        }
    }
}
