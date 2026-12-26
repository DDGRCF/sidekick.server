//! Bridge Service 的共享状态与历史能力接线。
//!
//! LocalBackend 负责请求分派。启动、终端、工作区和历史读取各自持有具体操作。

mod editor;
mod launch;
mod sessions;
mod terminal;
mod ui;
mod workspace;
use launch::*;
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
use crate::local_rpc::{
    AgentBackend, HistoryBackend, LocalError, SessionBackend, TerminalBackend, WorkspaceBackend,
};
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

// 为恢复后的实时消息预留空间。只复制尾部，避免克隆整个共享快照。
fn resume_tail<'a>(tool: &str, messages: &'a [Message]) -> &'a [Message] {
    let mut remaining = resume_budget(tool) * 3 / 4;
    let mut start = messages.len();
    for message in messages
        .iter()
        .rev()
        .take(crate::session::SESSION_MESSAGE_COUNT_LIMIT * 3 / 4)
    {
        let cost =
            crate::history::incremental::estimate_cost("", &[], std::slice::from_ref(message))
                as usize;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start -= 1;
    }
    &messages[start..]
}

#[derive(Clone)]
enum ManagedAgent {
    Ui(Arc<AgentSession>),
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
            Self::Ui(session) => session.clone(),
            Self::Codex(session) => session.agent(),
            Self::Claude(session) => session.agent(),
            Self::Acp(session) => session.agent(),
            Self::Pi(session) => session.agent(),
        }
    }

    fn send_prompt(&self, text: &str) -> Result<(), RuntimeError> {
        match self {
            Self::Ui(_) => Err(RuntimeError::Unsupported("UI only".into())),
            Self::Codex(session) => session.send_prompt(text),
            Self::Claude(session) => session.send_prompt(text),
            Self::Acp(session) => session.submit_prompt(text),
            Self::Pi(session) => session.send_prompt(text),
        }
    }

    fn close(&self, reason: &str) {
        match self {
            Self::Ui(session) => session.close(reason),
            Self::Codex(session) => session.close(reason),
            Self::Claude(session) => session.close(reason),
            Self::Acp(session) => session.close(reason),
            Self::Pi(session) => session.close(reason),
        }
    }

    fn interrupt(&self) -> Result<(), RuntimeError> {
        self.agent().cancel_followups();
        self.agent().cancel_ui(BridgeService::now_ms());
        match self {
            Self::Ui(_) => Ok(()),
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
    scoped_quotas: quotas::scoped::Scoped,
    agy_catalog: Arc<crate::runtime::acp::agy_catalog::Catalog>,
    mux: Tmux,
    state_dir: PathBuf,
    agents: Arc<Mutex<HashMap<String, ManagedAgent>>>,
    starting: Starting,
    agent_defaults: Mutex<crate::bridge::agent_defaults::AgentDefaultStore>,
    media: crate::bridge::media::MediaStore,
    workspaces: Mutex<Vec<String>>,
    ui_socket: Option<PathBuf>,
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
        let media = crate::bridge::media::MediaStore::new(&home);
        let workspace_list = config.workspaces.clone();
        Ok(Self {
            state_dir: state_dir.clone(),
            mux: Tmux::new(&config.tmux_socket, Arc::new(ProcessRunner::default())),
            config,
            history: Registry::new(tool_configs).with_state_dir(state_dir),
            scoped_quotas: Default::default(),
            quotas: crate::runtime::quota_providers::ProviderQuotas::new(Arc::new(Self::now_ms)),
            agy_catalog: Default::default(),
            agents: Arc::default(),
            starting: Mutex::new(HashMap::new()),
            media,
            workspaces: Mutex::new(workspace_list),
            ui_socket: None,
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

    fn live_agent(&self, sid: &str) -> Option<ManagedAgent> {
        lock(&self.agents)
            .get(sid)
            .filter(|a| !a.agent().is_closed())
            .cloned()
    }

    // 对核对过身份的进程执行动作，避免校验后按 SID 再查时命中新实例。
    fn conversation_agent(&self, id: &str, conv: Option<&str>) -> Result<ManagedAgent, LocalError> {
        self.live_agent(id)
            .filter(|agent| conv.is_none_or(|id| agent.agent().session().conversation_id() == id))
            .ok_or_else(|| LocalError::not_found("runtime session not found"))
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

    fn mux_sessions(&self) -> Result<Vec<crate::mux::Session>, LocalError> {
        if !executable_available(self.mux.binary_path()) {
            return Ok(Vec::new());
        }
        self.mux.list().map_err(Self::map_mux_error)
    }

    fn mux_records(&self, sessions: &[crate::mux::Session]) -> Vec<state::Record> {
        sessions
            .iter()
            .filter_map(|session| state::read(&self.state_dir, &session.id))
            .collect()
    }

    fn raw_sessions(&self) -> Result<Vec<Session>, LocalError> {
        let mux_sessions = self.mux_sessions()?;
        if mux_sessions.is_empty() {
            return Ok(self.runtime_sessions());
        }
        let state_records = self.mux_records(&mux_sessions);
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
            RuntimeError::Startup(failure) => {
                eprintln!("[agent.start] {failure}");
                LocalError::unavailable(failure.to_string())
            }
            RuntimeError::Unsupported(_) => LocalError::unsupported("当前 Agent 不支持此操作"),
            RuntimeError::QueueUnavailable => LocalError::unavailable("待发队列已满或已停止"),
            RuntimeError::Closed => LocalError::not_found("runtime session not found"),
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

impl SessionBackend for BridgeService {
    fn hello_info(&self, agent: &str) -> crate::frames::Hello {
        let quotas = self.quota_snapshots(false);
        let workspaces =
            crate::bridge::service_logic::proto_workspaces(&self.workspaces_snapshot());
        let tools = self
            .config
            .tools
            .iter()
            .filter(|tool| tool.as_str() != "shell")
            .map(|tool| crate::frames::ToolInfo {
                name: tool.clone(),
                installed: executable_available(&binary_for_tool(tool)),
                structured_history: self.history.supports_structured(tool),
                quota: quotas
                    .get(&crate::runtime::local_thinking::canonical_tool(tool))
                    .cloned()
                    .map(Box::new),
            })
            .collect();
        let mut capabilities = vec![
            "history".to_owned(),
            "workspace_context".to_owned(),
            "rpc_runtime".to_owned(),
            "session_config".to_owned(),
            "input_delivery_v1".to_owned(),
            "native_access_v1".to_owned(),
            "agent_maintenance".to_owned(),
            crate::session::CHAT_IDENTITY_CAPABILITY.to_owned(),
        ];
        if self.editor_available() {
            capabilities.push("open_in_nvim".to_owned());
        }
        if crate::platform::preview_worker().is_some() {
            capabilities.push("desktop_preview_v5".into());
        }
        if executable_available(self.mux.binary_path())
            && crate::platform::terminal::available(executable_available)
        {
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
    fn list_sessions(&self) -> Result<Vec<Session>, LocalError> {
        Ok(crate::bridge::session_scan::list_sessions_sorted(
            self.raw_sessions()?,
        ))
    }
    fn remote_input(&self, request: &crate::frames::InputRequest) -> Result<(), LocalError> {
        use crate::runtime::followups::Target;
        let id = &request.session_id;
        let text = &request.text;
        if request.delivery.is_empty() {
            return self.input(id, text, request.submit);
        }
        if !request.submit || text.len() > self.max_input_bytes() {
            return Err(LocalError::invalid("invalid native input"));
        }
        let agent = lock(&self.agents)
            .get(id)
            .cloned()
            .ok_or_else(|| LocalError::not_found("runtime session not found"))?;
        match (request.delivery.as_str(), &agent) {
            ("steer", ManagedAgent::Acp(s)) => s.submit_input(text, true),
            ("steer", _) | ("queue", ManagedAgent::Acp(_)) => agent.send_prompt(text),
            ("queue", ManagedAgent::Pi(s)) => s.queue_prompt(text),
            ("queue", ManagedAgent::Codex(s)) => s
                .agent()
                .queue_input(text, Target::Codex(Arc::downgrade(s))),
            ("queue", ManagedAgent::Claude(s)) => s.queue_prompt(text),
            _ => return Err(LocalError::invalid("invalid delivery")),
        }
        .map_err(Self::map_runtime_error)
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
    fn interrupt_session(&self, id: &str, conv: Option<&str>) -> Result<(), LocalError> {
        let agent = self.conversation_agent(id, conv)?;
        agent.interrupt().map_err(Self::map_runtime_error)
    }
    fn ui(
        &self,
        id: &str,
        conv: &str,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, LocalError> {
        self.route_ui(id, conv, input)
    }
    fn respond_runtime_request(
        &self,
        request: &crate::frames::RespondRuntimeRequest,
        conv: Option<&str>,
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
        let agent = self.conversation_agent(&request.session_id, conv)?;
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
        sessions::start_remote(self, request)
    }
    fn rpc_session(&self, id: &str) -> Option<Arc<dyn crate::local_rpc::RpcSessionHandle>> {
        self.live_agent(id).map(|agent| {
            Arc::new(crate::local_rpc::SessionRpcHandle::new(
                agent.agent().session(),
            )) as Arc<dyn crate::local_rpc::RpcSessionHandle>
        })
    }
    fn send_prompt_to(&self, id: &str, conv: &str, text: &str) -> Result<(), LocalError> {
        if text.len() > self.max_input_bytes() {
            return Err(LocalError::invalid("input exceeds configured byte limit"));
        }
        let agent = self.conversation_agent(id, Some(conv))?;
        agent.send_prompt(text).map_err(Self::map_runtime_error)
    }
    fn start_session(
        &self,
        tool: &str,
        cwd: &str,
        resume: &str,
        instance: &str,
    ) -> Result<Session, LocalError> {
        sessions::start_session(self, tool, cwd, resume, instance)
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
impl HistoryBackend for BridgeService {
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
        sessions::get_messages_page_anchored(self, tool, conv, after, before, limit, anchor)
    }
}
impl AgentBackend for BridgeService {
    fn tool_quotas(&self) -> Vec<(String, crate::frames::QuotaInfo)> {
        self.quota_snapshots(true).into_iter().collect()
    }
    fn agent_maintenance(
        &self,
        req: &crate::frames::AgentMaintenanceRequest,
    ) -> Result<crate::frames::AgentMaintenanceResponse, LocalError> {
        self.maintain(req)
    }
    fn session_config(&self, id: &str) -> Result<crate::frames::SessionConfig, LocalError> {
        let agent = self.live_agent(id);
        match agent {
            Some(agent) => {
                let runtime = agent.agent();
                if let ManagedAgent::Codex(codex) = &agent {
                    codex.ensure_catalog();
                }
                if runtime.session().tool() == "antigravity" {
                    self.agy_catalog.ensure(&runtime);
                }
                if matches!(agent, ManagedAgent::Acp(_)) {
                    runtime.refresh_acp_context(false);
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
        if runtime_mode != crate::frames::RuntimeMode::Unspecified {
            if !model.trim().is_empty() || !thinking.trim().is_empty() {
                return Err(LocalError::invalid("请单独切换访问权限"));
            }
            let runtime = agent.agent();
            let _guard = runtime
                .idle_access_guard()
                .map_err(|_| LocalError::unavailable("请等当前操作完成后再切换权限"))?;
            let session = runtime.session();
            let config = session.config();
            if !config.supported_runtime_modes.contains(&runtime_mode) {
                return Err(LocalError::invalid("当前 Agent 不支持切换到此权限"));
            }
            if config.runtime_mode == runtime_mode {
                return Ok(config);
            }
            let result = match &agent {
                ManagedAgent::Codex(codex) => codex.change_access(runtime_mode),
                ManagedAgent::Claude(claude) => claude.change_access(runtime_mode),
                _ => return Err(LocalError::invalid("权限由 Agent 管理")),
            };
            result.map_err(|_| LocalError::unavailable("Agent 未确认权限切换，请检查当前权限"))?;
            let actual = session.config();
            if runtime.is_closed() || actual.runtime_mode != runtime_mode {
                return Err(LocalError::unavailable("Agent 当前权限与请求不一致"));
            }
            return Ok(actual);
        }
        if let ManagedAgent::Codex(codex) = &agent
            && (!model.trim().is_empty() || !thinking.trim().is_empty())
        {
            return codex
                .select(model.trim(), thinking.trim(), Self::now_ms())
                .map_err(Self::map_runtime_error);
        }
        if let ManagedAgent::Pi(pi) = &agent
            && (!model.trim().is_empty() || !thinking.trim().is_empty())
        {
            let config = pi
                .configure(model.trim(), thinking.trim())
                .map_err(Self::map_runtime_error)?;
            if !model.trim().is_empty() {
                self.refresh_quota(&agent.agent());
            }
            return Ok(config);
        }
        if let ManagedAgent::Acp(acp) = &agent
            && (!model.trim().is_empty() || !thinking.trim().is_empty())
        {
            return acp
                .select(model.trim(), thinking.trim())
                .map_err(Self::map_runtime_error);
        }
        let session = agent.agent().session();
        let config = session.configure(model.trim(), thinking.trim(), Self::now_ms());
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
}
impl TerminalBackend for BridgeService {
    fn capture(&self, id: &str, lines: i64) -> Result<(String, u32, u32), LocalError> {
        let capture = self.mux.capture(id, lines).map_err(Self::map_mux_error)?;
        Ok((
            String::from_utf8_lossy(&capture.ansi).into_owned(),
            capture.cols,
            capture.rows,
        ))
    }
    fn pty_write(&self, id: &str, data: &[u8]) -> Result<(), LocalError> {
        terminal::pty_write(self, id, data)
    }
    fn pty_resize(&self, id: &str, cols: u32, rows: u32, _force: bool) -> Result<(), LocalError> {
        terminal::pty_resize(self, id, cols, rows, _force)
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
    fn open_pty(&self, id: &str) -> Result<(), LocalError> {
        terminal::open_pty(self, id)
    }
    fn read_pty(&self, id: &str, max: usize) -> Result<Option<(Vec<u8>, u32, u32)>, LocalError> {
        terminal::read_pty(self, id, max)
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
        terminal::handover_session(self, request)
    }
    fn switch_to_terminal(
        &self,
        request: &crate::frames::SwitchToTerminalRequest,
    ) -> Result<crate::frames::SwitchToTerminalResponse, LocalError> {
        terminal::switch_to_terminal(self, request)
    }
}
impl WorkspaceBackend for BridgeService {
    fn attach_files(&self, cwd: &str, message: &mut crate::frames::Message) {
        self.media.attach_files(cwd, message);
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
        workspace::read_file(self, request)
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
        workspace::upload_media(self, peer_id, request)
    }
    fn list_files(
        &self,
        request: &crate::frames::ListFilesRequest,
    ) -> Result<crate::frames::ListFilesResponse, LocalError> {
        workspace::list_files(self, request)
    }
    fn get_workspace_context(
        &self,
        request: &crate::frames::GetWorkspaceContextRequest,
    ) -> Result<crate::frames::WorkspaceContext, LocalError> {
        workspace::get_workspace_context(self, request)
    }
    fn browse_host_dirs(
        &self,
        request: &crate::frames::BrowseHostDirsRequest,
    ) -> Result<crate::frames::BrowseHostDirsResponse, LocalError> {
        workspace::browse_host_dirs(self, request)
    }
    fn open_in_nvim(
        &self,
        request: &crate::frames::OpenInNvimRequest,
    ) -> Result<crate::frames::OpenInNvimResponse, LocalError> {
        editor::open_in_nvim(self, request)
    }
    fn add_workspace(
        &self,
        request: &crate::frames::AddWorkspaceRequest,
    ) -> Result<crate::frames::AddWorkspaceResponse, LocalError> {
        workspace::add_workspace(self, request)
    }
}

fn resolve_session_cwd(
    agents: &Mutex<HashMap<String, ManagedAgent>>,
    state_dir: &std::path::Path,
    sid: &str,
) -> Option<String> {
    if let Some(agent) = { lock(agents).get(sid).cloned() } {
        return Some(agent.agent().session().cwd());
    }
    saved_session(state_dir, sid).map(|record| record.cwd)
}

fn saved_session(state_dir: &std::path::Path, sid: &str) -> Option<state::Record> {
    state::read(state_dir, sid).or_else(|| state::read(&state_dir.join("runtime"), sid))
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

pub(super) fn random_instance_hex() -> String {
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
            service
                .send_prompt_to(sid, "missing", "test")
                .err()
                .map(|e| e.code()),
            Some(ErrorCode::NotFound)
        );
        assert!(service.session_config(sid).is_err());
        assert!(service.runtime_sessions().is_empty());
        assert_eq!(pi.agent().session().conversation_id(), "history");
        Ok(())
    }

    #[test]
    fn native_binding_survives_close_without_becoming_a_mux_binding()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("docklet-bind-{}", std::process::id()));
        let cwd = "/tmp/workspace";
        let sid = crate::sid::generate_sid("pi", cwd, "", cwd, None)?;
        let session = crate::session::SingleSession::new(
            crate::session::SessionSpec {
                sid: sid.clone(),
                tool: "pi".into(),
                cwd: cwd.into(),
                conversation_id: "resumed".into(),
                ..Default::default()
            },
            0,
        );
        session.bind_storage(dir.join("runtime"))?;
        let bound = || saved_session(&dir, &sid).and_then(|record| record.conversation);
        assert_eq!(bound().ok_or("未写入已恢复会话")?.id, "resumed");
        session.set_conversation_id("confirmed", 1);
        session.close("test", 2);
        assert_eq!(bound().ok_or("关闭后丢失绑定")?.id, "confirmed");
        assert!(state::list(&dir)?.is_empty());
        assert_eq!(
            resolve_session_cwd(&Mutex::default(), &dir, &sid).as_deref(),
            Some(cwd)
        );
        std::fs::remove_dir_all(dir)?;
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
        assert_eq!(resume_tail("codex", &seed).len(), seed.len());
        assert!((1..seed.len()).contains(&resume_tail("pi", &seed).len()));
        assert_eq!(
            resume_tail("codex", &vec![Message::default(); 10_001]).len(),
            7500
        );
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
