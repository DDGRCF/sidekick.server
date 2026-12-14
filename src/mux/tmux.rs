//! tmux 后端（对照基线 `tmux.go`）。
//!
//! 只做参数拼装与输出解析：所有命令都经过注入的 [`MuxRunner`]，因此测试不需要
//! 真正的 tmux 服务器。

use std::sync::Arc;

use crate::frames::{Backend as BackendKind, Key};
use crate::mux::{Backend, MuxError, MuxRunner, RunOutput, ScreenCapture, Session, StartSpec};

/// 默认 socket（空表示 tmux 默认 socket）。
pub const DEFAULT_SOCKET: &str = "";

/// tmux 后端。
#[derive(Clone)]
pub struct Tmux {
    socket: String,
    runner: Arc<dyn MuxRunner>,
    binary: String,
}

impl Tmux {
    /// 用 socket 与命令执行器构造。
    pub fn new(socket: &str, runner: Arc<dyn MuxRunner>) -> Self {
        Self {
            socket: socket.to_owned(),
            runner,
            binary: "tmux".to_owned(),
        }
    }

    /// 覆盖 tmux 可执行文件路径（测试/自定义安装）。
    pub fn with_binary(mut self, binary: &str) -> Self {
        if !binary.trim().is_empty() {
            self.binary = binary.to_owned();
        }
        self
    }

    /// 可执行文件。
    pub fn binary_path(&self) -> &str {
        &self.binary
    }

    /// `-L <socket>` 前缀参数。
    pub fn base_args(&self) -> Vec<String> {
        let mut args = vec![self.binary.clone()];
        if !self.socket.is_empty() {
            args.push("-L".to_owned());
            args.push(self.socket.clone());
        }
        args
    }

    /// 执行一条 tmux 命令（自动加前缀）。
    ///
    /// # Errors
    /// 进程启动失败时返回错误。
    pub fn run(&self, stdin: Option<&[u8]>, command: &[String]) -> Result<RunOutput, MuxError> {
        let mut args = self.base_args();
        args.extend(command.iter().cloned());
        self.runner.run(stdin, &args).map_err(MuxError::Failed)
    }

    /// `attach-session` 参数（PTY 客户端用）。
    pub fn attach_args(&self, id: &str) -> Vec<String> {
        let mut args = self.base_args();
        args.push("attach-session".to_owned());
        args.push("-t".to_owned());
        args.push(exact_target(id));
        args
    }

    /// 确保目标会话开启鼠标（只作用于该会话）。
    pub fn enable_mouse(&self, id: &str) {
        let _ = self.run(
            None,
            &[
                "set-option".to_owned(),
                "-t".to_owned(),
                exact_target(id),
                "mouse".to_owned(),
                "on".to_owned(),
            ],
        );
    }

    /// 查询活动 pane 尺寸与已连接客户端数。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    pub fn pane_info(&self, id: &str) -> Result<(u32, u32, i64), MuxError> {
        let output = self.run(
            None,
            &[
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                exact_target(id),
                "#{pane_width}\t#{pane_height}\t#{session_attached}".to_owned(),
            ],
        )?;
        if !output.success {
            if is_missing_session_err(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux display-message: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(parse_pane_info(&output.stdout))
    }

    /// 调整窗口尺寸。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    pub fn resize_window(&self, id: &str, cols: u32, rows: u32) -> Result<(), MuxError> {
        let output = self.run(
            None,
            &[
                "resize-window".to_owned(),
                "-t".to_owned(),
                exact_target(id),
                "-x".to_owned(),
                cols.to_string(),
                "-y".to_owned(),
                rows.to_string(),
            ],
        )?;
        if !output.success {
            if is_missing_session_err(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux resize-window: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    /// 请求客户端整屏重绘。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    pub fn refresh_client(&self, id: &str) -> Result<(), MuxError> {
        let output = self.run(
            None,
            &[
                "refresh-client".to_owned(),
                "-t".to_owned(),
                exact_target(id),
            ],
        )?;
        if !output.success {
            if is_missing_session_err(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux refresh-client: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    /// 抓取指定 pane。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    pub fn capture_pane(
        &self,
        pane_id: &str,
        lines: i64,
        include_size: bool,
    ) -> Result<ScreenCapture, MuxError> {
        let lines = if lines <= 0 { 2000 } else { lines };
        let output = self.run(
            None,
            &[
                "capture-pane".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                pane_id.to_owned(),
                "-S".to_owned(),
                format!("-{lines}"),
                "-E".to_owned(),
                "-".to_owned(),
                "-e".to_owned(),
            ],
        )?;
        if !output.success {
            if is_missing_session_err(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux capture-pane: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let mut capture = ScreenCapture {
            ansi: output.stdout,
            ..Default::default()
        };
        if !include_size {
            return Ok(capture);
        }
        let meta = self.run(
            None,
            &[
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                pane_id.to_owned(),
                "#{pane_width}\t#{pane_height}\t#{cursor_y}\t#{cursor_x}".to_owned(),
            ],
        )?;
        if meta.success {
            let meta_text = String::from_utf8_lossy(&meta.stdout).trim().to_owned();
            let fields: Vec<&str> = meta_text.split('\t').collect();
            if fields.len() >= 4 {
                capture.cols = fields[0].parse().unwrap_or(0);
                capture.rows = fields[1].parse().unwrap_or(0);
                capture.cursor_row = fields[2].parse().unwrap_or(0);
                capture.cursor_col = fields[3].parse().unwrap_or(0);
            }
        }
        Ok(capture)
    }

    /// 首个 pane id。
    ///
    /// # Errors
    /// 会话不存在或命令失败时返回错误。
    pub fn first_pane_id(&self, id: &str) -> Result<String, MuxError> {
        let output = self.run(
            None,
            &[
                "list-panes".to_owned(),
                "-t".to_owned(),
                exact_target(id),
                "-F".to_owned(),
                "#{pane_id}".to_owned(),
            ],
        )?;
        if !output.success {
            if is_missing_session_err(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux list-panes: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
            .ok_or(MuxError::NotFound)
    }
}

impl Backend for Tmux {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn list(&self) -> Result<Vec<Session>, MuxError> {
        let output = self.run(
            None,
            &[
                "list-sessions".to_owned(),
                "-F".to_owned(),
                "#{session_name}\t#{session_attached}\t#{session_activity}\t#{session_windows}"
                    .to_owned(),
            ],
        )?;
        if !output.success {
            if is_no_server_err(&output.stderr) {
                return Ok(Vec::new());
            }
            return Err(MuxError::Failed(format!(
                "tmux list-sessions: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let panes = self.run(
            None,
            &[
                "list-panes".to_owned(),
                "-a".to_owned(),
                "-F".to_owned(),
                "#{session_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_path}\t#{pane_dead}"
                    .to_owned(),
            ],
        )?;
        Ok(parse_list(
            &output.stdout,
            if panes.success {
                Some(&panes.stdout)
            } else {
                None
            },
        ))
    }

    fn start(&self, spec: &StartSpec) -> Result<Session, MuxError> {
        if spec.sid.is_empty() || spec.cwd.is_empty() || spec.cmd.is_empty() {
            return Err(MuxError::Failed("invalid start spec".to_owned()));
        }
        let mut args: Vec<String> = vec![
            "new-session".to_owned(),
            "-d".to_owned(),
            "-s".to_owned(),
            spec.sid.clone(),
            "-c".to_owned(),
            spec.cwd.clone(),
        ];
        if spec.cols > 0 && spec.rows > 0 {
            args.push("-x".to_owned());
            args.push(spec.cols.to_string());
            args.push("-y".to_owned());
            args.push(spec.rows.to_string());
        }
        let mut env = spec.env.clone();
        env.sort_by(|left, right| left.0.cmp(&right.0));
        let mut unset: Vec<String> = Vec::new();
        for (key, value) in env {
            match value {
                Some(value) => {
                    args.push("-e".to_owned());
                    args.push(format!("{key}={value}"));
                }
                None => {
                    unset.push("-u".to_owned());
                    unset.push(key);
                }
            }
        }
        if !unset.is_empty() {
            args.push("env".to_owned());
            args.extend(unset);
        }
        args.extend(spec.cmd.iter().cloned());

        let output = self.run(None, &args)?;
        if !output.success {
            return Err(MuxError::Failed(format!(
                "tmux new-session: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let target = exact_target(&spec.sid);
        for (option, value) in [
            ("status", "off"),
            ("detach-on-destroy", "on"),
            ("mouse", "on"),
        ] {
            let _ = self.run(
                None,
                &[
                    "set-option".to_owned(),
                    "-t".to_owned(),
                    target.clone(),
                    option.to_owned(),
                    value.to_owned(),
                ],
            );
        }
        for session in self.list()? {
            if session.id == spec.sid {
                return Ok(session);
            }
        }
        let parsed = crate::sid::parse_sid(&spec.sid);
        Ok(Session {
            id: spec.sid.clone(),
            tool: parsed
                .map(|value| value.tool.to_owned())
                .unwrap_or_default(),
            instance_id: parsed
                .and_then(|value| value.instance_id.map(str::to_owned))
                .unwrap_or_default(),
            backend: BackendKind::Tmux,
            ..Default::default()
        })
    }

    fn capture(&self, id: &str, lines: i64) -> Result<ScreenCapture, MuxError> {
        let pane_id = self.first_pane_id(id)?;
        self.capture_pane(&pane_id, lines, true)
    }

    fn input(&self, id: &str, text: &str, submit: bool, mux_focus: bool) -> Result<(), MuxError> {
        let pane_id = self.first_pane_id(id)?;
        if mux_focus {
            let output = self.run(
                None,
                &[
                    "send-keys".to_owned(),
                    "-t".to_owned(),
                    pane_id.clone(),
                    "Escape".to_owned(),
                    "[".to_owned(),
                    "I".to_owned(),
                ],
            )?;
            if !output.success {
                if is_missing_session_err(&output.stderr) {
                    return Err(MuxError::NotFound);
                }
                return Err(MuxError::Failed(format!(
                    "tmux send-keys focus: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !text.is_empty() {
            let buffer_name = format!("sidekick-{}", pane_id.trim_start_matches('%'));
            let loaded = self.run(
                Some(text.as_bytes()),
                &[
                    "load-buffer".to_owned(),
                    "-b".to_owned(),
                    buffer_name.clone(),
                    "-".to_owned(),
                ],
            )?;
            if !loaded.success {
                return Err(MuxError::Failed(format!(
                    "tmux load-buffer: {}",
                    String::from_utf8_lossy(&loaded.stderr).trim()
                )));
            }
            let pasted = self.run(
                None,
                &[
                    "paste-buffer".to_owned(),
                    "-b".to_owned(),
                    buffer_name,
                    "-d".to_owned(),
                    "-r".to_owned(),
                    "-t".to_owned(),
                    pane_id.clone(),
                ],
            )?;
            if !pasted.success {
                if is_missing_session_err(&pasted.stderr) {
                    return Err(MuxError::NotFound);
                }
                return Err(MuxError::Failed(format!(
                    "tmux paste-buffer: {}",
                    String::from_utf8_lossy(&pasted.stderr).trim()
                )));
            }
        }
        if submit {
            if !text.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let submitted = self.run(
                None,
                &[
                    "send-keys".to_owned(),
                    "-t".to_owned(),
                    pane_id,
                    "Enter".to_owned(),
                ],
            )?;
            if !submitted.success {
                if is_missing_session_err(&submitted.stderr) {
                    return Err(MuxError::NotFound);
                }
                return Err(MuxError::Failed(format!(
                    "tmux send-keys submit: {}",
                    String::from_utf8_lossy(&submitted.stderr).trim()
                )));
            }
        }
        Ok(())
    }

    fn keys(&self, id: &str, keys: &[Key]) -> Result<(), MuxError> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut mapped: Vec<String> = Vec::with_capacity(keys.len());
        for key in keys {
            mapped.push(tmux_key_name(*key)?);
        }
        let pane_id = self.first_pane_id(id)?;
        // 导航键 + Enter：先发导航，短暂停顿后单独发 Enter。
        if keys.len() > 1 && keys[keys.len() - 1] == Key::Enter {
            let mut args: Vec<String> =
                vec!["send-keys".to_owned(), "-t".to_owned(), pane_id.clone()];
            args.extend(mapped[..mapped.len() - 1].iter().cloned());
            let sent = self.run(None, &args)?;
            if !sent.success {
                if is_missing_session_err(&sent.stderr) {
                    return Err(MuxError::NotFound);
                }
                return Err(MuxError::Failed(format!(
                    "tmux send-keys: {}",
                    String::from_utf8_lossy(&sent.stderr).trim()
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
            let entered = self.run(
                None,
                &[
                    "send-keys".to_owned(),
                    "-t".to_owned(),
                    pane_id,
                    "Enter".to_owned(),
                ],
            )?;
            if !entered.success {
                if is_missing_session_err(&entered.stderr) {
                    return Err(MuxError::NotFound);
                }
                return Err(MuxError::Failed(format!(
                    "tmux send-keys: {}",
                    String::from_utf8_lossy(&entered.stderr).trim()
                )));
            }
            return Ok(());
        }
        let mut args: Vec<String> = vec!["send-keys".to_owned(), "-t".to_owned(), pane_id];
        args.extend(mapped);
        let sent = self.run(None, &args)?;
        if !sent.success {
            if is_missing_session_err(&sent.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux send-keys: {}",
                String::from_utf8_lossy(&sent.stderr).trim()
            )));
        }
        Ok(())
    }

    fn stop(&self, id: &str) -> Result<(), MuxError> {
        let output = self.run(
            None,
            &["kill-session".to_owned(), "-t".to_owned(), exact_target(id)],
        )?;
        if !output.success {
            if is_missing_session_err(&output.stderr) {
                return Err(MuxError::NotFound);
            }
            return Err(MuxError::Failed(format!(
                "tmux kill-session: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }
}

/// 精确匹配会话（避免前缀误命中）。
pub fn exact_target(id: &str) -> String {
    format!("={id}")
}

/// stderr 是否表示「没有 tmux 服务器」。
pub fn is_no_server_err(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    text.contains("no server running") || text.contains("error connecting to")
}

/// stderr 是否表示「会话不存在」。
pub fn is_missing_session_err(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    text.contains("can't find session")
        || text.contains("no such session")
        || text.contains("session not found")
        || text.contains("no server running")
}

/// 解析 `list-sessions` + `list-panes` 输出。
pub fn parse_list(sessions_out: &[u8], panes_out: Option<&[u8]>) -> Vec<Session> {
    use std::collections::BTreeMap;
    struct PaneInfo {
        id: String,
        pid: i64,
        cwd: String,
        dead: bool,
    }
    let mut panes: BTreeMap<String, PaneInfo> = BTreeMap::new();
    if let Some(raw) = panes_out {
        for line in String::from_utf8_lossy(raw).trim().split('\n') {
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 2 {
                continue;
            }
            let session_name = fields[0];
            if panes.contains_key(session_name) {
                continue;
            }
            panes.insert(
                session_name.to_owned(),
                PaneInfo {
                    id: fields
                        .get(1)
                        .map(|value| value.trim().to_owned())
                        .unwrap_or_default(),
                    pid: fields
                        .get(2)
                        .and_then(|value| value.trim().parse::<i64>().ok())
                        .unwrap_or(0),
                    cwd: fields
                        .get(3)
                        .map(|value| value.trim().to_owned())
                        .unwrap_or_default(),
                    dead: fields.get(4).map(|value| value.trim()) == Some("1"),
                },
            );
        }
    }

    let mut sessions: Vec<Session> = Vec::new();
    for line in String::from_utf8_lossy(sessions_out).trim().split('\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 4 {
            continue;
        }
        let name = fields[0];
        let Some(parsed) = crate::sid::parse_sid(name) else {
            continue;
        };
        let attached: i64 = fields[1].trim().parse().unwrap_or(0);
        let activity: i64 = fields[2].trim().parse().unwrap_or(0);
        let windows: i64 = fields[3].trim().parse().unwrap_or(0);
        let pane = panes.get(name);
        sessions.push(Session {
            id: name.to_owned(),
            tool: parsed.tool.to_owned(),
            cwd: pane.map(|info| info.cwd.clone()).unwrap_or_default(),
            instance_id: parsed.instance_id.map(str::to_owned).unwrap_or_default(),
            attached_locally: attached > 0,
            attached_count: attached,
            last_activity_unix_ms: activity.saturating_mul(1000),
            windows,
            pane_id: pane.map(|info| info.id.clone()).unwrap_or_default(),
            pane_pid: pane.map(|info| info.pid).unwrap_or(0),
            dead: pane.map(|info| info.dead).unwrap_or(false),
            backend: BackendKind::Tmux,
        });
    }
    sessions
}

/// 解析 `display-message` 的 `宽\t高\t客户端数`。
pub fn parse_pane_info(raw: &[u8]) -> (u32, u32, i64) {
    let text = String::from_utf8_lossy(raw).trim().to_owned();
    let fields: Vec<&str> = text.split('\t').collect();
    let cols = fields
        .first()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let rows = fields
        .get(1)
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let attached = fields
        .get(2)
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0);
    (cols, rows, attached)
}

/// 协议按键 → tmux 键名。
///
/// # Errors
/// 不在白名单的按键返回 `MuxError::InvalidKey`。
pub fn tmux_key_name(key: Key) -> Result<String, MuxError> {
    let name = match key {
        Key::Enter => "Enter",
        Key::Escape => "Escape",
        Key::Tab => "Tab",
        Key::ShiftTab => "BTab",
        Key::Backspace => "BSpace",
        Key::Up => "Up",
        Key::Down => "Down",
        Key::Left => "Left",
        Key::Right => "Right",
        Key::CtrlC => "C-c",
        Key::CtrlD => "C-d",
        other => return Err(MuxError::InvalidKey(format!("{other:?}"))),
    };
    Ok(name.to_owned())
}
