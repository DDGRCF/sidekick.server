//! 合并 ACP 分批上报的窗口和用量。数据库仅补齐原生驱动没发的指标。
use super::{AcpDriver, AcpSpec, DriverEvent, Value};
use crate::history::{Parser, ToolCfg, devin, opencode};
use crate::runtime::{AgentSession, usage};
use crate::session::SingleSession;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
        self.reported_window = [
            result["usage"]["size"].as_u64(),
            result["contextWindow"].as_u64(),
        ]
        .into_iter()
        .flatten()
        .any(|n| n > 0);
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
        self.reported_window |= window.is_some();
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
        let first_count = !self.usage_seen && reported.is_some_and(|n| n > 0);
        if reported.is_some_and(|n| n > 0) {
            self.recovery.invalidate();
            self.usage_seen = true;
        }
        if (!first_count && self.usage == Some((used, size))) || (used == 0 && size == 0) {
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
        if !self.reported_window && !self.model.is_empty() {
            let size = result["contextWindow"]
                .as_u64()
                .filter(|n| *n > 0)
                .or_else(|| self.windows.get(&self.model).copied())
                .or_else(|| {
                    (self.spec == AcpSpec::ANTIGRAVITY)
                        .then(|| usage::infer_antigravity_context_window(&self.model))
                });
            if let Some(size) = size.filter(|n| *n > 0) {
                self.observe_usage(&serde_json::json!({"size":size}), &mut events);
                self.reported_window = result["contextWindow"].as_u64().is_some_and(|n| n > 0);
            }
        }
        events
    }
}

// 随会话销毁。读盘期间不持有驱动锁，换轮、换模型或原生计数到达都使在途结果失效。
#[derive(Default)]
pub(super) struct Recovery {
    epoch: u64,
    reading: bool,
    last: Option<Instant>,
    pub(super) pending: bool,
    candidate: String,
}

impl Recovery {
    pub(super) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = false;
        self.last = None;
        self.candidate.clear();
    }
}

struct Probe {
    epoch: u64,
    spec: AcpSpec,
    id: String,
    model: String,
}

impl AcpDriver {
    fn probe(&mut self, session: &SingleSession, now: Instant, after_turn: bool) -> Option<Probe> {
        let state = &mut self.recovery;
        if self.spec == AcpSpec::GROK
            || self.session_id.is_empty()
            || state.reading
            || (after_turn && !state.pending)
            || (!after_turn
                && state
                    .last
                    .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(10)))
        {
            return None;
        }
        let cfg = session.config();
        if !state.pending && !cfg.is_running && session.latest_seq() == 0 && !self.usage_seen {
            return None;
        }
        let ctx = cfg.context_usage.as_deref();
        let missing_count = ctx.is_none_or(|u| u.used_tokens == 0);
        let missing_window =
            self.spec == AcpSpec::OPENCODE && ctx.is_none_or(|u| u.max_tokens == 0);
        if !state.pending && !missing_count && !missing_window && !self.model.is_empty() {
            return None;
        }
        state.last = Some(now);
        state.reading = true;
        Some(Probe {
            epoch: state.epoch,
            spec: self.spec,
            id: self.session_id.clone(),
            model: self.model.clone(),
        })
    }

    fn accept_snapshot(
        &mut self,
        session: &SingleSession,
        probe: &Probe,
        snapshot: usage::TranscriptSnapshot,
    ) {
        if !probe.current(self, session) {
            return;
        }
        let candidate = &snapshot.model;
        if !candidate.is_empty() {
            if candidate.starts_with("MODEL_PLACEHOLDER_") || candidate.len() > 256 {
                return;
            }
            if self.model.is_empty() {
                // 连续两次同一会话的本地观测一致才补显示型号，不能当作选择确认。
                if self.recovery.candidate != *candidate {
                    self.recovery.candidate.clone_from(candidate);
                    return;
                }
                self.model.clone_from(candidate);
                self.model_needs_confirmation = true;
                session.apply_options(crate::frames::SessionConfig {
                    model: candidate.clone(),
                    ..Default::default()
                });
            } else if !snapshot.matches_model(self.spec.tool, &self.model) {
                return;
            }
        }
        if let Some(mut observed) = snapshot.usage {
            let current = session.config().context_usage;
            if observed.max_tokens > 0 {
                session.seed_window(&self.model, observed.max_tokens);
            }
            if observed.used_tokens == 0 || self.usage_seen {
                return;
            }
            // 原生窗口优先于本地估算；轮末读到上一轮相同计数仍需等落盘。
            if let Some(existing) = current {
                if existing.used_tokens == observed.used_tokens {
                    return;
                }
                if existing.max_tokens > 0 {
                    observed.max_tokens = existing.max_tokens;
                    observed.percent =
                        usage::compute_context_percent(observed.used_tokens, existing.max_tokens);
                }
            }
            session.update_context(Box::new(observed), !self.recovery.pending);
            self.recovery.pending = false;
        }
    }
}

impl Probe {
    fn current(&self, driver: &AcpDriver, session: &SingleSession) -> bool {
        driver.recovery.epoch == self.epoch
            && driver.session_id == self.id
            && driver.model == self.model
            && session.conversation_id() == self.id
            && session.config().model == self.model
    }

    fn read(&self) -> usage::TranscriptSnapshot {
        let home = crate::runtime::quota_providers::default_home();
        let cfg = ToolCfg {
            home: home.to_string_lossy().into_owned(),
            ..Default::default()
        };
        match self.spec {
            AcpSpec::ANTIGRAVITY => usage::read_antigravity_transcript_snapshot(&home, &self.id),
            AcpSpec::OPENCODE => {
                let mut snapshot = opencode::OpenCodeParser
                    .roots(&cfg)
                    .first()
                    .and_then(|p| opencode::context_usage(p, &self.id))
                    .map(usage::TranscriptSnapshot::opencode)
                    .unwrap_or_default();
                let model = usage::choose_non_empty(&self.model, &snapshot.model);
                if let Some(size) = super::catalog::window(&model) {
                    snapshot
                        .usage
                        .get_or_insert_with(Default::default)
                        .max_tokens = size;
                }
                snapshot
            }
            AcpSpec::DEVIN => usage::TranscriptSnapshot {
                usage: devin::DevinParser
                    .roots(&cfg)
                    .first()
                    .and_then(|p| devin::context_usage(p, &self.id)),
                ..Default::default()
            },
            _ => Default::default(),
        }
    }
}

impl AgentSession {
    fn with_acp<T>(&self, f: impl FnOnce(&mut AcpDriver) -> T) -> Option<T> {
        self.with_driver(|d| Some(f(d.as_any_mut()?.downcast_mut::<AcpDriver>()?)))
    }

    pub(crate) fn refresh_acp_context(self: &Arc<Self>, after_turn: bool) {
        if self.is_closed() {
            return;
        }
        let Some(probe) = self
            .with_acp(|d| d.probe(&self.inner, Instant::now(), after_turn))
            .flatten()
        else {
            return;
        };
        let weak = Arc::downgrade(self);
        if std::thread::Builder::new()
            .name("acp-context".into())
            .spawn(move || {
                // 轮末只安排一次延迟复查，之后由前台已有的配置请求触发。
                for attempt in 0..=1 {
                    if attempt == 1 {
                        std::thread::sleep(Duration::from_secs(1));
                        if !weak.upgrade().is_some_and(|a| {
                            !a.is_closed()
                                && a.with_acp(|d| probe.current(d, &a.inner)) == Some(true)
                        }) {
                            break;
                        }
                    }
                    let result = probe.read();
                    let Some(agent) = weak.upgrade().filter(|a| !a.is_closed()) else {
                        return;
                    };
                    let retry = agent.with_acp(|d| {
                        d.accept_snapshot(&agent.inner, &probe, result);
                        after_turn && d.recovery.pending && probe.current(d, &agent.inner)
                    });
                    if retry != Some(true) {
                        break;
                    }
                }
                if let Some(agent) = weak.upgrade() {
                    let superseded = agent.with_acp(|d| {
                        d.recovery.reading = false;
                        d.recovery.pending && d.recovery.epoch != probe.epoch
                    });
                    if superseded == Some(true) {
                        agent.refresh_acp_context(true);
                    }
                }
            })
            .is_err()
        {
            self.with_acp(|d| d.recovery.reading = false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionSpec;
    use serde_json::json;

    type Result = std::result::Result<(), Box<dyn std::error::Error>>;

    fn setup() -> (AcpDriver, SingleSession) {
        let mut driver = AcpDriver::new(AcpSpec::ANTIGRAVITY);
        driver.set_session_id("test");
        let session = SingleSession::new(
            SessionSpec {
                tool: "antigravity".into(),
                conversation_id: "test".into(),
                ..Default::default()
            },
            0,
        );
        (driver, session)
    }

    fn sample(model: &str, used: u64) -> usage::TranscriptSnapshot {
        usage::TranscriptSnapshot {
            model: model.into(),
            usage: Some(usage::context(used, 1_000_000)),
            ..Default::default()
        }
    }

    #[test]
    fn late_write_replaces_previous_turn_but_keeps_native_window() -> Result {
        let (mut driver, session) = setup();
        session.apply_options(driver.options(&json!({"model":"gemini"})).config);
        session.update_context(Box::new(usage::context(20, 4000)), false);
        driver.recovery.pending = true;
        let now = Instant::now();
        let probe = driver.probe(&session, now, true).ok_or("turn")?;
        assert!(driver.probe(&session, now, false).is_none());
        driver.accept_snapshot(&session, &probe, sample("gemini", 20));
        assert!(driver.recovery.pending);
        driver.recovery.reading = false;
        assert!(driver.probe(&session, now, false).is_none());
        let follow = driver
            .probe(&session, now + Duration::from_secs(15), false)
            .ok_or("refresh")?;
        driver.accept_snapshot(&session, &follow, sample("gemini", 400));
        let ctx = session.config().context_usage.ok_or("usage")?;
        assert_eq!(
            (ctx.used_tokens, ctx.max_tokens, ctx.percent),
            (400, 4000, 10)
        );
        assert!(!driver.recovery.pending);
        Ok(())
    }

    #[test]
    fn later_native_updates_and_new_turn_invalidate_disk_read() -> Result {
        for action in ["usage", "model", "prompt", "conversation"] {
            let (mut driver, session) = setup();
            session.apply_options(driver.options(&json!({"model":"gemini"})).config);
            driver.recovery.pending = true;
            let probe = driver.probe(&session, Instant::now(), true).ok_or("turn")?;
            match action {
                "usage" => driver.observe_usage(&json!({"used": 333}), &mut Vec::new()),
                "model" => {
                    session.apply_options(driver.options(&json!({"model":"next"})).config);
                }
                "prompt" => {
                    driver.prompt_line("next", "test");
                }
                _ => session.set_conversation_id("other", 2),
            }
            driver.accept_snapshot(&session, &probe, sample("gemini", 999));
            assert!(
                session
                    .config()
                    .context_usage
                    .is_none_or(|u| u.used_tokens != 999),
                "{action}"
            );
        }
        Ok(())
    }

    #[test]
    fn repeated_local_model_is_only_a_hint() -> Result {
        let (mut driver, session) = setup();
        driver.recovery.pending = true;
        let probe = driver.probe(&session, Instant::now(), true).ok_or("turn")?;
        driver.accept_snapshot(&session, &probe, sample("old", 10));
        driver.accept_snapshot(&session, &probe, sample("gemini", 100));
        assert!(session.config().model.is_empty());
        driver.accept_snapshot(&session, &probe, sample("gemini", 100));
        assert_eq!(session.config().model, "gemini");
        assert!(driver.model_needs_confirmation);
        assert_eq!(
            session.config().context_usage.ok_or("usage")?.used_tokens,
            100
        );
        Ok(())
    }
}
