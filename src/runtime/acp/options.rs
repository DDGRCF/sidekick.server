//! ACP 模型与思考选项。优先用 configOptions，避免把思考档位拼进模型 ID。
use super::{AcpDriver, Value};
use crate::frames::{ModelOption, SessionConfig};

fn text<'a>(v: &'a Value, field: &str) -> &'a str {
    v[field].as_str().unwrap_or_default().trim()
}

fn values(option: &Value) -> impl Iterator<Item = &Value> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|item| {
            item["options"]
                .as_array()
                .map_or_else(|| std::slice::from_ref(item), Vec::as_slice)
        })
}

fn model(item: &Value, field: &str) -> Option<ModelOption> {
    let id = text(item, field);
    (!id.is_empty()).then(|| ModelOption {
        id: id.into(),
        name: text(item, "name").into(),
        ..Default::default()
    })
}

impl AcpDriver {
    pub(super) fn options(&mut self, result: &Value) -> SessionConfig {
        let mut cfg = SessionConfig::default();
        for option in result["configOptions"].as_array().into_iter().flatten() {
            let id = text(option, "id");
            let current = text(option, "currentValue");
            match (text(option, "category"), id) {
                ("model", _) | (_, "model") => {
                    self.model_option = id.into();
                    cfg.model = current.into();
                    cfg.available_models =
                        values(option).filter_map(|v| model(v, "value")).collect();
                }
                ("thought_level" | "reasoning_effort", _)
                | (_, "thought_level" | "reasoning_effort") => {
                    self.thinking_option = id.into();
                    cfg.thinking_level = current.into();
                    cfg.available_thinking_levels = values(option)
                        .map(|v| text(v, "value"))
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
                _ => {}
            }
        }
        let models = &result["models"];
        if cfg.model.is_empty() {
            for value in [text(models, "currentModelId"), text(result, "model")] {
                if !value.is_empty() {
                    cfg.model = value.into();
                    break;
                }
            }
        }
        if cfg.available_models.is_empty() {
            cfg.available_models = models["availableModels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| model(v, "modelId"))
                .collect();
        }
        if !cfg.model.is_empty() {
            if !self.model.is_empty() && self.model != cfg.model {
                self.usage = None;
            }
            self.model.clone_from(&cfg.model);
        }
        cfg
    }
}

impl super::AcpSession {
    pub(crate) fn select(
        &self,
        model: &str,
        thinking: &str,
        mode: crate::frames::RuntimeMode,
        now: i64,
    ) -> Result<SessionConfig, crate::runtime::RuntimeError> {
        use crate::runtime::RuntimeError;
        let session = self.agent.session();
        for (is_model, value) in [(true, model), (false, thinking)] {
            if value.is_empty() {
                continue;
            }
            let cfg = session.config();
            let (current, valid) = if is_model {
                (
                    cfg.model,
                    cfg.available_models.iter().any(|m| m.id == value),
                )
            } else {
                (
                    cfg.thinking_level,
                    cfg.available_thinking_levels
                        .iter()
                        .any(|level| level == value),
                )
            };
            if current == value {
                continue;
            }
            if !valid {
                return Err(RuntimeError::Unsupported("unknown ACP option".into()));
            }
            let option = self
                .agent
                .with_driver(|driver| {
                    let driver = driver.as_any_mut()?.downcast_mut::<AcpDriver>()?;
                    Some(if is_model {
                        driver.model_option.clone()
                    } else {
                        driver.thinking_option.clone()
                    })
                })
                .ok_or(RuntimeError::Closed)?;
            let sid = session.conversation_id();
            let (method, params) = if !option.is_empty() {
                (
                    "session/set_config_option",
                    serde_json::json!({"sessionId":sid,"configId":option,"value":value}),
                )
            } else if is_model {
                (
                    "session/set_model",
                    serde_json::json!({"sessionId":sid,"modelId":value}),
                )
            } else {
                return Err(RuntimeError::Unsupported("missing ACP option".into()));
            };
            let id = self.agent.next_request_id();
            let line = serde_json::json!({"jsonrpc":"2.0","id":id.to_string(),"method":method,"params":params});
            let response = self
                .agent
                .rpc_request(&line.to_string(), id, self.timeout)?;
            let result = response
                .get("result")
                .filter(|_| response.get("error").is_none())
                .ok_or_else(|| RuntimeError::Unsupported("ACP option rejected".into()))?;
            self.agent.with_driver(|driver| {
                if let Some(driver) = driver
                    .as_any_mut()
                    .and_then(|v| v.downcast_mut::<AcpDriver>())
                {
                    let mut options = driver.options(result);
                    if method == "session/set_model" && options.model.is_empty() {
                        options.model = value.into();
                        driver.model.clone_from(&options.model);
                    }
                    session.apply_options(options);
                }
            });
            let actual = session.config();
            if (if is_model {
                actual.model
            } else {
                actual.thinking_level
            }) != value
            {
                return Err(RuntimeError::Unsupported("ACP option not confirmed".into()));
            }
        }
        if mode == crate::frames::RuntimeMode::Unspecified {
            Ok(session.config())
        } else {
            Ok(session.configure("", "", mode, now))
        }
    }
}
