//! 本地 Unix socket 控制面：单行 JSON 请求/响应与 rpc_watch 长连接。
//!
//! 对照基线 `internal/bridge/socket.go` 与 `rpc_socket.go`：socket 目录
//! 不存在时以 0700 创建、socket 文件权限 0600；活跃 socket 二次绑定
//! 明确拒绝，失效路径先探测后移除。命令集与错误文案对齐基线，未实现
//! 的后端能力返回明确的 unsupported 错误，绝不用空成功冒充。
//! 数据面（Agent 进程、Mux、历史解析）通过 [`LocalBackend`](crate::local_rpc::LocalBackend) 注入，
//! 本模块只负责帧、权限、门控与 watch 转发。

mod backend;
pub use backend::{
    AgentBackend, HistoryBackend, LocalBackend, RpcSessionHandle, SessionBackend, SessionRpcHandle,
    TerminalBackend, WorkspaceBackend,
};
mod codec;
pub use codec::{message_to_json, session_to_json};
mod watch;
use codec::{parse_control_request, request_to_value, response_from_value, response_to_value};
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
#[cfg(test)]
use watch::watch_frame;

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
        // 控制连接长期无数据时让出槽位，watch 在切入订阅后单独接管。
        if stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .is_err()
            || stream.set_write_timeout(Some(WATCH_WRITE_TIMEOUT)).is_err()
        {
            return;
        }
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
