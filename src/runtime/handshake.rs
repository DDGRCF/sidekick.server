//! Codex 与 ACP 的启动请求共享一个等待预算。仅适用于启动失败必须关闭子进程的协议。

use super::{AgentSession, RuntimeError};
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) struct Handshake<'a> {
    agent: &'a AgentSession,
    start: Instant,
    budget: Duration,
}

impl<'a> Handshake<'a> {
    pub(super) fn new(agent: &'a AgentSession, budget: Duration) -> Self {
        Self {
            agent,
            start: Instant::now(),
            budget,
        }
    }

    pub(super) fn request(&self, stage: &str, line: &str, id: u64) -> Result<Value, RuntimeError> {
        let remaining = self.budget.saturating_sub(self.start.elapsed());
        if remaining.is_zero() {
            self.agent.close(stage);
            return Err(RuntimeError::TimedOut(stage.to_owned()));
        }
        self.agent
            .rpc_request(line, id, remaining)
            .and_then(|reply| {
                if !reply["error"].is_null() {
                    return Err(RuntimeError::Unsupported(format!("{stage} rejected")));
                }
                Ok(reply)
            })
            .inspect_err(|_| self.agent.close(stage))
    }

    pub(super) fn notify(&self, line: &str) -> Result<(), RuntimeError> {
        self.agent
            .write_raw(line)
            .inspect_err(|_| self.agent.close("initialized notification failed"))
    }
}
