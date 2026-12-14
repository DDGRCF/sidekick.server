//! zellij 后端（对照基线 `zellij.go`）。
//!
//! zellij 不暴露 pane 寻址，因此输入总是落到「当前焦点 pane」；远程创建在 v1
//! 不支持（见 `remote-sync-server.md` §3.3）。所有命令走注入的 [`MuxRunner`]。

use std::sync::Arc;

use crate::frames::{Backend as BackendKind, Key};
use crate::mux::{Backend, MuxError, MuxRunner, RunOutput, ScreenCapture, Session, StartSpec};

/// 默认可执行文件。
pub const DEFAULT_BINARY: &str = "zellij";
/// 提交回车前等待合并输入的间隔。
pub const SUBMIT_DELAY_MS: u64 = 50;
/// 按键之间间隔。
pub const KEY_DELAY_MS: u64 = 30;

/// zellij 后端。
#[derive(Clone)]
pub struct Zellij {
    /// 可执行文件。
    pub binary: String,
    runner: Arc<dyn MuxRunner>,
}

impl Zellij {
    /// 用命令执行器构造。
    pub fn new(runner: Arc<dyn MuxRunner>) -> Self {
        Self {
            binary: DEFAULT_BINARY.to_owned(),
            runner,
        }
    }

    /// 可执行文件。
    pub fn bin(&self) -> &str {
        if self.binary.trim().is_empty() {
            DEFAULT_BINARY
        } else {
            &self.binary
        }
    }

    /// 执行一条 zellij 命令。
    ///
    /// # Errors
    /// 进程启动失败时返回错误。
    pub fn run(&self, command: &[String]) -> Result<RunOutput, MuxError> {
        let mut args = vec![self.bin().to_owned()];
        args.extend(command.iter().cloned());
        self.runner.run(None, &args).map_err(MuxError::Failed)
    }

    fn write_bytes(&self, id: &str, bytes: &[u8]) -> Result<(), MuxError> {
        let mut args: Vec<String> = vec![
            "-s".to_owned(),
            id.to_owned(),
            "action".to_owned(),
            "write".to_owned(),
        ];
        args.extend(bytes.iter().map(u8::to_string));
        let output = self.run(&args)?;
        if !output.success {
            if is_zellij_missing_session(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "zellij write: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        // zellij 对未知会话只写 stderr 但退出码为 0。
        if is_zellij_missing_session(&output.stderr) {
            return Err(MuxError::NotFound);
        }
        Ok(())
    }
}

impl Backend for Zellij {
    fn name(&self) -> &'static str {
        "zellij"
    }

    fn list(&self) -> Result<Vec<Session>, MuxError> {
        let mut output = self.run(&["list-sessions".to_owned(), "-ns".to_owned()])?;
        if !output.success {
            let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
            if stderr.contains("no active zellij") || stderr.contains("exited") {
                return Ok(Vec::new());
            }
            // `-ns` 不支持时回落到普通 `list-sessions`。
            output = self.run(&["list-sessions".to_owned()])?;
            if !output.success {
                return Ok(Vec::new());
            }
        }
        Ok(parse_list(&output.stdout))
    }

    fn start(&self, _spec: &StartSpec) -> Result<Session, MuxError> {
        Err(MuxError::Unsupported)
    }

    fn capture(&self, id: &str, _lines: i64) -> Result<ScreenCapture, MuxError> {
        let output = self.run(&[
            "-s".to_owned(),
            id.to_owned(),
            "action".to_owned(),
            "dump-screen".to_owned(),
            "-f".to_owned(),
        ])?;
        if !output.success {
            if is_zellij_missing_session(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "zellij dump-screen: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(ScreenCapture {
            ansi: output.stdout,
            ..Default::default()
        })
    }

    fn input(&self, id: &str, text: &str, submit: bool, _mux_focus: bool) -> Result<(), MuxError> {
        if !text.is_empty() {
            let output = self.run(&[
                "-s".to_owned(),
                id.to_owned(),
                "action".to_owned(),
                "write-chars".to_owned(),
                text.to_owned(),
            ])?;
            if !output.success {
                if is_zellij_missing_session(&output.stderr) {
                    return Err(MuxError::NotFound);
                }
                return Err(MuxError::Failed(format!(
                    "zellij write-chars: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            if is_zellij_missing_session(&output.stderr) {
                return Err(MuxError::NotFound);
            }
        }
        if submit {
            if !text.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(SUBMIT_DELAY_MS));
            }
            self.write_bytes(id, &[13])?;
        }
        Ok(())
    }

    fn keys(&self, id: &str, keys: &[Key]) -> Result<(), MuxError> {
        for (index, key) in keys.iter().enumerate() {
            let bytes = zellij_key_bytes(*key)?;
            if index > 0 {
                std::thread::sleep(std::time::Duration::from_millis(KEY_DELAY_MS));
            }
            self.write_bytes(id, bytes)?;
        }
        Ok(())
    }

    fn stop(&self, id: &str) -> Result<(), MuxError> {
        let output = self.run(&["kill-session".to_owned(), id.to_owned()])?;
        if !output.success {
            let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
            if stderr.contains("not found") || stderr.contains("no session") {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "zellij kill-session: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }
}

/// 去掉 ANSI CSI 转义。
pub fn strip_ansi(text: &str) -> String {
    static RE: std::sync::LazyLock<Option<regex::Regex>> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").ok());
    match RE.as_ref() {
        Some(regex) => regex.replace_all(text, "").into_owned(),
        None => text.to_owned(),
    }
}

/// 解析 `list-sessions`（兼容 `-ns` 与普通格式）。
pub fn parse_list(raw: &[u8]) -> Vec<Session> {
    let mut sessions: Vec<Session> = Vec::new();
    for raw_line in String::from_utf8_lossy(raw).split('\n') {
        let line = strip_ansi(raw_line).trim().to_owned();
        if line.is_empty() || line.contains("(EXITED") {
            continue;
        }
        // `-ns` 只打印名字；普通格式是 `<name> [Created ...]`。
        let name = match line.find(" [Created ") {
            Some(index) if index > 0 => line[..index].trim().to_owned(),
            _ => line.clone(),
        };
        let Some(parsed) = crate::sid::parse_sid(&name) else {
            continue;
        };
        let tool = parsed.tool.to_owned();
        let instance_id = parsed.instance_id.map(str::to_owned).unwrap_or_default();
        sessions.push(Session {
            id: name,
            tool,
            instance_id,
            backend: BackendKind::Zellij,
            ..Default::default()
        });
    }
    sessions
}

/// stderr 是否表示会话不存在。
pub fn is_zellij_missing_session(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    text.contains("not found") || text.contains("no session") || text.contains("no active session")
}

/// 协议按键 → 终端字节序列。
///
/// # Errors
/// 不在白名单的按键返回 `MuxError::InvalidKey`。
pub fn zellij_key_bytes(key: Key) -> Result<&'static [u8], MuxError> {
    let bytes: &'static [u8] = match key {
        Key::Enter => &[13],
        Key::Escape => &[27],
        Key::Tab => &[9],
        Key::ShiftTab => &[27, 91, 90],
        Key::Backspace => &[127],
        Key::Up => &[27, 91, 65],
        Key::Down => &[27, 91, 66],
        Key::Right => &[27, 91, 67],
        Key::Left => &[27, 91, 68],
        Key::CtrlC => &[3],
        Key::CtrlD => &[4],
        other => return Err(MuxError::InvalidKey(format!("{other:?}"))),
    };
    Ok(bytes)
}
