//! 手机默认模型/思考级别偏好的 RPC 处理（对照基线 `agent_defaults_rpc.go`）。

use crate::bridge::agent_defaults::AgentDefaultStore;
use crate::bridge::service_logic::ServiceError;
use crate::config::BridgeConfig;
use crate::frames::{
    AgentDefault, AgentDefaultResponse, ClearAgentDefaultRequest, ErrorCode, SetAgentDefaultRequest,
};
use crate::runtime::local_thinking::canonical_tool;

/// 归一化并校验工具名（必须在允许名单内）。
///
/// # Errors
/// 工具名归一化后为空或不在允许名单时返回 `FORBIDDEN`。
pub fn validate_agent_default_tool(
    config: &BridgeConfig,
    raw_tool: &str,
) -> Result<String, ServiceError> {
    let canonical = canonical_tool(raw_tool);
    if canonical.is_empty() || !config.validate_tool(&canonical) {
        return Err(ServiceError::new(
            ErrorCode::Forbidden,
            "tool is not allowlisted",
        ));
    }
    Ok(canonical)
}

/// 读取默认偏好；未保存过时返回仅带工具名的空默认（不是错误）。
///
/// # Errors
/// 工具名不在允许名单时返回错误。
pub fn get_agent_default(
    config: &BridgeConfig,
    store: &AgentDefaultStore,
    raw_tool: &str,
) -> Result<AgentDefaultResponse, ServiceError> {
    let tool = validate_agent_default_tool(config, raw_tool)?;
    let default = store.get(&tool).unwrap_or_else(|| AgentDefault {
        tool: tool.clone(),
        ..Default::default()
    });
    Ok(AgentDefaultResponse {
        default: Some(Box::new(default)),
    })
}

/// 保存手机选择的模型/思考级别对（供后续新会话使用）。
///
/// # Errors
/// 请求缺失、工具不在允许名单、模型为空或落盘失败时返回错误。
pub fn set_agent_default(
    config: &BridgeConfig,
    store: &mut AgentDefaultStore,
    request: Option<&SetAgentDefaultRequest>,
) -> Result<AgentDefaultResponse, ServiceError> {
    let Some(request) = request else {
        return Err(ServiceError::new(
            ErrorCode::InvalidArgument,
            "set_agent_default request required",
        ));
    };
    let tool = validate_agent_default_tool(config, &request.tool)?;
    let model = request.model.trim();
    if model.is_empty() {
        return Err(ServiceError::new(
            ErrorCode::InvalidArgument,
            "model required",
        ));
    }
    let stored = store
        .set(&tool, model, &request.thinking_level)
        .map_err(|error| ServiceError::new(ErrorCode::Internal, error))?;
    Ok(AgentDefaultResponse {
        default: Some(Box::new(stored)),
    })
}

/// 清除保存的偏好，让后续会话重新跟随工具自身配置。
///
/// # Errors
/// 请求缺失、工具不在允许名单或落盘失败时返回错误。
pub fn clear_agent_default(
    config: &BridgeConfig,
    store: &mut AgentDefaultStore,
    request: Option<&ClearAgentDefaultRequest>,
) -> Result<AgentDefaultResponse, ServiceError> {
    let Some(request) = request else {
        return Err(ServiceError::new(
            ErrorCode::InvalidArgument,
            "clear_agent_default request required",
        ));
    };
    let tool = validate_agent_default_tool(config, &request.tool)?;
    store
        .clear(&tool)
        .map_err(|error| ServiceError::new(ErrorCode::Internal, error))?;
    Ok(AgentDefaultResponse {
        default: Some(Box::new(AgentDefault {
            tool,
            ..Default::default()
        })),
    })
}
