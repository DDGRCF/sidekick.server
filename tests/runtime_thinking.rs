//! 本地思考级别与默认模型：配置文件解析、优先级与级别夹取。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::runtime::local_thinking::{
    canonical_tool, clamp_thinking_level, local_config_paths, lookup_local_model,
    lookup_thinking_level, normalize_level, resolve_local_default_thinking_level,
    resolve_thinking_override, thinking_level_rank,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn home(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-think-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write(home: &Path, rel: &str, body: &str) -> TResult {
    let path = home.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    Ok(())
}

#[test]
fn reads_thinking_level_from_each_agents_config() -> TResult {
    let cases = [
        (
            "pi",
            ".pi/agent/settings.json",
            r#"{"defaultThinkingLevel":"xhigh"}"#,
            "xhigh",
        ),
        (
            "codex",
            ".codex/config.toml",
            "model_reasoning_effort = \"low\"\n",
            "low",
        ),
        (
            "claude",
            ".claude/settings.json",
            r#"{"modelSettings":{"claude-opus-5-5":{"effortLevel":"high"}}}"#,
            "high",
        ),
        (
            "claude",
            ".claude/settings.json",
            r#"{"effortLevel":"medium"}"#,
            "medium",
        ),
        (
            "pi",
            ".pi/agent/settings.json",
            r#"{"defaultThinkingLevel":"turbo"}"#,
            "",
        ),
        ("pi", "", "", ""),
        (
            "pi",
            ".pi/agent/settings.json",
            r#"{"defaultThinkingLevel":"#,
            "",
        ),
    ];
    for (tool, rel, body, want) in cases {
        let root = home("lookup")?;
        let cwd = root.join("repo");
        fs::create_dir_all(&cwd)?;
        if !rel.is_empty() {
            write(&root, rel, body)?;
        }
        let got = lookup_thinking_level(tool, &cwd, &root.to_string_lossy(), "claude-opus-5-5");
        assert_eq!(got, want, "tool={tool} rel={rel} body={body}");
        let _ = fs::remove_dir_all(&root);
    }
    Ok(())
}

#[test]
fn claude_prefers_requested_model_and_project_over_home() -> TResult {
    let root = home("claude")?;
    let cwd = root.join("repo");
    fs::create_dir_all(&cwd)?;
    write(
        &root,
        ".claude/settings.json",
        r#"{"modelSettings":{"claude-opus-5-5":{"effortLevel":"high"},"claude-sonnet-5-5":{"effortLevel":"low"}}}"#,
    )?;
    let home_str = root.to_string_lossy().to_string();
    assert_eq!(
        lookup_thinking_level("claude", &cwd, &home_str, "claude-sonnet-5-5"),
        "low"
    );
    assert_eq!(
        lookup_thinking_level("claude", &cwd, &home_str, "claude-opus-5-5"),
        "high"
    );
    // 未知模型不能借用别的模型的级别。
    assert_eq!(
        lookup_thinking_level("claude", &cwd, &home_str, "claude-unknown"),
        ""
    );

    // 项目内 settings.local.json 优先级最高。
    write(&root, ".claude/settings.json", r#"{"effortLevel":"low"}"#)?;
    write(
        &root,
        ".claude/settings.local.json",
        r#"{"effortLevel":"max"}"#,
    )?;
    write(
        &root,
        "repo/.claude/settings.local.json",
        r#"{"effortLevel":"medium"}"#,
    )?;
    assert_eq!(
        lookup_thinking_level("claude", &cwd, &home_str, ""),
        "medium"
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn default_level_precedence_is_override_then_file_then_rpc() -> TResult {
    let root = home("precedence")?;
    let cwd = root.join("repo");
    fs::create_dir_all(&cwd)?;
    write(
        &root,
        ".pi/agent/settings.json",
        r#"{"defaultThinkingLevel":"high"}"#,
    )?;
    let home_str = root.to_string_lossy().to_string();
    let empty = BTreeMap::new();

    assert_eq!(
        resolve_local_default_thinking_level("pi", &cwd, "", "", &empty, &home_str, "medium"),
        "high",
        "配置文件胜过 RPC"
    );
    assert_eq!(
        resolve_local_default_thinking_level("pi", &cwd, "", "low", &empty, &home_str, "medium"),
        "low",
        "全局覆盖胜过文件"
    );
    let mut tool_overrides = BTreeMap::new();
    tool_overrides.insert("pi".to_owned(), "xhigh".to_owned());
    assert_eq!(
        resolve_local_default_thinking_level(
            "pi",
            &cwd,
            "",
            "low",
            &tool_overrides,
            &home_str,
            "medium"
        ),
        "xhigh",
        "每工具覆盖最高"
    );
    // 未知覆盖被忽略，回落到文件。
    assert_eq!(
        resolve_local_default_thinking_level("pi", &cwd, "", "turbo", &empty, &home_str, "medium"),
        "high"
    );
    // 没有配置文件时用 RPC 报告值。
    let other = home("empty")?;
    assert_eq!(
        resolve_local_default_thinking_level(
            "pi",
            &cwd,
            "",
            "",
            &empty,
            &other.to_string_lossy(),
            "medium"
        ),
        "medium"
    );
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&other);
    Ok(())
}

#[test]
fn overrides_ignore_unknown_levels_and_respect_aliases() {
    let mut tool_overrides = BTreeMap::new();
    tool_overrides.insert("pi".to_owned(), "nope".to_owned());
    assert_eq!(
        resolve_thinking_override("pi", "low", &tool_overrides),
        "low"
    );
    assert_eq!(
        resolve_thinking_override("pi", "turbo", &BTreeMap::new()),
        ""
    );

    let mut agy = BTreeMap::new();
    agy.insert("antigravity".to_owned(), "max".to_owned());
    assert_eq!(resolve_thinking_override("agy", "", &agy), "max");
    assert_eq!(canonical_tool(" AGY "), "antigravity");
}

#[test]
fn local_model_lookup_is_tool_scoped() -> TResult {
    let root = home("model")?;
    let cwd = root.join("repo");
    fs::create_dir_all(&cwd)?;
    write(
        &root,
        ".pi/agent/settings.json",
        r#"{"defaultModel":"commandcode/deepseek-v4"}"#,
    )?;
    write(&root, ".codex/config.toml", "model = \"gpt-6.1-terra\"\n")?;
    let home_str = root.to_string_lossy().to_string();
    assert_eq!(
        lookup_local_model("pi", &cwd, &home_str),
        "commandcode/deepseek-v4"
    );
    assert_eq!(
        lookup_local_model("codex", &cwd, &home_str),
        "gpt-6.1-terra"
    );
    assert_eq!(lookup_local_model("claude", &cwd, &home_str), "");
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn config_paths_are_tool_scoped() -> TResult {
    let root = home("paths")?;
    let cwd = root.join("repo");
    for tool in [
        "pi",
        "omp",
        "codex",
        "claude",
        "antigravity",
        "devin",
        "grok",
    ] {
        let paths = local_config_paths(tool, &cwd, &root);
        assert!(!paths.is_empty(), "{tool} 必须有候选配置路径");
        assert!(
            paths.iter().all(|path| path.is_absolute()),
            "{tool} 路径必须绝对"
        );
    }
    assert!(local_config_paths("unknown", &cwd, &root).is_empty());
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn levels_rank_and_clamp() {
    assert_eq!(thinking_level_rank(""), 0);
    assert_eq!(thinking_level_rank("OFF"), 0);
    assert_eq!(thinking_level_rank("minimal"), 1);
    assert_eq!(thinking_level_rank("low"), 2);
    assert_eq!(thinking_level_rank("xhigh"), 5);
    assert_eq!(thinking_level_rank("max"), 6);
    assert_eq!(thinking_level_rank("turbo"), -1);
    assert_eq!(normalize_level(" High "), "high");
    assert_eq!(normalize_level("turbo"), "");

    let available = vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()];
    assert_eq!(clamp_thinking_level("high", &available), "high");
    // 目标级别不存在时取不超过它的最高项。
    assert_eq!(clamp_thinking_level("xhigh", &available), "high");
    // 目标低于所有可用项时取最低。
    assert_eq!(clamp_thinking_level("off", &available), "low");
    // 空列表原样返回规范化后的级别。
    assert_eq!(clamp_thinking_level("medium", &[]), "medium");
}
