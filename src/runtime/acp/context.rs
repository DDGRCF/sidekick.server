//! 合并 ACP 分批上报的窗口和用量。数据库仅补齐原生驱动没发的指标。
use super::{AcpDriver, AcpSpec, DriverEvent, Value};
use crate::history::{Parser, ToolCfg, devin, opencode};
use crate::runtime::usage;

impl AcpDriver {
    pub(super) fn switched_usage(
        &mut self,
        result: &Value,
        model: &str,
    ) -> Option<Box<crate::frames::ContextUsage>> {
        self.usage = None;
        self.usage_seen = false;
        // 切换响应、异步推送和直接 set_model 共用窗口解析。不要复用上个模型的计数。
        let used = result["usage"]["used"].as_u64();
        let size = [
            result["usage"]["size"].as_u64(),
            result["contextWindow"].as_u64(),
            self.windows.get(model).copied(),
        ]
        .into_iter()
        .flatten()
        .find(|v| *v > 0)
        .unwrap_or_else(|| match self.spec {
            super::AcpSpec::ANTIGRAVITY => {
                crate::runtime::usage::infer_antigravity_context_window(model)
            }
            super::AcpSpec::OPENCODE => super::catalog::window(model).unwrap_or_default(),
            _ => 0,
        });
        if size > 0 || used.is_some() {
            let mut usage = crate::runtime::usage::context(used.unwrap_or_default(), size);
            if used.is_none() {
                usage.percent = -1;
            }
            self.usage = Some((usage.used_tokens, size));
            self.usage_seen = usage.used_tokens > 0;
            return Some(Box::new(usage));
        }
        None
    }

    pub(super) fn observe_usage(&mut self, update: &Value, events: &mut Vec<DriverEvent>) {
        let reported = update["used"].as_u64();
        let window = update["size"].as_u64().filter(|n| *n > 0);
        if reported.is_none() && window.is_none() {
            return;
        }
        let (old_used, old_size) = self.usage.unwrap_or_default();
        let mut used = reported.unwrap_or(old_used);
        if used == 0 && (self.loading_history || self.active_prompt.is_none()) {
            used = old_used;
        }
        let mut size = window.unwrap_or(old_size);
        if size == 0 && self.spec == AcpSpec::ANTIGRAVITY {
            size = usage::infer_antigravity_context_window(&self.model);
        }
        self.usage_seen |= reported.is_some_and(|n| n > 0);
        if self.usage == Some((used, size)) || (used == 0 && size == 0) {
            return;
        }
        self.usage = Some((used, size));
        // 会话层可能在本轮从主链补过更新的计数，单独的窗口通知不能重放驱动旧值。
        let count = reported.filter(|n| *n > 0).unwrap_or_default();
        let mut snapshot = usage::context(count, size);
        if reported.is_none() {
            snapshot.percent = -1;
        }
        events.push(DriverEvent::Context(Box::new(snapshot)));
    }

    pub(super) fn bind_usage(&mut self, result: &Value) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        self.observe_usage(&result["usage"], &mut events);
        if self.usage.is_none_or(|(_, size)| size == 0) && !self.model.is_empty() {
            let selected = result["models"]["availableModels"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["modelId"] == self.model);
            if let Some(size) = result["contextWindow"]
                .as_u64()
                .or_else(|| selected?["contextWindow"].as_u64())
                .or_else(|| self.windows.get(&self.model).copied())
                .filter(|n| *n > 0)
            {
                self.observe_usage(&serde_json::json!({"size":size}), &mut events);
            }
        }
        events
    }
}

pub(in crate::runtime) fn local_usage(tool: &str, id: &str) -> Option<crate::frames::ContextUsage> {
    let home = crate::runtime::quota_providers::default_home();
    let cfg = ToolCfg {
        home: home.to_string_lossy().into_owned(),
        ..Default::default()
    };
    match tool {
        "antigravity" => usage::read_antigravity_transcript_snapshot(&home, id).usage,
        "opencode" => opencode::OpenCodeParser
            .roots(&cfg)
            .first()
            .and_then(|p| opencode::context_usage(p, id))
            .map(|(_, _, u)| u),
        "devin" => devin::DevinParser
            .roots(&cfg)
            .first()
            .and_then(|p| devin::context_usage(p, id)),
        _ => None,
    }
}
