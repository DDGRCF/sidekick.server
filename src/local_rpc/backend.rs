//! 本地控制面需要的会话和后端能力。
use super::{
    Arc, DEFAULT_MAX_INPUT_BYTES, HistoryEntry, Key, LocalError, Message, Session, SingleSession,
    Subscription,
};

/// RPC 会话的只读句柄（watch/锚点/列表用）；发送动作走后端接口。
pub trait RpcSessionHandle: Send + Sync {
    /// 原子读取绑定会话的运行状态和回复序号，关闭或换绑时返回空。
    fn agent_progress(&self, conversation: &str) -> Option<crate::session::AgentProgress>;
    /// 会话 proto 视图。
    fn proto_session(&self) -> Session;
    /// 当前 conversation id。
    fn conversation_id(&self) -> String;
    /// 会话是否存活。
    fn is_live(&self) -> bool;
    /// 工具名。
    fn tool(&self) -> String;
    /// 只读配置快照，不触发模型或额度查询。
    fn config(&self) -> crate::frames::SessionConfig;
    /// 仍在等待答复的请求。
    fn pending_requests(&self) -> Vec<crate::frames::RuntimeRequest>;
    /// 按 seq 取消息（锚点校验用）。
    fn message_by_seq(&self, seq: u64) -> Option<Message>;
    /// 订阅事件窗口（after_seq、初始尾窗、仅通知）。
    fn subscribe_window(&self, after_seq: u64, tail: u32, notify_only: bool) -> Subscription;
}

/// 把单会话状态机适配为 RPC 句柄。
pub struct SessionRpcHandle {
    session: Arc<SingleSession>,
}

impl SessionRpcHandle {
    /// 用共享的单会话状态机构造句柄。
    pub fn new(session: Arc<SingleSession>) -> Self {
        Self { session }
    }

    /// 取回底层会话状态机。
    pub fn session(&self) -> &Arc<SingleSession> {
        &self.session
    }
}

impl RpcSessionHandle for SessionRpcHandle {
    fn agent_progress(&self, conversation: &str) -> Option<crate::session::AgentProgress> {
        self.session.agent_progress(conversation)
    }
    fn proto_session(&self) -> Session {
        self.session.proto_session()
    }
    fn conversation_id(&self) -> String {
        self.session.conversation_id()
    }
    fn is_live(&self) -> bool {
        !self.session.is_closed()
    }
    fn tool(&self) -> String {
        self.session.tool()
    }
    fn config(&self) -> crate::frames::SessionConfig {
        self.session.config()
    }
    fn pending_requests(&self) -> Vec<crate::frames::RuntimeRequest> {
        self.session.pending_requests()
    }
    fn message_by_seq(&self, seq: u64) -> Option<Message> {
        self.session.message_by_seq(seq)
    }
    fn subscribe_window(&self, after_seq: u64, tail: u32, notify_only: bool) -> Subscription {
        self.session.subscribe_window(after_seq, tail, notify_only)
    }
}

/// 会话身份、生命周期、输入与交互。未实现的操作显式返回不支持。
pub trait SessionBackend: Send + Sync {
    /// 返回已配置的 Rig 工作站状态目录，禁止从手机传入。
    fn rig_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// 返回工作站用户技能的基目录。默认仅使用当前项目，不访问运行账户的个人目录。
    fn rig_skill_home(&self) -> &str {
        ""
    }
    /// 当前账户实际配置的候选模型。只允许返回公开标识，不含端点和凭据。
    fn rig_models(&self) -> Option<Vec<crate::frames::ModelOption>> {
        None
    }
    /// 按协议字段组装 Hello 能力；默认只暴露身份协商。
    fn hello_info(&self, agent: &str) -> crate::frames::Hello {
        crate::frames::Hello {
            agent: agent.to_owned(),
            capabilities: vec![crate::session::CHAT_IDENTITY_CAPABILITY.to_owned()],
            ..Default::default()
        }
    }
    /// status 响应里除 pid/socket 外的字段（workspaces/tools 等由部署方提供）。
    fn status_fields(&self) -> Vec<(String, serde_json::Value)> {
        Vec::new()
    }
    /// 全部会话列表（sessions/list 与 rpc_list 的数据源）。
    fn list_sessions(&self) -> Result<Vec<Session>, LocalError> {
        Err(LocalError::unsupported(
            "list_sessions is not available in this backend",
        ))
    }
    /// rpc_list 数据源：默认取 list_sessions 中 live 的子集。
    fn rpc_sessions(&self) -> Result<Vec<Session>, LocalError> {
        match self.list_sessions() {
            Ok(sessions) => Ok(sessions.into_iter().filter(|s| s.live).collect()),
            Err(err) => Err(err),
        }
    }
    /// rpc 句柄查询（rpc_watch/rpc_result/rpc_send 守卫）。
    fn rpc_session(&self, _id: &str) -> Option<Arc<dyn RpcSessionHandle>> {
        None
    }
    /// 向匹配的受管会话发布、更新或查询一个本地界面。
    ///
    /// # Errors
    /// 后端不支持、身份已过期或布局无效。
    fn ui(
        &self,
        _id: &str,
        _conv: &str,
        _input: &serde_json::Value,
    ) -> Result<serde_json::Value, LocalError> {
        Err(LocalError::unsupported("UI unavailable"))
    }
    /// 向 rpc 会话发送提示文本（调用方已完成 conv/live/门控校验）。
    fn send_prompt_to(&self, _id: &str, _conv: &str, _text: &str) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "rpc send is not available in this backend",
        ))
    }
    /// 按远端指定的启动策略执行。缺少目标时禁止隐式新建。
    fn start_remote(
        &self,
        request: &crate::frames::StartSessionRequest,
    ) -> Result<Session, LocalError> {
        use crate::frames::StartSessionRequestTarget as Target;
        match request.target {
            Some(Target::Native(_)) => self.start_session(
                &request.tool,
                &request.cwd,
                &request.resume_conversation_id,
                "",
            ),
            None => Err(LocalError::invalid("target required")),
            _ => Err(LocalError::unsupported("session target unavailable")),
        }
    }
    /// 启动会话（start 命令）。
    fn start_session(
        &self,
        _tool: &str,
        _cwd: &str,
        _resume: &str,
        _instance: &str,
    ) -> Result<Session, LocalError> {
        Err(LocalError::unsupported(
            "start is not available in this backend",
        ))
    }
    /// 停止单个会话（stop 命令带 id 时）。
    fn stop_session(&self, _id: &str) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "stop is not available in this backend",
        ))
    }
    /// 中断 native Agent 当前轮次。
    fn interrupt_session(&self, _id: &str, _conv: Option<&str>) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "interrupt is not available in this backend",
        ))
    }
    /// 回复 native Agent 发出的审批请求。
    fn respond_runtime_request(
        &self,
        _request: &crate::frames::RespondRuntimeRequest,
        _conv: Option<&str>,
    ) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "runtime request response is not available in this backend",
        ))
    }
    /// 向 mux/任意会话递交输入（input 命令）。
    fn input(&self, _id: &str, _text: &str, _submit: bool) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "input is not available in this backend",
        ))
    }
    /// 发送允许列表按键（keys 命令）。
    fn keys(&self, _id: &str, _keys: &[Key]) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "keys are not available in this backend",
        ))
    }
    /// 编辑器接管（rpc_takeover；server/id/conv 已由分发层校验非空）。
    fn takeover(&self, _server: &str, _id: &str, _conv: &str) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "takeover is not available in this backend",
        ))
    }
    /// rpc 工具是否在允许列表内（默认放行，部署层按配置覆盖）。
    fn validate_tool(&self, _tool: &str) -> bool {
        true
    }
    /// 最大输入字节数（rpc_send 检查）。
    fn max_input_bytes(&self) -> usize {
        DEFAULT_MAX_INPUT_BYTES
    }
}

/// 历史列表、锚点和分页。未实现的操作显式返回不支持。
pub trait HistoryBackend: Send + Sync {
    /// 历史条目（history 命令；本阶段不支持 page_token 续页）。
    fn list_history(
        &self,
        _tool: &str,
        _cwd: &str,
        _limit: u32,
    ) -> Result<Vec<HistoryEntry>, LocalError> {
        Err(LocalError::unsupported(
            "history is not available in this backend",
        ))
    }
    /// 历史分页；未实现游标语义的后端必须显式返回 unsupported。
    fn list_history_page(
        &self,
        tool: &str,
        cwd: &str,
        limit: u32,
        _page_token: &str,
    ) -> Result<(Vec<HistoryEntry>, String), LocalError> {
        let _ = (tool, cwd, limit);
        Err(LocalError::unsupported(
            "history pagination is not available in this backend",
        ))
    }
    /// 消息增量/分页（messages 命令）。
    fn get_messages(
        &self,
        _tool: &str,
        _conv: &str,
        _after: u64,
        _limit: u32,
    ) -> Result<(Vec<Message>, bool), LocalError> {
        Err(LocalError::unsupported(
            "messages are not available in this backend",
        ))
    }
    /// 消息分页并返回当前最新序号，用于判断客户端是否需要 Reset。
    fn get_messages_page(
        &self,
        tool: &str,
        conv: &str,
        after: u64,
        _before: u64,
        limit: u32,
    ) -> Result<(Vec<Message>, bool, u64), LocalError> {
        let _ = (tool, conv, after, limit);
        Err(LocalError::unsupported(
            "message pagination is not available in this backend",
        ))
    }
    /// 带历史锚点的消息分页；默认忽略锚点并委托 [`HistoryBackend::get_messages_page`]。
    ///
    /// 锚点不匹配时应返回当前尾窗并把 `rewritten` 置真（见 `A1`）。
    fn get_messages_page_anchored(
        &self,
        tool: &str,
        conv: &str,
        after: u64,
        before: u64,
        limit: u32,
        _anchor: Option<&crate::history::MessageAnchor>,
    ) -> Result<crate::history::AnchoredPage, LocalError> {
        let (messages, has_more, latest_seq) =
            self.get_messages_page(tool, conv, after, before, limit)?;
        Ok(crate::history::AnchoredPage {
            messages,
            has_more,
            latest_seq,
            rewritten: false,
        })
    }
}

/// Agent 配置、配额与维护。未实现的操作显式返回不支持。
pub trait AgentBackend: Send + Sync {
    /// 查询、更新或重启已配对的本机会话。
    ///
    /// # Errors
    /// 只允许受支持的活动会话和固定来源的版本。
    fn agent_maintenance(
        &self,
        _req: &crate::frames::AgentMaintenanceRequest,
    ) -> Result<crate::frames::AgentMaintenanceResponse, LocalError> {
        Err(LocalError::unsupported("Agent maintenance unavailable"))
    }
    /// 会话配置（GetSessionConfig）。
    fn session_config(&self, _id: &str) -> Result<crate::frames::SessionConfig, LocalError> {
        Err(LocalError::unsupported(
            "session config is not available in this backend",
        ))
    }
    /// 更新会话配置（SetSessionConfig），返回更新后的配置。
    fn set_session_config(
        &self,
        _id: &str,
        _model: &str,
        _thinking: &str,
        _runtime_mode: crate::frames::RuntimeMode,
    ) -> Result<crate::frames::SessionConfig, LocalError> {
        Err(LocalError::unsupported(
            "session config is not available in this backend",
        ))
    }
    /// 斜杠命令目录（ListCommands）。
    fn list_commands(
        &self,
        _request: &crate::frames::ListCommandsRequest,
    ) -> Result<Vec<crate::frames::SlashCommand>, LocalError> {
        Err(LocalError::unsupported(
            "commands are not available in this backend",
        ))
    }
    /// 旁白查询（BtwQuery）。
    fn btw_query(
        &self,
        _request: &crate::frames::BtwQueryRequest,
    ) -> Result<crate::frames::BtwQueryResponse, LocalError> {
        Err(LocalError::unsupported(
            "btw query is not available in this backend",
        ))
    }
    /// 压缩会话（CompactSession）；返回（是否开始, 状态文案）。
    fn compact_session(
        &self,
        _id: &str,
        _instructions: &str,
    ) -> Result<(bool, String), LocalError> {
        Err(LocalError::unsupported(
            "compaction is not available in this backend",
        ))
    }
    /// 读取 Agent 默认模型/思考级别（GetAgentDefault）。
    fn agent_default(
        &self,
        _tool: &str,
    ) -> Result<crate::frames::AgentDefaultResponse, LocalError> {
        Err(LocalError::unsupported(
            "agent defaults are not available in this backend",
        ))
    }
    /// 写入 Agent 默认（SetAgentDefault）。
    fn set_agent_default(
        &self,
        _tool: &str,
        _model: &str,
        _thinking: &str,
    ) -> Result<crate::frames::AgentDefaultResponse, LocalError> {
        Err(LocalError::unsupported(
            "agent defaults are not available in this backend",
        ))
    }
    /// 清空 Agent 默认（ClearAgentDefault）。
    fn clear_agent_default(&self, _tool: &str) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "agent defaults are not available in this backend",
        ))
    }
    /// 工具额度快照（ListSessions.quotas_only）；无 Provider 时为空。
    fn tool_quotas(&self) -> Vec<(String, crate::frames::QuotaInfo)> {
        Vec::new()
    }
}

/// 终端、屏幕和移交。未实现的操作显式返回不支持。
pub trait TerminalBackend: Send + Sync {
    /// 写入终端原始输入（PtyWrite）。含控制字节时明确拒绝，避免把控制序列
    /// 当作文本粘贴进复用器会话。
    fn pty_write(&self, _id: &str, _data: &[u8]) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "pty write is not available in this backend",
        ))
    }
    /// 调整终端尺寸（PtyResize）。
    fn pty_resize(
        &self,
        _id: &str,
        _cols: u32,
        _rows: u32,
        _force: bool,
    ) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "pty resize is not available in this backend",
        ))
    }
    /// 抓取终端屏幕（STREAM_SCREEN 订阅）。
    fn capture_screen(&self, _id: &str, _lines: i64) -> Result<crate::frames::Screen, LocalError> {
        Err(LocalError::unsupported(
            "screen capture is not available in this backend",
        ))
    }
    /// 打开 PTY 会话（STREAM_PTY 订阅前置）。
    fn open_pty(&self, _id: &str) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "pty sessions are not available in this backend",
        ))
    }
    /// 非阻塞读取 PTY 输出；返回（数据, 列, 行）。
    fn read_pty(&self, _id: &str, _max: usize) -> Result<Option<(Vec<u8>, u32, u32)>, LocalError> {
        Err(LocalError::unsupported(
            "pty sessions are not available in this backend",
        ))
    }
    /// 关闭 PTY 会话。
    fn close_pty(&self, _id: &str) {}
    /// 会话交接（HandoverSession）：把源会话上下文交给目标会话。
    fn handover_session(
        &self,
        _request: &crate::frames::HandoverSessionRequest,
    ) -> Result<crate::frames::HandoverSessionResponse, LocalError> {
        Err(LocalError::unsupported(
            "session handover is not available in this backend",
        ))
    }
    /// 把 headless 会话切换到终端 TUI（SwitchToTerminal）。
    fn switch_to_terminal(
        &self,
        _request: &crate::frames::SwitchToTerminalRequest,
    ) -> Result<crate::frames::SwitchToTerminalResponse, LocalError> {
        Err(LocalError::unsupported(
            "terminal switch is not available in this backend",
        ))
    }
    /// 抓取终端快照（capture 命令）：返回（ansi, cols, rows）。
    fn capture(&self, _id: &str, _lines: i64) -> Result<(String, u32, u32), LocalError> {
        Err(LocalError::unsupported(
            "capture is not available in this backend",
        ))
    }
}

/// 工作区与附件。未实现的操作显式返回不支持。
pub trait WorkspaceBackend: Send + Sync {
    /// 为已提交的出站消息登记附件。无媒体通道的后端保持原文。
    fn attach_files(&self, _cwd: &str, _message: &mut Message) {}

    /// 列出工作区目录（ListDir）。
    fn list_dir(
        &self,
        _request: &crate::frames::ListDirRequest,
    ) -> Result<crate::frames::ListDirResponse, LocalError> {
        Err(LocalError::unsupported(
            "directory listing is not available in this backend",
        ))
    }
    /// 读取工作区文件（ReadFile）。
    fn read_file(
        &self,
        _request: &crate::frames::ReadFileRequest,
    ) -> Result<crate::frames::ReadFileResponse, LocalError> {
        Err(LocalError::unsupported(
            "file reading is not available in this backend",
        ))
    }
    /// 读取媒体分块（GetMedia）。
    fn get_media(
        &self,
        _request: &crate::frames::GetMediaRequest,
    ) -> Result<crate::frames::GetMediaResponse, LocalError> {
        Err(LocalError::unsupported(
            "media streaming is not available in this backend",
        ))
    }
    /// 接收上传分块（UploadMedia）。
    fn upload_media(
        &self,
        _peer_id: &str,
        _request: &crate::frames::UploadMediaRequest,
    ) -> Result<crate::frames::UploadMediaResponse, LocalError> {
        Err(LocalError::unsupported(
            "media upload is not available in this backend",
        ))
    }
    /// 工作区文件索引（ListFiles）。
    fn list_files(
        &self,
        _request: &crate::frames::ListFilesRequest,
    ) -> Result<crate::frames::ListFilesResponse, LocalError> {
        Err(LocalError::unsupported(
            "file index is not available in this backend",
        ))
    }
    /// 工作区上下文（GetWorkspaceContext）：git 状态与 diff。
    fn get_workspace_context(
        &self,
        _request: &crate::frames::GetWorkspaceContextRequest,
    ) -> Result<crate::frames::WorkspaceContext, LocalError> {
        Err(LocalError::unsupported(
            "workspace context is not available in this backend",
        ))
    }
    /// 浏览主机目录（BrowseHostDirs），仅限 home 与已登记工作区。
    fn browse_host_dirs(
        &self,
        _request: &crate::frames::BrowseHostDirsRequest,
    ) -> Result<crate::frames::BrowseHostDirsResponse, LocalError> {
        Err(LocalError::unsupported(
            "host directory browsing is not available in this backend",
        ))
    }
    /// 在 nvim 中打开会话（OpenInNvim）。
    fn open_in_nvim(
        &self,
        _request: &crate::frames::OpenInNvimRequest,
    ) -> Result<crate::frames::OpenInNvimResponse, LocalError> {
        Err(LocalError::unsupported(
            "nvim open is not available in this backend",
        ))
    }
    /// 添加工作区（AddWorkspace）：可创建目录并登记到配置。
    fn add_workspace(
        &self,
        _request: &crate::frames::AddWorkspaceRequest,
    ) -> Result<crate::frames::AddWorkspaceResponse, LocalError> {
        Err(LocalError::unsupported(
            "add workspace is not available in this backend",
        ))
    }
}

/// 本地和远端控制入口共享同一组能力。
pub trait LocalBackend:
    SessionBackend + HistoryBackend + AgentBackend + TerminalBackend + WorkspaceBackend
{
}
impl<T: SessionBackend + HistoryBackend + AgentBackend + TerminalBackend + WorkspaceBackend>
    LocalBackend for T
{
}
