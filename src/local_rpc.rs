//! 本地 Unix socket 控制面：单行 JSON 请求/响应与 rpc_watch 长连接。
//!
//! 对照基线 `internal/bridge/socket.go` 与 `rpc_socket.go`：socket 目录
//! 不存在时以 0700 创建、socket 文件权限 0600；活跃 socket 二次绑定
//! 明确拒绝，失效路径先探测后移除。命令集与错误文案对齐基线，未实现
//! 的后端能力返回明确的 unsupported 错误，绝不用空成功冒充。
//! 数据面（Agent 进程、Mux、历史解析）通过 [`LocalBackend`](crate::local_rpc::LocalBackend) 注入，
//! 本模块只负责帧、权限、门控与 watch 转发。

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::frames::{
    Conversation, ErrorCode, HistoryEntry, Key, MediaKind, MediaPart, Message, Part, Role, Session,
    SessionActivity, SystemEventPart, TextPart, ThinkingPart, ToolCallPart, ToolCallStatus,
    ToolResultPart,
};
use crate::session::{SingleSession, Subscription, SubscriptionRecv};

/// 单行请求最大字节数（与基线 scanner 缓冲一致）。
const MAX_REQUEST_LINE_BYTES: usize = 4 * 1024 * 1024;
/// 单行响应最大字节数（客户端读取上限，与基线 CallSocket 一致）。
const MAX_RESPONSE_LINE_BYTES: usize = 16 * 1024 * 1024;
/// 本地控制 socket 的并发连接上限。
const MAX_ACTIVE_CONTROL_CONNECTIONS: usize = 32;
/// rpc_watch 单帧写超时。
const WATCH_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 基线默认最大输入字节数。
pub const DEFAULT_MAX_INPUT_BYTES: usize = 65536;

/// 已接纳本地连接持有的配额。
struct ControlConnectionPermit(Arc<AtomicUsize>);

impl Drop for ControlConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 本地 RPC 错误类别（边界处再映射到响应 code/error 字段）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalError {
    code: ErrorCode,
    message: String,
}

impl LocalError {
    /// 以指定协议错误码构造。
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// INVALID_ARGUMENT。
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    /// NOT_FOUND。
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// FORBIDDEN。
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, message)
    }

    /// UNAVAILABLE。
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }

    /// UNSUPPORTED（后端未实现该能力）。
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unsupported, message)
    }

    /// INTERNAL。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    /// 错误码。
    pub fn code(&self) -> ErrorCode {
        self.code
    }

    /// 错误文案（不含正文与凭据，由构造方保证）。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for LocalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", error_code_name(self.code), self.message)
    }
}

impl std::error::Error for LocalError {}

/// 错误码的线格式名（与 Go `ErrorCode.String()` 一致；未知数值回退为十进制）。
pub fn error_code_name(code: ErrorCode) -> String {
    match code {
        ErrorCode::Unspecified => "ERROR_CODE_UNSPECIFIED".to_owned(),
        ErrorCode::InvalidArgument => "ERROR_CODE_INVALID_ARGUMENT".to_owned(),
        ErrorCode::NotFound => "ERROR_CODE_NOT_FOUND".to_owned(),
        ErrorCode::Forbidden => "ERROR_CODE_FORBIDDEN".to_owned(),
        ErrorCode::Unavailable => "ERROR_CODE_UNAVAILABLE".to_owned(),
        ErrorCode::Unsupported => "ERROR_CODE_UNSUPPORTED".to_owned(),
        ErrorCode::Internal => "ERROR_CODE_INTERNAL".to_owned(),
        ErrorCode::TimedOut => "ERROR_CODE_TIMED_OUT".to_owned(),
        ErrorCode::Unknown(value) => value.to_string(),
    }
}

/// 单行 JSON 控制请求（字段名与基线 ControlRequest 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlRequest {
    /// 锚点校验（消息摘要）。
    pub anchor: String,
    /// 编辑器 server 地址（rpc_takeover）。
    pub server: String,
    /// 命令名。
    pub cmd: String,
    /// 会话/消息目标 id。
    pub id: String,
    /// 工具名。
    pub tool: String,
    /// 工作目录。
    pub cwd: String,
    /// 续接的 conversation id。
    pub resume: String,
    /// 实例号。
    pub instance: String,
    /// 输入文本。
    pub text: String,
    /// 输入后是否提交。
    pub submit: bool,
    /// 按键名列表。
    pub keys: Vec<String>,
    /// capture 行数。
    pub lines: i64,
    /// conversation id（rpc_* 守卫）。
    pub conv: String,
    /// 增量游标（消息 seq；rpc_result 时为目标 seq）。
    pub after: u64,
    /// 页大小上限。
    pub limit: u32,
    /// 预共享密钥占位字段（enroll 交接在后续阶段处理，本阶段不消费）。
    pub psk: String,
}

/// 单行 JSON 控制响应（空字段按 omitempty 省略，与基线一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlResponse {
    /// 是否成功。
    pub ok: bool,
    /// 错误码字符串（失败时）。
    pub code: String,
    /// 错误文案（失败时）。
    pub error: String,
    /// 会话列表。
    pub sessions: Vec<Session>,
    /// 单会话。
    pub session: Option<Session>,
    /// capture 的 ANSI 文本。
    pub ansi: String,
    /// capture 列数。
    pub cols: u32,
    /// capture 行数。
    pub rows: u32,
    /// 状态键值表（如 pid/socket/workspaces/output）。
    pub status: Option<serde_json::Map<String, serde_json::Value>>,
    /// 消息页。
    pub messages: Vec<Message>,
    /// 历史条目。
    pub history: Vec<HistoryEntry>,
    /// 是否还有更旧/更新页。
    pub has_more: bool,
    /// 历史是否被重写（watch 锚点失效时为真）。
    pub reset: bool,
}

impl ControlResponse {
    /// 按本地控制协议序列化，CLI 与 socket 使用相同字段。
    pub fn to_json(&self) -> serde_json::Value {
        response_to_value(self)
    }

    fn ok_empty() -> Self {
        Self {
            ok: true,
            ..Default::default()
        }
    }

    fn plain_error(message: impl Into<String>) -> Self {
        Self {
            error: message.into(),
            ..Default::default()
        }
    }
}

/// RPC 会话的只读句柄（watch/锚点/列表用）；发送动作走后端接口。
pub trait RpcSessionHandle: Send + Sync {
    /// 会话 proto 视图。
    fn proto_session(&self) -> Session;
    /// 当前 conversation id。
    fn conversation_id(&self) -> String;
    /// 会话是否存活。
    fn is_live(&self) -> bool;
    /// 工具名。
    fn tool(&self) -> String;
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
    fn message_by_seq(&self, seq: u64) -> Option<Message> {
        self.session.message_by_seq(seq)
    }
    fn subscribe_window(&self, after_seq: u64, tail: u32, notify_only: bool) -> Subscription {
        self.session.subscribe_window(after_seq, tail, notify_only)
    }
}

/// 本地后端能力接口：默认实现一律返回 unsupported，显性失败。
pub trait LocalBackend: Send + Sync {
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
    /// 带历史锚点的消息分页；默认忽略锚点并委托 [`LocalBackend::get_messages_page`]。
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
    /// 抓取终端屏幕（STREAM_SCREEN 订阅）。
    fn capture_screen(&self, _id: &str, _lines: i64) -> Result<crate::frames::Screen, LocalError> {
        Err(LocalError::unsupported(
            "screen capture is not available in this backend",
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
    /// rpc 句柄查询（rpc_watch/rpc_result/rpc_send 守卫）。
    fn rpc_session(&self, _id: &str) -> Option<Arc<dyn RpcSessionHandle>> {
        None
    }
    /// 向 rpc 会话发送提示文本（调用方已完成 conv/live/门控校验）。
    fn send_prompt_to(&self, _id: &str, _text: &str) -> Result<(), LocalError> {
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
    fn interrupt_session(&self, _id: &str) -> Result<(), LocalError> {
        Err(LocalError::unsupported(
            "interrupt is not available in this backend",
        ))
    }
    /// 回复 native Agent 发出的审批请求。
    fn respond_runtime_request(
        &self,
        _request: &crate::frames::RespondRuntimeRequest,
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
    /// 抓取终端快照（capture 命令）：返回（ansi, cols, rows）。
    fn capture(&self, _id: &str, _lines: i64) -> Result<(String, u32, u32), LocalError> {
        Err(LocalError::unsupported(
            "capture is not available in this backend",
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

#[derive(Default)]
struct RpcGate {
    writers: Mutex<HashMap<String, i32>>,
}

/// 输入/移交互斥预留（基线 reserveRPC 语义）：正数为活跃输入数，
/// -1 为独占移交。预留对象丢弃时自动释放。
pub struct RpcReservation {
    gate: Arc<RpcGate>,
    id: String,
}

impl Drop for RpcReservation {
    fn drop(&mut self) {
        let mut writers = lock(&self.gate.writers);
        match writers.get(&self.id).copied() {
            Some(value) if value > 1 => {
                writers.insert(self.id.clone(), value - 1);
            }
            _ => {
                writers.remove(&self.id);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 本地 socket 服务器（0600 Unix socket，线程/连接）。
pub struct SocketServer {
    backend: Arc<dyn LocalBackend>,
    socket_path: PathBuf,
    on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
    listener: Mutex<Option<Arc<UnixListener>>>,
    closed: AtomicBool,
    gate: Arc<RpcGate>,
}

impl SocketServer {
    /// 构造服务器（需随后调用 [`SocketServer::listen_and_serve`]）。
    pub fn new(
        backend: Arc<dyn LocalBackend>,
        socket_path: PathBuf,
        on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            backend,
            socket_path,
            on_stop,
            listener: Mutex::new(None),
            closed: AtomicBool::new(false),
            gate: Arc::new(RpcGate::default()),
        }
    }

    /// 同 [`SocketServer::new`] 的别名构造（对齐基线 NewSocketServer 注入点）。
    pub fn new_with_on_stop(
        backend: Arc<dyn LocalBackend>,
        socket_path: PathBuf,
        on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self::new(backend, socket_path, on_stop)
    }

    /// socket 路径。
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// 预留输入（handoff=false）或独占移交（handoff=true）。
    ///
    /// # Errors
    /// 已有活跃输入/移交时返回 UNAVAILABLE，文案“会话正在处理输入或移交，请稍后再试”。
    pub fn reserve_rpc(&self, id: &str, handoff: bool) -> Result<RpcReservation, LocalError> {
        let mut writers = lock(&self.gate.writers);
        let current = writers.get(id).copied().unwrap_or(0);
        if current < 0 || (handoff && current != 0) {
            return Err(LocalError::unavailable(
                "会话正在处理输入或移交，请稍后再试",
            ));
        }
        if handoff {
            writers.insert(id.to_owned(), -1);
        } else {
            writers.insert(id.to_owned(), current + 1);
        }
        Ok(RpcReservation {
            gate: Arc::clone(&self.gate),
            id: id.to_owned(),
        })
    }

    /// 绑定并服务直到 `close` 被调用。重复绑定活跃 socket 返回 UNAVAILABLE；
    /// 失效路径上的旧文件先探测后移除。正常关闭返回 Ok。
    ///
    /// # Errors
    /// 目录创建/绑定/权限设置失败，或路径已被活跃监听占用时返回错误。
    pub fn listen_and_serve(self: &Arc<Self>) -> Result<(), LocalError> {
        self.serve_when_ready(|| {})
    }

    /// 在 socket 已绑定、权限已设置后执行一次就绪回调。
    ///
    /// # Errors
    /// 绑定或监听失败时返回本地错误。
    pub fn serve_when_ready(self: &Arc<Self>, ready: impl FnOnce()) -> Result<(), LocalError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(parent) = self.socket_path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(parent)
                .map_err(|e| LocalError::internal(format!("create socket dir: {e}")))?;
        }
        if self.socket_path.exists() {
            match UnixStream::connect(&self.socket_path) {
                Ok(_) => {
                    return Err(LocalError::unavailable(format!(
                        "bridge socket already active at {}",
                        self.socket_path.display()
                    )));
                }
                Err(_) => {
                    let _ = fs::remove_file(&self.socket_path);
                }
            }
        }
        let listener = Arc::new(
            UnixListener::bind(&self.socket_path)
                .map_err(|e| LocalError::internal(format!("bind bridge socket: {e}")))?,
        );
        if let Err(e) = fs::set_permissions(&self.socket_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&self.socket_path);
            return Err(LocalError::internal(format!("chmod bridge socket: {e}")));
        }
        {
            let mut slot = lock(&self.listener);
            *slot = Some(Arc::clone(&listener));
        }
        ready();
        let mut result: Result<(), LocalError> = Ok(());
        let active = Arc::new(AtomicUsize::new(0));
        loop {
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if self.closed.load(Ordering::SeqCst) {
                        break;
                    }
                    let permit = active
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                            (count < MAX_ACTIVE_CONTROL_CONNECTIONS).then_some(count + 1)
                        })
                        .ok()
                        .map(|_| ControlConnectionPermit(Arc::clone(&active)));
                    let Some(permit) = permit else {
                        let mut stream = stream;
                        let busy = ControlResponse {
                            code: "UNAVAILABLE".to_owned(),
                            error: "bridge is busy".to_owned(),
                            ..Default::default()
                        };
                        let _ = write_response(&mut stream, &busy);
                        continue;
                    };
                    let server = Arc::clone(self);
                    let spawn = std::thread::Builder::new()
                        .name("sidekick-bridge-control".to_owned())
                        .spawn(move || {
                            let _permit = permit;
                            server.handle_conn(stream);
                        });
                    if let Err(error) = spawn {
                        result = Err(LocalError::internal(format!(
                            "spawn bridge control worker: {error}"
                        )));
                        break;
                    }
                }
                Err(e) => {
                    if self.closed.load(Ordering::SeqCst) {
                        break;
                    }
                    result = Err(LocalError::internal(format!("accept bridge socket: {e}")));
                    break;
                }
            }
        }
        {
            let mut slot = lock(&self.listener);
            *slot = None;
        }
        let _ = fs::remove_file(&self.socket_path);
        result
    }

    /// 关闭服务器：置关闭标记、唤醒 accept、移除 socket 文件（幂等）。
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // 先唤醒阻塞中的 accept（路径仍在时连一次空连接，循环见 closed 即退出），
        // 再移除 socket 文件；顺序反了路径消失后唤醒连接必然失败。
        let _ = UnixStream::connect(&self.socket_path);
        let _ = fs::remove_file(&self.socket_path);
    }

    fn handle_conn(&self, stream: UnixStream) {
        let read_stream = match stream.try_clone() {
            Ok(clone) => clone,
            Err(_) => return,
        };
        let mut reader = BufReader::new(read_stream);
        let mut writer = stream;
        loop {
            let mut line = String::new();
            // 有界读取：与基线 scanner 的 4 MiB 上限一致，超限直接断开，
            // 不在内存里攒超长行。
            let mut limited = (&mut reader).take(MAX_REQUEST_LINE_BYTES as u64 + 1);
            match limited.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => {
                    let _ = write_response_value(
                        &mut writer,
                        &serde_json::json!({
                            "ok": false,
                            "code": "INVALID_ARGUMENT",
                            "error": "invalid request encoding",
                        }),
                    );
                    return;
                }
            }
            if line.len() > MAX_REQUEST_LINE_BYTES {
                let _ = write_response(
                    &mut writer,
                    &ControlResponse {
                        code: "INVALID_ARGUMENT".to_owned(),
                        error: "request line too large".to_owned(),
                        ..Default::default()
                    },
                );
                return;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let request = match parse_control_request(trimmed) {
                Ok(req) => req,
                Err(message) => {
                    let _ = write_response(
                        &mut writer,
                        &ControlResponse {
                            code: "INVALID_ARGUMENT".to_owned(),
                            error: message,
                            ..Default::default()
                        },
                    );
                    continue;
                }
            };
            if request.cmd == "rpc_watch" {
                self.watch_rpc(&mut writer, &request);
                // watch 内部另有 try_clone 的读端线程；shutdown 整个 socket
                // 才能让客户端在服务端收尾时立刻读到 EOF。
                let _ = writer.shutdown(std::net::Shutdown::Both);
                return;
            }
            let response = self.dispatch(request);
            if write_response(&mut writer, &response).is_err() {
                return;
            }
        }
    }

    /// 分发单条命令（rpc_watch 除外，其为长连接单独处理）。
    pub fn dispatch(&self, req: ControlRequest) -> ControlResponse {
        match req.cmd.as_str() {
            "rpc_takeover" => {
                if req.server.is_empty() || req.id.is_empty() || req.conv.is_empty() {
                    return ControlResponse::plain_error("Missing editor or conversation");
                }
                match self.backend.takeover(&req.server, &req.id, &req.conv) {
                    Ok(()) => ControlResponse::ok_empty(),
                    Err(err) => err_response(err),
                }
            }
            "rpc_list" => match self.backend.rpc_sessions() {
                Ok(sessions) => ControlResponse {
                    ok: true,
                    sessions,
                    ..Default::default()
                },
                Err(err) => err_response(err),
            },
            "rpc_result" => self.dispatch_rpc_result(&req),
            "rpc_send" => self.dispatch_rpc_send(&req),
            "sessions" | "list" => match self.backend.list_sessions() {
                Ok(sessions) => ControlResponse {
                    ok: true,
                    sessions,
                    ..Default::default()
                },
                Err(err) => err_response(err),
            },
            "start" => {
                match self
                    .backend
                    .start_session(&req.tool, &req.cwd, &req.resume, &req.instance)
                {
                    Ok(session) => ControlResponse {
                        ok: true,
                        session: Some(session),
                        ..Default::default()
                    },
                    Err(err) => err_response(err),
                }
            }
            "capture" => match self.backend.capture(&req.id, req.lines) {
                Ok((ansi, cols, rows)) => ControlResponse {
                    ok: true,
                    ansi,
                    cols,
                    rows,
                    ..Default::default()
                },
                Err(err) => err_response(err),
            },
            "input" => match self.backend.input(&req.id, &req.text, req.submit) {
                Ok(()) => ControlResponse::ok_empty(),
                Err(err) => err_response(err),
            },
            "keys" => match parse_keys(&req.keys) {
                Ok(keys) => match self.backend.keys(&req.id, &keys) {
                    Ok(()) => ControlResponse::ok_empty(),
                    Err(err) => err_response(err),
                },
                Err(err) => err_response(err),
            },
            "stop" => {
                if req.id.is_empty() {
                    if let Some(on_stop) = &self.on_stop {
                        on_stop();
                    }
                    return ControlResponse::ok_empty();
                }
                match self.backend.stop_session(&req.id) {
                    Ok(()) => ControlResponse::ok_empty(),
                    Err(err) => err_response(err),
                }
            }
            "history" => match self.backend.list_history(&req.tool, &req.cwd, req.limit) {
                Ok(history) => ControlResponse {
                    ok: true,
                    history,
                    ..Default::default()
                },
                Err(err) => err_response(err),
            },
            "messages" => match self
                .backend
                .get_messages(&req.tool, &req.conv, req.after, req.limit)
            {
                Ok((messages, has_more)) => ControlResponse {
                    ok: true,
                    messages,
                    has_more,
                    ..Default::default()
                },
                Err(err) => err_response(err),
            },
            "status" => {
                let mut status = serde_json::Map::new();
                status.insert(
                    "pid".to_owned(),
                    serde_json::Value::Number(std::process::id().into()),
                );
                status.insert(
                    "socket".to_owned(),
                    serde_json::Value::String(self.socket_path.display().to_string()),
                );
                for (key, value) in self.backend.status_fields() {
                    status.insert(key, value);
                }
                ControlResponse {
                    ok: true,
                    status: Some(status),
                    ..Default::default()
                }
            }
            other => ControlResponse {
                code: "INVALID_ARGUMENT".to_owned(),
                error: format!("unknown cmd: {other}"),
                ..Default::default()
            },
        }
    }

    fn dispatch_rpc_result(&self, req: &ControlRequest) -> ControlResponse {
        let Some(handle) = self.backend.rpc_session(&req.id) else {
            return ControlResponse::plain_error("Session unavailable");
        };
        if req.after == 0 || handle.conversation_id() != req.conv {
            return ControlResponse::plain_error("Session unavailable");
        }
        let Some(message) = rpc_anchor(&handle, req) else {
            return ControlResponse::plain_error("History changed");
        };
        let mut outputs: Vec<String> = Vec::new();
        for part in &message.parts {
            if let Part::ToolResult(result) = part {
                outputs.push(tool_output(result, 128 * 1024));
            }
        }
        let mut status = serde_json::Map::new();
        status.insert(
            "output".to_owned(),
            serde_json::Value::String(outputs.join("\n")),
        );
        ControlResponse {
            ok: true,
            status: Some(status),
            ..Default::default()
        }
    }

    fn dispatch_rpc_send(&self, req: &ControlRequest) -> ControlResponse {
        let reservation = match self.reserve_rpc(&req.id, false) {
            Ok(reservation) => reservation,
            Err(err) => return err_response(err),
        };
        if req.text.len() > self.backend.max_input_bytes() {
            return ControlResponse::plain_error("Message exceeds input limit");
        }
        let Some(handle) = self.backend.rpc_session(&req.id) else {
            return ControlResponse::plain_error(
                "Conversation changed or unavailable. Reopen before sending.",
            );
        };
        if !handle.is_live()
            || req.conv != handle.conversation_id()
            || req.text.trim().is_empty()
            || !self.backend.validate_tool(&handle.tool())
        {
            return ControlResponse::plain_error(
                "Conversation changed or unavailable. Reopen before sending.",
            );
        }
        let result = self.backend.send_prompt_to(&req.id, &req.text);
        drop(reservation);
        match result {
            Ok(()) => ControlResponse::ok_empty(),
            Err(err) => err_response(err),
        }
    }

    fn watch_rpc(&self, conn: &mut UnixStream, req: &ControlRequest) {
        let Some(handle) = self.backend.rpc_session(&req.id) else {
            let _ = write_response(
                conn,
                &ControlResponse::plain_error("RPC session ended or changed"),
            );
            return;
        };
        if !handle.is_live() || (!req.conv.is_empty() && req.conv != handle.conversation_id()) {
            let _ = write_response(
                conn,
                &ControlResponse::plain_error("RPC session ended or changed"),
            );
            return;
        }
        let _ = conn.set_write_timeout(Some(WATCH_WRITE_TIMEOUT));
        let reader_stream = match conn.try_clone() {
            Ok(clone) => clone,
            Err(_) => return,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let flag = Arc::clone(&cancelled);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1];
                let mut reader = reader_stream;
                let _ = reader.read(&mut buf);
                flag.store(true, Ordering::SeqCst);
            });
        }
        let reset = req.after != 0 && rpc_anchor(&handle, req).is_none();
        let after = if reset { 0 } else { req.after };
        let mut subscription = handle.subscribe_window(after, 40, false);
        let mut ack = ControlResponse {
            ok: true,
            session: Some(handle.proto_session()),
            reset,
            ..Default::default()
        };
        if write_response(conn, &ack).is_err() {
            return;
        }
        ack.ok = false;
        loop {
            if cancelled.load(Ordering::SeqCst) {
                return;
            }
            match subscription.recv_timeout(Duration::from_millis(50)) {
                SubscriptionRecv::Timeout => {}
                SubscriptionRecv::Closed => return,
                SubscriptionRecv::Event(ev) => {
                    let Some(frame) = watch_frame(&ev) else {
                        return;
                    };
                    if write_response_value(conn, &frame).is_err() {
                        return;
                    }
                    if matches!(ev, crate::session::Event::Reset) {
                        // 硬上限丢事件后重拉尾部快照：客户端按 reset 帧清空视图，
                        // 随后收到快照与实时事件，不会静默丢消息。
                        subscription = handle.subscribe_window(0, 40, false);
                    }
                }
            }
        }
    }
}

fn err_response(err: LocalError) -> ControlResponse {
    ControlResponse {
        code: error_code_name(err.code),
        error: err.message,
        ..Default::default()
    }
}

fn rpc_anchor(handle: &Arc<dyn RpcSessionHandle>, req: &ControlRequest) -> Option<Message> {
    if req.after == 0 {
        return None;
    }
    let message = handle.message_by_seq(req.after)?;
    if !req.anchor.is_empty() && message_anchor(&message) != req.anchor {
        return None;
    }
    Some(message)
}

/// 消息锚点：确定性编码的 SHA-256 前 12 字节小写十六进制（检测同长度改写）。
pub fn message_anchor(message: &Message) -> String {
    let digest = Sha256::digest(message.encode());
    let mut out = String::with_capacity(24);
    for byte in &digest[..12] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 工具结果文本：`Completed · <output>` / `Failed · <output>`，
/// 超出 `limit` 字节时在字符边界截断并加省略号，truncated 时追加标记。
pub fn tool_output(result: &ToolResultPart, limit: usize) -> String {
    let label = if result.is_error {
        "Failed"
    } else {
        "Completed"
    };
    let mut output = result.output.clone();
    if output.len() > limit {
        let mut cut = limit;
        while cut > 0 && !output.is_char_boundary(cut) {
            cut -= 1;
        }
        output = format!("{}…", &output[..cut]);
    }
    if result.truncated {
        output.push_str(" [truncated]");
    }
    format!("{label} · {output}")
}

/// 把 CLI 按键名转换成协议 Key 枚举。与基线一致：先去 `KEY_` 前缀
/// 再小写，任意键名拒绝（不接受任意字符串当键）。
///
/// # Errors
/// 任一名称不在允许别名表时返回 INVALID_ARGUMENT。
pub fn parse_keys(names: &[String]) -> Result<Vec<Key>, LocalError> {
    let mut out = Vec::with_capacity(names.len());
    for raw in names {
        let trimmed = raw.trim();
        let stripped = trimmed.strip_prefix("KEY_").unwrap_or(trimmed);
        let normalized = stripped.to_ascii_lowercase();
        let key = match normalized.as_str() {
            "enter" => Key::Enter,
            "escape" | "esc" => Key::Escape,
            "tab" => Key::Tab,
            "shift_tab" | "btab" => Key::ShiftTab,
            "backspace" | "bspace" => Key::Backspace,
            "up" => Key::Up,
            "down" => Key::Down,
            "left" => Key::Left,
            "right" => Key::Right,
            "ctrl_c" | "c-c" => Key::CtrlC,
            "ctrl_d" | "c-d" => Key::CtrlD,
            _ => return Err(LocalError::invalid(format!("unknown key {raw:?}"))),
        };
        out.push(key);
    }
    Ok(out)
}

fn role_watch_name(role: Role) -> String {
    match role {
        Role::User => "USER".to_owned(),
        Role::Assistant => "ASSISTANT".to_owned(),
        Role::System => "SYSTEM".to_owned(),
        Role::Tool => "TOOL".to_owned(),
        Role::Unspecified => "ROLE_UNSPECIFIED".to_owned(),
        Role::Unknown(value) => value.to_string(),
    }
}

fn tool_status_watch_name(status: ToolCallStatus) -> String {
    let name = match status {
        ToolCallStatus::Unspecified => "TOOL_CALL_STATUS_UNSPECIFIED",
        ToolCallStatus::Pending => "TOOL_CALL_STATUS_PENDING",
        ToolCallStatus::Running => "TOOL_CALL_STATUS_RUNNING",
        ToolCallStatus::Completed => "TOOL_CALL_STATUS_COMPLETED",
        ToolCallStatus::Failed => "TOOL_CALL_STATUS_FAILED",
        ToolCallStatus::Unknown(_) => return String::new(),
    };
    name.strip_prefix("TOOL_CALL_STATUS_")
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn watch_frame(ev: &crate::session::Event) -> Option<serde_json::Value> {
    let mut frame = serde_json::Map::new();
    frame.insert("ok".to_owned(), serde_json::Value::Bool(true));
    match ev {
        crate::session::Event::Reset => {
            frame.insert("reset".to_owned(), serde_json::Value::Bool(true));
        }
        crate::session::Event::Message(message) => {
            let mut texts: Vec<String> = Vec::new();
            let mut is_result = false;
            for part in &message.parts {
                match part {
                    Part::Text(text) => texts.push(text.text.clone()),
                    Part::ToolCall(call) => {
                        texts.push(format!(
                            "› {} · {}",
                            call.name,
                            tool_status_watch_name(call.status)
                        ));
                    }
                    Part::ToolResult(result) => {
                        is_result = true;
                        texts.push(tool_output(result, 320));
                    }
                    Part::SystemEvent(event) => texts.push(event.title.clone()),
                    Part::Media(_) => texts.push("[Attachment]".to_owned()),
                    Part::Thinking(_) | Part::Empty => {}
                }
            }
            if is_result {
                frame.insert("result".to_owned(), serde_json::Value::Bool(true));
            }
            frame.insert(
                "seq".to_owned(),
                serde_json::Value::Number(message.seq.into()),
            );
            frame.insert(
                "anchor".to_owned(),
                serde_json::Value::String(message_anchor(message)),
            );
            frame.insert(
                "role".to_owned(),
                serde_json::Value::String(role_watch_name(message.role)),
            );
            frame.insert(
                "text".to_owned(),
                serde_json::Value::String(texts.join("\n")),
            );
        }
        crate::session::Event::Draft(draft) => {
            frame.insert("draft".to_owned(), serde_json::Value::Bool(draft.active));
            frame.insert(
                "text".to_owned(),
                serde_json::Value::String(draft.text.clone()),
            );
            frame.insert(
                "status".to_owned(),
                serde_json::Value::String(draft.status.clone()),
            );
        }
        crate::session::Event::Request(request) => {
            frame.insert(
                "request".to_owned(),
                serde_json::Value::String(request.title.clone()),
            );
            frame.insert(
                "resolved".to_owned(),
                serde_json::Value::Bool(request.resolved),
            );
        }
        crate::session::Event::Updated(session) => {
            frame.insert("session".to_owned(), session_to_json(session));
        }
        crate::session::Event::Config(config) => {
            frame.insert(
                "running".to_owned(),
                serde_json::Value::Bool(config.is_running),
            );
        }
        crate::session::Event::Closed(_) => return None,
    }
    Some(serde_json::Value::Object(frame))
}

fn write_response(conn: &mut UnixStream, response: &ControlResponse) -> Result<(), LocalError> {
    write_response_value(conn, &response_to_value(response))
}

fn write_response_value(
    conn: &mut UnixStream,
    value: &serde_json::Value,
) -> Result<(), LocalError> {
    let text = serde_json::to_string(value)
        .map_err(|e| LocalError::internal(format!("encode response: {e}")))?;
    conn.write_all(text.as_bytes())
        .and_then(|()| conn.write_all(b"\n"))
        .map_err(|e| LocalError::internal(format!("write response: {e}")))
}

/// 向本地 socket 发送一条请求并读取一条响应（与基线 CallSocket 对照）。
/// rpc_watch 不适用本函数（长连接，需自行逐行读取）。
///
/// # Errors
/// 连接/读写/解析失败时返回 INTERNAL（解析失败为 INVALID_ARGUMENT 的线错误经
/// 响应体返回，传输失败才走这里）。
pub fn call_socket(
    socket_path: &Path,
    request: &ControlRequest,
) -> Result<ControlResponse, LocalError> {
    let mut conn = UnixStream::connect(socket_path)
        .map_err(|e| LocalError::internal(format!("connect bridge socket: {e}")))?;
    let encoded = serde_json::to_string(&request_to_value(request))
        .map_err(|e| LocalError::internal(format!("encode request: {e}")))?;
    conn.write_all(encoded.as_bytes())
        .and_then(|()| conn.write_all(b"\n"))
        .map_err(|e| LocalError::internal(format!("write request: {e}")))?;
    let mut reader = BufReader::new(conn).take(MAX_RESPONSE_LINE_BYTES as u64 + 1);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|e| LocalError::internal(format!("read response: {e}")))?;
    if read == 0 {
        return Err(LocalError::internal("eof from bridge socket"));
    }
    if line.len() > MAX_RESPONSE_LINE_BYTES {
        return Err(LocalError::internal("response line too large"));
    }
    let value: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|e| LocalError::internal(format!("decode response: {e}")))?;
    response_from_value(&value).map_err(LocalError::internal)
}

fn parse_control_request(line: &str) -> Result<ControlRequest, String> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "request must be a JSON object".to_owned())?;
    Ok(ControlRequest {
        anchor: json_string(object, "anchor")?,
        server: json_string(object, "server")?,
        cmd: json_string(object, "cmd")?,
        id: json_string(object, "id")?,
        tool: json_string(object, "tool")?,
        cwd: json_string(object, "cwd")?,
        resume: json_string(object, "resume")?,
        instance: json_string(object, "instance")?,
        text: json_string(object, "text")?,
        submit: json_bool(object, "submit")?,
        keys: json_string_array(object, "keys")?,
        lines: json_i64(object, "lines")?,
        conv: json_string(object, "conv")?,
        after: json_u64(object, "after")?,
        limit: u32::try_from(json_u64(object, "limit")?)
            .map_err(|_| "field limit out of range".to_owned())?,
        psk: json_string(object, "psk")?,
    })
}

fn json_string(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<String, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("field {key} must be a string")),
    }
}

fn json_bool(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<bool, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("field {key} must be a boolean")),
    }
}

fn json_u64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<u64, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| format!("field {key} must be a non-negative integer")),
        Some(_) => Err(format!("field {key} must be a number")),
    }
}

fn json_i64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<i64, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| format!("field {key} must be an integer")),
        Some(_) => Err(format!("field {key} must be a number")),
    }
}

fn json_string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Vec<String>, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => out.push(s.to_owned()),
                    None => return Err(format!("field {key} must contain strings")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("field {key} must be an array")),
    }
}

fn request_to_value(request: &ControlRequest) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    insert_str(&mut map, "anchor", &request.anchor);
    insert_str(&mut map, "server", &request.server);
    map.insert(
        "cmd".to_owned(),
        serde_json::Value::String(request.cmd.clone()),
    );
    insert_str(&mut map, "id", &request.id);
    insert_str(&mut map, "tool", &request.tool);
    insert_str(&mut map, "cwd", &request.cwd);
    insert_str(&mut map, "resume", &request.resume);
    insert_str(&mut map, "instance", &request.instance);
    insert_str(&mut map, "text", &request.text);
    if request.submit {
        map.insert("submit".to_owned(), serde_json::Value::Bool(true));
    }
    if !request.keys.is_empty() {
        map.insert(
            "keys".to_owned(),
            serde_json::Value::Array(
                request
                    .keys
                    .iter()
                    .map(|k| serde_json::Value::String(k.clone()))
                    .collect(),
            ),
        );
    }
    if request.lines != 0 {
        map.insert(
            "lines".to_owned(),
            serde_json::Value::Number(request.lines.into()),
        );
    }
    insert_str(&mut map, "conv", &request.conv);
    if request.after != 0 {
        map.insert(
            "after".to_owned(),
            serde_json::Value::Number(request.after.into()),
        );
    }
    if request.limit != 0 {
        map.insert(
            "limit".to_owned(),
            serde_json::Value::Number(request.limit.into()),
        );
    }
    insert_str(&mut map, "psk", &request.psk);
    serde_json::Value::Object(map)
}

fn insert_str(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: &str) {
    if !value.is_empty() {
        map.insert(key.to_owned(), serde_json::Value::String(value.to_owned()));
    }
}

fn response_to_value(response: &ControlResponse) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("ok".to_owned(), serde_json::Value::Bool(response.ok));
    insert_str(&mut map, "code", &response.code);
    insert_str(&mut map, "error", &response.error);
    if !response.sessions.is_empty() {
        map.insert(
            "sessions".to_owned(),
            serde_json::Value::Array(response.sessions.iter().map(session_to_json).collect()),
        );
    }
    if let Some(session) = &response.session {
        map.insert("session".to_owned(), session_to_json(session));
    }
    insert_str(&mut map, "ansi", &response.ansi);
    if response.cols != 0 {
        map.insert(
            "cols".to_owned(),
            serde_json::Value::Number(response.cols.into()),
        );
    }
    if response.rows != 0 {
        map.insert(
            "rows".to_owned(),
            serde_json::Value::Number(response.rows.into()),
        );
    }
    if let Some(status) = &response.status {
        map.insert(
            "status".to_owned(),
            serde_json::Value::Object(status.clone()),
        );
    }
    if !response.messages.is_empty() {
        map.insert(
            "messages".to_owned(),
            serde_json::Value::Array(response.messages.iter().map(message_to_json).collect()),
        );
    }
    if !response.history.is_empty() {
        map.insert(
            "history".to_owned(),
            serde_json::Value::Array(response.history.iter().map(history_to_json).collect()),
        );
    }
    if response.has_more {
        map.insert("has_more".to_owned(), serde_json::Value::Bool(true));
    }
    if response.reset {
        map.insert("reset".to_owned(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(map)
}

fn response_from_value(value: &serde_json::Value) -> Result<ControlResponse, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "response must be a JSON object".to_owned())?;
    let mut sessions = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("sessions") {
        for item in items {
            sessions.push(session_from_json(item)?);
        }
    }
    let session = match object.get("session") {
        None | Some(serde_json::Value::Null) => None,
        Some(item) => Some(session_from_json(item)?),
    };
    let mut messages = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("messages") {
        for item in items {
            messages.push(message_from_json(item)?);
        }
    }
    let mut history = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("history") {
        for item in items {
            history.push(history_from_json(item)?);
        }
    }
    let status = match object.get("status") {
        Some(serde_json::Value::Object(map)) => Some(map.clone()),
        _ => None,
    };
    Ok(ControlResponse {
        ok: object.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
        code: json_string(object, "code")?,
        error: json_string(object, "error")?,
        sessions,
        session,
        ansi: json_string(object, "ansi")?,
        cols: u32::try_from(json_u64(object, "cols")?).unwrap_or(0),
        rows: u32::try_from(json_u64(object, "rows")?).unwrap_or(0),
        status,
        messages,
        history,
        has_more: json_bool(object, "has_more")?,
        reset: json_bool(object, "reset")?,
    })
}

fn obj_str<'a>(object: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> &'a str {
    object.get(key).and_then(|v| v.as_str()).unwrap_or_default()
}

fn obj_u64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> u64 {
    object.get(key).and_then(|v| v.as_u64()).unwrap_or(0)
}

fn obj_i64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> i64 {
    object.get(key).and_then(|v| v.as_i64()).unwrap_or(0)
}

fn obj_bool(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    object.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn put_str(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: &str) {
    insert_str(map, key, value);
}

fn put_u64(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: u64) {
    if value != 0 {
        map.insert(key.to_owned(), serde_json::Value::Number(value.into()));
    }
}

fn put_i64(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: i64) {
    if value != 0 {
        map.insert(key.to_owned(), serde_json::Value::Number(value.into()));
    }
}

fn put_bool(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: bool) {
    if value {
        map.insert(key.to_owned(), serde_json::Value::Bool(true));
    }
}

fn put_enum(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: i32) {
    if value != 0 {
        map.insert(key.to_owned(), serde_json::Value::Number(value.into()));
    }
}

fn conversation_to_json(conversation: &Conversation) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "id", &conversation.id);
    put_str(&mut map, "provider", &conversation.provider);
    put_bool(&mut map, "resumable", conversation.resumable);
    serde_json::Value::Object(map)
}

fn conversation_from_json(value: &serde_json::Value) -> Option<Box<Conversation>> {
    let object = value.as_object()?;
    Some(Box::new(Conversation {
        id: obj_str(object, "id").to_owned(),
        provider: obj_str(object, "provider").to_owned(),
        resumable: obj_bool(object, "resumable"),
    }))
}

/// Session 的 JSON 形状与基线 Go 结构体 json tag 对齐（蛇形键、省略零值）。
pub fn session_to_json(session: &Session) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "id", &session.id);
    put_str(&mut map, "tool", &session.tool);
    put_str(&mut map, "cwd", &session.cwd);
    put_str(&mut map, "instance_id", &session.instance_id);
    put_str(&mut map, "title", &session.title);
    if let Some(conversation) = &session.conversation {
        map.insert(
            "conversation".to_owned(),
            conversation_to_json(conversation),
        );
    }
    put_enum(&mut map, "backend", session.backend.value());
    put_bool(&mut map, "live", session.live);
    put_bool(&mut map, "attached_locally", session.attached_locally);
    put_i64(
        &mut map,
        "last_activity_unix_ms",
        session.last_activity_unix_ms,
    );
    put_enum(&mut map, "activity", session.activity.value());
    put_str(&mut map, "status_text", &session.status_text);
    put_i64(
        &mut map,
        "activity_since_unix_ms",
        session.activity_since_unix_ms,
    );
    put_str(&mut map, "last_reply_preview", &session.last_reply_preview);
    serde_json::Value::Object(map)
}

fn session_from_json(value: &serde_json::Value) -> Result<Session, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "session must be an object".to_owned())?;
    Ok(Session {
        id: obj_str(object, "id").to_owned(),
        tool: obj_str(object, "tool").to_owned(),
        cwd: obj_str(object, "cwd").to_owned(),
        instance_id: obj_str(object, "instance_id").to_owned(),
        title: obj_str(object, "title").to_owned(),
        conversation: object.get("conversation").and_then(conversation_from_json),
        backend: crate::frames::Backend::from_value(obj_i64(object, "backend") as i32),
        live: obj_bool(object, "live"),
        attached_locally: obj_bool(object, "attached_locally"),
        last_activity_unix_ms: obj_i64(object, "last_activity_unix_ms"),
        activity: SessionActivity::from_value(obj_i64(object, "activity") as i32),
        status_text: obj_str(object, "status_text").to_owned(),
        activity_since_unix_ms: obj_i64(object, "activity_since_unix_ms"),
        last_reply_preview: obj_str(object, "last_reply_preview").to_owned(),
    })
}

fn text_part_to_json(text: &str) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "text", text);
    serde_json::Value::Object(map)
}

fn part_to_json(part: &Part) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    match part {
        Part::Empty => {}
        Part::Text(text) => {
            map.insert("text".to_owned(), text_part_to_json(&text.text));
        }
        Part::Thinking(text) => {
            map.insert("thinking".to_owned(), text_part_to_json(&text.text));
        }
        Part::ToolCall(call) => {
            let mut inner = serde_json::Map::new();
            put_str(&mut inner, "call_id", &call.call_id);
            put_str(&mut inner, "name", &call.name);
            put_str(&mut inner, "input_json", &call.input_json);
            put_enum(&mut inner, "status", call.status.value());
            map.insert("tool_call".to_owned(), serde_json::Value::Object(inner));
        }
        Part::ToolResult(result) => {
            let mut inner = serde_json::Map::new();
            put_str(&mut inner, "call_id", &result.call_id);
            put_str(&mut inner, "output", &result.output);
            put_bool(&mut inner, "is_error", result.is_error);
            put_bool(&mut inner, "truncated", result.truncated);
            map.insert("tool_result".to_owned(), serde_json::Value::Object(inner));
        }
        Part::Media(media) => {
            map.insert("media".to_owned(), media_to_json(media));
        }
        Part::SystemEvent(event) => {
            map.insert("system_event".to_owned(), system_event_to_json(event));
        }
    }
    serde_json::Value::Object(map)
}

fn media_to_json(media: &MediaPart) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "media_id", &media.media_id);
    put_enum(&mut map, "kind", media.kind.value());
    put_str(&mut map, "mime_type", &media.mime_type);
    put_str(&mut map, "filename", &media.filename);
    put_u64(&mut map, "size_bytes", media.size_bytes);
    if media.width != 0 {
        map.insert(
            "width".to_owned(),
            serde_json::Value::Number(media.width.into()),
        );
    }
    if media.height != 0 {
        map.insert(
            "height".to_owned(),
            serde_json::Value::Number(media.height.into()),
        );
    }
    put_u64(&mut map, "duration_ms", media.duration_ms);
    if !media.sha256_plain.is_empty() {
        map.insert(
            "sha256_plain".to_owned(),
            serde_json::Value::String(base64_encode(&media.sha256_plain)),
        );
    }
    if !media.thumbnail.is_empty() {
        map.insert(
            "thumbnail".to_owned(),
            serde_json::Value::String(base64_encode(&media.thumbnail)),
        );
    }
    put_str(&mut map, "path", &media.path);
    serde_json::Value::Object(map)
}

fn system_event_to_json(event: &SystemEventPart) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "kind", &event.kind);
    put_str(&mut map, "title", &event.title);
    put_str(&mut map, "detail", &event.detail);
    put_bool(&mut map, "is_error", event.is_error);
    serde_json::Value::Object(map)
}

/// Message 的 JSON 形状与基线 Go 结构体 json tag 对齐；Part 为单键对象。
pub fn message_to_json(message: &Message) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_u64(&mut map, "seq", message.seq);
    put_str(&mut map, "id", &message.id);
    put_enum(&mut map, "role", message.role.value());
    if !message.parts.is_empty() {
        map.insert(
            "parts".to_owned(),
            serde_json::Value::Array(message.parts.iter().map(part_to_json).collect()),
        );
    }
    put_i64(&mut map, "created_unix_ms", message.created_unix_ms);
    put_str(&mut map, "model", &message.model);
    put_str(&mut map, "conversation_id", &message.conversation_id);
    serde_json::Value::Object(map)
}

fn part_from_json(value: &serde_json::Value) -> Option<Part> {
    let object = value.as_object()?;
    if let Some(inner) = object.get("text").and_then(|v| v.as_object()) {
        return Some(Part::Text(TextPart {
            text: obj_str(inner, "text").to_owned(),
        }));
    }
    if let Some(inner) = object.get("thinking").and_then(|v| v.as_object()) {
        return Some(Part::Thinking(ThinkingPart {
            text: obj_str(inner, "text").to_owned(),
        }));
    }
    if let Some(inner) = object.get("tool_call").and_then(|v| v.as_object()) {
        return Some(Part::ToolCall(ToolCallPart {
            call_id: obj_str(inner, "call_id").to_owned(),
            name: obj_str(inner, "name").to_owned(),
            input_json: obj_str(inner, "input_json").to_owned(),
            status: ToolCallStatus::from_value(obj_i64(inner, "status") as i32),
        }));
    }
    if let Some(inner) = object.get("tool_result").and_then(|v| v.as_object()) {
        return Some(Part::ToolResult(ToolResultPart {
            call_id: obj_str(inner, "call_id").to_owned(),
            output: obj_str(inner, "output").to_owned(),
            is_error: obj_bool(inner, "is_error"),
            truncated: obj_bool(inner, "truncated"),
        }));
    }
    if let Some(inner) = object.get("media").and_then(|v| v.as_object()) {
        return Some(Part::Media(MediaPart {
            media_id: obj_str(inner, "media_id").to_owned(),
            kind: MediaKind::from_value(obj_i64(inner, "kind") as i32),
            mime_type: obj_str(inner, "mime_type").to_owned(),
            filename: obj_str(inner, "filename").to_owned(),
            size_bytes: obj_u64(inner, "size_bytes"),
            width: u32::try_from(obj_u64(inner, "width")).unwrap_or(0),
            height: u32::try_from(obj_u64(inner, "height")).unwrap_or(0),
            duration_ms: obj_u64(inner, "duration_ms"),
            sha256_plain: bytes_from_json(inner.get("sha256_plain")),
            thumbnail: bytes_from_json(inner.get("thumbnail")),
            path: obj_str(inner, "path").to_owned(),
        }));
    }
    if let Some(inner) = object.get("system_event").and_then(|v| v.as_object()) {
        return Some(Part::SystemEvent(SystemEventPart {
            kind: obj_str(inner, "kind").to_owned(),
            title: obj_str(inner, "title").to_owned(),
            detail: obj_str(inner, "detail").to_owned(),
            is_error: obj_bool(inner, "is_error"),
        }));
    }
    None
}

fn message_from_json(value: &serde_json::Value) -> Result<Message, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "message must be an object".to_owned())?;
    let mut parts = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("parts") {
        for item in items {
            if let Some(part) = part_from_json(item) {
                parts.push(part);
            }
        }
    }
    Ok(Message {
        seq: obj_u64(object, "seq"),
        id: obj_str(object, "id").to_owned(),
        role: Role::from_value(obj_i64(object, "role") as i32),
        parts,
        created_unix_ms: obj_i64(object, "created_unix_ms"),
        model: obj_str(object, "model").to_owned(),
        conversation_id: obj_str(object, "conversation_id").to_owned(),
    })
}

fn history_to_json(entry: &HistoryEntry) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(conversation) = &entry.conversation {
        map.insert(
            "conversation".to_owned(),
            conversation_to_json(conversation),
        );
    }
    put_str(&mut map, "tool", &entry.tool);
    put_str(&mut map, "cwd", &entry.cwd);
    put_str(&mut map, "title", &entry.title);
    put_i64(&mut map, "created_unix_ms", entry.created_unix_ms);
    put_i64(&mut map, "updated_unix_ms", entry.updated_unix_ms);
    if entry.message_count != 0 {
        map.insert(
            "message_count".to_owned(),
            serde_json::Value::Number(entry.message_count.into()),
        );
    }
    put_str(&mut map, "preview", &entry.preview);
    put_str(&mut map, "session_id", &entry.session_id);
    serde_json::Value::Object(map)
}

fn history_from_json(value: &serde_json::Value) -> Result<HistoryEntry, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "history entry must be an object".to_owned())?;
    Ok(HistoryEntry {
        conversation: object.get("conversation").and_then(conversation_from_json),
        tool: obj_str(object, "tool").to_owned(),
        cwd: obj_str(object, "cwd").to_owned(),
        title: obj_str(object, "title").to_owned(),
        created_unix_ms: obj_i64(object, "created_unix_ms"),
        updated_unix_ms: obj_i64(object, "updated_unix_ms"),
        message_count: u32::try_from(obj_u64(object, "message_count")).unwrap_or(0),
        preview: obj_str(object, "preview").to_owned(),
        session_id: obj_str(object, "session_id").to_owned(),
    })
}

fn bytes_from_json(value: Option<&serde_json::Value>) -> Vec<u8> {
    match value {
        Some(serde_json::Value::String(s)) => base64_decode(s).unwrap_or_default(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect(),
        _ => Vec::new(),
    }
}

const BASE64_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(BASE64_ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            BASE64_ALPHABET[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64_ALPHABET[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(byte - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut vals = [0u32; 4];
        let mut pad = 0usize;
        for (i, byte) in chunk.iter().enumerate() {
            if *byte == b'=' {
                pad += 1;
            } else {
                vals[i] = value(*byte)?;
            }
        }
        let triple = (vals[0] << 18) | (vals[1] << 12) | (vals[2] << 6) | vals[3];
        out.push((triple >> 16) as u8);
        if pad < 2 {
            out.push((triple >> 8) as u8);
        }
        if pad < 1 {
            out.push(triple as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_frame_maps_reset_and_hides_closed() -> Result<(), Box<dyn std::error::Error>> {
        let frame = watch_frame(&crate::session::Event::Reset).ok_or("reset 帧缺失")?;
        assert_eq!(frame.get("ok"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(frame.get("reset"), Some(&serde_json::Value::Bool(true)));
        assert!(
            watch_frame(&crate::session::Event::Closed(
                crate::frames::SessionClosed {
                    reason: "done".to_owned(),
                }
            ))
            .is_none(),
            "Closed 不产出帧，watch 循环据此收尾"
        );
        Ok(())
    }
}
