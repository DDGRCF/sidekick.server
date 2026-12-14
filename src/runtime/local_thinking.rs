//! Agent 本地配置里的思考级别与默认模型（对照基线 `local_thinking.go`）。
//!
//! Agent 通过 RPC 已经会报告当前值，这个模块只覆盖 RPC 覆盖不到的两个场景：
//! - 全新会话：Agent 还没回放转录，Bridge 得先决定初始思考级别；
//! - 某些 ACP 实现不回传思考级别。
//!
//! 读的是各 CLI 自己的配置文件（JSON 或 TOML，按扩展名判断），因此手机上看到
//! 的就是用户在桌面端配置的那一套，不需要第二处同步。

use std::path::{Path, PathBuf};

use serde_json::Value;

/// 思考级别排序（未知级别返回 -1）。与基线 `thinkingLevelRank` 一致。
pub fn thinking_level_rank(level: &str) -> i32 {
    match level.trim().to_lowercase().as_str() {
        "" | "off" | "none" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        _ => -1,
    }
}

/// 只接受运行时可理解的级别；拼错的配置项当作「没配」。
pub fn normalize_level(raw: &str) -> String {
    let trimmed = raw.trim().to_lowercase();
    if thinking_level_rank(&trimmed) < 0 {
        String::new()
    } else {
        trimmed
    }
}

/// 工具名归一化：`agy` → `antigravity`。
pub fn canonical_tool(tool: &str) -> String {
    let lowered = tool.trim().to_lowercase();
    if lowered == "agy" {
        "antigravity".to_owned()
    } else {
        lowered
    }
}

/// 每个工具承载默认思考级别的配置键（先命中先用）。
fn thinking_level_keys(tool: &str) -> &'static [&'static str] {
    match tool {
        "pi" | "omp" => &["defaultThinkingLevel", "thinkingLevel"],
        "codex" => &["model_reasoning_effort", "reasoning_effort"],
        "claude" => &["effortLevel", "modelSettings.effortLevel"],
        "antigravity" | "gemini" | "devin" | "grok" => {
            &["thoughtLevel", "thinkingLevel", "reasoningEffort"]
        }
        _ => &[],
    }
}

/// 承载默认模型的配置键。
fn model_keys(tool: &str) -> &'static [&'static str] {
    match tool {
        "pi" | "omp" => &["defaultModel", "model"],
        "codex" => &["model"],
        _ => &[],
    }
}

/// 工具的候选配置文件（优先级从高到低）。返回空表示该工具不走本地文件。
pub fn local_config_paths(tool: &str, cwd: &Path, home: &Path) -> Vec<PathBuf> {
    match tool {
        "pi" => vec![
            cwd.join(".pi").join("agent").join("settings.json"),
            home.join(".pi").join("agent").join("settings.json"),
        ],
        "omp" => vec![
            cwd.join(".omp").join("agent").join("settings.json"),
            home.join(".omp").join("agent").join("settings.json"),
        ],
        "codex" => vec![
            cwd.join(".codex").join("config.toml"),
            home.join(".codex").join("config.toml"),
        ],
        "claude" => vec![
            cwd.join(".claude").join("settings.local.json"),
            cwd.join(".claude").join("settings.json"),
            home.join(".claude").join("settings.local.json"),
            home.join(".claude").join("settings.json"),
        ],
        "antigravity" | "gemini" => vec![
            home.join(".gemini")
                .join("antigravity-cli")
                .join("settings.json"),
        ],
        "devin" => vec![
            cwd.join(".devin").join("settings.json"),
            home.join(".config").join("devin").join("settings.json"),
        ],
        "grok" => vec![home.join(".grok").join("settings.json")],
        _ => Vec::new(),
    }
}

/// 读配置：按扩展名分流 JSON / TOML，统一成 JSON 值；读不到或格式错误返回 `None`。
fn read_config(path: &Path) -> Option<Value> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    if extension.eq_ignore_ascii_case("toml") {
        let parsed: toml::Table = text.parse().ok()?;
        return serde_json::to_value(parsed).ok();
    }
    serde_json::from_str(&text).ok()
}

/// 取点号分隔的嵌套字段（如 `modelSettings.<model>.effortLevel`）。
fn dotted_string(value: &Value, key: &str) -> String {
    let mut current = value;
    for part in key.split('.') {
        match current.get(part) {
            Some(next) => current = next,
            None => return String::new(),
        }
    }
    current.as_str().unwrap_or("").to_owned()
}

/// 在已读配置里按候选键找第一个「真实存在」的级别。
fn first_known_level(value: &Value, keys: &[&str], model: &str) -> String {
    for key in keys {
        if !model.is_empty() {
            let nested = format!("modelSettings.{model}.{key}");
            let level = normalize_level(&dotted_string(value, &nested));
            if !level.is_empty() {
                return level;
            }
        }
        let level = normalize_level(&dotted_string(value, key));
        if !level.is_empty() {
            return level;
        }
    }
    String::new()
}

fn home_or_default(home: &str, fallback: &std::path::Path) -> PathBuf {
    let trimmed = home.trim();
    if trimmed.is_empty() {
        fallback.to_path_buf()
    } else {
        PathBuf::from(trimmed)
    }
}

/// 在工具的候选配置文件里查找思考级别（找不到返回空串）。
pub fn lookup_thinking_level(tool: &str, cwd: &Path, home: &str, model: &str) -> String {
    let keys = thinking_level_keys(tool);
    if keys.is_empty() {
        return String::new();
    }
    let home = home_or_default(home, cwd);
    for path in local_config_paths(tool, cwd, &home) {
        let Some(config) = read_config(&path) else {
            continue;
        };
        let level = first_known_level(&config, keys, model);
        if !level.is_empty() {
            return level;
        }
    }
    String::new()
}

/// 查找工具配置里的默认模型（找不到返回空串）。
pub fn lookup_local_model(tool: &str, cwd: &Path, home: &str) -> String {
    let keys = model_keys(tool);
    if keys.is_empty() {
        return String::new();
    }
    let home = home_or_default(home, cwd);
    for path in local_config_paths(tool, cwd, &home) {
        let Some(config) = read_config(&path) else {
            continue;
        };
        for key in keys {
            let model = dotted_string(&config, key);
            if !model.trim().is_empty() {
                return model.trim().to_owned();
            }
        }
    }
    String::new()
}

/// Bridge 配置的思考级别覆盖（每个工具的条目优先于全局默认）。
///
/// 未知级别被忽略，避免 `config.toml` 里的拼写错误把会话级别清空。
pub fn resolve_thinking_override(
    tool: &str,
    override_level: &str,
    tool_overrides: &std::collections::BTreeMap<String, String>,
) -> String {
    let canonical = canonical_tool(tool);
    for (key, value) in tool_overrides {
        if canonical_tool(key) == canonical {
            let level = normalize_level(value);
            if !level.is_empty() {
                return level;
            }
        }
    }
    normalize_level(override_level)
}

/// 新会话的默认思考级别：显式覆盖 > Agent 自己的配置 > RPC 报告值。
pub fn resolve_local_default_thinking_level(
    tool: &str,
    cwd: &Path,
    model: &str,
    override_level: &str,
    tool_overrides: &std::collections::BTreeMap<String, String>,
    home_dir: &str,
    rpc_reported: &str,
) -> String {
    let override_level = resolve_thinking_override(tool, override_level, tool_overrides);
    if !override_level.is_empty() {
        return override_level;
    }
    let home = home_or_default(home_dir, cwd);
    let level = lookup_thinking_level(&canonical_tool(tool), cwd, &home.to_string_lossy(), model);
    if !level.is_empty() {
        return level;
    }
    rpc_reported.trim().to_lowercase()
}

/// 把级别夹到 Agent 支持的列表里（对照基线 `clampThinkingLevel`）。
///
/// 列表为空时原样返回；命中大小写不敏感等同项时返回列表里的写法；未知级别
/// 返回列表第一项；否则先找最近的更高等级，再找最近的更低等级。
pub fn clamp_thinking_level(current: &str, allowed: &[String]) -> String {
    if allowed.is_empty() {
        return current.to_owned();
    }
    let trimmed = current.trim();
    for level in allowed {
        if level.eq_ignore_ascii_case(trimmed) {
            return level.clone();
        }
    }
    let want_rank = thinking_level_rank(trimmed);
    if want_rank < 0 {
        return allowed[0].clone();
    }
    let mut up_best: Option<(i32, String)> = None;
    let mut down_best: Option<(i32, String)> = None;
    for level in allowed {
        let rank = thinking_level_rank(level);
        if rank < 0 {
            continue;
        }
        if rank >= want_rank
            && up_best
                .as_ref()
                .map(|(best, _)| rank < *best)
                .unwrap_or(true)
        {
            up_best = Some((rank, level.clone()));
        }
        if rank <= want_rank
            && down_best
                .as_ref()
                .map(|(best, _)| rank > *best)
                .unwrap_or(true)
        {
            down_best = Some((rank, level.clone()));
        }
    }
    if let Some((_, level)) = up_best {
        return level;
    }
    if let Some((_, level)) = down_best {
        return level;
    }
    allowed[0].clone()
}
