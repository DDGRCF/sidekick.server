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

pub(super) struct ParsedOptions {
    pub(super) config: SessionConfig,
    pub(super) placeholder: bool,
}

impl AcpDriver {
    pub(super) fn options(&mut self, result: &Value) -> ParsedOptions {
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
        self.native_catalog |= !cfg.available_models.is_empty();
        // Agy 加载期间可能只给内部占位键。只有目录明确列出时才将其视为可选 ID。
        let placeholder = self.spec == super::AcpSpec::ANTIGRAVITY
            && cfg.model.starts_with("MODEL_PLACEHOLDER_")
            && !cfg
                .available_models
                .iter()
                .any(|model| model.id == cfg.model);
        if placeholder {
            cfg.model.clear();
            self.model_needs_confirmation = true;
        }
        for (item, key) in models["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| (v, "modelId"))
            .chain(
                result["configOptions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|o| text(o, "id") == "model" || text(o, "category") == "model")
                    .flat_map(values)
                    .map(|v| (v, "value")),
            )
        {
            let id = text(item, key);
            if !id.is_empty()
                && id.len() <= 256
                && self.windows.len() < 512
                && let Some(size) = item["contextWindow"].as_u64().filter(|n| *n > 0)
            {
                self.windows.insert(id.into(), size);
            }
        }
        if !cfg.model.is_empty() {
            if self.model != cfg.model {
                self.recovery.invalidate();
            }
            if !self.model.is_empty() && self.model != cfg.model {
                cfg.context_usage = self.switched_usage(result, &cfg.model);
            }
            self.model_needs_confirmation = false;
            self.model.clone_from(&cfg.model);
        }
        ParsedOptions {
            config: cfg,
            placeholder,
        }
    }
}

impl super::AcpSession {
    pub(crate) fn select(
        &self,
        model: &str,
        thinking: &str,
    ) -> Result<SessionConfig, crate::runtime::RuntimeError> {
        use crate::runtime::RuntimeError;
        let _guard = self
            .configuring
            .try_lock()
            .map_err(|_| RuntimeError::Unsupported("模型配置正在切换".into()))?;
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
            let (option, needs_confirmation) = self
                .agent
                .with_driver(|driver| {
                    let driver = driver.as_any_mut()?.downcast_mut::<AcpDriver>()?;
                    Some(if is_model {
                        (driver.model_option.clone(), driver.model_needs_confirmation)
                    } else {
                        (driver.thinking_option.clone(), false)
                    })
                })
                .ok_or(RuntimeError::Closed)?;
            if current == value && !needs_confirmation {
                continue;
            }
            if !valid {
                return Err(RuntimeError::Unsupported("unknown ACP option".into()));
            }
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
                    // 恢复初期的配置推送和 RPC 回包可能交错。仅当这个会话已推送
                    // 所请求的新模型，且回包恰好仍是切换前的值时，保留推送。
                    if is_model
                        && current != value
                        && driver.model == value
                        && !driver.model_needs_confirmation
                        && result["configOptions"].as_array().is_some_and(|items| {
                            items.iter().any(|item| {
                                text(item, "id") == option
                                    && !option.is_empty()
                                    && text(item, "currentValue") == current
                            })
                        })
                    {
                        return;
                    }
                    let was_unknown = driver.model.is_empty();
                    let parsed = driver.options(result);
                    if parsed.placeholder {
                        return;
                    }
                    let mut options = parsed.config;
                    if method == "session/set_model" && options.model.is_empty() {
                        if driver.model != current && driver.model != value {
                            return;
                        }
                        let mut confirmed = result.clone();
                        if confirmed.is_null() {
                            confirmed = serde_json::json!({});
                        }
                        if !confirmed.is_object() {
                            return;
                        }
                        confirmed["model"] = Value::String(value.into());
                        options = driver.options(&confirmed).config;
                    }
                    if is_model && was_unknown && !options.model.is_empty() {
                        options.context_usage = driver.switched_usage(result, &options.model);
                    }
                    session.apply_options(options);
                }
            });
            if needs_confirmation
                && self.agent.with_driver(|driver| {
                    driver
                        .as_any_mut()
                        .and_then(|v| v.downcast_mut::<AcpDriver>())
                        .is_none_or(|d| d.model_needs_confirmation)
                })
            {
                return Err(RuntimeError::Unsupported("ACP model not confirmed".into()));
            }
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
        Ok(session.config())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AcpSession, AcpSpec};
    use crate::runtime::{ChildProcess, LaunchSpec, RuntimeError};
    use serde_json::{Value, json};
    use std::io::{BufReader, PipeWriter, Write};
    use std::time::Duration;

    struct FakeAgy {
        writer: PipeWriter,
        catalog: Value,
        response: Value,
        method: &'static str,
    }
    impl ChildProcess for FakeAgy {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            let request: Value = serde_json::from_str(line).map_err(|_| RuntimeError::Closed)?;
            let mut reply = match request["method"].as_str() {
                Some("initialize") => json!({"result":{"protocolVersion":1}}),
                Some("initialized") => return Ok(()),
                Some("session/load") => json!({"result":self.catalog}),
                Some(method) => {
                    assert_eq!(method, self.method);
                    let params = &request["params"];
                    assert_eq!(params["sessionId"], "restored");
                    if method == "session/set_model" {
                        assert_eq!(params["modelId"], "new");
                    } else {
                        assert_eq!(params["configId"], "model");
                        assert_eq!(params["value"], "new");
                    }
                    if let Some(update) = self.response.get("beforeReply") {
                        let event = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"restored","update":update}});
                        writeln!(self.writer, "{event}").map_err(|_| RuntimeError::Closed)?;
                    }
                    self.response.clone()
                }
                None => return Err(RuntimeError::Closed),
            };
            reply["id"] = request["id"].clone();
            writeln!(self.writer, "{reply}").map_err(|_| RuntimeError::Closed)
        }
        fn kill(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }
    }

    fn start_fake(
        catalog: Value,
        response: Value,
        method: &'static str,
        initial_messages: Vec<crate::frames::Message>,
    ) -> Result<std::sync::Arc<AcpSession>, Box<dyn std::error::Error>> {
        let (reader, writer) = std::io::pipe()?;
        let spec = LaunchSpec {
            sid: "agy test".into(),
            tool: "antigravity".into(),
            cwd: "/tmp".into(),
            instance_id: "test".into(),
            resume_conversation: "restored".into(),
            initial_messages,
            now_ms: 1,
        };
        AcpSession::start(
            spec,
            AcpSpec::ANTIGRAVITY,
            Box::new(FakeAgy {
                writer,
                catalog,
                response,
                method,
            }),
            Box::new(BufReader::new(reader)),
            Duration::from_secs(2),
        )
        .map_err(Into::into)
    }

    #[test]
    fn late_catalog_fills_window_without_resetting_count() -> Result<(), Box<dyn std::error::Error>>
    {
        let session = start_fake(
            json!({"model":"custom","usage":{"used":321}}),
            json!({}),
            "",
            Vec::new(),
        )?;
        let agent = session.agent();
        let update = json!({"sessionUpdate":"config_option_update","configOptions":[
            {"id":"model","currentValue":"custom","options":[{"value":"custom","contextWindow":4096}]}
        ]});
        let events = agent.with_driver(|d| {
            d.on_json(
                json!({"method":"session/update","params":{"update":update}}),
                1,
            )
        });
        agent.apply(events, 1);
        let usage = agent
            .session()
            .config()
            .context_usage
            .ok_or("missing usage")?;
        session.close("test");
        assert_eq!((usage.used_tokens, usage.max_tokens), (321, 4096));
        Ok(())
    }

    #[test]
    fn agy_placeholder_cannot_replace_confirmed_model() -> Result<(), Box<dyn std::error::Error>> {
        let session = start_fake(
            json!({"model":"custom","usage":{"used":321,"size":4096}}),
            json!({}),
            "",
            Vec::new(),
        )?;
        let agent = session.agent();
        let update = json!({"sessionUpdate":"config_option_update","usage":{"used":999,"size":1024},"configOptions":[
            {"id":"model","currentValue":"MODEL_PLACEHOLDER_M532","options":[]}
        ]});
        let events = agent.with_driver(|d| {
            d.on_json(
                json!({"method":"session/update","params":{"update":update}}),
                1,
            )
        });
        agent.apply(events, 1);
        let cfg = agent.session().config();
        session.close("test");
        assert_eq!(cfg.model, "custom");
        assert_eq!(cfg.context_usage.ok_or("missing usage")?.used_tokens, 321);
        Ok(())
    }

    #[test]
    fn live_catalog_supersedes_fallback_and_survives_late_results()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = start_fake(json!({"model":"custom"}), json!({}), "", Vec::new())?;
        let agent = session.agent();
        let publish = |id: &str| {
            super::super::agy_catalog::publish(
                &agent,
                &[crate::frames::ModelOption {
                    id: id.into(),
                    ..Default::default()
                }],
            )
        };
        publish("first");
        publish("second");
        assert_eq!(agent.session().config().available_models[0].id, "second");
        let update = json!({"sessionUpdate":"config_option_update","configOptions":[
            {"id":"model","currentValue":"custom","options":[{"value":"custom"}]}
        ]});
        agent.apply(
            agent.with_driver(|d| {
                d.on_json(
                    json!({"method":"session/update","params":{"update":update}}),
                    1,
                )
            }),
            1,
        );
        publish("stale");
        assert_eq!(agent.session().config().available_models[0].id, "custom");
        session.close("test");
        Ok(())
    }

    #[test]
    fn failed_executor_allows_explicit_reselection() -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime::driver::Driver;
        let config = json!({"configOptions":[{"id":"model","currentValue":"new","options":[{"value":"new"}]}]});
        let session = start_fake(
            config,
            json!({"error":{"code":-32602}}),
            "session/set_config_option",
            Vec::new(),
        )?;
        assert!(session.select("new", "").is_ok());
        session.agent.with_driver(|d| {
            if let Some(driver) = d.as_any_mut().and_then(|d| d.downcast_mut::<super::AcpDriver>()) {
                driver.active_prompt = Some(super::super::ActivePrompt { id:"turn".into(), input:None, segment:0 });
                driver.text = "⚠ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M532: model not found".into();
                let _ = driver.on_json(json!({"id":"turn","result":{"stopReason":"end_turn"}}), 1);
            }
        });
        assert!(
            session.select("new", "").is_err(),
            "不能把失效的同名模型直接当成已确认"
        );
        session.close("test");
        Ok(())
    }

    #[test]
    fn restore_selection_preserves_newer_native_confirmation()
    -> Result<(), Box<dyn std::error::Error>> {
        let config = |current: &str| json!({"id":"model","currentValue":current,"options":[{"value":"old"},{"value":"new"}]});
        let session = start_fake(
            json!({"configOptions":[config("old")]}),
            json!({"beforeReply":{"sessionUpdate":"config_option_update","configOptions":[config("new")]},
                   "result":{"configOptions":[config("old")]}}),
            "session/set_config_option",
            Vec::new(),
        )?;
        let selected = session.select("new", "");
        session.close("test");
        assert_eq!(selected?.model, "new");
        Ok(())
    }

    #[test]
    fn restored_legacy_selection_accepts_newly_advertised_config()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = start_fake(
            json!({"models":{"currentModelId":"old","availableModels":[{"modelId":"new"}]}}),
            json!({"beforeReply":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","currentValue":"old","options":[{"value":"new"}]}]},
                   "result":{}}),
            "session/set_model",
            Vec::new(),
        )?;
        assert_eq!(session.select("new", "")?.model, "new");
        session.close("test");
        Ok(())
    }

    #[test]
    fn historical_selection_needs_live_confirmation() -> Result<(), Box<dyn std::error::Error>> {
        for result in [json!({}), json!({"model":"new"})] {
            let session = start_fake(
                json!({"configOptions":[{"id":"model","options":[{"value":"new"}]}]}),
                json!({"result":result}),
                "session/set_config_option",
                vec![crate::frames::Message {
                    seq: 1,
                    role: crate::frames::Role::Assistant,
                    model: "new".into(),
                    ..Default::default()
                }],
            )?;
            assert_eq!(session.agent().session().config().model, "new");
            assert_eq!(session.select("new", "").is_ok(), result["model"] == "new");
            session.close("test");
        }
        Ok(())
    }

    #[test]
    fn unknown_to_supported_resolves_window() -> Result<(), Box<dyn std::error::Error>> {
        let session = start_fake(
            json!({"models":{"availableModels":[{"modelId":"new","contextWindow":1000}]}}),
            json!({"result":{}}),
            "session/set_model",
            Vec::new(),
        )?;
        let usage = session
            .select("new", "")?
            .context_usage
            .ok_or("window missing")?;
        assert_eq!((usage.max_tokens, usage.percent), (1000, -1));
        session.close("test");
        Ok(())
    }

    #[test]
    fn agy_selection_checks_the_response_on_both_routes() -> Result<(), Box<dyn std::error::Error>>
    {
        let config = |current: &str| json!({"configOptions":[{"id":"model","currentValue":current,"options":[{"value":"old"},{"value":"new"}]}]});
        for (method, response, expected) in [
            (
                "session/set_config_option",
                json!({"result":{"configOptions":config("new")["configOptions"],"contextWindow":8192,"usage":{"used":1024}}}),
                true,
            ),
            (
                "session/set_config_option",
                json!({"result":config("old")}),
                false,
            ),
            (
                "session/set_config_option",
                json!({"error":{"code":-32602}}),
                false,
            ),
            ("session/set_model", json!({"result":{}}), true),
            (
                "session/set_model",
                json!({"result":{"model":"old"}}),
                false,
            ),
            ("session/set_model", json!({"error":{"code":-32602}}), false),
        ] {
            let catalog = if method == "session/set_model" {
                json!({"models":{"currentModelId":"old","availableModels":[{"modelId":"old"},{"modelId":"new","contextWindow":8192}]}})
            } else {
                config("old")
            };
            let session = start_fake(catalog, response, method, Vec::new())?;
            let result = session.select("new", "");
            assert_eq!(result.is_ok(), expected, "{method}");
            assert_eq!(
                session.agent().session().config().model,
                if expected { "new" } else { "old" }
            );
            if expected {
                let usage = result?
                    .context_usage
                    .ok_or("missing context after switch")?;
                assert_eq!(usage.max_tokens, 8192);
                if method == "session/set_config_option" {
                    assert_eq!(usage.used_tokens, 1024);
                }
            }
            session.close("test");
        }
        Ok(())
    }
}
