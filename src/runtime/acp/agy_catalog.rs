//! Agy 恢复响应缺少模型列表时，共享一次有时限的只读目录查询。
use super::AcpDriver;
use crate::frames::ModelOption;
use crate::runtime::{AgentSession, lock, usage::split_antigravity_model_and_thinking};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Catalog(Mutex<State>);

#[derive(Default)]
struct State {
    last: Option<Instant>,
    models: Vec<ModelOption>,
    waiting: Vec<Weak<AgentSession>>,
    loading: bool,
}

impl Catalog {
    pub(crate) fn ensure(self: &Arc<Self>, agent: &Arc<AgentSession>) {
        if agent.is_closed()
            || agent.with_driver(|driver| {
                driver
                    .as_any_mut()
                    .and_then(|d| d.downcast_mut::<AcpDriver>())
                    .is_none_or(|d| d.native_catalog)
            })
        {
            return;
        }
        let mut state = lock(&self.0);
        if !state.loading
            && state.last.is_some_and(|t| {
                t.elapsed() < Duration::from_secs(if state.models.is_empty() { 30 } else { 120 })
            })
        {
            let models = state.models.clone();
            drop(state);
            publish(agent, &models);
            return;
        }
        let weak = Arc::downgrade(agent);
        state.waiting.retain(|w| w.strong_count() > 0);
        if !state.waiting.iter().any(|w| w.ptr_eq(&weak)) {
            state.waiting.push(weak);
        }
        if state.loading {
            return;
        }
        state.loading = true;
        drop(state);
        let cache = Arc::clone(self);
        if std::thread::Builder::new()
            .name("agy-models".into())
            .spawn(move || {
                cache.finish(read_models().unwrap_or_default());
            })
            .is_err()
        {
            self.finish(Vec::new());
        }
    }

    fn finish(&self, models: Vec<ModelOption>) {
        let mut state = lock(&self.0);
        state.last = Some(Instant::now());
        state.loading = false;
        state.models.clone_from(&models);
        let waiting = std::mem::take(&mut state.waiting);
        drop(state);
        for agent in waiting.into_iter().filter_map(|w| w.upgrade()) {
            publish(&agent, &models);
        }
    }
}

pub(super) fn publish(agent: &AgentSession, models: &[ModelOption]) {
    if models.is_empty() || agent.is_closed() {
        return;
    }
    agent.with_driver(|driver| {
        let Some(acp) = driver
            .as_any_mut()
            .and_then(|d| d.downcast_mut::<AcpDriver>())
        else {
            return;
        };
        if acp.spec != super::AcpSpec::ANTIGRAVITY || acp.native_catalog {
            return;
        }
        let session = agent.session();
        let config = session.config();
        let grouped = !acp.model_option.is_empty();
        let entries = options(models, grouped, &config.model, &config.thinking_level);
        if config.available_models.is_empty() {
            session.fill_missing_models(entries);
            acp.model = session.config().model;
        } else {
            session.apply_options(crate::frames::SessionConfig {
                available_models: entries,
                ..Default::default()
            });
        }
    });
}

fn options(models: &[ModelOption], grouped: bool, current: &str, level: &str) -> Vec<ModelOption> {
    let mut entries = Vec::<ModelOption>::new();
    for item in models {
        let (family, effort) = split_antigravity_model_and_thinking(&item.id);
        let mut entry = item.clone();
        if grouped && !effort.is_empty() {
            if entries.iter().any(|m| m.id == family) {
                continue;
            }
            entry.id = family;
            if let Some((name, suffix)) = item.name.rsplit_once(" (")
                && suffix.trim_end_matches(')').eq_ignore_ascii_case(&effort)
            {
                entry.name = name.into();
            }
        } else if family == current && effort == level && !level.is_empty() {
            entry.current = true;
        }
        entries.push(entry);
    }
    entries
}

fn read_models() -> Option<Vec<ModelOption>> {
    let mut child = Command::new("timeout")
        .args(["-k", "1s", "12s", "agy", "models"])
        .current_dir(crate::runtime::quota_providers::default_home())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut raw = Vec::new();
    let read = child.stdout.take()?.take(65537).read_to_end(&mut raw);
    if !child.wait().ok()?.success() || read.ok()? > 65536 {
        return None;
    }
    Some(parse(std::str::from_utf8(&raw).ok()?))
}

fn parse(raw: &str) -> Vec<ModelOption> {
    let mut ids = std::collections::HashSet::new();
    raw.lines()
        .filter_map(|line| {
            let (id, name) = line.trim().split_once('\t')?;
            let name = name.trim();
            if id.is_empty()
                || id.len() > 192
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._/:".contains(&b))
                || name.is_empty()
                || name.len() > 256
                || name.chars().any(char::is_control)
                || !ids.insert(id)
            {
                return None;
            }
            Some(ModelOption {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            })
        })
        .take(256)
        .collect()
}

#[test]
fn catalog_keeps_native_ids_and_groups_config_options() {
    let raw = parse(
        "noise\ngemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-neon-low\tGemini 4 Neon (Low)\ngemini-4-neon-low\tDupe\ninvalid id\tBad",
    );
    assert_eq!(raw.len(), 2);
    let grouped = options(&raw, true, "gemini-4-neon", "low");
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].id, "gemini-4-neon");
    assert_eq!(grouped[0].name, "Gemini 4 Neon");
    let direct = options(&raw, false, "gemini-4-neon", "low");
    assert_eq!(direct[1].id, "gemini-4-neon-low");
    assert!(direct[1].current);
}

#[test]
fn delayed_catalog_cannot_override_live_options() {
    use crate::session::{SessionSpec, SingleSession};
    let s = SingleSession::new(SessionSpec::default(), 0);
    let models = parse("gemini-low\tGemini (Low)\ngemini-high\tGemini (High)");
    s.apply_options(crate::frames::SessionConfig {
        model: "gemini".into(),
        thinking_level: "high".into(),
        ..Default::default()
    });
    s.fill_missing_models(options(&models, false, "gemini", "high"));
    assert_eq!(s.config().model, "gemini-high");
    assert!(s.config().available_models[1].current);
    s.apply_options(crate::frames::SessionConfig {
        model: "live".into(),
        available_models: parse("live\tLive"),
        ..Default::default()
    });
    s.fill_missing_models(models.clone());
    assert_eq!(s.config().available_models[0].id, "live");
    let blank = SingleSession::new(SessionSpec::default(), 0);
    blank.fill_missing_models(models);
    assert!(blank.config().model.is_empty());
}
