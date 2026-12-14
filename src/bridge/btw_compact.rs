//! 旁白查询与会话压缩的桥接校验（对照基线 `btw_compact.go` 的纯逻辑部分）。
//!
//! 真正的执行在 `runtime::btw` 与会话压缩状态机里；这里只负责参数校验、
//! 错误到协议错误码的映射、以及 mux 会话的 `/compact` 命令拼装。

use crate::bridge::workspace_browse::BrowseError;
use crate::frames::ErrorCode;

/// 旁白问题上限（32 KiB）。
pub const MAX_BTW_QUESTION_BYTES: usize = 32 * 1024;
/// 压缩指令上限（4 KiB）。
pub const MAX_COMPACT_INSTRUCTIONS_BYTES: usize = 4 * 1024;
/// 旁白兜底捕获的行数。
pub const BTW_FALLBACK_SCREEN_LINES: usize = 80;
/// 旁白兜底上下文最多保留的行数。
pub const BTW_FALLBACK_MAX_KEEP_LINES: usize = 40;

/// 校验后的旁白问题。
///
/// # Errors
/// 空问题返回用法提示（INVALID_ARGUMENT），超限返回长度错误。
pub fn validate_btw_question(question: &str) -> Result<String, BrowseError> {
    let trimmed = question.trim();
    if trimmed.is_empty() {
        return Err(BrowseError {
            code: ErrorCode::InvalidArgument,
            message: "用法：/btw <问题>".to_owned(),
        });
    }
    if trimmed.len() > MAX_BTW_QUESTION_BYTES {
        return Err(BrowseError {
            code: ErrorCode::InvalidArgument,
            message: "旁白问题长度超过限制".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

/// 校验压缩指令（可空）。
///
/// # Errors
/// 超过 4 KiB 时返回 INVALID_ARGUMENT。
pub fn validate_compact_instructions(instructions: &str) -> Result<String, BrowseError> {
    let trimmed = instructions.trim();
    if trimmed.len() > MAX_COMPACT_INSTRUCTIONS_BYTES {
        return Err(BrowseError {
            code: ErrorCode::InvalidArgument,
            message: "compact instructions exceed limit".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

/// mux 会话的压缩命令（基线 `cmd := "/compact"; if instructions != "" { cmd += " " + instructions }`）。
pub fn compact_slash_command(instructions: &str) -> String {
    let trimmed = instructions.trim();
    if trimmed.is_empty() {
        "/compact".to_owned()
    } else {
        format!("/compact {trimmed}")
    }
}

/// 旁白执行失败时的协议错误码（按基线文案判定）。
pub fn btw_error_code(message: &str) -> ErrorCode {
    if message.contains("暂不支持") {
        ErrorCode::Unsupported
    } else if message.contains("用法：") {
        ErrorCode::InvalidArgument
    } else {
        ErrorCode::Internal
    }
}

/// 压缩冲突时的提示（会话正在跑任务）。
pub const COMPACT_BUSY_MESSAGE: &str = "当前会话正在执行任务，请等待完成后再压缩上下文";
/// 压缩开始的响应状态。
pub const COMPACT_STARTED_STATUS: &str = "正在压缩上下文…";
/// 已转发给终端会话的响应状态。
pub const COMPACT_FORWARDED_STATUS: &str = "已向终端会话发送 /compact";

/// 校验旁白请求的会话/工具线索是否足够定位 Agent。
///
/// 基线在无法识别工具时返回「无法识别当前会话所属 Agent 工具」。
///
/// # Errors
/// 工具名归一化后为空时返回 INVALID_ARGUMENT。
pub fn require_canonical_tool(tool: &str) -> Result<String, BrowseError> {
    let canonical = crate::runtime::local_thinking::canonical_tool(tool);
    if canonical.is_empty() {
        return Err(BrowseError {
            code: ErrorCode::InvalidArgument,
            message: "无法识别当前会话所属 Agent 工具".to_owned(),
        });
    }
    Ok(canonical)
}
