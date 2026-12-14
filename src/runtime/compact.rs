//! 上下文压缩与运行时模式相关的纯逻辑（对照基线 `proc.go` 的尾部工具函数）。
//!
//! 压缩状态机本身在 `session.rs`（`SingleSession::{begin_compact, finish_compact}`），
//! 这里放可独立测试的格式化、截断与自动批准判定。

use crate::frames::RuntimeMode;

/// 压缩请求与正在进行的压缩/回合冲突时的提示文案（基线 `ErrCompactBusy`）。
pub const COMPACT_BUSY_DETAIL: &str = "当前会话正在压缩或执行任务，请等待完成后再试";

/// 压缩开始时展示的标题。
pub const COMPACT_STARTED_TITLE: &str = "正在压缩上下文…";
/// 压缩完成时的标题。
pub const COMPACT_COMPLETED_TITLE: &str = "上下文已压缩";
/// 压缩失败时的标题。
pub const COMPACT_FAILED_TITLE: &str = "上下文压缩失败";

/// 人类可读的 token 数（`1.2k` / `3M`）。
pub fn format_compact_token_count(count: u64) -> String {
    if count >= 1_000_000 {
        let tenths = (count * 10) / 1_000_000;
        return if tenths.is_multiple_of(10) {
            format!("{}M", tenths / 10)
        } else {
            format!("{:.1}M", tenths as f64 / 10.0)
        };
    }
    if count >= 1_000 {
        let tenths = (count * 10) / 1_000;
        return if tenths.is_multiple_of(10) {
            format!("{}k", tenths / 10)
        } else {
            format!("{:.1}k", tenths as f64 / 10.0)
        };
    }
    count.to_string()
}

/// 按字符（而不是字节）截断，超长时以省略号结尾。
pub fn truncate_runes(text: &str, max_runes: usize) -> String {
    let trimmed = text.trim();
    if max_runes == 0 || trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let runes: Vec<char> = trimmed.chars().collect();
    if runes.len() <= max_runes {
        return trimmed.to_owned();
    }
    if max_runes <= 1 {
        return "…".to_owned();
    }
    let head: String = runes[..max_runes - 1].iter().collect();
    format!("{}…", head.trim())
}

/// 只读工具：任何模式下都自动批准。
const READ_ONLY_TOOLS: [&str; 10] = [
    "read",
    "read_file",
    "grep",
    "grep_search",
    "find",
    "find_by_name",
    "glob",
    "ls",
    "list_dir",
    "tool_search",
];

/// 写类工具：只有自动/自动接受编辑模式才跳过确认。
const WRITE_TOOLS: [&str; 8] = [
    "edit",
    "edit_file",
    "write",
    "write_to_file",
    "write_file",
    "patch",
    "apply_patch",
    "multiedit",
];

/// 该模式下是否无需人工确认即可执行工具。
///
/// 基线只对固定清单放行：全权模式放行一切；只读工具在任何模式都放行；
/// 写类工具仅在自动/自动接受编辑模式放行。
pub fn should_auto_approve_for_mode(mode: RuntimeMode, tool_name: &str) -> bool {
    if mode == RuntimeMode::FullAccess {
        return true;
    }
    let normalized = tool_name.trim().to_lowercase();
    if READ_ONLY_TOOLS.contains(&normalized.as_str()) {
        return true;
    }
    if WRITE_TOOLS.contains(&normalized.as_str()) {
        return mode == RuntimeMode::AutoAcceptEdits || mode == RuntimeMode::Auto;
    }
    false
}

/// 压缩完成后的事件描述（`before → after` 或「已按要求压缩」）。
pub fn compact_completed_detail(
    before_tokens: u64,
    after_tokens: u64,
    instructions: &str,
) -> String {
    if before_tokens > 0 && after_tokens > 0 && after_tokens != before_tokens {
        return format!(
            "{} → {}",
            format_compact_token_count(before_tokens),
            format_compact_token_count(after_tokens)
        );
    }
    if !instructions.trim().is_empty() {
        return format!("已按要求压缩（{}）", truncate_runes(instructions, 48));
    }
    String::new()
}

/// 开始压缩时的失败原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactError {
    /// 会话已关闭。
    Closed,
    /// 已有压缩或回合在跑。
    Busy,
}

impl std::fmt::Display for CompactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(f, "会话已关闭，无法压缩上下文"),
            Self::Busy => write!(f, "{COMPACT_BUSY_DETAIL}"),
        }
    }
}

impl std::error::Error for CompactError {}
