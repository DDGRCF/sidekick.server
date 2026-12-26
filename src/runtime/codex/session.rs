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
        Self::start_with_rollout(spec, None, None, child, stdout, mode, timeout)
    }

    pub(crate) fn start_with_rollout(
        spec: crate::runtime::LaunchSpec,
        rollout: Option<&std::path::Path>,
        fork: Option<&str>,
        child: Box<dyn crate::runtime::ChildProcess>,
        stdout: Box<dyn std::io::BufRead + Send>,
        mode: RuntimeMode,
        timeout: std::time::Duration,
    ) -> Result<std::sync::Arc<Self>, crate::runtime::RuntimeError> {
        let mut spec = spec;
        let mut inherited = fork.map(|_| std::mem::take(&mut spec.initial_messages));
        let resume = spec.resume_conversation.clone();
        let path = rollout
            .filter(|_| !resume.is_empty())
            .and_then(std::path::Path::to_str);
        let cwd = spec.cwd.clone();
        let driver = CodexDriver::new(mode);
        let agent = crate::runtime::AgentSession::start(spec, Box::new(driver), child, stdout);

        let handshake = crate::runtime::handshake::Handshake::new(&agent, "Codex", timeout);
        let initialize_id = agent.next_request_id();
        handshake.request(
            "初始化",
            &CodexDriver::initialize_line(initialize_id),
            initialize_id,
        )?;
        handshake.notify(&CodexDriver::initialized_line())?;

        let thread_id = agent.next_request_id();
        let response = if let Some(parent) = fork {
            let line = serde_json::json!({"jsonrpc":"2.0","id":thread_id,"method":"thread/fork",
                "params":{"threadId":parent,"cwd":cwd,"excludeTurns":true}});
            handshake.request("派生会话", &line.to_string(), thread_id)?
        } else if resume.is_empty() {
            handshake.request(
                "新建会话",
                &CodexDriver::thread_start_line(thread_id, &cwd),
                thread_id,
            )?
        } else {
            let reply = handshake.exchange(
                "恢复会话",
                &CodexDriver::thread_resume_line(thread_id, &resume),
                thread_id,
            )?;
            // 只有明确找不到编号时才重试一次。超时、权限错误、编号不符均不得另开会话。
            if let Some(path) = path
                && reply["error"]["code"].as_i64() == Some(-32600)
                && reply["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("no rollout found for thread id"))
            {
                let id = agent.next_request_id();
                handshake.request(
                    "按历史文件恢复会话",
                    &CodexDriver::resume_line(id, &resume, Some(path)),
                    id,
                )?
            } else {
                handshake.accept("恢复会话", reply)?
            }
        };
        let applied = agent.with_driver(|driver| {
            let driver = driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>());
            match driver {
                Some(driver) => {
                    let bound = driver
                        .apply_thread_response(&response)
                        .filter(|id| Some(id.as_str()) != fork);
                    driver.access.bind(&agent.session(), &response["result"]);
                    bound
                }
                None => None,
            }
        });
        let bound = handshake.bind(applied, &resume)?;
        agent.session().set_conversation_id(&bound, 0);
        if let Some(name) = response["result"]["thread"]["name"].as_str() {
            agent.session().set_native_title(name);
        }
        if let Some(mut messages) = inherited.take() {
            let first = messages.first().map_or(1, |m| m.seq.max(1));
            for message in &mut messages {
                message.conversation_id.clone_from(&bound);
            }
            agent.session().seed_from(messages, first, 0);
        }
        if let Some(model) = response["result"]["model"].as_str() {
            agent.session().update_activity(false, model, 0);
        }
        if let Some(level) = response["result"]["reasoningEffort"].as_str() {
            agent.session().configure("", level, 0);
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

    pub(in crate::runtime) fn send_now(
        &self,
        text: &str,
    ) -> Result<(), crate::runtime::RuntimeError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{ChildProcess, LaunchSpec, RuntimeError};
    use serde_json::{Value, json};

    struct Unindexed(std::io::PipeWriter, usize);

    impl ChildProcess for Unindexed {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            use std::io::Write;
            let req: Value = serde_json::from_str(line).map_err(|_| RuntimeError::Closed)?;
            let id = &req["id"];
            let args = &req["params"];
            self.1 += 1;
            let reply = match (self.1, req["method"].as_str()) {
                (1, Some("initialize")) if args["capabilities"]["experimentalApi"] == true => {
                    json!({"id":id,"result":{}})
                }
                (2, Some("initialized")) => return Ok(()),
                (3, Some("thread/fork"))
                    if args["threadId"] == "parent" && args["excludeTurns"] == true =>
                {
                    json!({"id":id,"result":{"thread":{"id":"branch"}}})
                }
                (3, Some("thread/resume")) if args.get("path").is_none() => {
                    json!({"id":id,"error":{"code":-32600,"message":"no rollout found for thread id test"}})
                }
                (4, Some("thread/resume"))
                    if args["path"] == "/tmp/test.jsonl"
                        && args["threadId"] == "test"
                        && args["excludeTurns"] == true =>
                {
                    json!({"id":id,"result":{"thread":{"id":"test"},"approvalPolicy":"on-request","sandbox":{"type":"readOnly"}}})
                }
                (5, Some("thread/settings/update"))
                    if args["threadId"] == "test"
                        && args["approvalPolicy"] == "never"
                        && args["sandboxPolicy"]["type"] == "dangerFullAccess" =>
                {
                    let update = json!({"method":"thread/settings/updated","params":{"threadId":"test","threadSettings":args}});
                    writeln!(self.0, "{update}").map_err(|_| RuntimeError::Closed)?;
                    json!({"id":id,"result":{}})
                }
                (6, Some("thread/settings/update")) => {
                    json!({"id":id,"error":{"message":"denied"}})
                }
                (7, Some("thread/settings/update")) => {
                    let other = json!({"method":"thread/settings/updated","params":{"threadId":"other","threadSettings":args}});
                    writeln!(self.0, "{other}").map_err(|_| RuntimeError::Closed)?;
                    json!({"id":id,"result":{}})
                }
                _ => return Err(RuntimeError::Closed),
            };
            writeln!(self.0, "{reply}").map_err(|_| RuntimeError::Closed)
        }
        fn kill(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }
    }

    #[test]
    fn fork_binds_new_thread() -> Result<(), Box<dyn std::error::Error>> {
        let (reader, writer) = std::io::pipe()?;
        let spec = LaunchSpec {
            sid: "sid".into(),
            tool: "codex".into(),
            cwd: "/tmp".into(),
            instance_id: "instance".into(),
            resume_conversation: String::new(),
            initial_messages: Vec::new(),
            now_ms: 1,
        };
        let session = CodexSession::start_with_rollout(
            spec,
            None,
            Some("parent"),
            Box::new(Unindexed(writer, 0)),
            Box::new(std::io::BufReader::new(reader)),
            RuntimeMode::ApprovalRequired,
            std::time::Duration::from_secs(2),
        )?;
        assert_eq!(session.thread_id(), "branch");
        session.close("done");
        Ok(())
    }

    #[test]
    fn missing_index_reuses_the_validated_rollout() -> Result<(), Box<dyn std::error::Error>> {
        let (reader, writer) = std::io::pipe()?;
        let spec = LaunchSpec {
            sid: "sid".into(),
            tool: "codex".into(),
            cwd: "/tmp".into(),
            instance_id: "instance".into(),
            resume_conversation: "test".into(),
            initial_messages: Vec::new(),
            now_ms: 1,
        };
        let session = CodexSession::start_with_rollout(
            spec,
            Some(std::path::Path::new("/tmp/test.jsonl")),
            None,
            Box::new(Unindexed(writer, 0)),
            Box::new(std::io::BufReader::new(reader)),
            RuntimeMode::ApprovalRequired,
            std::time::Duration::from_secs(2),
        )?;
        assert_eq!(session.thread_id(), "test");
        let runtime = session.agent();
        assert_eq!(
            runtime.session().config().runtime_mode,
            RuntimeMode::ApprovalRequired
        );
        runtime.session().set_running(true, 2);
        assert!(runtime.idle_access_guard().is_err());
        runtime.session().set_running(false, 3);
        session.change_access(RuntimeMode::FullAccess)?;
        assert!(session.change_access(RuntimeMode::Auto).is_err());
        assert_eq!(
            runtime.session().config().runtime_mode,
            RuntimeMode::FullAccess
        );
        // 只有回执和另一条会话的通知不能证明已经收紧权限。
        assert!(
            session
                .change_access(RuntimeMode::ApprovalRequired)
                .is_err()
        );
        assert_eq!(
            runtime.session().config().runtime_mode,
            RuntimeMode::Unspecified
        );
        session.close("done");
        Ok(())
    }
}
