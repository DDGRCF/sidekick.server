//! 启动准入、历史恢复和进程创建。
use super::{
    AcpSession, AcpSpec, Arc, BridgeService, ClaudeSession, CodexSession, Duration, LaunchSpec,
    LocalError, MAX_MANAGED_AGENT_SESSIONS, ManagedAgent, Message, ResumeKey, Session, StartGuard,
    StdChild, admission_fits, live_session, lock, resume_budget, resume_fits,
};

impl BridgeService {
    // 固定按 agents → starting 加锁。仅保留占位跨磁盘读取与握手。
    pub(super) fn reserve_start(
        &self,
        sid: &str,
        tool: &str,
        resume: &str,
        native: bool,
    ) -> Result<StartGuard<'_>, LocalError> {
        let mut agents = lock(&self.agents);
        agents.retain(|_, a| !a.agent().is_closed());
        let mut starting = lock(&self.starting);
        if agents.contains_key(sid) || starting.contains_key(sid) {
            return Err(LocalError::unavailable(
                "session already active or starting",
            ));
        }
        let key = (!resume.is_empty()).then(|| ResumeKey {
            tool: tool.to_owned(),
            conversation: resume.to_owned(),
        });
        if let Some(ref target) = key
            && (starting.values().flatten().any(|k| k == target)
                || live_session(&agents, tool, resume).is_some())
        {
            return Err(LocalError::unavailable(
                "conversation already active or starting",
            ));
        }
        if native && agents.len() + starting.len() >= MAX_MANAGED_AGENT_SESSIONS {
            return Err(LocalError::unavailable("native Agent capacity reached"));
        }
        if native {
            let pending = starting
                .values()
                .flatten()
                .chain(key.iter())
                .fold(0usize, |sum, k| sum.saturating_add(resume_budget(&k.tool)));
            let used = agents.values().fold(0usize, |sum, agent| {
                let memory = agent.agent().session().memory_usage();
                sum.saturating_add(memory.message_bytes)
                    .saturating_add(memory.subscriber_queue_bytes)
                    .saturating_add(memory.draft_bytes)
            });
            if !admission_fits(used, pending) {
                return Err(LocalError::unavailable(
                    "active sessions exceed memory budget",
                ));
            }
        }
        starting.insert(sid.to_owned(), key);
        Ok(StartGuard {
            starting: &self.starting,
            sid: sid.to_owned(),
        })
    }

    pub(super) fn resume_messages(
        &self,
        tool: &str,
        conv: &str,
        workspace: &std::path::Path,
        home: &str,
    ) -> Result<(Vec<Message>, Option<crate::frames::ContextUsage>), LocalError> {
        if conv.is_empty() {
            return Ok((Vec::new(), None));
        }
        let (handle, _) = self
            .history
            .find(tool, conv)
            .map_err(Self::map_history_error)?;
        if !handle.resumable
            || handle.conversation_id != conv
            || handle.provider != tool
            || self.resolve_workspace(&handle.cwd, home).ok().as_deref() != Some(workspace)
        {
            return Err(LocalError::forbidden(
                "conversation does not belong to this workspace",
            ));
        }
        let snapshot = self
            .history
            .snapshot(&handle)
            .map_err(Self::map_history_error)?;
        if !resume_fits(tool, &snapshot) {
            return Err(LocalError::unavailable(
                "conversation exceeds resume budget",
            ));
        }
        if snapshot.iter().enumerate().any(|(i, m)| {
            m.seq != i as u64 + 1 || (!m.conversation_id.is_empty() && m.conversation_id != conv)
        }) {
            return Err(LocalError::invalid(
                "inconsistent history identity or sequence",
            ));
        }
        let usage = if tool == "opencode" {
            crate::history::opencode::context_usage(&handle.path, conv).map(|(_, _, usage)| usage)
        } else {
            crate::runtime::usage::read_transcript_snapshot(tool, &handle.path).usage
        };
        Ok((Arc::unwrap_or_clone(snapshot), usage))
    }

    // 已有订阅持有自己的句柄，可以继续读到 Closed。新操作只绑定存活的实例。
    pub(super) fn launch_reserved(
        &self,
        launch: LaunchSpec,
        mode: crate::frames::RuntimeMode,
        initial_usage: Option<crate::frames::ContextUsage>,
    ) -> Result<Session, LocalError> {
        let sid = launch.sid.clone();
        let tool = launch.tool.clone();
        let cwd = launch.cwd.clone();
        let resume = launch.resume_conversation.clone();
        let (program, args) = launch_command(&tool, &resume, mode)?;
        let mut child =
            StdChild::spawn(&program, &args, &cwd, &[]).map_err(Self::map_runtime_error)?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| LocalError::internal("Agent stdout is unavailable"))?;
        let managed = match tool.as_str() {
            "codex" => ManagedAgent::Codex(
                CodexSession::start(
                    launch,
                    Box::new(child),
                    stdout,
                    mode,
                    Duration::from_secs(30),
                )
                .map_err(Self::map_runtime_error)?,
            ),
            "claude" => ManagedAgent::Claude(
                ClaudeSession::start(
                    launch,
                    Box::new(child),
                    stdout,
                    mode,
                    Duration::from_secs(30),
                )
                .map_err(Self::map_runtime_error)?,
            ),
            "pi" | "omp" => ManagedAgent::Pi(crate::runtime::pi::PiSession::start(
                launch,
                Box::new(child),
                stdout,
                Duration::from_secs(10),
            )),
            _ => {
                let acp = AcpSpec::for_tool(&tool)
                    .ok_or_else(|| LocalError::unsupported("native Agent driver is unavailable"))?;
                ManagedAgent::Acp(
                    AcpSession::start(
                        launch,
                        acp,
                        Box::new(child),
                        stdout,
                        Duration::from_secs(30),
                    )
                    .map_err(Self::map_runtime_error)?,
                )
            }
        };
        // 已加载的历史 id 不能替代真实的 Pi 启动确认。身份不符时保留原终端。
        if tool == "pi"
            && let ManagedAgent::Pi(pi) = &managed
            && (!pi.identity_confirmed
                || (!resume.is_empty() && pi.agent().session().conversation_id() != resume))
        {
            managed.close("Pi identity unavailable");
            return Err(LocalError::unavailable("Pi 未确认会话编号，请重试"));
        }
        if managed.agent().is_closed() {
            return Err(LocalError::unavailable("Agent exited during startup"));
        }
        if let Some(usage) = initial_usage {
            managed
                .agent()
                .session()
                .update_context(Box::new(usage), true);
        }
        if let ManagedAgent::Codex(codex) = &managed {
            codex.ensure_catalog();
        }
        let session = Self::runtime_session(&managed);
        let runtime = managed.agent();
        lock(&self.agents).insert(sid, managed);
        if tool == "antigravity" {
            self.refresh_quota(&runtime);
        }
        Ok(session)
    }
}
pub(super) fn launch_command(
    tool: &str,
    resume: &str,
    mode: crate::frames::RuntimeMode,
) -> Result<(String, Vec<String>), LocalError> {
    match tool {
        "codex" => Ok(("codex".to_owned(), vec!["app-server".to_owned()])),
        "pi" => {
            let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
            if !resume.is_empty() {
                args.push("--session".to_owned());
                args.push(resume.to_owned());
            }
            Ok(("pi".to_owned(), args))
        }
        "omp" => {
            let approval = match mode {
                crate::frames::RuntimeMode::FullAccess => "yolo",
                crate::frames::RuntimeMode::AutoAcceptEdits | crate::frames::RuntimeMode::Auto => {
                    "write"
                }
                _ => "always-ask-cached",
            };
            let mut args = vec![
                "--mode".to_owned(),
                "rpc".to_owned(),
                "--approval-mode".to_owned(),
                approval.to_owned(),
            ];
            if !resume.is_empty() {
                args.push("--resume".to_owned());
                args.push(resume.to_owned());
            }
            Ok(("omp".to_owned(), args))
        }
        "claude" => {
            let mut args = vec![
                "--print".to_owned(),
                "--verbose".to_owned(),
                "--input-format".to_owned(),
                "stream-json".to_owned(),
                "--output-format".to_owned(),
                "stream-json".to_owned(),
                "--include-partial-messages".to_owned(),
                "--permission-prompts".to_owned(),
                "host".to_owned(),
            ];
            if !resume.is_empty() {
                args.push("--resume".to_owned());
                args.push(resume.to_owned());
            }
            Ok(("claude".to_owned(), args))
        }
        _ => {
            let acp = AcpSpec::for_tool(tool)
                .ok_or_else(|| LocalError::unsupported("native Agent driver is unavailable"))?;
            Ok((
                acp.binary.to_owned(),
                acp.args.iter().map(|arg| (*arg).to_owned()).collect(),
            ))
        }
    }
}

pub(super) fn binary_for_tool(tool: &str) -> String {
    let canonical = crate::runtime::local_thinking::canonical_tool(tool);
    match canonical.as_str() {
        "antigravity" => "agy".to_owned(),
        _ => canonical,
    }
}

pub(super) fn executable_available(program: &str) -> bool {
    let candidate = if program.contains('/') {
        std::path::PathBuf::from(program)
    } else {
        let Some(paths) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&paths)
            .map(|directory| directory.join(program))
            .find(|path| path.is_file())
            .unwrap_or_default()
    };
    if !candidate.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(candidate)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}
