//! Bridge Service 的共享状态与历史能力接线。
//!
//! 这里先将既有历史注册表接到本地控制面。协议字段、socket 路径与现有命令名保持不变。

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
    mux: Tmux,
    state_dir: PathBuf,
    agents: Mutex<HashMap<String, ManagedAgent>>,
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
            agents: Mutex::new(HashMap::new()),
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
    ) -> Result<Vec<Message>, LocalError> {
        if conv.is_empty() {
            return Ok(Vec::new());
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
        if snapshot.len() > 16_384
            || crate::history::incremental::estimate_cost("", &[], &snapshot) > 8 << 20
        {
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
        Ok(Arc::unwrap_or_clone(snapshot))
    }

    fn raw_sessions(&self) -> Result<Vec<Session>, LocalError> {
        let mux_sessions = self.mux.list().map_err(Self::map_mux_error)?;
        let state_records = state::list(&self.state_dir)
            .map_err(|_| LocalError::internal("session state could not be read"))?;
        let empty_attach_count = |_id: &str| 0;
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
            remote_pty_attach_count: &empty_attach_count,
            resolve_conv_from_pid: &no_conversation,
            remembered_conversation: &no_remembered_conversation,
            native_activity: &native_activity,
        };
        let runtime_sessions = lock(&self.agents)
            .values()
            .map(Self::runtime_session)
            .collect::<Vec<_>>();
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
            RuntimeError::Closed => LocalError::unavailable("Agent session is closed"),
            RuntimeError::Io(_) => LocalError::unavailable("Agent process could not be started"),
            RuntimeError::TimedOut(_) => {
                LocalError::new(ErrorCode::TimedOut, "Agent response timed out")
            }
        }
    }

    fn runtime_session(runtime: &ManagedAgent) -> Session {
        runtime.agent().session().proto_session()
    }
}

impl LocalBackend for BridgeService {
    fn hello_info(&self, agent: &str) -> crate::frames::Hello {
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
                ..Default::default()
            })
            .collect();
        crate::frames::Hello {
            agent: agent.to_owned(),
            capabilities: vec![
                "history".to_owned(),
                "rpc_runtime".to_owned(),
                crate::session::CHAT_IDENTITY_CAPABILITY.to_owned(),
            ],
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
        self.mux.stop(id).map_err(Self::map_mux_error)
    }

    fn interrupt_session(&self, id: &str) -> Result<(), LocalError> {
        let agent = lock(&self.agents)
            .get(id)
            .cloned()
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
        let agent = lock(&self.agents)
            .get(&request.session_id)
            .cloned()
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
        lock(&self.agents).get(id).map(|agent| {
            Arc::new(crate::local_rpc::SessionRpcHandle::new(
                agent.agent().session(),
            )) as Arc<dyn crate::local_rpc::RpcSessionHandle>
        })
    }

    fn send_prompt_to(&self, id: &str, text: &str) -> Result<(), LocalError> {
        if text.len() > self.max_input_bytes() {
            return Err(LocalError::invalid("input exceeds configured byte limit"));
        }
        let agent = lock(&self.agents)
            .get(id)
            .cloned()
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
        let sid = crate::sid::generate_sid(
            &tool,
            &cwd,
            &home,
            &cwd,
            (!instance.is_empty()).then_some(instance),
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
        let (program, args) = launch_command(&tool, resume, mode)?;
        let initial_messages = self.resume_messages(&tool, resume, &workspace, &home)?;
        let launch = LaunchSpec {
            sid: sid.clone(),
            tool: tool.clone(),
            cwd: cwd.clone(),
            instance_id: instance.to_owned(),
            resume_conversation: resume.to_owned(),
            initial_messages,
            now_ms: Self::now_ms(),
        };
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
        if managed.agent().is_closed() {
            return Err(LocalError::unavailable("Agent exited during startup"));
        }
        let session = Self::runtime_session(&managed);
        lock(&self.agents).insert(sid, managed);
        Ok(session)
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
        if let Some(session) = session {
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
        let agent = { lock(&self.agents).get(id).cloned() };
        match agent {
            Some(agent) => Ok(agent.agent().session().config()),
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
        let agent = { lock(&self.agents).get(id).cloned() };
        let Some(agent) = agent else {
            return Err(LocalError::not_found("session not found"));
        };
        let session = agent.agent().session();
        let mut config = session.config();
        if !model.trim().is_empty() {
            config.model = model.trim().to_owned();
        }
        if !thinking.trim().is_empty() {
            config.thinking_level = thinking.trim().to_owned();
        }
        if runtime_mode != crate::frames::RuntimeMode::Unspecified {
            config.runtime_mode = runtime_mode;
        }
        session.update_config(config.clone(), Self::now_ms());
        Ok(config)
    }

    fn list_commands(
        &self,
        request: &crate::frames::ListCommandsRequest,
    ) -> Result<Vec<crate::frames::SlashCommand>, LocalError> {
        // 命令目录来自驱动的 available_commands_update / initialize 声明；
        // 未知会话返回空表（客户端据此不展示斜杠命令入口）。
        let agent = { lock(&self.agents).get(&request.session_id).cloned() };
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
        let agent = { lock(&self.agents).get(id).cloned() };
        let Some(agent) = agent else {
            return Err(LocalError::not_found("session not found"));
        };
        let model = agent.agent().session().config().model;
        match agent.agent().session().begin_compact(&model, instructions) {
            Ok((_seq, status)) => Ok((true, status)),
            Err(crate::runtime::compact::CompactError::Busy) => {
                Ok((false, "压缩已在进行中".to_owned()))
            }
            Err(crate::runtime::compact::CompactError::Closed) => {
                Err(LocalError::not_found("session not found"))
            }
        }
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
        let mut ptys = lock(&self.ptys);
        if ptys.contains_key(id) {
            return Ok(());
        }
        let cwd = resolve_session_cwd(&self.agents, &self.state_dir, id)
            .ok_or_else(|| LocalError::not_found("session not found"))?;
        let home = crate::home_from_env();
        let workspace = self
            .resolve_workspace(&cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
        let shell_env = crate::env_str("SHELL");
        let shell = crate::bridge::pty_stream::resolve_default_shell(
            if shell_env.is_empty() {
                None
            } else {
                Some(&shell_env)
            },
            |candidate| std::path::Path::new(candidate).exists(),
        );
        let pty = crate::bridge::pty_stream::PtyAttachment::open(
            &shell,
            &[],
            &workspace,
            &crate::bridge::pty_stream::pty_attach_env(&[]),
            120,
            40,
        )
        .map_err(|error| LocalError::new(error.code, error.message))?;
        ptys.insert(id.to_owned(), Arc::new(pty));
        Ok(())
    }

    fn read_pty(&self, id: &str, max: usize) -> Result<Option<(Vec<u8>, u32, u32)>, LocalError> {
        let pty = { lock(&self.ptys).get(id).cloned() };
        let Some(pty) = pty else {
            return Ok(None);
        };
        let mut buffer = vec![0u8; max.max(1)];
        match pty.read_chunk(&mut buffer) {
            Ok(Some(read)) => {
                buffer.truncate(read);
                let (cols, rows, _) = pty.meta();
                Ok(Some((buffer, cols, rows)))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                lock(&self.ptys).remove(id);
                pty.close();
                Err(LocalError::new(error.code, error.message))
            }
        }
    }

    fn close_pty(&self, id: &str) {
        if let Some(pty) = lock(&self.ptys).remove(id) {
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
            let agent = { lock(&self.agents).get(target_id).cloned() };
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
        let agent = { lock(&self.agents).get(sid).cloned() };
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
        let conversation = session.conversation_id();
        // 热切换是进程接力：先停掉 RPC 进程，等写锁释放，再用新实例启动终端会话。
        session.close("switched to terminal", Self::now_ms());
        lock(&self.agents).remove(sid);
        wait_writer_lock_released(&self.state_dir, &tool, &conversation);
        let cwd = workspace.to_string_lossy().into_owned();
        let instance = random_instance_hex();
        let new_sid = crate::sid::generate_sid(&tool, &cwd, &home, &cwd, Some(&instance))
            .map_err(|_| LocalError::invalid("could not create session id"))?;
        let (program, args) = terminal_command(&tool, &conversation);
        let mut cmd = vec![program];
        cmd.extend(args);
        let started = self
            .mux
            .start(&crate::mux::StartSpec {
                sid: new_sid.clone(),
                cwd: cwd.clone(),
                cmd,
                env: crate::bridge::pty_stream::pty_attach_env(&[])
                    .into_iter()
                    .map(|(key, value)| (key, Some(value)))
                    .collect(),
                mux_focus: false,
                cols,
                rows,
            })
            .map_err(Self::map_mux_error)?;
        let session = crate::frames::Session {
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
