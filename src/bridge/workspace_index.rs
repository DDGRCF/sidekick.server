//! 工作区文件索引与斜杠命令发现（对照基线 `workspace_index.go`）。
//!
//! 手机端要快速搜文件、快速看到「这个 Agent 有哪些命令」。这里实现文件扫描
//! （优先 `git ls-files`，否则有界目录遍历）、模糊打分排序，以及内置命令表 +
//! 项目/用户级 markdown 命令、skills、插件命令的发现。命令执行与缓存由服务层
//! 负责。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::bridge::handover::truncate_utf8;
use crate::frames::{FileEntry, SlashCommand, SlashCommandSource};

/// 默认返回条目数。
pub const DEFAULT_LIST_FILES_LIMIT: u32 = 50;
/// 单次上限。
pub const MAX_LIST_FILES_LIMIT: u32 = 100;
/// 索引最多文件数。
pub const MAX_INDEXED_FILES: usize = 5000;
/// 索引缓存 TTL（毫秒）。
pub const FILE_INDEX_TTL_MS: i64 = 15_000;
/// `git ls-files` 超时（毫秒）。
pub const GIT_LIST_TIMEOUT_MS: u64 = 2000;
/// 描述截断长度（字符）。
pub const COMMAND_DESC_MAX_CHARS: usize = 96;

/// 目录遍历时跳过的目录。
pub const SKIP_WALK_DIRS: [&str; 8] = [
    ".git",
    "node_modules",
    "build",
    ".gradle",
    ".next",
    "target",
    "dist",
    "__pycache__",
];

/// 索引缓存条目。
#[derive(Clone, Debug, Default)]
pub struct CachedFileIndex {
    /// 文件条目。
    pub entries: Vec<FileEntry>,
    /// 是否被上限截断。
    pub truncated: bool,
    /// 抓取时间（Unix 毫秒）。
    pub fetched_ms: i64,
}

/// 按工作区缓存文件索引（TTL 15s）。
#[derive(Debug, Default)]
pub struct FileIndexCache {
    by_root: std::sync::Mutex<BTreeMap<String, CachedFileIndex>>,
}

impl FileIndexCache {
    /// 新建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读缓存；过期返回 `None`。
    pub fn get(&self, root: &str, now_ms: i64) -> Option<CachedFileIndex> {
        let cache = lock(&self.by_root);
        let entry = cache.get(root)?;
        if now_ms.saturating_sub(entry.fetched_ms) > FILE_INDEX_TTL_MS {
            return None;
        }
        Some(entry.clone())
    }

    /// 写入缓存。
    pub fn put(&self, root: &str, entry: CachedFileIndex) {
        lock(&self.by_root).insert(root.to_owned(), entry);
    }

    /// 当前缓存的根数量（诊断/测试用）。
    pub fn roots(&self) -> usize {
        lock(&self.by_root).len()
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 扫描工作区文件：优先 `git ls-files`（有 `.git` 且 `git` 可用），否则遍历。
///
/// # Errors
/// 目录不可读时返回错误描述。
pub fn scan_workspace_files(
    root: &Path,
    max_entries: usize,
) -> Result<(Vec<FileEntry>, bool), String> {
    if which_git().is_some()
        && root.join(".git").exists()
        && let Some((files, truncated)) = scan_git_files(root, max_entries)
    {
        return Ok((files, truncated));
    }
    scan_walk_files(root, max_entries)
}

fn which_git() -> Option<PathBuf> {
    for candidate in ["/usr/bin/git", "/usr/local/bin/git", "/bin/git"] {
        if Path::new(candidate).exists() {
            return Some(PathBuf::from(candidate));
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())
    })
}

/// `git ls-files -co --exclude-standard -z`；返回 `None` 表示 git 不可用或失败。
pub fn scan_git_files(root: &Path, max_entries: usize) -> Option<(Vec<FileEntry>, bool)> {
    let git = which_git()?;
    let output = std::process::Command::new(git)
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut files: Vec<FileEntry> = Vec::new();
    let mut truncated = false;
    for record in output.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        if files.len() >= max_entries {
            truncated = true;
            break;
        }
        let rel_path = String::from_utf8_lossy(record).to_string();
        let mut size_bytes = 0;
        if let Ok(metadata) = std::fs::metadata(root.join(&rel_path))
            && metadata.is_file()
            && metadata.len() > 0
        {
            size_bytes = metadata.len();
        }
        files.push(FileEntry {
            rel_path,
            is_dir: false,
            size_bytes,
        });
    }
    Some((files, truncated))
}

/// 有界目录遍历（跳过构建目录与 VCS 目录）。
///
/// # Errors
/// 根目录不可读时返回错误描述。
pub fn scan_walk_files(root: &Path, max_entries: usize) -> Result<(Vec<FileEntry>, bool), String> {
    let mut files: Vec<FileEntry> = Vec::new();
    let mut truncated = false;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|error| error.to_string())?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if SKIP_WALK_DIRS.contains(&name.as_str()) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if files.len() >= max_entries {
                truncated = true;
                break;
            }
            let Some(rel) = path.strip_prefix(root).ok() else {
                continue;
            };
            let size_bytes = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            files.push(FileEntry {
                rel_path: rel.to_string_lossy().replace('\\', "/"),
                is_dir: false,
                size_bytes,
            });
        }
        if truncated {
            break;
        }
    }
    Ok((files, truncated))
}

/// 按查询给文件打分并截断。
///
/// 打分：文件名前缀 0、文件名包含 1、路径前缀 2、路径包含 3、子序列 4；
/// 同分时短路径优先，再按字典序。
pub fn filter_and_rank_files(entries: &[FileEntry], query: &str, limit: usize) -> Vec<FileEntry> {
    if entries.is_empty() || limit == 0 {
        return Vec::new();
    }
    if query.is_empty() {
        return entries.iter().take(limit).cloned().collect();
    }
    let needle = query.to_lowercase();
    let mut hits: Vec<(i32, FileEntry)> = Vec::new();
    for entry in entries {
        let path = entry.rel_path.to_lowercase();
        let base = path.rsplit('/').next().unwrap_or(&path).to_owned();
        let score = if base.starts_with(&needle) {
            0
        } else if base.contains(&needle) {
            1
        } else if path.starts_with(&needle) {
            2
        } else if path.contains(&needle) {
            3
        } else if fuzzy_subseq(&path, &needle) {
            4
        } else {
            -1
        };
        if score >= 0 {
            hits.push((score, entry.clone()));
        }
    }
    hits.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(left.1.rel_path.len().cmp(&right.1.rel_path.len()))
            .then(left.1.rel_path.cmp(&right.1.rel_path))
    });
    hits.into_iter()
        .take(limit)
        .map(|(_, entry)| entry)
        .collect()
}

/// `needle` 是否是 `haystack` 的子序列。
pub fn fuzzy_subseq(haystack: &str, needle: &str) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    let mut needle_iter = needle.chars();
    let mut next = needle_iter.next();
    for ch in haystack.chars() {
        let Some(wanted) = next else {
            return true;
        };
        if ch == wanted {
            next = needle_iter.next();
        }
    }
    next.is_none()
}

/// 各工具的内置命令（跨版本兜底表）。
pub fn core_builtin_commands(tool: &str) -> Vec<SlashCommand> {
    let command = |name: &str, description: &str, args_hint: &str| SlashCommand {
        name: name.to_owned(),
        description: description.to_owned(),
        args_hint: args_hint.to_owned(),
        source: SlashCommandSource::Builtin,
    };
    match tool.trim().to_lowercase().as_str() {
        "claude" => vec![
            command("compact", "压缩会话上下文（可选重点说明）", "[focus]"),
            command("btw", "旁白追问（不写入主对话上下文）", "<question>"),
            command("clear", "清空当前对话上下文", ""),
            command("model", "切换当前对话模型", ""),
            command("context", "查看上下文窗口占用情况", ""),
            command("diff", "查看当前工作区变更", ""),
            command("review", "代码变更审查", "[target]"),
        ],
        "codex" => vec![
            command("compact", "压缩会话上下文摘要", "[focus]"),
            command("btw", "旁白追问（不写入主对话上下文）", "<question>"),
            command("model", "切换模型或推理强度", ""),
            command("diff", "查看工作区 Git diff", ""),
            command("approvals", "调整审批与权限策略", ""),
            command("status", "显示当前会话状态", ""),
            command("review", "发起代码审查", "[target]"),
        ],
        "pi" => vec![
            command("btw", "旁白追问（不写入主对话上下文）", "<question>"),
            command("model", "打开模型选择弹窗", ""),
            command("thinking", "调整思考强度", ""),
            command("settings", "打开 Pi 会话设置", ""),
            command("compact", "压缩上下文并保留关键状态", "[focus]"),
            command("clear", "开启新会话 / 清空上下文", ""),
            command("tree", "浏览对话分支树", ""),
            command("reload", "重载扩展与技能配置", ""),
        ],
        "omp" => vec![
            command("btw", "旁白追问（不写入主对话上下文）", "<question>"),
            command("model", "打开模型选择弹窗", ""),
            command("thinking", "调整思考强度", ""),
            command("compact", "压缩上下文并保留关键状态", "[focus]"),
            command("clear", "开启新会话 / 清空上下文", ""),
            command("tree", "浏览对话分支树", ""),
            command("status", "查看会话状态", ""),
        ],
        "grok" => vec![
            command("compact", "压缩对话历史释放上下文", "[focus]"),
            command("btw", "旁白追问（不写入主对话上下文）", "<question>"),
            command("context", "查看上下文窗口与会话统计", ""),
            command("model", "切换当前对话模型", ""),
            command("always-approve", "切换自动审批模式", "[on|off]"),
            command("session-info", "查看会话详情", ""),
            command("goal", "设置或查看自主目标", "[objective]"),
            command("help", "显示内置命令帮助", ""),
        ],
        "devin" | "antigravity" | "agy" => vec![
            command("model", "切换当前对话模型", ""),
            command("compact", "压缩上下文摘要", "[focus]"),
            command("btw", "旁白追问（不写入主对话上下文）", "<question>"),
            command("clear", "清空当前会话上下文", ""),
            command("status", "查看会话状态", ""),
            command("help", "显示内置命令帮助", ""),
        ],
        _ => vec![
            command("compact", "压缩上下文摘要", "[focus]"),
            command("clear", "清空当前会话上下文", ""),
            command("status", "查看会话状态", ""),
            command("help", "显示内置命令帮助", ""),
        ],
    }
}

/// Sidekick 自带提示词命令。
pub fn sidekick_builtin_prompts() -> Vec<SlashCommand> {
    let prompt = |name: &str, description: &str| SlashCommand {
        name: name.to_owned(),
        description: description.to_owned(),
        args_hint: String::new(),
        source: SlashCommandSource::Plugin,
    };
    vec![
        prompt("changes", "Sidekick: 审查当前工作区改动"),
        prompt("diagnostics", "Sidekick: 修复当前文件诊断错误"),
        prompt("review", "Sidekick: 代码审查当前目标"),
        prompt("fix", "Sidekick: 修复选中或当前位置问题"),
        prompt("explain", "Sidekick: 解释选中或当前代码"),
        prompt("tests", "Sidekick: 为当前代码编写测试"),
        prompt("optimize", "Sidekick: 优化选中或当前代码"),
    ]
}

/// 扫描技能目录（每个子目录按 `SKILL.md` 取名字与描述）。
pub fn scan_skills_dir(dir: &Path) -> Vec<SlashCommand> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<SlashCommand> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let skill_root = dir.join(&name);
        match std::fs::metadata(&skill_root) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => continue,
        }
        let skill_md = skill_root.join("SKILL.md");
        let (command_name, mut description) = parse_markdown_command_meta(&skill_md, &name);
        if description.is_empty() {
            description = "Skill".to_owned();
        }
        out.push(SlashCommand {
            name: command_name,
            description,
            args_hint: "[args]".to_owned(),
            source: SlashCommandSource::Skill,
        });
    }
    out.sort_by(|left, right| left.name.cmp(&right.name));
    out
}

/// 递归扫描 markdown 命令目录（相对路径以 `:` 连接作为命令名）。
pub fn scan_markdown_command_dir(root: &Path, source: SlashCommandSource) -> Vec<SlashCommand> {
    match std::fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        _ => return Vec::new(),
    }
    let mut out: Vec<SlashCommand> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !name.ends_with(".md") {
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_text = rel.to_string_lossy().replace('\\', "/");
            let no_ext = rel_text
                .rsplit_once('.')
                .map(|(stem, _)| stem.to_owned())
                .unwrap_or_else(|| rel_text.clone());
            let slug = no_ext.replace('/', ":");
            let (mut command_name, description) = parse_markdown_command_meta(&path, &slug);
            if !slug.is_empty() {
                command_name = slug;
            }
            out.push(SlashCommand {
                name: command_name,
                description,
                args_hint: "[args]".to_owned(),
                source,
            });
        }
    }
    out.sort_by(|left, right| left.name.cmp(&right.name));
    out
}

/// 扫描插件目录（`commands/` 与 `skills/`）。
pub fn scan_plugin_commands(root: &Path) -> Vec<SlashCommand> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<SlashCommand> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let plugin = root.join(&name);
        match std::fs::metadata(&plugin) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => continue,
        }
        out.extend(scan_markdown_command_dir(
            &plugin.join("commands"),
            SlashCommandSource::Plugin,
        ));
        out.extend(scan_skills_dir(&plugin.join("skills")));
    }
    out
}

/// 解析 markdown 命令的名字与描述（frontmatter `name`/`description`，否则首个标题）。
pub fn parse_markdown_command_meta(path: &Path, fallback_name: &str) -> (String, String) {
    let mut name = fallback_name.to_owned();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (name, String::new());
    };
    let mut description = String::new();
    let mut in_frontmatter = false;
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if index == 0 && line == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if line == "---" {
                in_frontmatter = false;
                if !description.is_empty() {
                    break;
                }
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_lowercase();
                let value = value.trim().trim_matches(['"', '\'']);
                match key.as_str() {
                    "name" if !value.is_empty() => name = value.to_owned(),
                    "description" if description.is_empty() && !value.is_empty() => {
                        description = truncate_utf8(value, COMMAND_DESC_MAX_CHARS);
                    }
                    _ => {}
                }
            }
            continue;
        }
        if line.is_empty() || line.starts_with("<!--") {
            continue;
        }
        let clean = line.trim_start_matches(['#', ' ']);
        if !clean.is_empty() {
            if description.is_empty() {
                description = truncate_utf8(clean, COMMAND_DESC_MAX_CHARS);
            }
            break;
        }
    }
    (name, description)
}

/// 组合内置命令、Sidekick 提示词与项目/用户级技能、命令、插件。
pub fn discover_commands(home_dir: &str, tool: &str, cwd: &str) -> Vec<SlashCommand> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<SlashCommand> = Vec::new();
    let mut add = |command: SlashCommand| {
        let name = command.name.trim().trim_start_matches('/').to_owned();
        if name.is_empty() {
            return;
        }
        let key = name.to_lowercase();
        if !seen.insert(key) {
            return;
        }
        out.push(SlashCommand {
            name,
            description: command.description.trim().to_owned(),
            args_hint: command.args_hint.trim().to_owned(),
            source: command.source,
        });
    };

    for command in core_builtin_commands(tool) {
        add(command);
    }
    for command in sidekick_builtin_prompts() {
        add(command);
    }

    if !cwd.is_empty() {
        for command in scan_markdown_command_dir(
            &Path::new(cwd).join(".claude").join("commands"),
            SlashCommandSource::Project,
        ) {
            add(command);
        }
        for command in scan_markdown_command_dir(
            &Path::new(cwd).join(".codex").join("prompts"),
            SlashCommandSource::Project,
        ) {
            add(command);
        }
        for skill_dir in [
            Path::new(cwd).join(".agents").join("skills"),
            Path::new(cwd).join(".claude").join("skills"),
            Path::new(cwd).join(".codex").join("skills"),
        ] {
            for command in scan_skills_dir(&skill_dir) {
                add(command);
            }
        }
    }

    if !home_dir.is_empty() {
        let home = Path::new(home_dir);
        for command in scan_markdown_command_dir(
            &home.join(".claude").join("commands"),
            SlashCommandSource::User,
        ) {
            add(command);
        }
        for command in scan_markdown_command_dir(
            &home.join(".codex").join("prompts"),
            SlashCommandSource::User,
        ) {
            add(command);
        }
        for skill_dir in [
            home.join(".agents").join("skills"),
            home.join(".claude").join("skills"),
            home.join(".codex").join("skills"),
            home.join(".pi").join("agent").join("skills"),
            home.join(".omp").join("agent").join("skills"),
            home.join(".grok").join("skills"),
        ] {
            for command in scan_skills_dir(&skill_dir) {
                add(command);
            }
        }
        for plugin_root in [
            home.join(".claude").join("plugins"),
            home.join(".pi").join("agent").join("extensions"),
            home.join(".omp").join("agent").join("extensions"),
        ] {
            for command in scan_plugin_commands(&plugin_root) {
                add(command);
            }
        }
    }

    out
}

/// 合并 RPC 上报的命令与本地发现：核心子集优先，其次是 Sidekick 提示词。
pub fn rpc_commands(
    home: &str,
    tool: &str,
    cwd: &str,
    advertised: &[SlashCommand],
) -> Vec<SlashCommand> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<SlashCommand> = Vec::new();
    let mut add_many = |commands: &[SlashCommand], out: &mut Vec<SlashCommand>| {
        for command in commands {
            let key = command.name.to_lowercase();
            if !key.is_empty() && seen.insert(key) {
                out.push(command.clone());
            }
        }
    };

    let core = core_builtin_commands(tool);
    let subset: Vec<SlashCommand> = core
        .iter()
        .filter(|command| {
            matches!(
                command.name.as_str(),
                "compact"
                    | "btw"
                    | "model"
                    | "thinking"
                    | "settings"
                    | "approvals"
                    | "context"
                    | "diff"
                    | "status"
            )
        })
        .cloned()
        .collect();
    add_many(&subset, &mut out);

    let extra = [
        ("btw", "旁白追问"),
        ("model", "切换模型"),
        ("context", "查看上下文用量"),
        ("quota", "查看可用额度"),
        ("diff", "查看工作区改动"),
    ]
    .iter()
    .map(|(name, description)| SlashCommand {
        name: (*name).to_owned(),
        description: (*description).to_owned(),
        args_hint: String::new(),
        source: SlashCommandSource::Builtin,
    })
    .collect::<Vec<_>>();
    add_many(&extra, &mut out);
    add_many(advertised, &mut out);
    add_many(&sidekick_builtin_prompts(), &mut out);

    if crate::runtime::local_thinking::canonical_tool(tool) == "codex" {
        for dir in [cwd, home] {
            if dir.is_empty() {
                continue;
            }
            for folder in [".agents", ".codex"] {
                let commands = scan_skills_dir(&Path::new(dir).join(folder).join("skills"));
                add_many(&commands, &mut out);
            }
        }
    }
    out
}
