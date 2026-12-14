//! RPC 会话配置桥（对照基线 `runtime_bridge.go` 的纯逻辑部分）。
//!
//! 原生 RPC 会话的配置由运行期直接给出；旧的 tmux/pi 会话只能靠 sideband
//! 快照（`.state.json`）与命令文件（`.cmd.jsonl`）沟通。这里实现 sideband
//! 快照解析、命令写入、写入后的「乐观覆盖」以及审批决策校验。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::{
    ErrorCode, ModelOption, RuntimeRequest, RuntimeRequestKind, RuntimeRequestOption,
    SessionConfig, SetSessionConfigRequest,
};
use crate::state;

/// sideband 快照缺失时的思考级别兜底。
pub const DEFAULT_THINKING_LEVELS: [&str; 5] = ["off", "minimal", "low", "medium", "high"];
/// sideband 快照文件名后缀。
pub const STATE_SUFFIX: &str = ".state.json";
/// sideband 命令文件名后缀。
pub const COMMAND_SUFFIX: &str = ".cmd.jsonl";

/// 会话的 control 文件路径（来自状态记录的 `conversation.data["control"]`）。
pub fn control_path_for_session(state_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if state_dir.as_os_str().is_empty() {
        return None;
    }
    let Ok(records) = state::list(state_dir) else {
        return None;
    };
    for record in records {
        if record.key != session_id {
            continue;
        }
        let Some(conversation) = record.conversation else {
            continue;
        };
        if let Some(Value::String(path)) = conversation.data.get("control")
            && !path.is_empty()
        {
            return Some(PathBuf::from(path));
        }
    }
    None
}

/// 兄弟文件名：`x.json` → `x<SUFFIX>`。
pub fn sibling_control_file(control_path: &Path, suffix: &str) -> PathBuf {
    let text = control_path.to_string_lossy();
    match text.strip_suffix(".json") {
        Some(stem) => PathBuf::from(format!("{stem}{suffix}")),
        None => PathBuf::from(format!("{text}{suffix}")),
    }
}

/// sideband 快照里的一条模型选项。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotModel {
    /// 模型 id。
    pub id: String,
    /// Provider。
    pub provider: String,
    /// 显示名。
    pub name: String,
    /// 是否支持推理。
    pub reasoning: bool,
    /// 该模型支持的思考级别。
    pub thinking_levels: Vec<String>,
}

/// pi sideband 快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PiSnapshot {
    /// 当前模型。
    pub model: String,
    /// 当前思考级别。
    pub thinking_level: String,
    /// 可选思考级别。
    pub available_thinking_levels: Vec<String>,
    /// 可选模型。
    pub available_models: Vec<SnapshotModel>,
}

/// 解析 pi 的 sideband 快照 JSON。
///
/// # Errors
/// JSON 非法时返回错误描述。
pub fn parse_pi_snapshot(raw: &[u8]) -> Result<PiSnapshot, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|error| format!("decode pi snapshot: {error}"))?;
    let text = |value: Option<&Value>| -> String {
        value.and_then(Value::as_str).unwrap_or("").to_owned()
    };
    let levels = |value: Option<&Value>| -> Vec<String> {
        value
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let models = parsed
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_object().map(|entry| SnapshotModel {
                        id: text(entry.get("id")),
                        provider: text(entry.get("provider")),
                        name: text(entry.get("name")),
                        reasoning: entry
                            .get("reasoning")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        thinking_levels: levels(entry.get("thinkingLevels")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(PiSnapshot {
        model: text(parsed.get("model")),
        thinking_level: text(parsed.get("thinkingLevel")),
        available_thinking_levels: levels(parsed.get("availableThinkingLevels")),
        available_models: models,
    })
}

/// 把 sideband 快照转成会话配置（基线的 legacy tmux/pi 回退路径）。
pub fn config_from_pi_snapshot(session_id: &str, snapshot: &PiSnapshot) -> SessionConfig {
    let mut config = SessionConfig {
        session_id: session_id.to_owned(),
        supports_interrupt: true,
        model: snapshot.model.clone(),
        thinking_level: snapshot.thinking_level.clone(),
        ..Default::default()
    };
    let mut levels = snapshot.available_thinking_levels.clone();
    if levels.is_empty() {
        levels = DEFAULT_THINKING_LEVELS
            .iter()
            .map(|level| (*level).to_owned())
            .collect();
    }
    config.available_thinking_levels = levels.clone();
    for model in &snapshot.available_models {
        let mut model_levels = model.thinking_levels.clone();
        if model_levels.is_empty() {
            model_levels = levels.clone();
        }
        let is_current = model.id == snapshot.model;
        if is_current && !model.thinking_levels.is_empty() {
            config.available_thinking_levels = model.thinking_levels.clone();
        }
        config.available_models.push(ModelOption {
            id: model.id.clone(),
            provider: model.provider.clone(),
            name: model.name.clone(),
            reasoning: model.reasoning,
            thinking_levels: model_levels,
            current: is_current,
        });
    }
    config
}

/// 一行 `.cmd.jsonl` 命令（`set_model` 优先于 `set_thinking_level`）。
pub fn config_command_line(request: &SetSessionConfigRequest) -> Option<String> {
    if !request.model.is_empty() {
        let payload = serde_json::json!({
            "type": "set_model",
            "model": request.model,
            "thinkingLevel": request.thinking_level,
        });
        return serde_json::to_string(&payload).ok();
    }
    if !request.thinking_level.is_empty() {
        let payload = serde_json::json!({
            "type": "set_thinking_level",
            "level": request.thinking_level,
        });
        return serde_json::to_string(&payload).ok();
    }
    None
}

/// 把刚写入的命令乐观覆盖到快照上，避免调用方立刻读回旧值。
pub fn overlay_config_request(config: &mut SessionConfig, request: &SetSessionConfigRequest) {
    if !request.model.is_empty() {
        config.model = request.model.clone();
        for option in &mut config.available_models {
            option.current = option.id == request.model;
            if option.current && !option.thinking_levels.is_empty() {
                config.available_thinking_levels = option.thinking_levels.clone();
            }
        }
    }
    if !request.thinking_level.is_empty() {
        config.thinking_level = request.thinking_level.clone();
    }
}

/// 审批决策校验：非取消的审批必须命中已提供的选项。
///
/// # Errors
/// 决策未被提供时返回 INVALID_ARGUMENT（与基线文案一致）。
pub fn validate_approval_decision(
    pending: &RuntimeRequest,
    decision: &str,
    cancelled: bool,
) -> Result<(), (ErrorCode, String)> {
    if cancelled || pending.kind != RuntimeRequestKind::Approval {
        return Ok(());
    }
    let offered = pending
        .approval_options
        .iter()
        .any(|option: &RuntimeRequestOption| !decision.is_empty() && option.id == decision);
    if offered {
        return Ok(());
    }
    Err((
        ErrorCode::InvalidArgument,
        "approval decision was not offered".to_owned(),
    ))
}

/// 从待处理请求里按 id 找目标。
pub fn find_pending_request(
    pending: &[RuntimeRequest],
    request_id: &str,
) -> Option<RuntimeRequest> {
    pending
        .iter()
        .find(|candidate| candidate.request_id == request_id)
        .cloned()
}

/// 校验 `respond` 请求的必填字段。
///
/// # Errors
/// `session_id`/`request_id` 为空时返回 INVALID_ARGUMENT。
pub fn validate_respond_request(
    session_id: &str,
    request_id: &str,
) -> Result<(), (ErrorCode, String)> {
    if session_id.trim().is_empty() || request_id.trim().is_empty() {
        return Err((
            ErrorCode::InvalidArgument,
            "session_id and request_id required".to_owned(),
        ));
    }
    Ok(())
}
