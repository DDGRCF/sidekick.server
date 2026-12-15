//! 终端复用器抽象（对照基线 `internal/mux`）。
//!
//! Bridge 既支持 tmux 也支持 zellij：上层只依赖 [`crate::mux::Backend`]，后端负责把
//! 「列出会话/启动/抓屏/输入/按键/终止」翻译成各自 CLI 的参数与输出格式。

use crate::frames::{Backend as BackendKind, Key};

pub mod tmux;
pub mod zellij;

/// 目标会话不存在。
pub const ERR_NOT_FOUND: &str = "mux session not found";
/// 后端不支持该操作。
pub const ERR_UNSUPPORTED: &str = "operation unsupported by mux backend";
/// 按键不在白名单内。
pub const ERR_INVALID_KEY: &str = "invalid or unsupported key";

/// 复用器错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MuxError {
    /// 会话不存在。
    NotFound,
    /// 后端不支持。
    Unsupported,
    /// 非法按键。
    InvalidKey(String),
    /// 命令失败（含 stderr 摘要）。
    Failed(String),
}

impl std::fmt::Display for MuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str(ERR_NOT_FOUND),
            Self::Unsupported => f.write_str(ERR_UNSUPPORTED),
            Self::InvalidKey(detail) => write!(f, "{ERR_INVALID_KEY}: {detail}"),
            Self::Failed(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for MuxError {}

/// 一个存活的复用器会话。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Session {
    /// 会话 id（SID）。
    pub id: String,
    /// 工具名。
    pub tool: String,
    /// 工作目录（来自首个 pane）。
    pub cwd: String,
    /// 实例号。
    pub instance_id: String,
    /// 是否有本地客户端连接。
    pub attached_locally: bool,
    /// 已连接客户端数量。
    pub attached_count: i64,
    /// 最近活动时间（Unix 毫秒）。
    pub last_activity_unix_ms: i64,
    /// 窗口数。
    pub windows: i64,
    /// 首个 pane 的 id。
    pub pane_id: String,
    /// 首个 pane 的 pid。
    pub pane_pid: i64,
    /// 进程已退出但会话仍被保留（`remain-on-exit`）。
    pub dead: bool,
    /// 后端类型。
    pub backend: BackendKind,
}

/// 启动参数；`env` 中值为 `None` 表示要 unset 的变量。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartSpec {
    /// 会话 id。
    pub sid: String,
    /// 工作目录。
    pub cwd: String,
    /// 命令与参数。
    pub cmd: Vec<String>,
    /// 环境变量（有序）。
    pub env: Vec<(String, Option<String>)>,
    /// 是否把焦点交给复用器。
    pub mux_focus: bool,
    /// 列数。
    pub cols: u32,
    /// 行数。
    pub rows: u32,
}

/// 一次屏幕快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenCapture {
    /// 带 ANSI SGR 的屏幕内容。
    pub ansi: Vec<u8>,
    /// 列数。
    pub cols: u32,
    /// 行数。
    pub rows: u32,
    /// 光标行。
    pub cursor_row: u32,
    /// 光标列。
    pub cursor_col: u32,
}

/// 复用器后端。
pub trait Backend {
    /// 后端名（`tmux`/`zellij`）。
    fn name(&self) -> &'static str;
    /// 列出会话。
    ///
    /// # Errors
    /// 命令失败时返回错误。
    fn list(&self) -> Result<Vec<Session>, MuxError>;
    /// 启动新会话。
    ///
    /// # Errors
    /// 参数不合法或命令失败时返回错误。
    fn start(&self, spec: &StartSpec) -> Result<Session, MuxError>;
    /// 抓取屏幕。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    fn capture(&self, id: &str, lines: i64) -> Result<ScreenCapture, MuxError>;
    /// 粘贴文本并可选回车提交。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    fn input(&self, id: &str, text: &str, submit: bool, mux_focus: bool) -> Result<(), MuxError>;
    /// 发送白名单按键。
    ///
    /// # Errors
    /// 会话不存在、按键非法或命令失败时返回错误。
    fn keys(&self, id: &str, keys: &[Key]) -> Result<(), MuxError>;
    /// 终止会话。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    fn stop(&self, id: &str) -> Result<(), MuxError>;
}

/// 执行复用器 CLI 的抽象（测试注入假实现，生产走 std::process）。
pub trait MuxRunner: Send + Sync {
    /// 运行一条命令；返回 (stdout, stderr, 退出码是否 0)。
    ///
    /// # Errors
    /// 进程无法启动时返回错误描述。
    fn run(&self, stdin: Option<&[u8]>, args: &[String]) -> Result<RunOutput, String>;
}

/// 命令输出。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOutput {
    /// 标准输出。
    pub stdout: Vec<u8>,
    /// 标准错误。
    pub stderr: Vec<u8>,
    /// 退出码是否 0。
    pub success: bool,
}

/// 真实执行（生产实现）。
#[derive(Debug, Default)]
pub struct ProcessRunner {
    /// 可执行文件；空表示按 `args[0]` 查找。
    pub program: String,
}

impl MuxRunner for ProcessRunner {
    fn run(&self, stdin: Option<&[u8]>, args: &[String]) -> Result<RunOutput, String> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let program = if self.program.trim().is_empty() {
            args.first().cloned().unwrap_or_default()
        } else {
            self.program.clone()
        };
        let rest: Vec<&String> = if self.program.trim().is_empty() {
            args.iter().skip(1).collect()
        } else {
            args.iter().collect()
        };
        let mut command = Command::new(&program);
        command
            .args(rest)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("{program}: {error}"))?;
        if let Some(payload) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            let _ = pipe.write_all(payload);
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("{program}: {error}"))?;
        Ok(RunOutput {
            stdout: output.stdout,
            stderr: output.stderr,
            success: output.status.success(),
        })
    }
}

/// 去掉控制字符，避免日志/标题被终端序列污染。
pub fn sanitize_text(raw: &str) -> String {
    raw.chars().filter(|ch| !ch.is_control()).collect()
}
