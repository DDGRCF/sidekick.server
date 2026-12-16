//! 原生终端 PTY 流（对照基线 `pty_stream.go`）。
//!
//! 手机端连的是真正的 VT100 PTY：为每个订阅者开一对 master/slave，把 tmux 的
//! `attach` 客户端挂到 slave 上，再把 master 的字节流转发给手机。这里实现尺寸
//! 夹取、环境整理、会话计数、写入合并与「桌面端优先」的 resize 决策；PTY 的
//! 打开/挂载/关闭用 `rustix::pty` + `setsid -c`（避免 `unsafe` 的 `pre_exec`）。

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::fd::AsFd;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcgetwinsize, tcsetwinsize};

use crate::frames::ErrorCode;

/// 最小列数。
pub const MIN_PTY_COLS: u32 = 20;
/// 最大列数。
pub const MAX_PTY_COLS: u32 = 400;
/// 最小行数。
pub const MIN_PTY_ROWS: u32 = 8;
/// 最大行数。
pub const MAX_PTY_ROWS: u32 = 200;
/// 单次写入上限。
pub const MAX_PTY_WRITE_BYTES: usize = 64 * 1024;
/// 写入合并延迟。
pub const PTY_COALESCE_DELAY: Duration = Duration::from_millis(12);
/// 达到该字节数立即冲刷。
pub const PTY_FLUSH_BYTES: usize = 16 * 1024;
/// 关闭时等待子进程退出的宽限。
pub const CLOSE_GRACE: Duration = Duration::from_millis(800);

/// PTY 操作错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtyError {
    /// 协议错误码。
    pub code: ErrorCode,
    /// 用户可见描述。
    pub message: String,
}

impl PtyError {
    fn new(code: ErrorCode, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
        }
    }

    /// 终端流未激活。
    pub fn inactive() -> Self {
        Self::new(ErrorCode::Unavailable, "terminal stream is not active")
    }

    /// 终端流已关闭。
    pub fn closed() -> Self {
        Self::new(ErrorCode::Unavailable, "terminal stream is closed")
    }
}

impl std::fmt::Display for PtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PtyError {}

/// 夹取 PTY 尺寸（0 视为默认 80x24）。
pub fn clamp_pty_dimensions(cols: u32, rows: u32) -> (u32, u32) {
    let mut cols = if cols == 0 { 80 } else { cols };
    let mut rows = if rows == 0 { 24 } else { rows };
    cols = cols.clamp(MIN_PTY_COLS, MAX_PTY_COLS);
    rows = rows.clamp(MIN_PTY_ROWS, MAX_PTY_ROWS);
    (cols, rows)
}

/// 终端环境：去掉 TERM/COLORTERM/TMUX 变量，强制 256 色 + truecolor + UTF-8。
pub fn pty_attach_env(base: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut has_utf8_lang = false;
    for (key, value) in base {
        if matches!(key.as_str(), "TERM" | "COLORTERM" | "TMUX" | "TMUX_PANE") {
            continue;
        }
        if key == "LANG" {
            let upper = value.to_uppercase();
            if upper.contains("UTF-8") || upper.contains("UTF8") {
                has_utf8_lang = true;
            }
        }
        out.push((key.clone(), value.clone()));
    }
    out.push(("TERM".to_owned(), "xterm-256color".to_owned()));
    out.push(("COLORTERM".to_owned(), "truecolor".to_owned()));
    if !has_utf8_lang {
        out.push(("LANG".to_owned(), "C.UTF-8".to_owned()));
    }
    out
}

/// 默认 shell：`$SHELL` 存在则用，否则 zsh → bash → sh。
pub fn resolve_default_shell(shell_env: Option<&str>, exists: impl Fn(&str) -> bool) -> String {
    if let Some(shell) = shell_env.map(str::trim)
        && !shell.is_empty()
        && exists(shell)
    {
        return shell.to_owned();
    }
    for candidate in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
        if exists(candidate) {
            return candidate.to_owned();
        }
    }
    "/bin/sh".to_owned()
}

/// 目录的短标签（用于会话标题）。
pub fn short_dir_label(cwd: &str) -> String {
    let trimmed = cwd.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "~".to_owned();
    }
    match trimmed.rsplit_once('/') {
        Some((_, base)) if !base.is_empty() => base.to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// 远程 PTY 附加计数（每个会话一个计数，归零即移除）。
#[derive(Debug, Default)]
pub struct PtyAttachCounts {
    counts: Mutex<HashMap<String, i64>>,
}

impl PtyAttachCounts {
    /// 新建空计数表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 增减计数（归零即删除条目）。
    pub fn add(&self, session_id: &str, delta: i64) {
        let mut counts = lock(&self.counts);
        let next = counts.get(session_id).copied().unwrap_or(0) + delta;
        if next <= 0 {
            counts.remove(session_id);
        } else {
            counts.insert(session_id.to_owned(), next);
        }
    }

    /// 当前计数。
    pub fn get(&self, session_id: &str) -> i64 {
        lock(&self.counts).get(session_id).copied().unwrap_or(0)
    }

    /// 跟踪的会话数（测试/诊断用）。
    pub fn tracked(&self) -> usize {
        lock(&self.counts).len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// resize 决策结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeDecision {
    /// 目标列数。
    pub cols: u32,
    /// 目标行数。
    pub rows: u32,
    /// 桌面端是否仍连着（连了就优先跟随桌面窗格尺寸）。
    pub desktop_attached: bool,
}

/// 计算 resize 目标：桌面端连着且未强制时跟随桌面窗格尺寸。
pub fn resolve_resize(
    requested_cols: u32,
    requested_rows: u32,
    pane_cols: u32,
    pane_rows: u32,
    total_clients: i64,
    remote_clients: i64,
    force: bool,
) -> ResizeDecision {
    let (cols, rows) = clamp_pty_dimensions(requested_cols, requested_rows);
    let desktop_attached = total_clients > remote_clients;
    if desktop_attached && !force {
        let (pane_cols, pane_rows) = clamp_pty_dimensions(pane_cols, pane_rows);
        return ResizeDecision {
            cols: pane_cols,
            rows: pane_rows,
            desktop_attached,
        };
    }
    ResizeDecision {
        cols,
        rows,
        desktop_attached,
    }
}

/// 写入合并器：把高频小写入攒成批次（12ms 或 16 KiB 触发）。
#[derive(Debug)]
pub struct PtyWriteCoalescer {
    pending: Vec<u8>,
    last_flush: Instant,
    max_write: usize,
    flush_bytes: usize,
    delay: Duration,
}

impl Default for PtyWriteCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyWriteCoalescer {
    /// 新建合并器。
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            last_flush: Instant::now(),
            max_write: MAX_PTY_WRITE_BYTES,
            flush_bytes: PTY_FLUSH_BYTES,
            delay: PTY_COALESCE_DELAY,
        }
    }

    /// 自定义阈值（测试用）。
    pub fn with_limits(delay: Duration, flush_bytes: usize, max_write: usize) -> Self {
        Self {
            pending: Vec::new(),
            last_flush: Instant::now(),
            max_write,
            flush_bytes,
            delay,
        }
    }

    /// 追加一段输入；返回可立即写出的字节（可能为空）。
    ///
    /// # Errors
    /// 单次累积超过上限时返回 INVALID_ARGUMENT（基线 `pty write exceeds limit`）。
    pub fn push(&mut self, data: &[u8], now: Instant) -> Result<Option<Vec<u8>>, PtyError> {
        if data.is_empty() {
            return Ok(None);
        }
        if data.len() > self.max_write {
            return Err(PtyError::new(
                ErrorCode::InvalidArgument,
                "pty write exceeds limit",
            ));
        }
        self.pending.extend_from_slice(data);
        if self.pending.len() >= self.flush_bytes
            || now.duration_since(self.last_flush) >= self.delay
        {
            let out = std::mem::take(&mut self.pending);
            self.last_flush = now;
            return Ok(Some(out));
        }
        Ok(None)
    }

    /// 到期冲刷（定时器调用）。
    pub fn flush_if_due(&mut self, now: Instant) -> Option<Vec<u8>> {
        if self.pending.is_empty() || now.duration_since(self.last_flush) < self.delay {
            return None;
        }
        self.last_flush = now;
        Some(std::mem::take(&mut self.pending))
    }

    /// 强制冲刷（关闭/中断时）。
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        self.last_flush = Instant::now();
        Some(std::mem::take(&mut self.pending))
    }

    /// 当前待写字节数。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// 一个已挂载的 PTY 终端。
#[derive(Debug)]
pub struct PtyAttachment {
    master: Mutex<Option<std::fs::File>>,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
    cols: Mutex<u32>,
    rows: Mutex<u32>,
    attached_locally: Mutex<bool>,
    resized_once: AtomicBool,
    slave_path: String,
}

impl PtyAttachment {
    /// 打开一对 PTY 并在 slave 上启动命令。
    ///
    /// 命令通过 `setsid -c` 启动，因此有控制终端（等价基线 `pty.Start` 的
    /// `Setsid` 行为），同时避免使用 `unsafe` 的 `pre_exec`。
    ///
    /// # Errors
    /// PTY 打开失败、命令启动失败时返回内部错误。
    pub fn open(
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        cols: u32,
        rows: u32,
    ) -> Result<Self, PtyError> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
            .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("open pty: {error}")))?;
        grantpt(&master)
            .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("grant pty: {error}")))?;
        unlockpt(&master)
            .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("unlock pty: {error}")))?;
        let slave_path = ptsname(&master, Vec::new())
            .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("pty name: {error}")))?;
        let slave_text = slave_path.to_string_lossy().to_string();
        // Docker 中 Bridge 可能是会话首进程。打开 slave 时禁止它抢先取得
        // 控制终端，否则随后 setsid -c 的 TIOCSCTTY 会被内核拒绝。
        let slave = std::fs::OpenOptions::new()
            .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
            .read(true)
            .write(true)
            .open(&slave_text)
            .map_err(|error| {
                PtyError::new(ErrorCode::Internal, &format!("open pty slave: {error}"))
            })?;
        let (clamped_cols, clamped_rows) = clamp_pty_dimensions(cols, rows);
        let _ = tcsetwinsize(
            slave.as_fd(),
            Winsize {
                ws_col: clamped_cols as u16,
                ws_row: clamped_rows as u16,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        );

        let stdin = Stdio::from(slave.try_clone().map_err(|error| {
            PtyError::new(ErrorCode::Internal, &format!("clone pty slave: {error}"))
        })?);
        let stdout = Stdio::from(slave.try_clone().map_err(|error| {
            PtyError::new(ErrorCode::Internal, &format!("clone pty slave: {error}"))
        })?);
        let stderr = Stdio::from(slave);

        let mut command = Command::new("setsid");
        command
            .arg("-c")
            .arg("--wait")
            .arg(program)
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().map(|(key, value)| (key.clone(), value.clone())))
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        let child = command.spawn().map_err(|error| {
            PtyError::new(ErrorCode::Internal, &format!("spawn pty child: {error}"))
        })?;
        let master_file = std::fs::File::from(master);
        Ok(Self {
            master: Mutex::new(Some(master_file)),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
            cols: Mutex::new(clamped_cols),
            rows: Mutex::new(clamped_rows),
            attached_locally: Mutex::new(false),
            resized_once: AtomicBool::new(false),
            slave_path: slave_text,
        })
    }

    /// 连接轮询使用。空闲时返回空缓冲区，不持有 master 锁等待下一次键盘输入。
    ///
    /// # Errors
    /// 设备不可读或子进程状态异常时返回内部错误。
    pub(crate) fn poll_chunk(&self, max: usize) -> Result<Option<Vec<u8>>, PtyError> {
        let mut guard = lock(&self.master);
        let Some(file) = guard.as_mut() else {
            return Ok(None);
        };
        let available = rustix::io::ioctl_fionread(&*file)
            .map_err(|_| PtyError::new(ErrorCode::Internal, "pty poll failed"))?;
        if available == 0 {
            let mut child = lock(&self.child);
            let Some(child) = child.as_mut() else {
                return Ok(None);
            };
            return match child.try_wait() {
                Ok(None) => Ok(Some(Vec::new())),
                Ok(Some(_)) => Ok(None),
                Err(_) => Err(PtyError::new(ErrorCode::Internal, "pty child unavailable")),
            };
        }
        let mut buffer = vec![0; max.clamp(1, 64 * 1024).min(available as usize)];
        Ok(Self::read_ready(file, &mut buffer)?.map(|read| {
            buffer.truncate(read);
            buffer
        }))
    }

    /// 从 master 读取一段输出；返回 `None` 表示流结束。
    ///
    /// # Errors
    /// 读取失败时返回内部错误。
    pub fn read_chunk(&self, buffer: &mut [u8]) -> Result<Option<usize>, PtyError> {
        let mut guard = lock(&self.master);
        let Some(file) = guard.as_mut() else {
            return Ok(None);
        };
        Self::read_ready(file, buffer)
    }

    fn read_ready(file: &mut std::fs::File, buffer: &mut [u8]) -> Result<Option<usize>, PtyError> {
        match file.read(buffer) {
            Ok(0) => Ok(None),
            Ok(read) => Ok(Some(read)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(Some(0)),
            Err(error) => Err(PtyError::new(
                ErrorCode::Internal,
                &format!("read pty: {error}"),
            )),
        }
    }

    /// 向 master 写入（手机按键/粘贴）。
    ///
    /// # Errors
    /// 流已关闭或超限时返回对应错误。
    pub fn write(&self, data: &[u8]) -> Result<(), PtyError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PtyError::inactive());
        }
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_PTY_WRITE_BYTES {
            return Err(PtyError::new(
                ErrorCode::InvalidArgument,
                "pty write exceeds limit",
            ));
        }
        let mut guard = lock(&self.master);
        let Some(file) = guard.as_mut() else {
            return Err(PtyError::closed());
        };
        use std::io::Write;
        file.write_all(data)
            .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("write pty: {error}")))
    }

    /// 当前尺寸与桌面端是否连着。
    pub fn meta(&self) -> (u32, u32, bool) {
        (
            *lock(&self.cols),
            *lock(&self.rows),
            *lock(&self.attached_locally),
        )
    }

    /// slave 路径（诊断/测试用）。
    pub fn slave_path(&self) -> &str {
        &self.slave_path
    }

    /// 应用 resize 决策；尺寸变化时真正下发 `TIOCSWINSZ`。
    ///
    /// # Errors
    /// 流已关闭或下发失败时返回对应错误。
    pub fn resize(&self, decision: ResizeDecision) -> Result<bool, PtyError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PtyError::inactive());
        }
        let (previous_cols, previous_rows) = {
            let mut cols = lock(&self.cols);
            let mut rows = lock(&self.rows);
            let previous = (*cols, *rows);
            *cols = decision.cols;
            *rows = decision.rows;
            *lock(&self.attached_locally) = decision.desktop_attached;
            previous
        };
        let first_resize = !self.resized_once.swap(true, Ordering::SeqCst);
        let changed = previous_cols != decision.cols || previous_rows != decision.rows;
        if changed {
            let guard = lock(&self.master);
            let Some(file) = guard.as_ref() else {
                return Err(PtyError::closed());
            };
            tcsetwinsize(
                file.as_fd(),
                Winsize {
                    ws_col: decision.cols as u16,
                    ws_row: decision.rows as u16,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                },
            )
            .map_err(|error| {
                PtyError::new(
                    ErrorCode::Internal,
                    &format!("failed to resize pty: {error}"),
                )
            })?;
        }
        Ok(first_resize || changed)
    }

    /// 当前内核里记录的窗口尺寸（测试用）。
    pub fn kernel_size(&self) -> Option<(u16, u16)> {
        let guard = lock(&self.master);
        let file = guard.as_ref()?;
        tcgetwinsize(file.as_fd())
            .ok()
            .map(|size| (size.ws_col, size.ws_row))
    }

    /// 关闭：SIGHUP 子进程、关 master、最多等 800ms，必要时 kill。
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let master = lock(&self.master).take();
        let child = lock(&self.child).take();
        if let Some(master) = master {
            drop(master);
        }
        if let Some(mut child) = child {
            let pid = rustix::process::Pid::from_raw(child.id() as i32);
            if let Some(pid) = pid {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::HUP);
            }
            let deadline = Instant::now() + CLOSE_GRACE;
            let mut status = None;
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(exit)) => {
                        status = Some(exit);
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
            if status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl Drop for PtyAttachment {
    fn drop(&mut self) {
        self.close();
    }
}

/// 便于多线程共享的附加句柄。
pub type SharedPtyAttachment = Arc<PtyAttachment>;
