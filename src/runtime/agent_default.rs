//! 把记住的模型/思考级别应用到新会话（对照基线 `agent_default.go`）。
//!
//! 规则与基线一致，重点是「宁可什么都不改」：
//! - 记住的模型已经不在 Agent 的模型列表里时，整对配置都作废（只应用一半会
//!   悄悄改变用户意图，应用一个失效模型则会让启动失败）；
//! - 目标值与当前值一致时不做任何写入；
//! - 思考级别要夹到「该模型自己的级别列表」，没有则用会话的通用列表。

use crate::frames::{SessionConfig, SetSessionConfigRequest};
use crate::runtime::local_thinking::clamp_thinking_level;

/// 记住的 Agent 默认值。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentDefault {
    /// 模型 id。
    pub model: String,
    /// 思考级别。
    pub thinking_level: String,
}

/// 计算需要写入的配置；`None` 表示保持 Agent 自己的默认值。
///
/// 返回 `Some((model, thinking_level))` 时调用方应发起一次
/// `SetSessionConfigRequest`（`session_id` 取当前会话）。
pub fn plan_agent_default(
    config: &SessionConfig,
    default: &AgentDefault,
) -> Option<(String, String)> {
    let model = default.model.trim();
    if model.is_empty() {
        return None;
    }
    if !config.available_models.is_empty()
        && !config
            .available_models
            .iter()
            .any(|candidate| candidate.id.trim() == model)
    {
        // 模型已消失：整对作废，保留 Agent 自己的默认值。
        return None;
    }

    let mut level = default.thinking_level.trim().to_owned();
    let model_matches = config.model.trim() == model;
    if model_matches && (level.is_empty() || level == config.thinking_level) {
        return None;
    }
    if !level.is_empty() {
        let mut levels = config.available_thinking_levels.clone();
        if let Some(option) = config
            .available_models
            .iter()
            .find(|option| option.id.trim() == model)
            && !option.thinking_levels.is_empty()
        {
            levels = option.thinking_levels.clone();
        }
        if !levels.is_empty() {
            level = clamp_thinking_level(&level, &levels);
        }
    }
    if model_matches && level == config.thinking_level {
        return None;
    }
    Some((model.to_owned(), level))
}

/// 用计划结果构造配置请求；没有计划时返回 `None`。
pub fn config_request(
    config: &SessionConfig,
    default: &AgentDefault,
) -> Option<SetSessionConfigRequest> {
    let (model, thinking_level) = plan_agent_default(config, default)?;
    Some(SetSessionConfigRequest {
        session_id: config.session_id.clone(),
        model,
        thinking_level,
        runtime_mode: crate::frames::RuntimeMode::Unspecified,
    })
}

/// 应用记住的默认值：真正写入由 `apply` 完成，成功返回 `true`。
///
/// `apply` 返回错误时保留 Agent 自己的默认值（基线只记日志）。
pub fn apply_agent_default(
    config: &SessionConfig,
    default: &AgentDefault,
    apply: impl FnOnce(SetSessionConfigRequest) -> bool,
) -> bool {
    match config_request(config, default) {
        Some(request) => apply(request),
        None => false,
    }
}
