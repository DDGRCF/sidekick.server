//! 工作区索引：缓存、扫描、模糊排序与命令发现。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::workspace_index::{
    COMMAND_DESC_MAX_CHARS, FILE_INDEX_TTL_MS, FileIndexCache, SKIP_WALK_DIRS,
    core_builtin_commands, discover_commands, filter_and_rank_files, fuzzy_subseq,
    parse_markdown_command_meta, rpc_commands, scan_markdown_command_dir, scan_plugin_commands,
    scan_skills_dir, scan_workspace_files, sidekick_builtin_prompts,
};
use sidekick_core::frames::{FileEntry, SlashCommand, SlashCommandSource};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-wsidx-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write(root: &Path, rel: &str, body: &str) -> TResult {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

#[test]
fn cache_expires_after_ttl() {
    let cache = FileIndexCache::new();
    assert!(cache.get("/repo", 0).is_none());
    cache.put(
        "/repo",
        sidekick_core::bridge::workspace_index::CachedFileIndex {
            entries: vec![FileEntry {
                rel_path: "a.rs".to_owned(),
                is_dir: false,
                size_bytes: 1,
            }],
            truncated: false,
            fetched_ms: 1_000,
        },
    );
    assert_eq!(cache.roots(), 1);
    assert!(cache.get("/repo", 1_500).is_some());
    // 超过 15s 过期。
    assert!(cache.get("/repo", 1_000 + FILE_INDEX_TTL_MS + 1).is_none());
    assert!(cache.get("/other", 1_500).is_none());
}

#[test]
fn scans_files_skipping_build_dirs() -> TResult {
    let root = temp_dir("scan")?;
    write(&root, "src/main.rs", "fn main() {}")?;
    write(&root, "README.md", "readme")?;
    write(&root, "node_modules/pkg/index.js", "x")?;
    write(&root, "target/debug/app", "bin")?;
    write(&root, ".git/config", "x")?;
    write(&root, "__pycache__/a.pyc", "x")?;

    let (files, truncated) = scan_workspace_files(&root, 100)?;
    let paths: Vec<&str> = files.iter().map(|entry| entry.rel_path.as_str()).collect();
    assert!(paths.contains(&"src/main.rs"), "{paths:?}");
    assert!(paths.contains(&"README.md"));
    for skipped in SKIP_WALK_DIRS {
        assert!(
            !paths.iter().any(|path| path.starts_with(skipped)),
            "{skipped} 应被跳过：{paths:?}"
        );
    }
    assert!(!truncated);
    // 大小非 0。
    assert!(
        files
            .iter()
            .find(|entry| entry.rel_path == "README.md")
            .map(|entry| entry.size_bytes)
            .unwrap_or_default()
            > 0
    );

    // 上限截断。
    let (files, truncated) = scan_workspace_files(&root, 1)?;
    assert_eq!(files.len(), 1);
    assert!(truncated);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn ranks_files_by_match_quality() {
    let entries = vec![
        FileEntry {
            rel_path: "src/lib/main.rs".to_owned(),
            is_dir: false,
            size_bytes: 1,
        },
        FileEntry {
            rel_path: "lib.rs".to_owned(),
            is_dir: false,
            size_bytes: 1,
        },
        FileEntry {
            rel_path: "docs/library.md".to_owned(),
            is_dir: false,
            size_bytes: 1,
        },
        FileEntry {
            rel_path: "src/other.txt".to_owned(),
            is_dir: false,
            size_bytes: 1,
        },
    ];
    let ranked = filter_and_rank_files(&entries, "lib", 10);
    let paths: Vec<&str> = ranked.iter().map(|entry| entry.rel_path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["lib.rs", "docs/library.md", "src/lib/main.rs"],
        "文件名前缀 > 文件名包含 > 路径包含"
    );
    // 子序列匹配。
    let ranked = filter_and_rank_files(&entries, "sotx", 10);
    assert_eq!(
        ranked.first().map(|entry| entry.rel_path.as_str()),
        Some("src/other.txt")
    );
    // 无查询按原序截断。
    let ranked = filter_and_rank_files(&entries, "", 2);
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].rel_path, "src/lib/main.rs");
    assert!(filter_and_rank_files(&entries, "", 0).is_empty());
    assert!(filter_and_rank_files(&[], "x", 10).is_empty());

    assert!(fuzzy_subseq("abcdef", "ace"));
    assert!(!fuzzy_subseq("abc", "abcd"));
    assert!(fuzzy_subseq("abc", ""));
}

#[test]
fn builtin_command_tables() {
    let claude = core_builtin_commands("claude");
    let names: Vec<&str> = claude.iter().map(|command| command.name.as_str()).collect();
    assert!(names.contains(&"compact"));
    assert!(names.contains(&"btw"));
    assert!(
        claude
            .iter()
            .all(|command| command.source == SlashCommandSource::Builtin)
    );

    // 每个支持的工具都给 /compact。
    for tool in [
        "claude",
        "codex",
        "pi",
        "omp",
        "grok",
        "devin",
        "antigravity",
        "unknown",
    ] {
        assert!(
            core_builtin_commands(tool)
                .iter()
                .any(|command| command.name == "compact"),
            "{tool} 缺少 /compact"
        );
    }
    // agy 与 antigravity 同表。
    assert_eq!(
        core_builtin_commands("agy").len(),
        core_builtin_commands("antigravity").len()
    );
    assert!(!sidekick_builtin_prompts().is_empty());
}

#[test]
fn discovers_local_commands_and_skills() -> TResult {
    let home = temp_dir("home")?;
    let cwd = temp_dir("cwd")?;
    // 项目级 markdown 命令（子目录用 `:` 连接）。
    write(
        &cwd,
        ".claude/commands/release:notes.md",
        "---\nname: release-notes\ndescription: 生成发布说明\n---\n正文\n",
    )?;
    write(&cwd, ".codex/prompts/simple.md", "# 简单提示\n内容\n")?;
    // 项目级技能。
    write(
        &cwd,
        ".agents/skills/unslop/SKILL.md",
        "---\nname: unslop\ndescription: 去 AI 味\n---\n",
    )?;
    // 用户级技能 + 插件。
    write(
        &home,
        ".claude/skills/review/SKILL.md",
        "---\nname: review\ndescription: 代码审查\n---\n",
    )?;
    write(
        &home,
        ".claude/plugins/pack/commands/ship.md",
        "---\nname: ship\ndescription: 发布\n---\n",
    )?;
    write(
        &home,
        ".claude/plugins/pack/skills/tidy/SKILL.md",
        "title: ignored\n第一行描述\n",
    )?;

    let commands = discover_commands(&home.to_string_lossy(), "claude", &cwd.to_string_lossy());
    let names: Vec<&str> = commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    // 项目命令用 `:` 连接并去掉扩展名。
    assert!(names.contains(&"release:notes"), "{names:?}");
    assert!(names.contains(&"simple"), "{names:?}");
    assert!(names.contains(&"unslop"), "{names:?}");
    assert!(names.contains(&"review"), "{names:?}");
    // 插件命令的 slug 相对 `commands/` 目录，因此是 `ship`。
    assert!(names.contains(&"ship"), "{names:?}");
    assert!(names.contains(&"tidy"), "{names:?}");
    // 去重：内置与 Sidekick 提示词只出现一次。
    let mut sorted = names.clone();
    sorted.sort_unstable();
    let unique_len = sorted.windows(2).filter(|pair| pair[0] != pair[1]).count() + 1;
    assert_eq!(sorted.len(), unique_len);
    // 详情：description 与 source。
    let skill = commands
        .iter()
        .find(|command| command.name == "unslop")
        .ok_or("应有 unslop 技能")?;
    assert_eq!(skill.description, "去 AI 味");
    assert_eq!(skill.source, SlashCommandSource::Skill);
    assert_eq!(skill.args_hint, "[args]");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
    Ok(())
}

#[test]
fn markdown_meta_parsing() -> TResult {
    let dir = temp_dir("meta")?;
    write(
        &dir,
        "a.md",
        "---\nName: 'quoted'\ndescription: \"加引号的描述\"\n---\n",
    )?;
    let (name, description) = parse_markdown_command_meta(&dir.join("a.md"), "fallback");
    assert_eq!(name, "quoted");
    assert_eq!(description, "加引号的描述");

    // 无 frontmatter：首个标题。
    write(&dir, "b.md", "\n<!-- 注释 -->\n## 标题描述\n正文\n")?;
    let (name, description) = parse_markdown_command_meta(&dir.join("b.md"), "b");
    assert_eq!(name, "b");
    assert_eq!(description, "标题描述");

    // 超长描述截断。
    let long = "字".repeat(COMMAND_DESC_MAX_CHARS * 2);
    write(&dir, "c.md", &long)?;
    let (_, description) = parse_markdown_command_meta(&dir.join("c.md"), "c");
    assert!(description.chars().count() <= COMMAND_DESC_MAX_CHARS + 1);
    assert!(description.ends_with('…'));

    // 缺失文件回退名字。
    let (name, description) = parse_markdown_command_meta(&dir.join("missing.md"), "gone");
    assert_eq!(name, "gone");
    assert!(description.is_empty());

    assert!(scan_skills_dir(&dir.join("nope")).is_empty());
    assert!(scan_plugin_commands(&dir.join("nope")).is_empty());
    assert!(scan_markdown_command_dir(&dir.join("nope"), SlashCommandSource::Project).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn rpc_commands_merge_advertised() {
    let advertised = vec![SlashCommand {
        name: "custom".to_owned(),
        description: "自定义".to_owned(),
        args_hint: String::new(),
        source: SlashCommandSource::Builtin,
    }];
    let merged = rpc_commands("", "codex", "", &advertised);
    let names: Vec<&str> = merged.iter().map(|command| command.name.as_str()).collect();
    assert!(names.contains(&"compact"));
    assert!(names.contains(&"quota"));
    assert!(names.contains(&"custom"));
    // 不含 codex 表里没有的条目（例如 pi 的 thinking）。
    assert!(!names.contains(&"reload"));
    // 去重。
    let count = names.iter().filter(|name| **name == "btw").count();
    assert_eq!(count, 1);
}
