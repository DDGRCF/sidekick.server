//! 工作区上下文快照（对照基线 `workspace_context.go` 的 git 与 nvim 部分）。
//!
//! 手机要看到「这台机器上的工作区现在是什么状态」：分支、改动文件、diff 预览，
//! 以及 nvim 里打开了哪些缓冲区、光标在哪、有哪些诊断。这里实现 git 解析、
//! 未跟踪文件预览合成、nvim 服务器匹配与启动脚本模板；真正的命令执行由调用方
//! 注入（`GitRunner`/`NvimProbe`）。

use std::path::Path;

use crate::bridge::handover::truncate_utf8;
use crate::frames::ChangedFile;
use crate::state::{NvimServerRecord, list_nvim_servers};

/// diff 上限（192 KiB）。
pub const MAX_WORKSPACE_DIFF_BYTES: usize = 192 * 1024;
/// 未跟踪文件预览上限（12 KiB）。
pub const MAX_UNTRACKED_PREVIEW_BYTES: usize = 12 * 1024;
/// git 命令超时。
pub const GIT_TIMEOUT_MS: u64 = 2500;
/// 工作区上下文缓存 TTL。
pub const WORKSPACE_CONTEXT_TTL_MS: i64 = 1500;

/// nvim 快照里的一个诊断。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NvimDiagnostic {
    /// 文件（相对工作区）。
    pub file: String,
    /// 行号（1 起）。
    pub line: u32,
    /// 列号（1 起）。
    pub col: u32,
    /// 严重度：`error`/`warn`/`info`/`hint`。
    pub severity: String,
    /// 消息正文。
    pub message: String,
    /// 来源（如 `lua_ls`）。
    pub source: String,
}

/// nvim 快照负载。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NvimSnapshot {
    /// 服务器地址。
    pub server: String,
    /// 工作目录。
    pub cwd: String,
    /// 当前文件（相对）。
    pub file: String,
    /// 光标行（1 起，0 表示无）。
    pub line: u32,
    /// 光标列（1 起，0 表示无）。
    pub col: u32,
    /// 打开的缓冲区（最多 20 个）。
    pub open_buffers: Vec<String>,
    /// 诊断（最多 50 条）。
    pub diagnostics: Vec<NvimDiagnostic>,
}

/// nvim 打开请求负载。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NvimOpenPayload {
    /// 只做可续接检查。
    pub check: bool,
    /// 在共享 RPC 里打开（走 `open_remote`）。
    pub shared: bool,
    /// 工具名。
    pub tool: String,
    /// 工作目录。
    pub cwd: String,
    /// 原生会话 id。
    pub conversation_id: String,
    /// Sidekick 会话 id。
    pub sid: String,
    /// 标题。
    pub title: String,
}

/// 把字符串安全地放进 Vim 单引号字面量（去掉控制字符，`'` 双写）。
pub fn vim_single_quote(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '\u{7f}')
        .collect();
    format!("'{}'", cleaned.replace('\'', "''"))
}

/// 解析 `git status --porcelain=v1 --branch -z`。
pub fn parse_git_porcelain_z(output: &[u8]) -> (String, Vec<ChangedFile>) {
    let mut branch = String::new();
    let mut files: Vec<ChangedFile> = Vec::new();
    let parts: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    let mut index = 0;
    while index < parts.len() {
        let record = String::from_utf8_lossy(parts[index]).to_string();
        index += 1;
        if record.is_empty() {
            continue;
        }
        if let Some(rest) = record.strip_prefix("## ") {
            let mut name = rest;
            if let Some(position) = name.find("...") {
                name = &name[..position];
            }
            name = name.strip_prefix("No commits yet on ").unwrap_or(name);
            name = name.strip_prefix("Initial commit on ").unwrap_or(name);
            branch = name.trim().to_owned();
            continue;
        }
        if record.len() < 4 {
            continue;
        }
        let xy = &record[..2];
        let path = &record[3..];
        let mut status = xy.trim().to_owned();
        if status.is_empty() {
            status = "M".to_owned();
        }
        if status.len() > 2 {
            status.truncate(2);
        }
        // 重命名/复制记录后面还跟着原路径。
        if (xy.contains('R') || xy.contains('C')) && index < parts.len() && !parts[index].is_empty()
        {
            index += 1;
        }
        files.push(ChangedFile {
            path: path.to_owned(),
            status,
            ..Default::default()
        });
    }
    (branch, files)
}

/// 解析 `git diff --numstat`（可多次调用累加）。
pub fn parse_git_numstat(
    output: &[u8],
    stats: &mut std::collections::BTreeMap<String, (i32, i32)>,
) {
    let text = String::from_utf8_lossy(output).replace("\r\n", "\n");
    for line in text.split('\n') {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 3 {
            continue;
        }
        let added: i32 = fields[0].parse().unwrap_or(0);
        let removed: i32 = fields[1].parse().unwrap_or(0);
        let path = fields[fields.len() - 1];
        let entry = stats.entry(path.to_owned()).or_insert((0, 0));
        entry.0 += added;
        entry.1 += removed;
    }
}

/// 为未跟踪文件合成一段 `new file` diff 预览。
///
/// 返回 (新增行数, diff 文本)；二进制、越界、不可读或空文件返回 (0, "")。
pub fn synthesize_untracked_diff(cwd: &str, rel_path: &str, max_bytes: usize) -> (i32, String) {
    let base = crate::bridge::media::normalize(Path::new(cwd));
    let absolute = crate::bridge::media::normalize(&base.join(rel_path));
    if absolute == base || !crate::bridge::media::is_subpath(&base, &absolute) {
        return (0, String::new());
    }
    let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
        return (0, String::new());
    };
    if !metadata.is_file() {
        return (0, String::new());
    }
    let Ok(raw) = crate::bridge::media::read_file_capped(&absolute, max_bytes as u64) else {
        return (0, String::new());
    };
    if raw.is_empty() {
        return (0, String::new());
    }
    let truncated = raw.len() > max_bytes;
    let raw = if truncated {
        &raw[..max_bytes]
    } else {
        &raw[..]
    };
    if raw.contains(&0) {
        return (0, String::new());
    }
    let normalized = String::from_utf8_lossy(raw).replace("\r\n", "\n");
    let normalized = normalized.trim_end_matches('\n');
    if normalized.is_empty() {
        return (0, String::new());
    }
    let lines: Vec<&str> = normalized.split('\n').collect();
    let added = lines.len() as i32;
    let slash_path = rel_path.replace('\\', "/");
    let mut out = String::new();
    out.push_str(&format!(
        "diff --git a/{slash_path} b/{slash_path}\nnew file mode 100644\n--- /dev/null\n+++ b/{slash_path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    ));
    for line in &lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if truncated {
        out.push_str("+... (truncated preview)\n");
    }
    (added, out.trim_end_matches('\n').to_owned())
}

/// 合并 git 采集结果：把 numstat 填进文件条目，并按需拼 diff。
pub fn merge_git_workspace(
    files: &mut [ChangedFile],
    numstat: &std::collections::BTreeMap<String, (i32, i32)>,
    cwd: &str,
    include_diff: bool,
    unstaged_diff: &[u8],
    staged_diff: &[u8],
) -> String {
    let mut untracked_diffs: Vec<String> = Vec::new();
    for file in files.iter_mut() {
        if let Some((added, removed)) = numstat.get(&file.path) {
            file.added = *added;
            file.removed = *removed;
        } else if file.status == "??" {
            let (added, block) =
                synthesize_untracked_diff(cwd, &file.path, MAX_UNTRACKED_PREVIEW_BYTES);
            file.added = added;
            if include_diff && !block.is_empty() {
                untracked_diffs.push(block);
            }
        }
    }
    if !include_diff {
        return String::new();
    }
    let mut diff = String::new();
    if !String::from_utf8_lossy(unstaged_diff).trim().is_empty() {
        diff.push_str(&String::from_utf8_lossy(unstaged_diff));
    }
    if !String::from_utf8_lossy(staged_diff).trim().is_empty() {
        if !diff.is_empty() {
            diff.push('\n');
        }
        diff.push_str(&String::from_utf8_lossy(staged_diff));
    }
    for block in untracked_diffs {
        if diff.len() >= MAX_WORKSPACE_DIFF_BYTES {
            break;
        }
        if !diff.is_empty() {
            diff.push('\n');
        }
        diff.push_str(&block);
    }
    truncate_utf8(diff.trim(), MAX_WORKSPACE_DIFF_BYTES)
}

/// 按工作目录匹配 nvim 服务器：精确匹配优先，其次前缀匹配更长的优先，其余按原顺序。
pub fn match_nvim_servers(records: &[NvimServerRecord], cwd: &str) -> Vec<String> {
    if records.is_empty() {
        return Vec::new();
    }
    let target = crate::bridge::media::normalize(Path::new(cwd));
    let mut candidates: Vec<(usize, usize, usize, String)> = Vec::new();
    for (index, record) in records.iter().enumerate() {
        if record.server.trim().is_empty() {
            continue;
        }
        let mut rank = 2usize;
        let mut prefix = 0usize;
        if !record.cwd.is_empty() {
            let server = crate::bridge::media::normalize(Path::new(&record.cwd));
            if server == target {
                rank = 0;
                prefix = server.to_string_lossy().len();
            } else if crate::bridge::media::is_subpath(&server, &target) {
                rank = 1;
                prefix = server.to_string_lossy().len();
            }
        }
        candidates.push((rank, prefix, index, record.server.clone()));
    }
    candidates.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(right.1.cmp(&left.1))
            .then(left.2.cmp(&right.2))
    });
    let mut out: Vec<String> = Vec::new();
    for (_, _, _, server) in candidates {
        if !out.contains(&server) {
            out.push(server);
        }
    }
    out
}

/// 便捷入口：从状态目录读服务器并按工作目录排序。
pub fn matching_nvim_servers(state_dir: &Path, cwd: &str) -> Vec<String> {
    let records = list_nvim_servers(state_dir);
    match_nvim_servers(&records, cwd)
}

/// 工具标识映射为实际的命令行程序，供终端、安装检查和编辑器共用。
pub(crate) fn binary_for_tool(tool: &str) -> String {
    let canonical = crate::runtime::local_thinking::canonical_tool(tool);
    match canonical.as_str() {
        "antigravity" => "agy".to_owned(),
        "grok" => crate::runtime::grok::program(),
        _ => canonical,
    }
}

/// 输入实际可执行文件名，返回恢复指定会话的子命令或选项。
pub(crate) fn resume_option(program: &str) -> &'static str {
    match program {
        "codex" => "resume",
        "pi" | "opencode" => "--session",
        "agy" => "--conversation",
        _ => "--resume",
    }
}

/// 组装供编辑器展示的工作目录和续接命令。
pub fn build_resume_command(tool: &str, cwd: &str, conversation_id: &str) -> String {
    let cd_prefix = if cwd.is_empty() {
        String::new()
    } else {
        format!("cd {cwd:?} && ")
    };
    let binary = binary_for_tool(tool);
    let binary = if binary.contains('/') {
        format!("'{}'", binary.replace('\'', "'\\''"))
    } else {
        binary
    };
    if conversation_id.is_empty() {
        return format!("{cd_prefix}{binary}");
    }
    let option = resume_option(&binary);
    format!("{cd_prefix}{binary} {option} {conversation_id:?}")
}

/// 取第一个非空（去空白后）值。
pub fn choose_str(first: &str, second: &str) -> String {
    if first.trim().is_empty() {
        second.to_owned()
    } else {
        first.to_owned()
    }
}

/// nvim 快照的 Lua 调用模板（`%s` 处填 [`vim_single_quote`] 后的工作目录）。
pub const NVIM_SNAPSHOT_LUA_TEMPLATE: &str = r#"luaeval('(function(cwd) local ok, rb = pcall(require, "sidekick.cli.remote_bridge"); if ok and type(rb) == "table" and type(rb.snapshot) == "function" then return vim.json.encode(rb.snapshot(cwd)) end; return vim.json.encode({ server = vim.v.servername or "", cwd = cwd, file = "", line = 0, col = 0, open_buffers = {}, diagnostics = {} }) end)(_A)', %s)"#;

/// nvim 打开动作的 Lua 调用模板（`%s` 处填 [`vim_single_quote`] 后的 JSON）。
pub const NVIM_OPEN_LUA_TEMPLATE: &str = r#"luaeval('(function(raw) local opts = vim.json.decode(raw) or {}; if opts.shared then return vim.json.encode(require("sidekick.cli.rpc").open_remote(opts)) end; if opts.check then return vim.json.encode(require("sidekick.cli.remote_bridge").can_resume(opts)) end; local ok_rb, rb = pcall(require, "sidekick.cli.remote_bridge"); if ok_rb and type(rb) == "table" and type(rb.open_conversation) == "function" then return vim.json.encode(rb.open_conversation(opts)) end; return vim.json.encode({ ok = false, error = "sidekick.nvim not loaded" }) end)(_A)', %s)"#;

/// 渲染快照模板。
pub fn render_snapshot_command(cwd: &str) -> String {
    NVIM_SNAPSHOT_LUA_TEMPLATE.replace("%s", &vim_single_quote(cwd))
}

/// 渲染打开模板。
pub fn render_open_command(payload_json: &str) -> String {
    NVIM_OPEN_LUA_TEMPLATE.replace("%s", &vim_single_quote(payload_json))
}

/// 解析 nvim 快照 JSON（字段缺失时给默认值）。
///
/// # Errors
/// JSON 非法时返回错误描述。
pub fn parse_nvim_snapshot(raw: &[u8]) -> Result<NvimSnapshot, String> {
    let parsed: serde_json::Value =
        serde_json::from_slice(raw).map_err(|error| format!("decode nvim snapshot: {error}"))?;
    let text = |value: Option<&serde_json::Value>| -> String {
        value
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let number = |value: Option<&serde_json::Value>| -> u32 {
        value
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32
    };
    Ok(NvimSnapshot {
        server: text(parsed.get("server")),
        cwd: text(parsed.get("cwd")),
        file: text(parsed.get("file")),
        line: number(parsed.get("line")),
        col: number(parsed.get("col")),
        open_buffers: parsed
            .get("open_buffers")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .take(20)
                    .collect()
            })
            .unwrap_or_default(),
        diagnostics: parsed
            .get("diagnostics")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.as_object().map(|entry| NvimDiagnostic {
                            file: text(entry.get("file")),
                            line: number(entry.get("line")),
                            col: number(entry.get("col")),
                            severity: text(entry.get("severity")),
                            message: text(entry.get("message")),
                            source: text(entry.get("source")),
                        })
                    })
                    .take(50)
                    .collect()
            })
            .unwrap_or_default(),
    })
}
