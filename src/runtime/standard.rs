//! 标准库子进程实现（对照基线 `runtime.CommandFactory` 的默认实现）。
//!
//! 子进程的 stdin 由 [`StdChild`] 独占写入；stdout 交给调用方决定（通常喂给
//! [`crate::runtime::AgentSession`] 的读线程）；stderr 由后台线程逐行收集，
//! 调用方用 [`StdChild::try_stderr`] 非阻塞取走并写日志。

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;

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
            .envs(env.iter().map(|(key, value)| (key.clone(), value.clone())));
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stderr_rx = stderr.map(|stderr| {
            let (sender, receiver) = std::sync::mpsc::channel::<String>();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end();
                            if !trimmed.is_empty() && sender.send(trimmed.to_owned()).is_err() {
                                break;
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

impl ChildProcess for StdChild {
    fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(RuntimeError::Closed);
        };
        write_line(stdin, line)
    }

    fn kill(&mut self) -> Result<(), RuntimeError> {
        self.stdin = None;
        match self.child.kill() {
            Ok(()) => {}
            // 进程已经退出。
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(err) => return Err(err.into()),
        }
        // 回收僵尸进程。
        let _ = self.child.wait();
        Ok(())
    }
}

impl Drop for StdChild {
    fn drop(&mut self) {
        let _ = self.kill();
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
