//! Codex 会话自己的模型目录。慢查询不阻塞启动、用户输入或配置读取。

use super::{CodexDriver, CodexSession};
use crate::frames::{ModelOption, RuntimeMode, SessionConfig};
use crate::runtime::RuntimeError;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn pages(mut read: impl FnMut(Option<&str>) -> Option<Value>) -> Option<Vec<ModelOption>> {
    let mut models = Vec::new();
    let mut ids = HashSet::new();
    let mut seen = HashSet::new();
    let mut cursor = None;
    for _ in 0..8 {
        let response = read(cursor.as_deref())?;
        let page = &response["result"];
        for item in page["data"].as_array()? {
            let id = item["model"].as_str()?.trim();
            if id.is_empty() || item["hidden"] == true || !ids.insert(id.to_owned()) {
                continue;
            }
            if models.len() >= 512 {
                return None;
            }
            let levels: Vec<_> = item["supportedReasoningEfforts"]
                .as_array()?
                .iter()
                .filter_map(|v| v["reasoningEffort"].as_str().map(str::to_owned))
                .collect();
            models.push(ModelOption {
                id: id.to_owned(),
                name: item["displayName"].as_str().unwrap_or(id).to_owned(),
                reasoning: !levels.is_empty(),
                thinking_levels: levels,
                ..Default::default()
            });
        }
        if page["nextCursor"].is_null() {
            return Some(models);
        }
        let next = page["nextCursor"].as_str()?;
        if next.is_empty() || !seen.insert(next.to_owned()) {
            return None;
        }
        cursor = Some(next.to_owned());
    }
    None
}

impl CodexSession {
    pub(crate) fn ensure_catalog(self: &Arc<Self>) {
        let mut last = super::super::lock(&self.catalog_attempt);
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(30))
            || !self.agent.session().config().available_models.is_empty()
        {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        let weak = Arc::downgrade(&self.agent);
        let _ = std::thread::Builder::new()
            .name("codex-models".into())
            .spawn(move || {
                let Some(agent) = weak.upgrade() else { return };
                let deadline = Instant::now() + Duration::from_secs(8);
                let models = pages(|cursor| {
                    if agent.is_closed() {
                        return None;
                    }
                    let timeout = deadline.checked_duration_since(Instant::now())?;
                    let id = agent.next_request_id();
                    let line = json!({"jsonrpc":"2.0","method":"model/list","id":id,
                    "params":{"cursor":cursor,"limit":64,"includeHidden":false}});
                    agent.rpc_request(&line.to_string(), id, timeout).ok()
                });
                if let Some(models) = models {
                    agent.session().update_catalog(models, Vec::new());
                }
            });
    }

    pub(crate) fn select(
        &self,
        model: &str,
        effort: &str,
        mode: RuntimeMode,
        now: i64,
    ) -> Result<SessionConfig, RuntimeError> {
        let session = self.agent.session();
        self.agent.with_driver(|driver| {
            let driver = driver
                .as_any_mut()
                .and_then(|d| d.downcast_mut::<CodexDriver>())
                .ok_or_else(|| RuntimeError::Unsupported("Codex 未连接".into()))?;
            let config = session.config();
            let id = if model.is_empty() {
                config.model.as_str()
            } else {
                model
            };
            let option = config
                .available_models
                .iter()
                .find(|m| m.id == id)
                .ok_or_else(|| RuntimeError::Unsupported("模型不可用，请刷新模型列表".into()))?;
            let level =
                if effort.is_empty() && option.thinking_levels.contains(&config.thinking_level) {
                    &config.thinking_level
                } else {
                    effort
                };
            if !level.is_empty() && !option.thinking_levels.iter().any(|s| s == level) {
                return Err(RuntimeError::Unsupported("当前模型不支持此推理强度".into()));
            }
            driver.selection = Some((id.to_owned(), level.to_owned()));
            Ok(session.configure(id, level, mode, now))
        })
    }
}

impl CodexDriver {
    pub(in crate::runtime) fn apply_selection(&mut self, params: &mut Value) {
        if let Some((model, effort)) = &self.selection {
            params["model"] = json!(model);
            if !effort.is_empty() {
                params["effort"] = json!(effort);
            }
            self.model.clone_from(model);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_pages_only_once() -> Result<(), &'static str> {
        let item = json!({"model":"one","displayName":"One","supportedReasoningEfforts":[{"reasoningEffort":"high"}]});
        let models = pages(|cursor| Some(if cursor.is_none() {
            json!({"result":{"data":[item,{"model":"hidden","hidden":true}],"nextCursor":"two"}})
        } else {
            assert_eq!(cursor, Some("two"));
            json!({"result":{"data":[item,{"model":"two","supportedReasoningEfforts":[]}]}})
        })).ok_or("目录未返回")?;
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].thinking_levels, ["high"]);
        assert_eq!(models[1].id, "two");
        assert!(pages(|_| Some(json!({"result":{"data":[],"nextCursor":"loop"}}))).is_none());
        Ok(())
    }

    #[test]
    fn options_only_on_start() -> Result<(), serde_json::Error> {
        let mut driver = CodexDriver::new(RuntimeMode::ApprovalRequired);
        driver.set_thread_id("thread");
        driver.selection = Some(("chosen".into(), "high".into()));
        let start: Value = serde_json::from_str(&driver.turn_start_line(1, "x"))?;
        assert_eq!(start["params"]["model"], "chosen");
        assert_eq!(start["params"]["effort"], "high");
        driver.turn_id = "active".into();
        let steer: Value = serde_json::from_str(&driver.submit_line(2, "y"))?;
        assert!(steer["params"].get("model").is_none());
        Ok(())
    }
}
