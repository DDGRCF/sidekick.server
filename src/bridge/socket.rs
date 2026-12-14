//! 本地 `ctl` 控制 socket（对照基线 `socket.go`）。
//!
//! nvim 侧通过一个 0600 的 unix socket 与 bridge 通信：一行 JSON 请求、一行
//! JSON 响应。这里实现协议结构、按键别名解析、客户端调用与「每连接一行」的
//! 服务器骨架；具体命令分派由注入的 [`SocketDispatch`] 完成（服务层在迁移中）。

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::frames::Key;

/// 响应里最多容纳的字节数（16 MiB）。
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// 未知命令的错误码字符串。
pub const CODE_INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";

/// 单行 JSON 控制请求。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ControlRequest {
    /// 锚点（diff 预览用）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub anchor: String,
    /// nvim 服务器地址。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    /// 命令名。
    pub cmd: String,
    /// 会话 id。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// 工具名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool: String,
    /// 工作目录。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// 恢复目标会话。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resume: String,
    /// 实例号。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance: String,
    /// 输入文本。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// 输入后是否提交。
    #[serde(default)]
    pub submit: bool,
    /// 按键别名列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    /// 捕获行数。
    #[serde(default)]
    pub lines: i64,
    /// 原生会话 id。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conv: String,
    /// 分页起点。
    #[serde(default)]
    pub after: u64,
    /// 分页上限。
    #[serde(default)]
    pub limit: u32,
    /// 预共享密钥（P4 enrollment 交接）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub psk: String,
}

/// 单行 JSON 控制响应。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ControlResponse {
    /// 是否成功。
    pub ok: bool,
    /// 错误码。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    /// 错误描述。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// 会话列表（帧结构由服务层序列化）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<Value>>,
    /// 单个会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Value>,
    /// 终端捕获（ANSI）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ansi: String,
    /// 捕获列数。
    #[serde(default)]
    pub cols: u32,
    /// 捕获行数。
    #[serde(default)]
    pub rows: u32,
    /// `status` 详情。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Value>,
    /// 消息列表。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Value>>,
    /// 历史条目。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<Value>>,
    /// 是否还有更多。
    #[serde(default)]
    pub has_more: bool,
    /// 是否重置。
    #[serde(default)]
    pub reset: bool,
}

impl ControlResponse {
    /// 成功响应。
    pub fn ok() -> Self {
        Self {
            ok: true,
            ..Default::default()
        }
    }

    /// 失败响应。
    pub fn failure(code: &str, error: &str) -> Self {
        Self {
            ok: false,
            code: code.to_owned(),
            error: error.to_owned(),
            ..Default::default()
        }
    }

    /// 仅带错误文案的失败（无错误码）。
    pub fn error(message: &str) -> Self {
        Self {
            ok: false,
            error: message.to_owned(),
            ..Default::default()
        }
    }
}

/// 命令分派（服务层实现；`None` 表示命令未知）。
pub trait SocketDispatch {
    /// 处理一条请求；返回 `None` 表示 unrecognized。
    fn dispatch(&self, request: &ControlRequest) -> Option<ControlResponse>;
}

/// 把 CLI 按键名解析成协议枚举。
///
/// # Errors
/// 遇到未知按键名时返回错误描述。
pub fn parse_keys(names: &[String]) -> Result<Vec<Key>, String> {
    let mut out: Vec<Key> = Vec::with_capacity(names.len());
    for raw in names {
        let normalized = raw.trim().trim_start_matches("KEY_").to_lowercase();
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
            _ => return Err(format!("unknown key {raw:?}")),
        };
        out.push(key);
    }
    Ok(out)
}

/// 向 socket 发送一条请求并读回响应。
///
/// # Errors
/// 连接、写、读或 JSON 解析失败时返回错误描述。
pub fn call_socket(
    socket_path: &Path,
    request: &ControlRequest,
) -> Result<ControlResponse, String> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|error| format!("connect {}: {error}", socket_path.display()))?;
    let mut payload = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .map_err(|error| format!("write socket: {error}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    let read = reader
        .read_until(b'\n', &mut line)
        .map_err(|error| format!("read socket: {error}"))?;
    if read == 0 {
        return Err("eof from bridge socket".to_owned());
    }
    serde_json::from_slice(&line).map_err(|error| format!("decode socket response: {error}"))
}

/// 本地控制 socket 服务器骨架。
pub struct SocketServer {
    socket_path: PathBuf,
}

impl SocketServer {
    /// 构造服务器（尚未绑定）。
    pub fn new(socket_path: &Path) -> Self {
        Self {
            socket_path: socket_path.to_path_buf(),
        }
    }

    /// socket 路径。
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// 绑定 socket（目录 0700、socket 0600，已存在则先删除）。
    ///
    /// # Errors
    /// 目录创建、删除旧 socket 或绑定失败时返回错误描述。
    pub fn bind(&self) -> Result<std::os::unix::net::UnixListener, String> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        if self.socket_path.exists() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
        let listener = std::os::unix::net::UnixListener::bind(&self.socket_path)
            .map_err(|error| format!("bind {}: {error}", self.socket_path.display()))?;
        std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("chmod {}: {error}", self.socket_path.display()))?;
        Ok(listener)
    }
}

/// 处理一条连接：读一行请求、分派、写回一行响应。
///
/// # Errors
/// 读写失败时返回错误描述（调用方通常只记日志）。
pub fn handle_connection<S: std::io::Read + std::io::Write, D: SocketDispatch>(
    stream: &mut S,
    dispatch: &D,
) -> Result<(), String> {
    let mut reader = BufReader::new(&mut *stream);
    let mut line = Vec::new();
    let read = reader
        .read_until(b'\n', &mut line)
        .map_err(|error| format!("read request: {error}"))?;
    if read == 0 {
        return Err("empty request".to_owned());
    }
    let response = match serde_json::from_slice::<ControlRequest>(&line) {
        Ok(request) => dispatch.dispatch(&request).unwrap_or_else(|| {
            ControlResponse::failure(
                CODE_INVALID_ARGUMENT,
                &format!("unknown cmd: {}", request.cmd),
            )
        }),
        Err(error) => ControlResponse::error(&format!("decode request: {error}")),
    };
    let mut payload = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .map_err(|error| format!("write response: {error}"))
}
