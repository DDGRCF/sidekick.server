//! Bridge Service 的共享状态与历史能力接线。
//!
//! 这里先将既有历史注册表接到本地控制面。协议字段、socket 路径与现有命令名保持不变。

mod maintenance;
mod pi_terminal;
mod quotas;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::BridgeConfig;
use crate::frames::{ErrorCode, Key, Message, Session};
use crate::history::registry::Registry;
use crate::history::{HistoryError, ToolCfg};
use crate::local_rpc::{LocalBackend, LocalError};
use crate::mux::tmux::Tmux;
use crate::mux::{Backend, MuxError, ProcessRunner};
use crate::runtime::acp::{AcpSession, AcpSpec};
use crate::runtime::claude::ClaudeSession;
use crate::runtime::codex::CodexSession;
use crate::runtime::standard::StdChild;
use crate::runtime::{AgentSession, LaunchSpec, RuntimeError};
use crate::state;

/// 单个 Bridge 进程可同时监督的 native Agent 会话数。
const MAX_MANAGED_AGENT_SESSIONS: usize = 16;
const RESUME_BYTES: usize = 8 << 20;
const NATIVE_ADMISSION_BYTES: usize = 96 << 20;

// 只在启动路径统计，不在每次增量到达时扫描会话。按最坏情况预留在途恢复量。
fn admission_fits(used: usize, pending_bytes: usize) -> bool {
    used.saturating_add(pending_bytes) < NATIVE_ADMISSION_BYTES
}

fn resume_budget(tool: &str) -> usize {
    if tool == "codex" {
        crate::session::SESSION_MESSAGE_BYTES_BUDGET
    } else {
        RESUME_BYTES
    }
}

fn resume_fits(tool: &str, messages: &[Message]) -> bool {
    messages.len() <= crate::session::SESSION_MESSAGE_COUNT_LIMIT
        && crate::history::incremental::estimate_cost("", &[], messages)
            <= resume_budget(tool) as i64
}

#[derive(Clone)]
enum ManagedAgent {
    Codex(Arc<CodexSession>),
    Claude(Arc<ClaudeSession>),
    Acp(Arc<AcpSession>),
    Pi(Arc<crate::runtime::pi::PiSession>),
}

#[derive(PartialEq, Eq)]
struct ResumeKey {
    tool: String,
    conversation: String,
}

type Starting = Mutex<HashMap<String, Option<ResumeKey>>>;

struct StartGuard<'a> {
    starting: &'a Starting,
    sid: String,
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        lock(self.starting).remove(&self.sid);
    }
}

impl ManagedAgent {
    fn agent(&self) -> Arc<AgentSession> {
        match self {
            Self::Codex(session) => session.agent(),
            Self::Claude(session) => session.agent(),
            Self::Acp(session) => session.agent(),
            Self::Pi(session) => session.agent(),
        }
    }

    fn send_prompt(&self, text: &str) -> Result<(), RuntimeError> {
        match self {
            Self::Codex(session) => session.send_prompt(text),
            Self::Claude(session) => session.send_prompt(text),
            Self::Acp(session) => session.submit_prompt(text),
            Self::Pi(session) => session.send_prompt(text),
        }
    }

    fn close(&self, reason: &str) {
        match self {
            Self::Codex(session) => session.close(reason),
            Self::Claude(session) => session.close(reason),
            Self::Acp(session) => session.close(reason),
            Self::Pi(session) => session.close(reason),
        }
    }

    fn interrupt(&self) -> Result<(), RuntimeError> {
        match self {
            Self::Codex(session) => session.interrupt(),
            Self::Claude(session) => session.interrupt(),
            Self::Acp(session) => session.interrupt(),
            Self::Pi(session) => session.interrupt(),
        }
    }
}

/// 本地 Bridge Service 的首个可运行切片。
pub struct BridgeService {
    config: BridgeConfig,
    history: Registry,
    quotas: crate::runtime::quota_providers::ProviderQuotas,
    mux: Tmux,
    state_dir: PathBuf,
    agents: Arc<Mutex<HashMap<String, ManagedAgent>>>,
    starting: Starting,
    agent_defaults: Mutex<crate::bridge::agent_defaults::AgentDefaultStore>,
    media: crate::bridge::media::MediaStore,
    workspaces: Mutex<Vec<String>>,
    config_path: Mutex<Option<PathBuf>>,
    ptys: Mutex<HashMap<String, Arc<crate::bridge::pty_stream::PtyAttachment>>>,
}

impl BridgeService {
    /// 用 Bridge 配置创建历史注册表。
    pub fn new(config: BridgeConfig) -> Result<Self, crate::config::ConfigError> {
        let home = crate::home_from_env();
        let tool_configs = config
            .tools
            .iter()
            .map(|tool| {
                let mut tool_config = ToolCfg::default();
                tool_config.home.clone_from(&home);
                (tool.clone(), tool_config)
            })
            .collect::<HashMap<_, _>>();
        let state_dir = if config.state_dir.is_empty() {
            crate::config::default_bridge_data_dir()?
        } else {
            PathBuf::from(&config.state_dir)
        };
        let agent_defaults = crate::bridge::agent_defaults::AgentDefaultStore::new(&state_dir)
            .unwrap_or_else(|_| {
                crate::bridge::agent_defaults::AgentDefaultStore::empty(&state_dir)
            });
        let media = crate::bridge::media::MediaStore::new(&config.workspaces, &home);
        let workspace_list = config.workspaces.clone();
        Ok(Self {
            state_dir,
            mux: Tmux::new(&config.tmux_socket, Arc::new(ProcessRunner::default())),
            config,
            history: Registry::new(tool_configs),
            quotas: crate::runtime::quota_providers::ProviderQuotas::new(Arc::new(Self::now_ms)),
            agents: Arc::default(),
            starting: Mutex::new(HashMap::new()),
            media,
            workspaces: Mutex::new(workspace_list),
            config_path: Mutex::new(None),
            ptys: Mutex::new(HashMap::new()),
            agent_defaults: Mutex::new(agent_defaults),
        })
    }

    /// 记录 Bridge 配置文件路径，供 `AddWorkspace` 写回（未设置时只更新内存）。
    pub fn with_config_path(self, path: PathBuf) -> Self {
        *lock(&self.config_path) = Some(path);
        self
    }

    fn workspaces_snapshot(&self) -> Vec<String> {
        lock(&self.workspaces).clone()
    }

    fn resolve_workspace(
        &self,
        cwd: &str,
        home: &str,
    ) -> Result<PathBuf, crate::config::ConfigError> {
        crate::config::validate_workspace_in(&self.workspaces_snapshot(), cwd, home)
    }

    // 固定按 agents → starting 加锁。仅保留占位跨磁盘读取与握手。
    fn reserve_start(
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

    fn resume_messages(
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
    fn live_agent(&self, sid: &str) -> Option<ManagedAgent> {
        lock(&self.agents)
            .get(sid)
            .filter(|a| !a.agent().is_closed())
            .cloned()
    }

    fn runtime_sessions(&self) -> Vec<Session> {
        let mut agents = lock(&self.agents);
        agents.retain(|_, a| !a.agent().is_closed());
        agents
            .values()
            .map(Self::runtime_session)
            .filter(|s| s.live)
            .collect()
    }

    fn raw_sessions(&self) -> Result<Vec<Session>, LocalError> {
        let mux_sessions = self.mux.list().map_err(Self::map_mux_error)?;
        let state_records = state::list(&self.state_dir)
            .map_err(|_| LocalError::internal("session state could not be read"))?;
        let attach_count = |id: &str| i64::from(lock(&self.ptys).contains_key(id));
        let no_conversation = |_tool: &str, _pid: i64| String::new();
        let no_remembered_conversation = |_id: &str| String::new();
        let now_ms = Self::now_ms();
        let native_activity = |tool: &str, conv: &str, extra: &[String]| {
            state::events::read_native_activity_with_extra(
                &self.state_dir,
                tool,
                conv,
                &extra.iter().map(PathBuf::from).collect::<Vec<_>>(),
                now_ms,
            )
        };
        let context = crate::bridge::session_scan::ScanContext {
            state_records: &state_records,
            remote_pty_attach_count: &attach_count,
            resolve_conv_from_pid: &no_conversation,
            remembered_conversation: &no_remembered_conversation,
            native_activity: &native_activity,
        };
        let runtime_sessions = self.runtime_sessions();
        let scan = crate::bridge::session_scan::scan_sessions_raw(
            &runtime_sessions,
            &mux_sessions,
            &context,
        );
        Ok(scan.sessions)
    }
    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or_default()
    }

    fn map_history_error(error: HistoryError) -> LocalError {
        match error {
            HistoryError::NotFound => LocalError::not_found("conversation not found"),
            HistoryError::UnsupportedTool(_) => {
                LocalError::unsupported("structured history is not available for this tool")
            }
            HistoryError::Io(_) | HistoryError::Storage(_) => {
                LocalError::internal("history storage could not be read")
            }
            HistoryError::Parse(_) => LocalError::invalid("history record could not be parsed"),
        }
    }

    fn map_mux_error(error: MuxError) -> LocalError {
        let mapped = crate::bridge::service_logic::map_mux_error(&error);
        LocalError::new(mapped.code, mapped.message)
    }

    fn map_runtime_error(error: RuntimeError) -> LocalError {
        match error {
            RuntimeError::Unsupported(_) => LocalError::unsupported("Agent operation unsupported"),
            RuntimeError::QueueUnavailable => LocalError::unavailable("压缩待发队列已满或已停止"),
            RuntimeError::Closed => LocalError::not_found("runtime session not found"),
            RuntimeError::Io(_) => LocalError::unavailable("Agent process could not be started"),
            RuntimeError::TimedOut(_) => {
                LocalError::new(ErrorCode::TimedOut, "Agent response timed out")
            }
        }
    }

    fn launch_reserved(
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

    fn runtime_session(runtime: &ManagedAgent) -> Session {
        runtime.agent().session().proto_session()
    }
}

impl LocalBackend for BridgeService {
    fn tool_quotas(&self) -> Vec<(String, crate::frames::QuotaInfo)> {
        self.quota_snapshots(true).into_iter().collect()
    }

    fn hello_info(&self, agent: &str) -> crate::frames::Hello {
        let quotas = self.quota_snapshots(false);
        let workspaces =
            crate::bridge::service_logic::proto_workspaces(&self.workspaces_snapshot());
        let tools = self
            .config
            .tools
            .iter()
            .map(|tool| crate::frames::ToolInfo {
                name: tool.clone(),
                installed: executable_available(&binary_for_tool(tool)),
                structured_history: self.history.supports_structured(tool),
                quota: quotas.get(tool).cloned().map(Box::new),
            })
            .collect();
        let mut capabilities = vec![
            "history".to_owned(),
            "rpc_runtime".to_owned(),
            "session_config".to_owned(),
            "agent_maintenance".to_owned(),
            crate::session::CHAT_IDENTITY_CAPABILITY.to_owned(),
        ];
        if executable_available(self.mux.binary_path()) && executable_available("setsid") {
            capabilities.push(crate::bridge::service_flow::NATIVE_PTY_CAPABILITY.to_owned());
            capabilities.push("pi_terminal_return_v1".into());
        }
        crate::frames::Hello {
            agent: agent.to_owned(),
            capabilities,
            tools,
            workspaces,
        }
    }

    fn status_fields(&self) -> Vec<(String, serde_json::Value)> {
        vec![
            (
                "tools".to_owned(),
                serde_json::Value::Array(
                    self.config
                        .tools
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            ),
            (
                "workspaces".to_owned(),
                serde_json::Value::Array(
                    self.config
                        .workspaces
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            ),
        ]
    }

    fn list_history(
        &self,
        tool: &str,
        cwd: &str,
        limit: u32,
    ) -> Result<Vec<crate::frames::HistoryEntry>, LocalError> {
        if !tool.is_empty() && !self.config.validate_tool(tool) {
            return Err(LocalError::forbidden("tool is not enabled"));
        }
        let (entries, _) = self
            .history
            .list_history(tool, cwd, limit, "", Self::now_ms());
        Ok(entries)
    }

    fn list_history_page(
        &self,
        tool: &str,
        cwd: &str,
        limit: u32,
        page_token: &str,
    ) -> Result<(Vec<crate::frames::HistoryEntry>, String), LocalError> {
        if !tool.is_empty() && !self.config.validate_tool(tool) {
            return Err(LocalError::forbidden("tool is not enabled"));
        }
        Ok(self
            .history
            .list_history(tool, cwd, limit, page_token, Self::now_ms()))
    }

    fn list_sessions(&self) -> Result<Vec<Session>, LocalError> {
        Ok(crate::bridge::session_scan::list_sessions_sorted(
            self.raw_sessions()?,
        ))
    }
    fn capture(&self, id: &str, lines: i64) -> Result<(String, u32, u32), LocalError> {
        let capture = self.mux.capture(id, lines).map_err(Self::map_mux_error)?;
        Ok((
            String::from_utf8_lossy(&capture.ansi).into_owned(),
            capture.cols,
            capture.rows,
        ))
    }

    fn input(&self, id: &str, text: &str, submit: bool) -> Result<(), LocalError> {
        if text.len() > self.max_input_bytes() {
            return Err(LocalError::invalid("input exceeds configured byte limit"));
        }
        let runtime = { lock(&self.agents).get(id).cloned() };
        if runtime.as_ref().is_some_and(|a| a.agent().is_closed()) {
            return Err(LocalError::not_found("runtime session not found"));
        }
        if let Some(agent) = runtime {
            if !submit {
                return Err(LocalError::invalid("native input requires submit"));
            }
            return agent.send_prompt(text).map_err(Self::map_runtime_error);
        }
        self.mux
            .input(id, text, submit, false)
            .map_err(Self::map_mux_error)
    }

    fn keys(&self, id: &str, keys: &[Key]) -> Result<(), LocalError> {
        self.mux.keys(id, keys).map_err(Self::map_mux_error)
    }

    fn stop_session(&self, id: &str) -> Result<(), LocalError> {
        let agent = { lock(&self.agents).get(id).cloned() };
        if let Some(agent) = agent {
            agent.close("stopped by client");
            let mut agents = lock(&self.agents);
            if agents
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(&current.agent(), &agent.agent()))
            {
                agents.remove(id);
            }
            return Ok(());
        }
        self.close_pty(id);
        self.mux.stop(id).map_err(Self::map_mux_error)
    }

    fn interrupt_session(&self, id: &str) -> Result<(), LocalError> {
        let agent = self
            .live_agent(id)
            .ok_or_else(|| LocalError::not_found("runtime session not found"))?;
        agent.interrupt().map_err(Self::map_runtime_error)
    }

    fn respond_runtime_request(
        &self,
        request: &crate::frames::RespondRuntimeRequest,
    ) -> Result<(), LocalError> {
        crate::bridge::runtime_bridge::validate_respond_request(
            &request.session_id,
            &request.request_id,
        )
        .map_err(|(code, msg)| LocalError::new(code, msg))?;
        let reply = request
            .response
            .as_ref()
            .ok_or_else(|| LocalError::invalid("response required"))?;
        let agent = self
            .live_agent(&request.session_id)
            .ok_or_else(|| LocalError::not_found("runtime session not found"))?;
        use crate::runtime::response::ResponseError;
        agent
            .agent()
            .respond_once(&request.request_id, reply, Self::now_ms())
            .map_err(|err| match err {
                ResponseError::Missing => LocalError::not_found("request not pending"),
                ResponseError::Invalid => LocalError::invalid("invalid response"),
                ResponseError::Unsupported => {
                    LocalError::unsupported("response unsupported by driver")
                }
                ResponseError::Write(other) => Self::map_runtime_error(other),
            })
    }

    fn start_remote(
        &self,
        request: &crate::frames::StartSessionRequest,
    ) -> Result<Session, LocalError> {
        use crate::frames::StartSessionRequestTarget as Target;
        let target = request
            .target
            .as_ref()
            .ok_or_else(|| LocalError::invalid("target required"))?;
        let tool = &request.tool;
        let resume = &request.resume_conversation_id;
        if !self.config.validate_tool(tool) {
            return Err(LocalError::forbidden("tool is not enabled"));
        }
        let home = crate::home_from_env();
        let cwd = self
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("workspace unavailable"))?
            .to_string_lossy()
            .into_owned();
        match target {
            Target::Native(source) if !source.source_terminal_id.is_empty() => {
                if tool != "pi" || !resume.is_empty() {
                    return Err(LocalError::invalid("无效的终端切换请求"));
                }
                self.take_over_pi(&source.source_terminal_id, &cwd)
            }
            Target::Native(_) => self.start_session(tool, &cwd, resume, ""),
            Target::AttachExisting(_) => {
                if resume.trim().is_empty() {
                    return Err(LocalError::invalid("conversation required"));
                }
                let mut matches = self.raw_sessions()?.into_iter().filter(|session| {
                    session.live
                        && session.tool == *tool
                        && session.cwd == cwd
                        && session
                            .conversation
                            .as_ref()
                            .is_some_and(|c| c.id == *resume)
                });
                let owner = matches
                    .next()
                    .ok_or_else(|| LocalError::not_found("no live owner"))?;
                if matches.next().is_some() {
                    return Err(LocalError::unavailable("multiple live owners"));
                }
                Ok(owner)
            }
            Target::Pty(size) => {
                if !(1..=1000).contains(&size.cols) || !(1..=1000).contains(&size.rows) {
                    return Err(LocalError::invalid("terminal dimensions must be 1..1000"));
                }
                if !resume.is_empty() {
                    return Err(LocalError::unsupported("PTY resume unavailable"));
                }
                let program = match tool.as_str() {
                    "shell" => "/bin/sh".into(),
                    "codex" | "claude" | "opencode" | "pi" | "omp" | "grok" | "devin"
                    | "antigravity" => binary_for_tool(tool),
                    _ => return Err(LocalError::unsupported("unsupported terminal tool")),
                };
                let sid = crate::sid::generate_sid(tool, &cwd, &home, &cwd, None)
                    .map_err(|_| LocalError::invalid("invalid session identity"))?;
                let _guard = self.reserve_start(&sid, tool, "", false)?;
                let mux = self
                    .mux
                    .start(&crate::mux::StartSpec {
                        sid,
                        cwd,
                        cmd: vec![program],
                        cols: size.cols,
                        rows: size.rows,
                        ..Default::default()
                    })
                    .map_err(Self::map_mux_error)?;
                Ok(Session {
                    id: mux.id,
                    tool: mux.tool,
                    cwd: mux.cwd,
                    backend: mux.backend,
                    live: !mux.dead,
                    instance_id: mux.instance_id,
                    ..Default::default()
                })
            }
        }
    }
    fn rpc_session(&self, id: &str) -> Option<Arc<dyn crate::local_rpc::RpcSessionHandle>> {
        self.live_agent(id).map(|agent| {
            Arc::new(crate::local_rpc::SessionRpcHandle::new(
                agent.agent().session(),
            )) as Arc<dyn crate::local_rpc::RpcSessionHandle>
        })
    }

    fn send_prompt_to(&self, id: &str, text: &str) -> Result<(), LocalError> {
        if text.len() > self.max_input_bytes() {
            return Err(LocalError::invalid("input exceeds configured byte limit"));
        }
        let agent = self
            .live_agent(id)
            .ok_or_else(|| LocalError::not_found("runtime session not found"))?;
        agent.send_prompt(text).map_err(Self::map_runtime_error)
    }

    fn start_session(
        &self,
        tool: &str,
        cwd: &str,
        resume: &str,
        instance: &str,
    ) -> Result<Session, LocalError> {
        if !self.validate_tool(tool) {
            return Err(LocalError::forbidden("tool is not enabled"));
        }
        let home = crate::home_from_env();
        let workspace = self
            .resolve_workspace(cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let cwd = workspace.to_string_lossy().into_owned();
        let tool = crate::runtime::local_thinking::canonical_tool(tool);
        let instance = runtime_instance(instance, resume);
        let sid = crate::sid::generate_sid(
            &tool,
            &cwd,
            &home,
            &cwd,
            (!instance.is_empty()).then_some(instance.as_str()),
        )
        .map_err(|_| LocalError::invalid("could not create session id"))?;
        let _start_guard = self.reserve_start(&sid, &tool, resume, true)?;
        let mode = crate::runtime::local_mode::resolve_local_default_runtime_mode(
            &tool,
            &workspace,
            &self.config.default_runtime_mode,
            &self.config.tool_runtime_modes,
            &home,
        );

        let (initial_messages, initial_usage) =
            self.resume_messages(&tool, resume, &workspace, &home)?;
        let launch = LaunchSpec {
            sid: sid.clone(),
            tool: tool.clone(),
            cwd: cwd.clone(),
            instance_id: instance,
            resume_conversation: resume.to_owned(),
            initial_messages,
            now_ms: Self::now_ms(),
        };
        self.launch_reserved(launch, mode, initial_usage)
    }

    fn agent_maintenance(
        &self,
        req: &crate::frames::AgentMaintenanceRequest,
    ) -> Result<crate::frames::AgentMaintenanceResponse, LocalError> {
        self.maintain(req)
    }

    fn get_messages(
        &self,
        tool: &str,
        conv: &str,
        after: u64,
        limit: u32,
    ) -> Result<(Vec<crate::frames::Message>, bool), LocalError> {
        let (messages, has_more, _) = self.get_messages_page(tool, conv, after, 0, limit)?;
        Ok((messages, has_more))
    }

    fn get_messages_page(
        &self,
        tool: &str,
        conv: &str,
        after: u64,
        before: u64,
        limit: u32,
    ) -> Result<(Vec<crate::frames::Message>, bool, u64), LocalError> {
        let page = self.get_messages_page_anchored(tool, conv, after, before, limit, None)?;
        Ok((page.messages, page.has_more, page.latest_seq))
    }

    fn get_messages_page_anchored(
        &self,
        tool: &str,
        conv: &str,
        after: u64,
        before: u64,
        limit: u32,
        anchor: Option<&crate::history::MessageAnchor>,
    ) -> Result<crate::history::AnchoredPage, LocalError> {
        if !self.config.validate_tool(tool) {
            return Err(LocalError::forbidden("tool is not enabled"));
        }
        if conv.trim().is_empty() {
            return Err(LocalError::invalid("missing conversation id"));
        }
        let tool = crate::runtime::local_thinking::canonical_tool(tool);
        let session = live_session(&lock(&self.agents), &tool, conv);
        if let Some(session) = session.filter(|s| !s.history_only()) {
            let (messages, has_more, latest_seq, rewritten) =
                session.messages_page_anchored(after, before, limit, anchor);
            return Ok(crate::history::AnchoredPage {
                messages,
                has_more,
                latest_seq,
                rewritten,
            });
        }
        let page = self
            .history
            .get_messages_page_anchored(&tool, conv, after, before, limit, anchor)
            .map_err(Self::map_history_error)?;
        Ok(crate::history::AnchoredPage {
            messages: page.messages,
            has_more: page.has_more,
            latest_seq: page.latest_seq,
            rewritten: page.rewritten,
        })
    }

    fn session_config(&self, id: &str) -> Result<crate::frames::SessionConfig, LocalError> {
        let agent = self.live_agent(id);
        match agent {
            Some(agent) => {
                let runtime = agent.agent();
                if let ManagedAgent::Codex(codex) = &agent {
                    codex.ensure_catalog();
                }
                self.refresh_quota(&runtime);
                Ok(runtime.session().config())
            }
            None => Err(LocalError::not_found("session not found")),
        }
    }

    fn set_session_config(
        &self,
        id: &str,
        model: &str,
        thinking: &str,
        runtime_mode: crate::frames::RuntimeMode,
    ) -> Result<crate::frames::SessionConfig, LocalError> {
        let agent = self.live_agent(id);
        let Some(agent) = agent else {
            return Err(LocalError::not_found("session not found"));
        };
        if let ManagedAgent::Codex(codex) = &agent
            && (!model.trim().is_empty() || !thinking.trim().is_empty())
        {
            return codex
                .select(model.trim(), thinking.trim(), runtime_mode, Self::now_ms())
                .map_err(Self::map_runtime_error);
        }
        if let ManagedAgent::Pi(pi) = &agent
            && (!model.trim().is_empty() || !thinking.trim().is_empty())
        {
            return pi
                .configure(model.trim(), thinking.trim(), runtime_mode)
                .map_err(Self::map_runtime_error);
        }
        if let ManagedAgent::Acp(acp) = &agent
            && (!model.trim().is_empty() || !thinking.trim().is_empty())
        {
            return acp
                .select(model.trim(), thinking.trim(), runtime_mode, Self::now_ms())
                .map_err(Self::map_runtime_error);
        }
        let session = agent.agent().session();
        let config = session.configure(model.trim(), thinking.trim(), runtime_mode, Self::now_ms());
        Ok(config)
    }

    fn list_commands(
        &self,
        request: &crate::frames::ListCommandsRequest,
    ) -> Result<Vec<crate::frames::SlashCommand>, LocalError> {
        // 命令目录来自驱动的 available_commands_update / initialize 声明；
        // 未知会话返回空表（客户端据此不展示斜杠命令入口）。
        let agent = self.live_agent(&request.session_id);
        match agent {
            Some(agent) => Ok(agent.agent().commands_snapshot()),
            None => Ok(Vec::new()),
        }
    }

    fn btw_query(
        &self,
        request: &crate::frames::BtwQueryRequest,
    ) -> Result<crate::frames::BtwQueryResponse, LocalError> {
        use crate::runtime::btw::{BtwInput, ProcessRunner, execute_btw};
        if request.question.trim().is_empty() {
            return Err(LocalError::invalid("question required"));
        }
        let tool = crate::runtime::local_thinking::canonical_tool(&request.tool);
        if !self.config.validate_tool(&tool) {
            return Err(LocalError::forbidden("tool is not enabled"));
        }
        let cwd = if request.cwd.trim().is_empty() {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"))
        } else {
            std::path::PathBuf::from(&request.cwd)
        };
        let messages = {
            let agents = lock(&self.agents);
            live_session(&agents, &tool, &request.conversation_id)
                .map(|session| session.messages(0, 200))
                .unwrap_or_default()
        };
        let input = BtwInput {
            tool: tool.clone(),
            model: String::new(),
            cwd,
            messages,
            fallback_context: String::new(),
            question: request.question.clone(),
            quote_author: request.quote_author.clone(),
            quote_excerpt: String::new(),
            history: Vec::new(),
        };
        let answer = execute_btw(&ProcessRunner::default(), &input)
            .map_err(|error| LocalError::unavailable(format!("btw failed: {error}")))?;
        Ok(crate::frames::BtwQueryResponse {
            answer,
            model: String::new(),
            tool,
        })
    }

    fn compact_session(&self, id: &str, instructions: &str) -> Result<(bool, String), LocalError> {
        let agent = self.live_agent(id);
        let Some(agent) = agent else {
            return Err(LocalError::not_found("session not found"));
        };
        agent
            .agent()
            .compact(instructions)
            .map_err(Self::map_runtime_error)
    }

    fn agent_default(&self, tool: &str) -> Result<crate::frames::AgentDefaultResponse, LocalError> {
        let store = lock(&self.agent_defaults);
        crate::bridge::agent_defaults_rpc::get_agent_default(&self.config, &store, tool)
            .map_err(map_service_error)
    }

    fn set_agent_default(
        &self,
        tool: &str,
        model: &str,
        thinking: &str,
    ) -> Result<crate::frames::AgentDefaultResponse, LocalError> {
        let request = crate::frames::SetAgentDefaultRequest {
            tool: tool.to_owned(),
            model: model.to_owned(),
            thinking_level: thinking.to_owned(),
        };
        let mut store = lock(&self.agent_defaults);
        crate::bridge::agent_defaults_rpc::set_agent_default(
            &self.config,
            &mut store,
            Some(&request),
        )
        .map_err(map_service_error)
    }

    fn clear_agent_default(&self, tool: &str) -> Result<(), LocalError> {
        let request = crate::frames::ClearAgentDefaultRequest {
            tool: tool.to_owned(),
        };
        let mut store = lock(&self.agent_defaults);
        crate::bridge::agent_defaults_rpc::clear_agent_default(
            &self.config,
            &mut store,
            Some(&request),
        )
        .map(|_| ())
        .map_err(map_service_error)
    }

    fn pty_write(&self, id: &str, data: &[u8]) -> Result<(), LocalError> {
        if data.is_empty() {
            return Ok(());
        }
        let pty = { lock(&self.ptys).get(id).cloned() };
        if let Some(pty) = pty {
            return pty
                .write(data)
                .map_err(|error| LocalError::new(error.code, error.message));
        }
        // 复用器会话只能粘贴文本；控制字节需要真实 PTY（尚未接入）。
        if data
            .iter()
            .any(|byte| *byte < 0x20 && *byte != b'\t' && *byte != b'\n')
        {
            return Err(LocalError::unsupported(
                "raw pty control bytes require a native pty session",
            ));
        }
        let text = String::from_utf8_lossy(data);
        self.mux
            .input(id, &text, false, false)
            .map_err(Self::map_mux_error)
    }

    fn pty_resize(&self, id: &str, cols: u32, rows: u32, _force: bool) -> Result<(), LocalError> {
        let pty = { lock(&self.ptys).get(id).cloned() };
        if let Some(pty) = pty {
            let (current_cols, current_rows, _) = pty.meta();
            let decision = crate::bridge::pty_stream::resolve_resize(
                cols,
                rows,
                current_cols,
                current_rows,
                0,
                0,
                _force,
            );
            return pty
                .resize(decision)
                .map(|_| ())
                .map_err(|error| LocalError::new(error.code, error.message));
        }
        let (cols, rows) = crate::bridge::pty_stream::clamp_pty_dimensions(cols, rows);
        self.mux
            .resize_window(id, cols, rows)
            .map_err(Self::map_mux_error)
    }

    fn list_dir(
        &self,
        request: &crate::frames::ListDirRequest,
    ) -> Result<crate::frames::ListDirResponse, LocalError> {
        let home = crate::home_from_env();
        let root = self
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        crate::bridge::workspace_browse::list_dir(&root, &request.rel_path)
            .map_err(map_browse_error)
    }

    fn read_file(
        &self,
        request: &crate::frames::ReadFileRequest,
    ) -> Result<crate::frames::ReadFileResponse, LocalError> {
        let home = crate::home_from_env();
        let root = self
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let workspaces: Vec<String> = self
            .workspaces_snapshot()
            .iter()
            .map(|workspace| {
                crate::bridge::workspace_manage::expand_path_with_home(workspace, &home)
            })
            .collect();
        crate::bridge::workspace_browse::read_file(
            &root,
            &request.rel_path,
            request.offset,
            request.limit,
            &workspaces,
            &home,
        )
        .map_err(map_browse_error)
    }

    fn get_media(
        &self,
        request: &crate::frames::GetMediaRequest,
    ) -> Result<crate::frames::GetMediaResponse, LocalError> {
        match self
            .media
            .get_chunk(&request.media_id, request.offset, request.limit)
        {
            Ok(Some(response)) => Ok(response),
            Ok(None) => Err(LocalError::not_found("media not found")),
            Err(message) => Err(LocalError::invalid(message)),
        }
    }

    fn upload_media(
        &self,
        peer_id: &str,
        request: &crate::frames::UploadMediaRequest,
    ) -> Result<crate::frames::UploadMediaResponse, LocalError> {
        let cwd = resolve_session_cwd(&self.agents, &self.state_dir, &request.session_id)
            .ok_or_else(|| LocalError::not_found("session not found"))?;
        let home = crate::home_from_env();
        let workspace = self
            .resolve_workspace(&cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        self.media
            .receive_upload_chunk(
                peer_id,
                &workspace.to_string_lossy(),
                request,
                Self::now_ms(),
            )
            .map_err(|error| LocalError::new(error.code(), error.to_string()))
    }

    fn list_files(
        &self,
        request: &crate::frames::ListFilesRequest,
    ) -> Result<crate::frames::ListFilesResponse, LocalError> {
        let home = crate::home_from_env();
        let root = self
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let (entries, truncated) =
            crate::bridge::workspace_index::scan_workspace_files(&root, 4000)
                .map_err(LocalError::internal)?;
        let limit = if request.limit == 0 {
            200
        } else {
            request.limit.min(1000) as usize
        };
        let files =
            crate::bridge::workspace_index::filter_and_rank_files(&entries, &request.query, limit);
        Ok(crate::frames::ListFilesResponse {
            root_cwd: root.to_string_lossy().into_owned(),
            files,
            truncated,
        })
    }

    fn get_workspace_context(
        &self,
        request: &crate::frames::GetWorkspaceContextRequest,
    ) -> Result<crate::frames::WorkspaceContext, LocalError> {
        use std::collections::BTreeMap;
        let home = crate::home_from_env();
        let root = self
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let cwd = root.to_string_lossy().into_owned();
        let status =
            run_git(&cwd, &["status", "--porcelain=v1", "-z", "--branch"]).unwrap_or_default();
        let (branch, mut files) = crate::bridge::workspace_context::parse_git_porcelain_z(&status);
        let mut numstat: BTreeMap<String, (i32, i32)> = BTreeMap::new();
        if let Some(output) = run_git(&cwd, &["diff", "--numstat", "-z"]) {
            crate::bridge::workspace_context::parse_git_numstat(&output, &mut numstat);
        }
        if let Some(output) = run_git(&cwd, &["diff", "--cached", "--numstat", "-z"]) {
            crate::bridge::workspace_context::parse_git_numstat(&output, &mut numstat);
        }
        let (unstaged, staged) = if request.include_diff {
            (
                run_git(&cwd, &["diff"]).unwrap_or_default(),
                run_git(&cwd, &["diff", "--cached"]).unwrap_or_default(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let diff = crate::bridge::workspace_context::merge_git_workspace(
            &mut files,
            &numstat,
            &cwd,
            request.include_diff,
            &unstaged,
            &staged,
        );
        let nvim_server =
            crate::bridge::workspace_context::matching_nvim_servers(&self.state_dir, &cwd)
                .into_iter()
                .next()
                .unwrap_or_default();
        Ok(crate::frames::WorkspaceContext {
            cwd,
            git_branch: branch,
            changed_files: files,
            git_diff: diff,
            nvim_connected: !nvim_server.is_empty(),
            nvim_server,
            ..Default::default()
        })
    }

    fn capture_screen(&self, id: &str, lines: i64) -> Result<crate::frames::Screen, LocalError> {
        let capture = self.mux.capture(id, lines).map_err(Self::map_mux_error)?;
        Ok(crate::frames::Screen {
            revision: 0,
            cols: capture.cols,
            rows: capture.rows,
            ansi: capture.ansi,
            cursor_row: capture.cursor_row,
            cursor_col: capture.cursor_col,
        })
    }

    fn browse_host_dirs(
        &self,
        request: &crate::frames::BrowseHostDirsRequest,
    ) -> Result<crate::frames::BrowseHostDirsResponse, LocalError> {
        let home = crate::home_from_env();
        let (roots, home_resolved) = crate::bridge::workspace_manage::allowed_host_browse_roots(
            &self.config.workspaces,
            &home,
        )
        .map_err(map_manage_error)?;
        let current = crate::bridge::workspace_manage::resolve_allowed_host_dir(
            &roots,
            &home_resolved,
            &request.path,
        )
        .map_err(map_manage_error)?;
        let parent = std::path::Path::new(&current)
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut dirs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&current) {
            for entry in entries.flatten() {
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if !request.include_hidden && name.starts_with('.') {
                    continue;
                }
                let path = entry.path().to_string_lossy().into_owned();
                let is_workspace = roots.iter().any(|root| root == &path);
                let is_git_repo = entry.path().join(".git").exists();
                dirs.push(crate::frames::HostDirEntry {
                    name,
                    path,
                    is_workspace,
                    is_git_repo,
                });
            }
        }
        dirs.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(crate::frames::BrowseHostDirsResponse {
            current_path: current,
            parent_path: parent,
            home_path: home_resolved,
            dirs,
            workspace_paths: roots,
        })
    }

    fn open_in_nvim(
        &self,
        request: &crate::frames::OpenInNvimRequest,
    ) -> Result<crate::frames::OpenInNvimResponse, LocalError> {
        let home = crate::home_from_env();
        let workspace = self
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let cwd = workspace.to_string_lossy().into_owned();
        let servers =
            crate::bridge::workspace_context::matching_nvim_servers(&self.state_dir, &cwd);
        let Some(server) = servers.first().cloned() else {
            // 没有运行中的 nvim 不是错误：客户端据此提示用户先打开编辑器。
            return Ok(crate::frames::OpenInNvimResponse {
                opened: false,
                nvim_server: String::new(),
                resume_command: String::new(),
                message: "没有运行中的 nvim 实例".to_owned(),
            });
        };
        let resume = crate::bridge::workspace_context::build_resume_command(
            &request.tool,
            &cwd,
            &request.conversation_id,
        );
        let payload = serde_json::json!({
            "cwd": cwd,
            "tool": request.tool,
            "conversation_id": request.conversation_id,
            "resume_command": resume,
            "stop_remote_rpc": request.stop_remote_rpc,
        })
        .to_string();
        let command = crate::bridge::workspace_context::render_open_command(&payload);
        let status = std::process::Command::new("nvim")
            .args(["--server", &server, "--remote-send", &command])
            .status()
            .map_err(|_| LocalError::unavailable("nvim could not be started"))?;
        if !status.success() {
            return Err(LocalError::unavailable("nvim --remote-send failed"));
        }
        Ok(crate::frames::OpenInNvimResponse {
            opened: true,
            nvim_server: server,
            resume_command: resume,
            message: String::new(),
        })
    }

    fn add_workspace(
        &self,
        request: &crate::frames::AddWorkspaceRequest,
    ) -> Result<crate::frames::AddWorkspaceResponse, LocalError> {
        let home = crate::home_from_env();
        let workspaces = self.workspaces_snapshot();
        let (roots, home_resolved) =
            crate::bridge::workspace_manage::allowed_host_browse_roots(&workspaces, &home)
                .map_err(map_manage_error)?;
        let folder = request.folder_name.trim();
        let (target, created) = if !folder.is_empty() {
            if folder.contains('/') || folder == "." || folder == ".." {
                return Err(LocalError::invalid("invalid folder name"));
            }
            let parent_raw = request.parent_path.trim();
            if parent_raw.is_empty() {
                return Err(LocalError::invalid(
                    "parent_path is required when creating a folder",
                ));
            }
            let parent = crate::bridge::workspace_manage::resolve_allowed_host_dir(
                &roots,
                &home_resolved,
                parent_raw,
            )
            .map_err(map_manage_error)?;
            let candidate = std::path::Path::new(&parent).join(folder);
            match std::fs::create_dir(&candidate) {
                Ok(()) => (candidate, true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    (candidate, false)
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(LocalError::forbidden("permission denied creating folder"));
                }
                Err(_) => return Err(LocalError::internal("create folder")),
            }
        } else {
            let raw = request.path.trim();
            if raw.is_empty() {
                return Err(LocalError::invalid("path or folder_name is required"));
            }
            let resolved = crate::bridge::workspace_manage::resolve_allowed_host_dir(
                &roots,
                &home_resolved,
                raw,
            )
            .map_err(map_manage_error)?;
            (std::path::PathBuf::from(resolved), false)
        };
        let resolved = std::fs::canonicalize(&target)
            .map_err(|_| LocalError::internal("resolve workspace"))?;
        let path = resolved.to_string_lossy().into_owned();
        let mut added = false;
        if request.register_workspace {
            let mut current = lock(&self.workspaces);
            if !current.iter().any(|workspace| workspace == &path) {
                current.push(path.clone());
                let config_path = lock(&self.config_path).clone();
                if let Some(config_path) = config_path
                    && let Err(error) =
                        crate::config::save_bridge_workspaces(&config_path, &current)
                {
                    current.pop();
                    return Err(LocalError::internal(format!(
                        "persist workspace config: {error}"
                    )));
                }
                self.media.set_workspaces(&current);
                added = true;
            }
        }
        let list = self.workspaces_snapshot();
        Ok(crate::frames::AddWorkspaceResponse {
            path,
            workspaces: crate::bridge::service_logic::proto_workspaces(&list),
            added,
            created_dir: created,
        })
    }

    fn open_pty(&self, id: &str) -> Result<(), LocalError> {
        if lock(&self.ptys).contains_key(id) {
            return Ok(());
        }
        let target = self
            .mux
            .list()
            .map_err(Self::map_mux_error)?
            .into_iter()
            .find(|s| s.id == id && !s.dead);
        let (cwd, command, env) = if let Some(target) = target {
            if !self.config.validate_tool(&target.tool) {
                return Err(LocalError::forbidden("terminal tool is not enabled"));
            }
            // setsid 清空环境，容器里的 tmux 依赖独立的 PATH 与动态库目录。
            let env = [
                "PATH",
                "HOME",
                "LD_LIBRARY_PATH",
                "TMUX_TMPDIR",
                "TERMINFO",
                "TERMINFO_DIRS",
            ]
            .into_iter()
            .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
            .collect::<Vec<_>>();
            (target.cwd, self.mux.attach_args(id), env)
        } else {
            if self.live_agent(id).is_some() {
                return Err(LocalError::unavailable("请先将对话切换到终端"));
            }
            // 失效的 Agent 记录不应打开一个与原会话无关的 shell。
            let record = state::read(&self.state_dir, id)
                .filter(|r| r.tool == "shell" && self.config.validate_tool(&r.tool))
                .ok_or_else(|| LocalError::not_found("terminal session not found"))?;
            let shell = crate::bridge::pty_stream::resolve_default_shell(
                std::env::var("SHELL").ok().as_deref(),
                |p| std::path::Path::new(p).exists(),
            );
            (record.cwd, vec![shell], Vec::new())
        };
        let workspace = self
            .resolve_workspace(&cwd, &crate::home_from_env())
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let (program, args) = command
            .split_first()
            .ok_or_else(|| LocalError::internal("terminal command missing"))?;
        let pty = crate::bridge::pty_stream::PtyAttachment::open(
            program,
            args,
            &workspace,
            &crate::bridge::pty_stream::pty_attach_env(&env),
            120,
            40,
        )
        .map_err(|error| LocalError::new(error.code, error.message))?;
        lock(&self.ptys)
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(pty));
        Ok(())
    }

    fn read_pty(&self, id: &str, max: usize) -> Result<Option<(Vec<u8>, u32, u32)>, LocalError> {
        let pty = { lock(&self.ptys).get(id).cloned() };
        let Some(pty) = pty else {
            return Ok(None);
        };
        match pty.poll_chunk(max) {
            Ok(Some(buffer)) if buffer.is_empty() => Ok(None),
            Ok(Some(buffer)) => {
                let (cols, rows, _) = pty.meta();
                Ok(Some((buffer, cols, rows)))
            }
            Ok(None) => {
                self.close_pty(id);
                Err(LocalError::unavailable("terminal closed"))
            }
            Err(error) => {
                lock(&self.ptys).remove(id);
                pty.close();
                Err(LocalError::new(error.code, error.message))
            }
        }
    }

    fn close_pty(&self, id: &str) {
        let attachment = lock(&self.ptys).remove(id);
        if let Some(pty) = attachment {
            pty.close();
        }
    }

    fn handover_session(
        &self,
        request: &crate::frames::HandoverSessionRequest,
    ) -> Result<crate::frames::HandoverSessionResponse, LocalError> {
        const MAX_NOTE_BYTES: usize = 32 * 1024;
        let source_sid = request.source_session_id.trim();
        if source_sid.is_empty() {
            return Err(LocalError::invalid("source_session_id is required"));
        }
        if request.target_tool.trim().is_empty() && request.target_session_id.trim().is_empty() {
            return Err(LocalError::invalid(
                "target_tool or target_session_id is required",
            ));
        }
        let note = request.handover_note.trim();
        if note.len() > MAX_NOTE_BYTES {
            return Err(LocalError::invalid("handover note too large"));
        }
        if !request.target_session_id.trim().is_empty()
            && request.target_session_id.trim() == source_sid
        {
            return Err(LocalError::invalid(
                "target session must differ from source",
            ));
        }

        let (source_tool, source_conv, source_cwd) =
            resolve_handover_source(&self.agents, &self.state_dir, source_sid)?;
        let home = crate::home_from_env();
        let workspace = self
            .resolve_workspace(&source_cwd, &home)
            .map_err(|_| LocalError::forbidden("source workspace is not allowlisted"))?;

        // 目标：指向现有会话时必须存在；否则按 target_tool 启动新会话。
        let target = if !request.target_session_id.trim().is_empty() {
            let target_id = request.target_session_id.trim();
            let agent = self.live_agent(target_id);
            match agent {
                Some(agent) => agent.agent().session().proto_session(),
                None => return Err(LocalError::not_found("target session not found")),
            }
        } else {
            self.start_session(
                request.target_tool.trim(),
                &workspace.to_string_lossy(),
                "",
                "",
            )?
        };

        let mut prompt = note.to_owned();
        if request.include_context {
            let context = {
                let agents = lock(&self.agents);
                live_session(&agents, &source_tool, &source_conv)
                    .map(|session| {
                        crate::bridge::handover::collect_context_from_messages(
                            &session.messages(0, 200),
                        )
                    })
                    .unwrap_or_default()
            };
            if !context.trim().is_empty() {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&context);
            }
        }
        if prompt.is_empty() {
            return Err(LocalError::invalid("handover note or context is required"));
        }
        self.input(&target.id, &prompt, true)?;
        Ok(crate::frames::HandoverSessionResponse {
            target_session: Some(Box::new(target)),
            handed_over_prompt: prompt,
        })
    }

    fn switch_to_terminal(
        &self,
        request: &crate::frames::SwitchToTerminalRequest,
    ) -> Result<crate::frames::SwitchToTerminalResponse, LocalError> {
        let sid = request.session_id.trim();
        if sid.is_empty() {
            return Err(LocalError::invalid("session_id is required"));
        }
        let (cols, rows) =
            crate::bridge::pty_stream::clamp_pty_dimensions(request.cols, request.rows);
        let agent = self.live_agent(sid);
        let Some(agent) = agent else {
            // 非 headless 会话：已存在的终端会话直接返回现状，不重启。
            if let Ok(sessions) = self.list_sessions()
                && let Some(session) = sessions.into_iter().find(|session| session.id == sid)
            {
                return Ok(crate::frames::SwitchToTerminalResponse {
                    session: Some(Box::new(session)),
                });
            }
            return Err(LocalError::not_found("session not found"));
        };
        let session = agent.agent().session();
        if session.config().is_running {
            return Err(LocalError::unavailable(
                "会话正在运行，等本轮结束后再切换终端（切换会重启 agent 进程）",
            ));
        }
        let tool = session.tool();
        if !self.config.validate_tool(&tool) {
            return Err(LocalError::forbidden("tool is not allowlisted"));
        }
        let home = crate::home_from_env();
        let workspace = self
            .resolve_workspace(&session.cwd(), &home)
            .map_err(|error| LocalError::forbidden(error.to_string()))?;
        if !executable_available(self.mux.binary_path())
            || !executable_available("setsid")
            || !executable_available(&binary_for_tool(&tool))
        {
            return Err(LocalError::unavailable("终端启动程序不可用"));
        }
        self.mux.list().map_err(Self::map_mux_error)?;
        let mut conversation = session.conversation_id();
        // Pi 在第一轮完成前可能只有内存中的会话号，不能用它恢复不存在的文件。
        if tool == "pi"
            && session.latest_seq() == 0
            && self.history.find(&tool, &conversation).is_err()
        {
            conversation.clear();
        }
        let original = session.proto_session();
        let instance = random_instance_hex();
        let new_sid = crate::sid::generate_sid(
            &tool,
            &session.cwd(),
            &home,
            &session.cwd(),
            Some(&instance),
        )
        .map_err(|_| LocalError::invalid("could not create session id"))?;
        let (program, args) = terminal_command(&tool, &conversation);
        let mut cmd = vec![program];
        cmd.extend(args);
        let mut env = crate::bridge::pty_stream::pty_attach_env(&[])
            .into_iter()
            .map(|(k, v)| (k, Some(v)))
            .collect();
        if tool == "pi" {
            self.prepare_pi_terminal(&instance, &mut cmd, &mut env)?;
        }
        // 热切换是进程接力：先停掉 RPC 进程，等写锁释放，再用新实例启动终端会话。
        {
            let mut agents = lock(&self.agents);
            if !agents
                .get(sid)
                .is_some_and(|a| Arc::ptr_eq(&a.agent(), &agent.agent()))
                || session.config().is_running
            {
                return Err(LocalError::unavailable("会话状态已变化，请重试"));
            }
            agents.remove(sid);
        }
        agent.close("switched to terminal");
        wait_writer_lock_released(&self.state_dir, &tool, &conversation);
        let cwd = workspace.to_string_lossy().into_owned();
        let started = self
            .mux
            .start(&crate::mux::StartSpec {
                sid: new_sid.clone(),
                cwd: cwd.clone(),
                cmd,
                env,
                mux_focus: false,
                cols,
                rows,
            })
            .map_err(Self::map_mux_error)?;
        {
            state::save(
                &self.state_dir,
                &state::Record {
                    key: new_sid.clone(),
                    tool: tool.clone(),
                    cwd: cwd.clone(),
                    instance_id: instance,
                    title: original.title.clone(),
                    conversation: (!conversation.is_empty()).then(|| state::Conversation {
                        id: conversation.clone(),
                        provider: tool.clone(),
                        resumable: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .map_err(|_| LocalError::internal("终端已启动，会话标识保存失败"))?;
        }
        let session = crate::frames::Session {
            title: original.title,
            conversation: original
                .conversation
                .filter(|c| !conversation.is_empty() && c.id == conversation),
            id: new_sid,
            tool: started.tool,
            cwd: if started.cwd.is_empty() {
                cwd
            } else {
                started.cwd
            },
            instance_id: started.instance_id,
            backend: started.backend,
            live: !started.dead,
            attached_locally: started.attached_locally,
            last_activity_unix_ms: started.last_activity_unix_ms,
            ..Default::default()
        };
        Ok(crate::frames::SwitchToTerminalResponse {
            session: Some(Box::new(session)),
        })
    }

    fn validate_tool(&self, tool: &str) -> bool {
        self.config.validate_tool(tool)
    }

    fn max_input_bytes(&self) -> usize {
        usize::try_from(self.config.max_input_bytes)
            .ok()
            .filter(|limit| *limit > 0)
            .unwrap_or(crate::local_rpc::DEFAULT_MAX_INPUT_BYTES)
    }
}

fn run_git(cwd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

fn resolve_handover_source(
    agents: &Mutex<HashMap<String, ManagedAgent>>,
    state_dir: &std::path::Path,
    source_sid: &str,
) -> Result<(String, String, String), LocalError> {
    let agent = { lock(agents).get(source_sid).cloned() };
    if let Some(agent) = agent {
        let session = agent.agent().session();
        return Ok((session.tool(), session.conversation_id(), session.cwd()));
    }
    let record = crate::state::list(state_dir)
        .ok()
        .and_then(|records| records.into_iter().find(|record| record.key == source_sid))
        .ok_or_else(|| LocalError::not_found("source session workspace not found"))?;
    Ok((record.tool, String::new(), record.cwd))
}

fn resolve_session_cwd(
    agents: &Mutex<HashMap<String, ManagedAgent>>,
    state_dir: &std::path::Path,
    sid: &str,
) -> Option<String> {
    if let Some(agent) = { lock(agents).get(sid).cloned() } {
        return Some(agent.agent().session().cwd());
    }
    crate::state::list(state_dir)
        .ok()?
        .into_iter()
        .find(|record| record.key == sid)
        .map(|record| record.cwd)
}

fn map_manage_error(error: crate::bridge::workspace_manage::ManageError) -> LocalError {
    LocalError::new(error.code, error.message)
}

fn map_browse_error(error: crate::bridge::workspace_browse::BrowseError) -> LocalError {
    LocalError::new(error.code, error.message)
}

fn map_service_error(error: crate::bridge::service_logic::ServiceError) -> LocalError {
    LocalError::new(error.code, error.message)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn live_session(
    agents: &HashMap<String, ManagedAgent>,
    tool: &str,
    conv: &str,
) -> Option<Arc<crate::session::SingleSession>> {
    agents
        .values()
        .map(ManagedAgent::agent)
        .filter(|a| !a.is_closed())
        .map(|a| a.session())
        .find(|s| s.tool() == tool && s.conversation_id() == conv)
}

// 工作目录不唯一标识一段历史。重复恢复同一对话仍由 reserve_start 按工具和对话 ID 拒绝。
fn runtime_instance(requested: &str, resume: &str) -> String {
    if requested.is_empty() && !resume.is_empty() {
        random_instance_hex()
    } else {
        requested.to_owned()
    }
}

fn random_instance_hex() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x =
        nanos ^ ((u64::from(std::process::id())) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    format!("{:08x}", x as u32)
}

fn wait_writer_lock_released(state_dir: &std::path::Path, tool: &str, conversation: &str) {
    std::thread::sleep(std::time::Duration::from_millis(250));
    if tool.trim().is_empty() || conversation.trim().is_empty() || state_dir.as_os_str().is_empty()
    {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while std::time::Instant::now() < deadline {
        if crate::writerlock::status(state_dir, tool, conversation)
            != crate::writerlock::LockStatus::Active
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
}

fn terminal_command(tool: &str, conversation: &str) -> (String, Vec<String>) {
    let resume_args = |flag: &str| {
        if conversation.trim().is_empty() {
            Vec::new()
        } else {
            vec![flag.to_owned(), conversation.trim().to_owned()]
        }
    };
    match tool {
        "codex" => ("codex".to_owned(), resume_args("resume")),
        "claude" => ("claude".to_owned(), resume_args("--resume")),
        "pi" => ("pi".to_owned(), resume_args("--session")),
        "omp" => ("omp".to_owned(), resume_args("--resume")),
        other => (other.to_owned(), Vec::new()),
    }
}

fn launch_command(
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

fn binary_for_tool(tool: &str) -> String {
    let canonical = crate::runtime::local_thinking::canonical_tool(tool);
    match canonical.as_str() {
        "antigravity" => "agy".to_owned(),
        _ => canonical,
    }
}

fn executable_available(program: &str) -> bool {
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

#[cfg(test)]
mod session_start_tests {
    use super::*;

    #[test]
    fn closed_pi_is_not_a_live_target() -> Result<(), Box<dyn std::error::Error>> {
        struct Child;
        impl crate::runtime::ChildProcess for Child {
            fn write_line(&mut self, _: &str) -> Result<(), RuntimeError> {
                Ok(())
            }
            fn kill(&mut self) -> Result<(), RuntimeError> {
                Ok(())
            }
        }
        let dir = std::env::temp_dir().join(format!("oms-closed-pi-{}", std::process::id()));
        let service = BridgeService::new(BridgeConfig {
            state_dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })?;
        let sid = "pi abc 12345678";
        let (reader, _writer) = std::io::pipe()?;
        let pi = crate::runtime::pi::PiSession::start(
            LaunchSpec {
                sid: sid.into(),
                tool: "pi".into(),
                cwd: "/tmp/ws".into(),
                instance_id: "12345678".into(),
                resume_conversation: "history".into(),
                initial_messages: vec![],
                now_ms: 1,
            },
            Box::new(Child),
            Box::new(std::io::BufReader::new(reader)),
            Duration::ZERO,
        );
        lock(&service.agents).insert(sid.into(), ManagedAgent::Pi(pi.clone()));
        assert_eq!(service.runtime_sessions().len(), 1);
        assert!(service.rpc_session(sid).is_some());
        pi.close("process exited");
        assert!(service.rpc_session(sid).is_none());
        assert_eq!(
            service.send_prompt_to(sid, "test").err().map(|e| e.code()),
            Some(ErrorCode::NotFound)
        );
        assert!(service.session_config(sid).is_err());
        assert!(service.runtime_sessions().is_empty());
        assert_eq!(pi.agent().session().conversation_id(), "history");
        Ok(())
    }

    #[test]
    fn history_has_a_runtime_instance_even_with_default_workspace() {
        let instance = runtime_instance("", "history");
        assert_eq!(instance.len(), 8);
        assert!(instance.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(runtime_instance("explicit", "history"), "explicit");
        assert_eq!(runtime_instance("", ""), "");
    }

    #[test]
    fn codex_restores_large_threads_without_expanding_other_tools() {
        let seed = vec![
            Message {
                parts: vec![crate::frames::Part::Text(crate::frames::TextPart {
                    text: "x".repeat(2048),
                })],
                ..Message::default()
            };
            4097
        ];
        assert!(resume_fits("codex", &seed));
        assert!(!resume_fits("pi", &seed));
        assert!(!resume_fits("codex", &vec![Message::default(); 10_001]));
        assert!(!admission_fits(0, 3 * resume_budget("codex")));
    }

    #[test]
    fn reserve_pending_restores_without_overflow() {
        assert!(admission_fits(0, RESUME_BYTES));
        assert!(!admission_fits(
            NATIVE_ADMISSION_BYTES - RESUME_BYTES,
            RESUME_BYTES
        ));
        assert!(!admission_fits(usize::MAX, usize::MAX));
    }
}
