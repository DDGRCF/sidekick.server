//! 启动准入、历史恢复和进程创建。
use super::{
    AcpSession, AcpSpec, Arc, BridgeService, ClaudeSession, CodexSession, Duration, LaunchSpec,
    LocalError, MAX_MANAGED_AGENT_SESSIONS, ManagedAgent, Message, ResumeKey, Session, StartGuard,
    StdChild, admission_fits, live_session, lock, resume_budget, resume_tail,
};

#[derive(Default)]
pub(super) struct ResumeSeed {
    pub(super) messages: Vec<Message>,
    pub(super) usage: crate::runtime::usage::TranscriptSnapshot,
    pub(super) rollout: Option<std::path::PathBuf>,
}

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
    ) -> Result<ResumeSeed, LocalError> {
        if conv.is_empty() {
            return Ok(ResumeSeed::default());
        }
        let (handle, _) = self
            .history
            .find(tool, conv)
            .map_err(Self::map_history_error)?;
        if !handle.resumable {
            return Err(LocalError::forbidden("此历史会话仅支持查看"));
        }
        if handle.conversation_id != conv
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
        if snapshot.iter().enumerate().any(|(i, m)| {
            m.seq != i as u64 + 1 || (!m.conversation_id.is_empty() && m.conversation_id != conv)
        }) {
            return Err(LocalError::invalid(
                "inconsistent history identity or sequence",
            ));
        }
        let tail = resume_tail(tool, &snapshot);
        if tail.is_empty() && !snapshot.is_empty() {
            return Err(LocalError::unavailable(
                "conversation exceeds resume budget",
            ));
        }
        let messages = if tail.len() == snapshot.len() {
            Arc::unwrap_or_clone(snapshot)
        } else {
            tail.to_vec()
        };
        let usage = if tool == "opencode" {
            crate::history::opencode::context_usage(&handle.path, conv)
                .map(crate::runtime::usage::TranscriptSnapshot::opencode)
                .unwrap_or_default()
        } else if tool == "devin" {
            crate::runtime::usage::TranscriptSnapshot {
                usage: crate::history::devin::context_usage(&handle.path, conv),
                ..Default::default()
            }
        } else {
            crate::runtime::usage::read_transcript_snapshot(tool, &handle.path)
        };
        // 文件来自已校验编号、工具和工作区的本机历史句柄，拒绝客户端路径。
        let rollout =
            if tool == "codex" {
                handle.path.canonicalize().ok().filter(|file| {
                    file.is_file()
                        && self.history.roots("codex").iter().any(|root| {
                            root.canonicalize().is_ok_and(|root| file.starts_with(root))
                        })
                })
            } else {
                None
            };
        Ok(ResumeSeed {
            messages,
            usage,
            rollout,
        })
    }

    // 已有订阅持有自己的句柄，可以继续读到 Closed。新操作只绑定存活的实例。
    pub(super) fn launch_reserved(
        &self,
        launch: LaunchSpec,
        mode: crate::frames::RuntimeMode,
        initial_usage: crate::runtime::usage::TranscriptSnapshot,
        rollout: Option<std::path::PathBuf>,
        fork: Option<&str>,
    ) -> Result<Session, LocalError> {
        let sid = launch.sid.clone();
        let tool = launch.tool.clone();
        let cwd = launch.cwd.clone();
        let resume = launch.resume_conversation.clone();
        let (program, args) = launch_command(&tool, &resume, mode)?;
        let ui = self.ui_launch(&sid)?;
        if program == "agy" {
            crate::runtime::agy_keyring::retry_if_needed(
                &crate::runtime::quota_providers::default_home(),
            );
        }
        let mut child =
            StdChild::spawn(&program, &args, &cwd, &ui.env).map_err(Self::map_runtime_error)?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| LocalError::internal("Agent stdout is unavailable"))?;
        let managed = match tool.as_str() {
            "codex" => ManagedAgent::Codex(
                CodexSession::start_with_rollout(
                    launch,
                    rollout.as_deref(),
                    fork,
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
        // 原生记录独立存放，避免将退出的 RPC 会话误认为同 SID 的终端。
        if managed
            .agent()
            .session()
            .bind_storage(self.state_dir.join("runtime"))
            .is_err()
        {
            managed.close("session storage unavailable");
            return Err(LocalError::internal("无法保存原生会话绑定"));
        }
        if tool == "omp" {
            // OMP 仅支持启动参数，不宣称可以在会话中切换。
            use crate::frames::RuntimeMode;
            let applied = match mode {
                RuntimeMode::FullAccess => RuntimeMode::FullAccess,
                RuntimeMode::AutoAcceptEdits | RuntimeMode::Auto => RuntimeMode::AutoAcceptEdits,
                _ => RuntimeMode::ApprovalRequired,
            };
            managed.agent().session().publish_access(applied, &[]);
        }
        let runtime = managed.agent();
        if initial_usage.usage.is_some() {
            runtime.with_driver(|_| {
                let session = runtime.session();
                if initial_usage.matches_model(&tool, &session.config().model)
                    && let Some(usage) = initial_usage.usage
                {
                    session.update_context(Box::new(usage), true);
                }
            });
        }
        if let ManagedAgent::Codex(codex) = &managed {
            codex.ensure_catalog();
        }
        let session = Self::runtime_session(&managed);
        if let Some(binding) = ui.binding {
            let _ = runtime.ui_binding.set(binding);
        }
        lock(&self.agents).insert(sid, managed);
        if tool == "antigravity" {
            self.agy_catalog.ensure(&runtime);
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
                binary_for_tool(tool),
                acp.args.iter().map(|arg| (*arg).to_owned()).collect(),
            ))
        }
    }
}

pub(super) use crate::bridge::workspace_context::binary_for_tool;

pub(super) fn executable_available(program: &str) -> bool {
    use crate::runtime::is_executable;
    if program.contains('/') {
        return is_executable(std::path::Path::new(program));
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| is_executable(&dir.join(program)))
    })
}
