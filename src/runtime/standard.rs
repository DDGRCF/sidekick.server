//! 标准库子进程实现（对照基线 `runtime.CommandFactory` 的默认实现）。
//!
//! 子进程的 stdin 由 [`StdChild`] 独占写入；stdout 交给调用方决定（通常喂给
//! [`crate::runtime::AgentSession`] 的读线程）；stderr 由后台线程逐行收集，
//! 调用方用 [`StdChild::try_stderr`] 非阻塞取走并写日志。

use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// stderr 行的有界队列容量。
const STDERR_QUEUE_CAPACITY: usize = 128;
/// 单条 stderr 日志的最大保留字节数。
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

use rustix::process::{Pid, Signal, kill_process_group};

use crate::runtime::{ChildProcess, RuntimeError};

/// 一个被监督的子进程。
pub struct StdChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr_rx: Option<Receiver<String>>,
}

impl StdChild {
    /// 启动子进程：stdin/stdout/stderr 都是管道，工作目录与环境由调用方给出。
    ///
    /// # Errors
    /// 进程无法启动时返回 `Io` 错误。
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: &str,
        env: &[(String, String)],
    ) -> Result<Self, RuntimeError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // 独立进程组：Close 时能连同孙进程一起终止（基线 `Setpgid`）。
            .process_group(0)
            .envs(env.iter().map(|(key, value)| (key.clone(), value.clone())));
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stderr_rx = stderr.map(|stderr| {
            let (sender, receiver) = std::sync::mpsc::sync_channel::<String>(STDERR_QUEUE_CAPACITY);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::with_capacity(1024);
                loop {
                    line.clear();
                    match read_bounded_stderr_line(&mut reader, &mut line, MAX_STDERR_LINE_BYTES) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = String::from_utf8_lossy(&line);
                            let trimmed = trimmed.trim_end();
                            if !trimmed.is_empty() {
                                match sender.try_send(trimmed.to_owned()) {
                                    Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                                }
                            }
                        }
                    }
                }
            });
            receiver
        });
        Ok(Self {
            child,
            stdin,
            stdout,
            stderr_rx,
        })
    }

    /// 取走 stdout（只允许取一次），交给会话读线程。
    pub fn take_stdout(&mut self) -> Option<Box<dyn BufRead + Send>> {
        self.stdout
            .take()
            .map(|stdout| Box::new(BufReader::new(stdout)) as Box<dyn BufRead + Send>)
    }

    /// 一次性请求写入后通知子进程输入结束，保留输出与进程组回收能力。
    pub(crate) fn finish_input(&mut self) {
        self.stdin.take();
    }

    /// 非阻塞取一行 stderr。
    pub fn try_stderr(&self) -> Option<String> {
        self.stderr_rx.as_ref()?.try_recv().ok()
    }

    /// 非阻塞查询退出状态。
    ///
    /// # Errors
    /// 查询失败时返回错误。
    pub fn try_exit(&mut self) -> Result<Option<ExitStatus>, RuntimeError> {
        Ok(self.child.try_wait()?)
    }

    /// 子进程 pid。
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

/// 保留 stderr 单行前缀并持续消费剩余字节，避免异常长行占满内存。
fn read_bounded_stderr_line<R: std::io::BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok(total);
        }
        let consume = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(available.len());
        let retain = consume.min(limit.saturating_sub(out.len()));
        out.extend_from_slice(&available[..retain]);
        let has_newline = available.get(consume.saturating_sub(1)) == Some(&b'\n');
        reader.consume(consume);
        total = total.saturating_add(consume);
        if has_newline {
            return Ok(total);
        }
    }
}

impl ChildProcess for StdChild {
    fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(RuntimeError::Closed);
        };
        // 半行写入失败后不可重用协议管道。关闭进程组，唤醒 stdout 读线程。
        if let Err(error) = write_with_deadline(stdin, line, Duration::from_secs(5)) {
            let _ = self.kill();
            return Err(error.into());
        }
        Ok(())
    }

    fn kill(&mut self) -> Result<(), RuntimeError> {
        let first_close = self.stdin.take().is_some();
        match self.child.try_wait() {
            // 已经退出：只需回收。
            Ok(Some(status)) => {
                if first_close && !status.success() {
                    eprintln!("[agent.exit] pid={} status={status}", self.child.id());
                }
                let _ = self.child.wait();
                return Ok(());
            }
            Ok(None) => {}
            Err(err) => return Err(err.into()),
        }
        let group = Pid::from_raw(self.child.id() as i32);
        if let Some(group) = group {
            // 先礼后兵：SIGTERM 整个进程组，超时再 SIGKILL（基线 1s + 500ms）。
            let _ = kill_process_group(group, Signal::TERM);
            if wait_bounded(
                &mut self.child,
                Duration::from_secs(1),
                Duration::from_millis(20),
            ) {
                return Ok(());
            }
            let _ = kill_process_group(group, Signal::KILL);
            if wait_bounded(
                &mut self.child,
                Duration::from_millis(500),
                Duration::from_millis(10),
            ) {
                return Ok(());
            }
        }
        // 进程组信号无效时退回单进程。
        match self.child.kill() {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(err) => return Err(err.into()),
        }
        let _ = self.child.wait();
        Ok(())
    }
}

impl Drop for StdChild {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

/// 在截止时间内轮询子进程退出；退出（或已回收）返回 `true`。
fn wait_bounded(child: &mut Child, total: Duration, step: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(step);
    }
}

/// 往写端写一行并 flush（驱动实现与测试复用）。
///
/// # Errors
/// 写入失败时返回错误。
pub fn write_line<W: Write>(writer: &mut W, line: &str) -> Result<(), RuntimeError> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// 非阻塞管道在写满时等候可写，整行共用一个截止时间。
fn write_with_deadline(
    stdin: &mut ChildStdin,
    line: &str,
    budget: Duration,
) -> std::io::Result<()> {
    use rustix::{
        event::{PollFd, PollFlags, Timespec, poll},
        fs::{OFlags, fcntl_getfl, fcntl_setfl},
    };
    use std::io::ErrorKind;
    let flags = fcntl_getfl(&*stdin)?;
    if !flags.contains(OFlags::NONBLOCK) {
        fcntl_setfl(&*stdin, flags | OFlags::NONBLOCK)?;
    }
    let deadline = Instant::now() + budget;
    for mut remaining in [line.as_bytes(), b"\n"] {
        while !remaining.is_empty() {
            let wait = deadline
                .checked_duration_since(Instant::now())
                .ok_or(ErrorKind::TimedOut)?;
            match stdin.write(remaining) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => remaining = &remaining[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let time = Timespec::try_from(wait).map_err(|_| ErrorKind::InvalidInput)?;
                    match poll(&mut [PollFd::new(&*stdin, PollFlags::OUT)], Some(&time)) {
                        Ok(0) => return Err(ErrorKind::TimedOut.into()),
                        Ok(_) | Err(rustix::io::Errno::INTR) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}
