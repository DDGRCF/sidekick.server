//! `/btw` 旁路查询（对照基线 `btw.go`）。
//!
//! 旁白问题不能污染主会话：这里只构造一个有界提示词，然后启动一次性 CLI 进程
//! （`--no-session` / `--ephemeral` 等），把答案交回调用方决定怎么落到消息里。
//! 提示词里会剔掉历史 `/btw` 提问与旁白回答，保证侧线程彼此隔离。

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::frames::{Message, Part, Role};

/// 上下文硬上限（字节）。
pub const MAX_CONTEXT_BYTES: usize = 40_000;
/// 侧线程历史最多保留条数。
pub const MAX_HISTORY_TURNS: usize = 10;
/// 侧线程历史硬上限（字节）。
pub const MAX_HISTORY_BYTES: usize = 12_000;
/// 引用片段硬上限（字节）。
pub const MAX_QUOTE_BYTES: usize = 4_000;
/// 单次旁白查询超时。
pub const TIMEOUT: Duration = Duration::from_secs(90);

/// 侧线程里的一轮对话。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtwTurn {
    /// `user` 或 `assistant`。
    pub role: String,
    /// 文本正文。
    pub text: String,
}

/// 一次旁白查询的输入。
#[derive(Clone, Debug, Default)]
pub struct BtwInput {
    /// 归一化后的工具名（`canonical_tool` 的结果）。
    pub tool: String,
    /// 当前模型 id（空表示用 CLI 默认）。
    pub model: String,
    /// 会话工作目录。
    pub cwd: std::path::PathBuf,
    /// 主会话的近期消息（用于构造上下文）。
    pub messages: Vec<Message>,
    /// 没有消息时使用的兜底上下文（终端转录）。
    pub fallback_context: String,
    /// 旁白问题。
    pub question: String,
    /// 引用片段的作者。
    pub quote_author: String,
    /// 引用片段。
    pub quote_excerpt: String,
    /// 侧线程历史。
    pub history: Vec<BtwTurn>,
}

/// 识别 `/btw` 命令；返回问题正文（`/btw` 单独出现时为空串）。
pub fn is_btw_command(trimmed: &str) -> Option<String> {
    if trimmed == "/btw" {
        return Some(String::new());
    }
    trimmed
        .strip_prefix("/btw ")
        .map(|rest| rest.trim().to_owned())
}

/// 从尾部截断到 `max_bytes`，不切断 UTF-8 字符。
pub fn tail_utf8_safe(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// 从头部截断到 `max_bytes`，追加省略号；不切断 UTF-8 字符。
pub fn head_utf8_safe(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text[..end].trim())
}

/// 把近期消息序列化成有界纯文本转录。
///
/// 只保留 user/assistant 的文本与工具调用；历史 `/btw` 提问与旁白回答被跳过。
pub fn build_btw_prompt_transcript(messages: &[Message]) -> String {
    let mut sections: Vec<String> = Vec::new();
    for message in messages {
        if message.role != Role::User && message.role != Role::Assistant {
            continue;
        }
        let mut lines: Vec<String> = Vec::new();
        for part in &message.parts {
            match part {
                Part::Text(text) => {
                    let trimmed = text.text.trim();
                    if trimmed.is_empty() || is_aside_text(trimmed) {
                        continue;
                    }
                    lines.push(trimmed.to_owned());
                }
                Part::ToolCall(call) => {
                    let name = call.name.trim();
                    if !name.is_empty() {
                        let mut input = call.input_json.trim().to_owned();
                        if input.len() > 300 {
                            input = head_utf8_safe(&input, 300);
                        }
                        lines.push(format!("Tool call: {name}({input})"));
                    }
                }
                _ => {}
            }
        }
        if lines.is_empty() {
            continue;
        }
        let label = if message.role == Role::Assistant {
            "Assistant"
        } else {
            "User"
        };
        sections.push(format!("{label}: {}", lines.join("\n")));
    }
    let joined = sections.join("\n\n");
    if joined.len() <= MAX_CONTEXT_BYTES {
        return joined;
    }
    format!(
        "[Earlier context omitted; showing the last {MAX_CONTEXT_BYTES} bytes.]\n{}",
        tail_utf8_safe(&joined, MAX_CONTEXT_BYTES)
    )
}

fn is_aside_text(text: &str) -> bool {
    text.starts_with("/btw")
        || text.starts_with("> **[旁白 /btw]**")
        || text.starts_with("**[旁白 /btw]**")
        || text.starts_with("[旁白 /btw]")
}

/// 格式化侧线程历史：最多 `MAX_HISTORY_TURNS` 轮、`MAX_HISTORY_BYTES` 字节。
pub fn format_btw_history(turns: &[BtwTurn]) -> String {
    let mut cleaned: Vec<String> = Vec::new();
    for turn in turns {
        let text = turn.text.trim();
        if text.is_empty() {
            continue;
        }
        let label = if turn.role.trim().eq_ignore_ascii_case("assistant") {
            "Assistant"
        } else {
            "User"
        };
        cleaned.push(format!("{label}: {text}"));
    }
    if cleaned.is_empty() {
        return String::new();
    }
    if cleaned.len() > MAX_HISTORY_TURNS {
        cleaned = cleaned.split_off(cleaned.len() - MAX_HISTORY_TURNS);
    }
    let joined = cleaned.join("\n\n");
    if joined.len() <= MAX_HISTORY_BYTES {
        return joined;
    }
    format!(
        "[Earlier side turns omitted.]\n{}",
        tail_utf8_safe(&joined, MAX_HISTORY_BYTES)
    )
}

/// 构造旁白提示词。
pub fn build_btw_prompt(input: &BtwInput) -> String {
    let mut prompt = String::from(
        "You are answering an out-of-band /btw side question about the ongoing coding session. \
Do not invoke tools or modify files. Answer concisely and directly in the user's language.\n\n",
    );

    let mut context = build_btw_prompt_transcript(&input.messages);
    if context.is_empty() {
        let fallback = input.fallback_context.trim();
        if !fallback.is_empty() {
            context = if fallback.len() > MAX_CONTEXT_BYTES {
                format!(
                    "[Earlier terminal context omitted; showing the last {MAX_CONTEXT_BYTES} bytes.]\n{}",
                    tail_utf8_safe(fallback, MAX_CONTEXT_BYTES)
                )
            } else {
                fallback.to_owned()
            };
        }
    }
    if !context.is_empty() {
        prompt.push_str("Session context:\n");
        prompt.push_str(&context);
        prompt.push_str("\n\n");
    }

    let excerpt = input.quote_excerpt.trim();
    if !excerpt.is_empty() {
        let excerpt = if excerpt.len() > MAX_QUOTE_BYTES {
            head_utf8_safe(excerpt, MAX_QUOTE_BYTES)
        } else {
            excerpt.to_owned()
        };
        let author = input.quote_author.trim();
        if author.is_empty() {
            prompt.push_str(&format!("Quoted excerpt:\n{excerpt}\n\n"));
        } else {
            prompt.push_str(&format!("Quoted excerpt (from {author}):\n{excerpt}\n\n"));
        }
    }

    let history = format_btw_history(&input.history);
    if !history.is_empty() {
        prompt.push_str("Previous side-thread turns:\n");
        prompt.push_str(&history);
        prompt.push_str("\n\n");
    }

    prompt.push_str("Side question:\n");
    prompt.push_str(input.question.trim());
    prompt
}

/// 一次性 CLI 调用方式：二进制、参数、提示词是否走 argv。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtwCommandSpec {
    /// 二进制名（后续会被 `resolve_tool_binary` 解析成绝对路径）。
    pub binary: String,
    /// 参数。
    pub args: Vec<String>,
    /// `true` 表示提示词追加到参数末尾，`false` 表示走 stdin。
    pub positional: bool,
}

/// 每个工具的一次性旁白调用方式；`None` 表示该工具不支持。
pub fn btw_command_spec(tool: &str, model: &str) -> Option<BtwCommandSpec> {
    let model = model.trim();
    let with_model = |args: &mut Vec<String>, flag: &str| {
        if !model.is_empty() {
            args.push(flag.to_owned());
            args.push(model.to_owned());
        }
    };
    let (binary, args, positional) = match tool {
        "pi" => (
            "pi",
            vec![
                "-p",
                "--no-session",
                "--no-tools",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-mcp",
            ],
            true,
        ),
        "claude" => (
            "claude",
            vec![
                "-p",
                "--no-session-persistence",
                "--tools",
                "",
                "--output-format",
                "text",
            ],
            false,
        ),
        "codex" => (
            "codex",
            vec![
                "exec",
                "--ephemeral",
                "--skip-git-repo-check",
                "-s",
                "read-only",
            ],
            false,
        ),
        "antigravity" => (
            "agy",
            vec![
                "--print",
                "--disable-slash-commands",
                "--output-format",
                "text",
            ],
            false,
        ),
        "omp" => ("omp", vec!["-p", "--no-session", "--no-tools"], false),
        "grok" => (
            "grok",
            vec![
                "-p",
                "--output-format",
                "plain",
                "--tools",
                "",
                "--no-memory",
                "--no-subagents",
            ],
            false,
        ),
        // 没有 --no-session，用历史解析器会过滤掉的标题标记这次性会话。
        "opencode" => ("opencode", vec!["run", "--title", "sidekick btw"], true),
        "devin" => (
            "devin",
            vec![
                "-p",
                "--respect-workspace-trust",
                "false",
                "--permission-mode",
                "auto",
            ],
            true,
        ),
        _ => return None,
    };
    let flag = match tool {
        "codex" => "-m",
        _ => "--model",
    };
    let mut args: Vec<String> = args.into_iter().map(str::to_owned).collect();
    with_model(&mut args, flag);
    if positional {
        args.push("--".to_owned());
    }
    // codex 用 `-` 从 stdin 读提示词。
    if tool == "codex" {
        args.push("-".to_owned());
    }
    Some(BtwCommandSpec {
        binary: binary.to_owned(),
        args,
        positional,
    })
}

/// 旁白查询失败原因（直接作为用户可见文案）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BtwError {
    /// 问题为空。
    EmptyQuestion,
    /// 该运行时不支持一次性旁白查询。
    Unsupported(String),
    /// 启动失败。
    Spawn(String),
    /// 已取消。
    Cancelled,
    /// 超时。
    TimedOut,
    /// 进程失败，附带被截断的 stderr。
    Failed(String),
}

impl std::fmt::Display for BtwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyQuestion => write!(f, "用法：/btw <问题>"),
            Self::Unsupported(tool) => {
                write!(f, "当前 {tool} 运行时暂不支持旁白单轮查询")
            }
            Self::Spawn(reason) => write!(f, "启动失败：{reason}"),
            Self::Cancelled => write!(f, "旁白查询已取消"),
            Self::TimedOut => write!(f, "旁白查询超时（90s）"),
            Self::Failed(detail) => write!(f, "查询失败：{detail}"),
        }
    }
}

impl std::error::Error for BtwError {}

/// 进程启动结果（供测试注入）。
#[derive(Clone, Debug, Default)]
pub struct BtwRunOutput {
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
    /// 退出码（`None` 视为失败）。
    pub exit_code: Option<i32>,
}

/// 真正启动进程的抽象，测试可替换。
pub trait BtwRunner {
    /// 执行一次旁白调用。
    ///
    /// # Errors
    /// 启动失败时返回错误描述。
    fn run(
        &self,
        spec: &BtwCommandSpec,
        cwd: &std::path::Path,
        prompt: &str,
        timeout: Duration,
    ) -> Result<BtwRunOutput, String>;

    /// 解析工具有效二进制路径；返回 `None` 表示用 `spec.binary`。
    fn resolve_binary(&self, _tool: &str) -> Option<String> {
        None
    }
}

/// 默认实现：按 `spec` 直接 spawn，带超时。
#[derive(Debug, Default)]
pub struct ProcessRunner {
    /// 允许覆盖二进制路径（测试与自定义安装）。
    pub binaries: BTreeMap<String, String>,
}

impl BtwRunner for ProcessRunner {
    fn run(
        &self,
        spec: &BtwCommandSpec,
        cwd: &std::path::Path,
        prompt: &str,
        timeout: Duration,
    ) -> Result<BtwRunOutput, String> {
        let program = self.binaries.get(&spec.binary).cloned().unwrap_or_else(|| {
            match spec.binary.as_str() {
                "grok" => super::grok::program(),
                _ => spec.binary.clone(),
            }
        });
        let mut args = spec.args.clone();
        if spec.positional {
            args.push(prompt.to_owned());
        }
        let mut command = Command::new(&program);
        command
            .args(&args)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !spec.positional {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("{program}: {error}"))?;
        if !spec.positional
            && let Some(mut stdin) = child.stdin.take()
        {
            // 提示词较小（≤64 KiB），写失败说明子进程已退出，交给等待阶段报错。
            let _ = stdin.write_all(prompt.as_bytes());
        }
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let output = child
                        .wait_with_output()
                        .map_err(|error| format!("{program}: {error}"))?;
                    return Ok(BtwRunOutput {
                        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                        exit_code: status.code(),
                    });
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("timeout".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(format!("{program}: {error}")),
            }
        }
    }

    fn resolve_binary(&self, tool: &str) -> Option<String> {
        self.binaries.get(tool).cloned()
    }
}

/// 执行一次旁白查询；成功返回答案文本（空白时返回固定占位）。
///
/// # Errors
/// 空问题、不支持的工具、启动失败、超时或非零退出都返回 `BtwError`。
pub fn execute_btw<R: BtwRunner>(runner: &R, input: &BtwInput) -> Result<String, BtwError> {
    let question = input.question.trim();
    if question.is_empty() {
        return Err(BtwError::EmptyQuestion);
    }
    let spec = btw_command_spec(&input.tool, &input.model)
        .ok_or_else(|| BtwError::Unsupported(input.tool.clone()))?;
    let prompt = build_btw_prompt(input);
    let result = runner
        .run(&spec, &input.cwd, &prompt, TIMEOUT)
        .map_err(|reason| {
            if reason == "timeout" {
                BtwError::TimedOut
            } else {
                BtwError::Spawn(reason)
            }
        })?;
    if result.exit_code.unwrap_or(1) != 0 {
        let detail = result.stderr.trim();
        let detail = if detail.is_empty() {
            format!("退出码 {:?}", result.exit_code)
        } else if detail.len() > 400 {
            head_utf8_safe(detail, 400)
        } else {
            detail.to_owned()
        };
        return Err(BtwError::Failed(detail));
    }
    let answer = result.stdout.trim();
    if answer.is_empty() {
        return Ok("（无回答内容）".to_owned());
    }
    Ok(answer.to_owned())
}

/// 把旁白结果渲染成落到消息里的文本。
pub fn format_btw_reply(question: &str, outcome: &Result<String, BtwError>) -> String {
    match outcome {
        Ok(answer) => format!("> **[旁白 /btw]** {}\n\n{}", question.trim(), answer.trim()),
        Err(error) => format!("[旁白 /btw] {error}"),
    }
}
