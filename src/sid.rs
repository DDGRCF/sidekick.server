//! 会话身份（SID）的路径规整与解析（P1.1）。
//!
//! 本模块只做词法处理：展开 `~`、把相对路径补全为绝对路径并清除
//! `.` 与 `..` 组件。不访问文件系统，不解析符号链接，也不要求路径真实存在。
//! 路径规整结果不能替代后续的文件授权检查。由工作目录生成哈希属于
//! P1.2，本模块不提供该能力。
//!
//! 注入参数使测试能使用样本内的虚拟 home 与当前目录，不依赖执行机器。

use std::error::Error;
use std::fmt;

/// 路径规整失败的类别。
///
/// 错误不保留底层来源，调用方只需区分空值与注入参数缺失即可在接口
/// 边界转换为协议错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NormalizeCwdError {
    /// 输入 cwd 为空字符串。
    EmptyCwd,
    /// 输入使用 `~` 展开，但注入的 home 为空字符串。
    EmptyHome,
    /// 输入是相对路径，但注入的当前目录为空字符串。
    EmptyCurrentDir,
    /// 输入是相对路径，而注入的当前目录本身不是绝对路径。
    RelativeCurrentDir,
}

impl fmt::Display for NormalizeCwdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::EmptyCwd => "empty cwd",
            Self::EmptyHome => "empty home",
            Self::EmptyCurrentDir => "empty current dir",
            Self::RelativeCurrentDir => "relative current dir",
        };
        f.write_str(message)
    }
}

impl Error for NormalizeCwdError {}

/// 解析成功后的 SID 组成部分，字段借用自输入字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParsedSid<'a> {
    /// 工具名，不为空且不含空格（空格为分隔符）。
    pub tool: &'a str,
    /// 小写十六进制哈希片段，工具名长度为 16 或至少 81 字节时为空。
    pub hash: &'a str,
    /// 可选的 8 位小写十六进制实例号，两段式 SID 时为 None。
    pub instance_id: Option<&'a str>,
}

/// 按 Go 基线的词法规则规整工作目录。
///
/// 输入为 UTF-8 字符串路径，路径分隔符固定为 `/`（Unix）。`home` 只在
/// 输入为 `~` 或以 `~/` 开头时使用；`current_dir`（样本中的 Neovim
/// 当前目录）只在展开后的路径仍为相对路径时使用，且此时必须是绝对
/// 路径。返回值总是以 `/` 开头的已清理绝对路径：重复斜线、`.` 组件与
/// 尾斜线被清除，`..` 按词法逐级向上清除，根目录保持为 `/`。空格与
/// Unicode 字符逐字保留。本函数不访问文件系统、不解析符号链接，
/// 也不裁剪空格。
///
/// # Errors
///
/// 空 cwd、需要展开 `~` 但 home 为空、需要补全相对路径但当前目录为空，
/// 或当前目录本身为相对路径时，返回对应的
/// [`NormalizeCwdError`]。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::sid::normalize_cwd;
///
/// assert_eq!(
///     normalize_cwd("~/Scripts/./demo/../demo/", "/home/r", "/unused"),
///     Ok("/home/r/Scripts/demo".to_owned())
/// );
/// assert_eq!(
///     normalize_cwd("app", "/unused", "/home/r/project"),
///     Ok("/home/r/project/app".to_owned())
/// );
/// ```
pub fn normalize_cwd(
    cwd: &str,
    home: &str,
    current_dir: &str,
) -> Result<String, NormalizeCwdError> {
    if cwd.is_empty() {
        return Err(NormalizeCwdError::EmptyCwd);
    }
    let (prefix, tail) = if cwd == "~" || cwd.starts_with("~/") {
        if home.is_empty() {
            return Err(NormalizeCwdError::EmptyHome);
        }
        (home, &cwd[1..])
    } else {
        (cwd, "")
    };
    let base = if prefix.starts_with('/') {
        ""
    } else if current_dir.is_empty() {
        return Err(NormalizeCwdError::EmptyCurrentDir);
    } else if !current_dir.starts_with('/') {
        return Err(NormalizeCwdError::RelativeCurrentDir);
    } else {
        current_dir
    };

    // 空缓冲区代表根目录。每个普通组件连同前导斜线写入，回退时一起删除。
    let mut out = String::with_capacity(base.len() + prefix.len() + tail.len() + 1);
    for part in [base, prefix, tail].into_iter().flat_map(|s| s.split('/')) {
        match part {
            "" | "." => {}
            ".." => out.truncate(out.rfind('/').unwrap_or(0)),
            _ => {
                out.push('/');
                out.push_str(part);
            }
        }
    }
    if out.is_empty() {
        out.push('/');
    }
    Ok(out)
}

/// 解析 SID 名称 `<tool> <hash>[ <instance_id>]`。
///
/// 按单个空格拆分，段数必须为 2 或 3，工具名不能为空。哈希必须全为
/// 小写十六进制字符，长度由工具名的 UTF-8 字节长度决定：小于 16 时
/// 为 `16 - 字节长度`，等于 16 时为 0，大于 16 时为
/// `81 - 字节长度` 并截断为不低于 0（与 Go 基线的
/// `64 + 1 + (16 - len)` 等价）。可选实例号必须恰为 8 位小写
/// 十六进制字符。本函数只借用输入切片，不分配内存。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::sid::parse_sid;
///
/// let parsed = parse_sid("codex 59bb842411d a947bb91");
/// assert_eq!(parsed.map(|p| (p.tool, p.hash, p.instance_id)), Some(("codex", "59bb842411d", Some("a947bb91"))));
/// assert_eq!(parse_sid("codex 59BB842411D"), None);
/// ```
pub fn parse_sid(name: &str) -> Option<ParsedSid<'_>> {
    let mut parts = name.split(' ');
    let tool = parts.next()?;
    let hash = parts.next()?;
    let instance_id = parts.next();
    if parts.next().is_some() || tool.is_empty() {
        return None;
    }
    if hash.len() != hash_len(tool.len()) || !is_lower_hex(hash) {
        return None;
    }
    if instance_id.is_some_and(|id| id.len() != 8 || !is_lower_hex(id)) {
        return None;
    }
    Some(ParsedSid {
        tool,
        hash,
        instance_id,
    })
}

/// Lua 的结束下标为负时从 64 字节的十六进制摘要末尾倒数。
fn hash_len(tool_bytes: usize) -> usize {
    const WIDTH: usize = 16;
    const DIGEST_LEN: usize = 64;
    if tool_bytes <= WIDTH {
        WIDTH - tool_bytes
    } else {
        (DIGEST_LEN + 1 + WIDTH).saturating_sub(tool_bytes)
    }
}

/// 判断字符串是否全为小写十六进制字符；空字符串返回 `true`。
fn is_lower_hex(input: &str) -> bool {
    input
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
