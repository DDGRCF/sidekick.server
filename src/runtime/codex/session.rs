//! 进程握手、输入提交和中断。
use super::{CodexDriver, RuntimeMode};
/// Codex app-server 会话编排：用 JSON-RPC 请求把握手与轮次串起来。
///
/// 与基线的 `startCodexRPC` 对应：`initialize` → `initialized` →
/// `thread/start`（新会话）或 `thread/resume`（恢复）。恢复失败时**不新建会话**，
/// 直接关闭并返回错误。
pub struct CodexSession {
    pub(super) catalog_attempt: std::sync::Mutex<Option<std::time::Instant>>,
    pub(super) agent: std::sync::Arc<crate::runtime::AgentSession>,
    timeout: std::time::Duration,
}

impl CodexSession {
    /// 启动并完成握手。
    ///
    /// # Errors
    /// 握手请求失败、恢复的会话不存在（响应缺 thread id）、或进程提前退出时返回错误。
    pub fn start(
        spec: crate::runtime::LaunchSpec,
        child: Box<dyn crate::runtime::ChildProcess>,
        stdout: Box<dyn std::io::BufRead + Send>,
        mode: RuntimeMode,
        timeout: std::time::Duration,
    ) -> Result<std::sync::Arc<Self>, crate::runtime::RuntimeError> {
        let resume = spec.resume_conversation.clone();
        let cwd = spec.cwd.clone();
        let driver = CodexDriver::new(mode);
        let agent = crate::runtime::AgentSession::start(spec, Box::new(driver), child, stdout);

        let handshake = crate::runtime::handshake::Handshake::new(&agent, timeout);
        let initialize_id = agent.next_request_id();
        handshake.request(
            "codex initialize",
            &CodexDriver::initialize_line(initialize_id),
            initialize_id,
        )?;
        handshake.notify(&CodexDriver::initialized_line())?;

        let thread_id = agent.next_request_id();
        let line = if resume.is_empty() {
            CodexDriver::thread_start_line(thread_id, &cwd)
        } else {
            CodexDriver::thread_resume_line(thread_id, &resume)
        };
        let response = handshake.request("codex thread", &line, thread_id)?;
        let applied = agent.with_driver(|driver| {
            let driver = driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>());
            match driver {
                Some(driver) => driver.apply_thread_response(&response),
                None => None,
            }
        });
        let Some(bound) =
            applied.filter(|id| !id.trim().is_empty() && (resume.is_empty() || *id == resume))
        else {
            agent.close("codex thread response missing id");
            return Err(crate::runtime::RuntimeError::Unsupported(
                "codex thread response missing thread id".to_owned(),
            ));
        };
        agent.session().set_conversation_id(&bound, 0);
        if let Some(model) = response["result"]["model"].as_str() {
            agent.session().update_activity(false, model, 0);
        }
        if let Some(level) = response["result"]["reasoningEffort"].as_str() {
            agent
                .session()
                .configure("", level, RuntimeMode::Unspecified, 0);
        }
        Ok(std::sync::Arc::new(Self {
            agent,
            timeout,
            catalog_attempt: std::sync::Mutex::new(None),
        }))
    }

    /// 受管的会话状态机。
    pub fn agent(&self) -> std::sync::Arc<crate::runtime::AgentSession> {
        std::sync::Arc::clone(&self.agent)
    }

    /// 当前 thread id。
    pub fn thread_id(&self) -> String {
        self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>())
                .map(|driver| driver.thread_id().to_owned())
                .unwrap_or_default()
        })
    }

    /// 发送一轮用户输入（`turn/start`）。
    ///
    /// # Errors
    /// 会话已关闭、请求失败或超时时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.submit(text, || self.send_now(text))
    }

    fn send_now(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.stop_batch();
        let id = self.agent.next_request_id();
        let line = self
            .agent
            .with_driver(|driver| {
                driver
                    .as_any_mut()?
                    .downcast_mut::<CodexDriver>()
                    .map(|d| d.submit_line(id, text))
            })
            .ok_or_else(|| {
                crate::runtime::RuntimeError::Unsupported("codex driver unavailable".into())
            })?;
        let response = self
            .agent
            .rpc_request(&line, id, self.timeout)
            .inspect_err(|_| {
                self.agent.with_driver(|driver| {
                    if let Some(d) = driver
                        .as_any_mut()
                        .and_then(|d| d.downcast_mut::<CodexDriver>())
                    {
                        d.discard_prompt(id);
                    }
                });
            })?;
        if !response["error"].is_null() || response.get("result").is_none() {
            self.agent.with_driver(|driver| {
                if let Some(d) = driver
                    .as_any_mut()
                    .and_then(|d| d.downcast_mut::<CodexDriver>())
                {
                    d.discard_prompt(id);
                }
            });
            return Err(crate::runtime::RuntimeError::Unsupported(format!(
                "codex turn/start: {}",
                response["error"]
            )));
        }
        Ok(())
    }

    /// 中断当前轮次。
    ///
    /// # Errors
    /// 没有进行中的轮次或写入失败时返回错误。
    pub fn interrupt(&self) -> Result<(), crate::runtime::RuntimeError> {
        let id = self.agent.next_request_id();
        let line = self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>())
                .and_then(|driver| driver.interrupt_line(id))
        });
        let Some(line) = line else {
            return Err(crate::runtime::RuntimeError::Unsupported(
                "interrupt: 没有进行中的轮次".to_owned(),
            ));
        };
        self.agent.rpc_request(&line, id, self.timeout)?;
        Ok(())
    }

    /// 回复服务端请求（审批/提问）。
    ///
    /// # Errors
    /// 请求不存在或写入失败时返回错误。
    pub fn respond(
        &self,
        request_id: &str,
        decision: &str,
    ) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.respond_decision(request_id, decision)
    }

    /// 关闭会话与子进程。
    pub fn close(&self, reason: &str) {
        self.agent.close(reason);
    }
}
