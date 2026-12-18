//! 运行时模式：字符串解析、配置读取与本地默认行为。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::frames::RuntimeMode;
use sidekick_core::runtime::local_mode::{parse_runtime_mode, resolve_local_default_runtime_mode};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn home(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-mode-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write(root: &Path, rel: &str, body: &str) -> TResult {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    Ok(())
}

#[test]
fn parses_all_documented_aliases() {
    for raw in [
        "approval-required",
        "APPROVAL_REQUIRED",
        "default",
        "untrusted",
        "plan",
    ] {
        assert_eq!(
            parse_runtime_mode(raw),
            Some(RuntimeMode::ApprovalRequired),
            "{raw}"
        );
    }
    for raw in ["auto-accept-edits", "acceptEdits", "auto_accept_edits"] {
        assert_eq!(
            parse_runtime_mode(raw),
            Some(RuntimeMode::AutoAcceptEdits),
            "{raw}"
        );
    }
    for raw in ["auto", "on-request"] {
        assert_eq!(parse_runtime_mode(raw), Some(RuntimeMode::Auto), "{raw}");
    }
    for raw in ["full-access", "bypassPermissions"] {
        assert_eq!(
            parse_runtime_mode(raw),
            Some(RuntimeMode::FullAccess),
            "{raw}"
        );
    }
    assert_eq!(parse_runtime_mode(""), None);
    assert_eq!(parse_runtime_mode("turbo"), None);
}

#[test]
fn overrides_beat_agent_config() -> TResult {
    let root = home("override")?;
    let cwd = root.join("repo");
    fs::create_dir_all(&cwd)?;
    write(
        &root,
        ".pi/agent/settings.json",
        r#"{"runtimeMode":"approval-required"}"#,
    )?;
    let home_str = root.to_string_lossy().to_string();

    // 文件说 approval-required，但全局覆盖是 full-access。
    assert_eq!(
        resolve_local_default_runtime_mode("pi", &cwd, "full-access", &BTreeMap::new(), &home_str),
        RuntimeMode::FullAccess
    );
    // 每工具覆盖优先于全局。
    let mut overrides = BTreeMap::new();
    overrides.insert("pi".to_owned(), "auto".to_owned());
    assert_eq!(
        resolve_local_default_runtime_mode("pi", &cwd, "full-access", &overrides, &home_str),
        RuntimeMode::Auto
    );
    // 未知覆盖被忽略，回落到文件。
    assert_eq!(
        resolve_local_default_runtime_mode("pi", &cwd, "turbo", &BTreeMap::new(), &home_str),
        RuntimeMode::ApprovalRequired
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn per_tool_cli_defaults_when_config_absent() -> TResult {
    let root = home("defaults")?;
    let cwd = root.join("repo");
    fs::create_dir_all(&cwd)?;
    let home_str = root.to_string_lossy().to_string();
    let empty = BTreeMap::new();

    assert_eq!(parse_runtime_mode("never"), None);
    assert_eq!(parse_runtime_mode("dontask"), None);
    assert_eq!(
        resolve_local_default_runtime_mode("pi", &cwd, "", &empty, &home_str),
        RuntimeMode::Unspecified
    );
    assert_eq!(
        resolve_local_default_runtime_mode("omp", &cwd, "", &empty, &home_str),
        RuntimeMode::ApprovalRequired
    );
    // 其余默认审批。
    for tool in ["grok", "codex", "claude", "antigravity", "devin", "unknown"] {
        assert_eq!(
            resolve_local_default_runtime_mode(tool, &cwd, "", &empty, &home_str),
            RuntimeMode::ApprovalRequired,
            "{tool}"
        );
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn reads_codex_toml_and_claude_permissions() -> TResult {
    let root = home("files")?;
    let cwd = root.join("repo");
    fs::create_dir_all(&cwd)?;
    write(&root, ".codex/config.toml", "approval_policy = \"never\"\n")?;
    write(
        &root,
        ".claude/settings.json",
        r#"{"permissions":{"defaultMode":"acceptEdits"}}"#,
    )?;
    let home_str = root.to_string_lossy().to_string();
    let empty = BTreeMap::new();

    assert_eq!(
        resolve_local_default_runtime_mode("codex", &cwd, "", &empty, &home_str),
        RuntimeMode::ApprovalRequired
    );
    assert_eq!(
        resolve_local_default_runtime_mode("claude", &cwd, "", &empty, &home_str),
        RuntimeMode::AutoAcceptEdits
    );

    // 项目内 claude 设置优先于 home。
    write(
        &root,
        "repo/.claude/settings.local.json",
        r#"{"permissions":{"defaultMode":"default"}}"#,
    )?;
    assert_eq!(
        resolve_local_default_runtime_mode("claude", &cwd, "", &empty, &home_str),
        RuntimeMode::ApprovalRequired
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
