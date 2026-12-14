//! 运行时模式（审批/自动/全权）的解析与本地默认值（对照基线 `local_mode.go`）。
//!
//! Bridge 配置可以按工具覆盖运行时模式；没有覆盖时读各 Agent 自己的配置，
//! 再回落该 CLI 的真实默认行为（例如本地交互式 `pi`/`omp` 默认不询问）。

use std::path::Path;

use serde_json::Value;

use crate::frames::RuntimeMode;
use crate::runtime::local_thinking::canonical_tool;

/// 把配置或 CLI 里的模式字符串解析成协议枚举。
pub fn parse_runtime_mode(raw: &str) -> Option<RuntimeMode> {
    match raw.trim().to_lowercase().as_str() {
        "approval-required" | "approval_required" | "default" | "untrusted" | "on-failure"
        | "plan" => Some(RuntimeMode::ApprovalRequired),
        "auto-accept-edits" | "auto_accept_edits" | "acceptedits" => {
            Some(RuntimeMode::AutoAcceptEdits)
        }
        "auto" | "on-request" => Some(RuntimeMode::Auto),
        "full-access" | "full_access" | "never" | "bypasspermissions" | "dontask" => {
            Some(RuntimeMode::FullAccess)
        }
        _ => None,
    }
}

/// 解析新会话的本地默认运行时模式。
///
/// 优先级：每工具覆盖 > 全局覆盖 > Agent 自己的配置文件 > 该 CLI 的默认行为。
pub fn resolve_local_default_runtime_mode(
    tool: &str,
    cwd: &Path,
    default_override: &str,
    tool_overrides: &std::collections::BTreeMap<String, String>,
    home_dir: &str,
) -> RuntimeMode {
    let canonical = canonical_tool(tool);
    for (key, value) in tool_overrides {
        if canonical_tool(key) == canonical
            && let Some(mode) = parse_runtime_mode(value)
        {
            return mode;
        }
    }
    if let Some(mode) = parse_runtime_mode(default_override) {
        return mode;
    }
    let home = if home_dir.trim().is_empty() {
        cwd.to_path_buf()
    } else {
        std::path::PathBuf::from(home_dir.trim())
    };

    match canonical.as_str() {
        "pi" => {
            if let Some(mode) = read_json_mode_field(
                &home.join(".pi").join("agent").join("settings.json"),
                &["runtimeMode", "permissionMode"],
            ) {
                return mode;
            }
            // 本地交互式 pi 默认不弹确认。
            RuntimeMode::FullAccess
        }
        "omp" => {
            if let Some(mode) = read_json_mode_field(
                &home.join(".omp").join("agent").join("settings.json"),
                &["runtimeMode", "permissionMode"],
            ) {
                return mode;
            }
            RuntimeMode::FullAccess
        }
        "grok" => RuntimeMode::ApprovalRequired,
        "codex" => read_codex_config_mode(&home.join(".codex").join("config.toml"))
            .unwrap_or(RuntimeMode::ApprovalRequired),
        "claude" => {
            let mut candidates = Vec::new();
            if !cwd.as_os_str().is_empty() {
                candidates.push(cwd.join(".claude").join("settings.local.json"));
                candidates.push(cwd.join(".claude").join("settings.json"));
            }
            if !home_dir.trim().is_empty() {
                candidates.push(home.join(".claude").join("settings.local.json"));
                candidates.push(home.join(".claude").join("settings.json"));
            }
            for path in candidates {
                if let Some(mode) = read_claude_settings_mode(&path) {
                    return mode;
                }
            }
            RuntimeMode::ApprovalRequired
        }
        "antigravity" => read_json_mode_field(
            &home
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json"),
            &["permissionMode", "approvalMode"],
        )
        .unwrap_or(RuntimeMode::ApprovalRequired),
        "devin" => read_json_mode_field(
            &home.join(".config").join("devin").join("settings.json"),
            &["permissionMode", "approvalMode"],
        )
        .unwrap_or(RuntimeMode::ApprovalRequired),
        _ => RuntimeMode::ApprovalRequired,
    }
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn read_json_mode_field(path: &Path, keys: &[&str]) -> Option<RuntimeMode> {
    let value = read_json_file(path)?;
    for key in keys {
        if let Some(raw) = value.get(*key).and_then(Value::as_str)
            && let Some(mode) = parse_runtime_mode(raw)
        {
            return Some(mode);
        }
    }
    None
}

fn read_codex_config_mode(path: &Path) -> Option<RuntimeMode> {
    let text = std::fs::read_to_string(path).ok()?;
    let table: toml::Table = text.parse().ok()?;
    let policy = table.get("approval_policy")?.as_str()?;
    parse_runtime_mode(policy)
}

fn read_claude_settings_mode(path: &Path) -> Option<RuntimeMode> {
    let value = read_json_file(path)?;
    let raw = value
        .get("permissions")?
        .get("defaultMode")?
        .as_str()
        .unwrap_or("");
    parse_runtime_mode(raw)
}

/// 协议枚举 → CLI 字符串（基线 `runtimeModeToString`）。
pub fn runtime_mode_to_string(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::AutoAcceptEdits => "auto-accept-edits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "full-access",
        _ => "approval-required",
    }
}

/// 协议枚举 → Claude `--permission-mode`（基线 `mapClaudePermissionMode`）。
pub fn map_claude_permission_mode(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::AutoAcceptEdits => "acceptEdits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "bypassPermissions",
        _ => "default",
    }
}

/// 协议枚举 → Codex `approval_policy`（基线 `mapCodexApprovalPolicy`）。
pub fn map_codex_approval_policy(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::FullAccess => "never",
        RuntimeMode::Auto | RuntimeMode::AutoAcceptEdits => "on-request",
        _ => "untrusted",
    }
}
