//! Codex 与 ACP 的启动请求共享等待预算。诊断只保留固定文案和数字错误码。

use super::{AgentSession, RuntimeError};
use serde_json::Value;
use std::time::{Duration, Instant};

/// 握手失败的安全摘要。原始 RPC 错误可能含路径、凭据或对话内容，不得转发。
#[derive(Debug)]
pub struct StartupFailure {
    tool: &'static str,
    stage: &'static str,
    reason: &'static str,
    code: Option<i64>,
}

impl std::fmt::Display for StartupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}失败，{}", self.tool, self.stage, self.reason)?;
        if let Some(code) = self.code {
            write!(f, "（{code}）")?;
        }
        Ok(())
    }
}

pub(super) struct Handshake<'a> {
    agent: &'a AgentSession,
    tool: &'static str,
    start: Instant,
    budget: Duration,
}

impl<'a> Handshake<'a> {
    pub(super) fn new(agent: &'a AgentSession, tool: &'static str, budget: Duration) -> Self {
        Self {
            agent,
            tool,
            start: Instant::now(),
            budget,
        }
    }

    fn fail(&self, stage: &'static str, reason: &'static str, code: Option<i64>) -> RuntimeError {
        self.agent.close("agent startup failed");
        RuntimeError::Startup(StartupFailure {
            tool: self.tool,
            stage,
            reason,
            code,
        })
    }

    fn transport(&self, stage: &'static str, error: RuntimeError) -> RuntimeError {
        match error {
            RuntimeError::TimedOut(_) => {
                self.agent.close("agent startup timeout");
                RuntimeError::TimedOut(format!("{} {}超时", self.tool, stage))
            }
            RuntimeError::Closed | RuntimeError::Unsupported(_) => {
                self.fail(stage, "进程退出或连接关闭", None)
            }
            _ => self.fail(stage, "无法与进程通信", None),
        }
    }

    pub(super) fn request(
        &self,
        stage: &'static str,
        line: &str,
        id: u64,
    ) -> Result<Value, RuntimeError> {
        let reply = self.exchange(stage, line, id)?;
        self.accept(stage, reply)
    }

    // 允许协议驱动在关闭进程前处理有确定恢复路径的错误，仍共用原截止时间。
    pub(super) fn exchange(
        &self,
        stage: &'static str,
        line: &str,
        id: u64,
    ) -> Result<Value, RuntimeError> {
        let remaining = self.budget.saturating_sub(self.start.elapsed());
        if remaining.is_zero() {
            return Err(self.transport(stage, RuntimeError::TimedOut(String::new())));
        }
        self.agent
            .rpc_request(line, id, remaining)
            .map_err(|e| self.transport(stage, e))
    }

    pub(super) fn accept(&self, stage: &'static str, reply: Value) -> Result<Value, RuntimeError> {
        let error = &reply["error"];
        if !error.is_null() {
            let code = error["code"].as_i64();
            let message = error["message"].as_str().unwrap_or_default();
            let reason = if message.starts_with("no rollout found for thread id") {
                "未找到历史记录，请刷新历史列表"
            } else if message.eq_ignore_ascii_case("aborted")
                || message.eq_ignore_ascii_case("abort")
            {
                "工具中止了请求"
            } else if code == Some(-32601) {
                "当前工具版本不支持此操作"
            } else if code == Some(-32602) {
                "工具拒绝了请求参数"
            } else if code == Some(401) || message.eq_ignore_ascii_case("authentication required") {
                "需要重新登录"
            } else {
                "工具拒绝了请求"
            };
            return Err(self.fail(stage, reason, code));
        }
        Ok(reply)
    }

    pub(super) fn notify(&self, line: &str) -> Result<(), RuntimeError> {
        self.agent
            .write_raw(line)
            .map_err(|e| self.transport("初始化确认", e))
    }

    pub(super) fn bind(&self, id: Option<String>, resume: &str) -> Result<String, RuntimeError> {
        let stage = if resume.is_empty() {
            "新建会话"
        } else {
            "恢复会话"
        };
        match id {
            Some(id) if !id.trim().is_empty() => {
                if !resume.is_empty() && id != resume {
                    return Err(self.fail(stage, "返回的会话编号不匹配，已停止连接", None));
                }
                Ok(id)
            }
            _ => Err(self.fail(stage, "工具未返回会话编号", None)),
        }
    }
}
