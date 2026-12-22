//! 按实际查询来源合并请求。OMP 一次返回全量报告，Pi 只查询所选 OAuth 供应商。
use super::{Arc, BTreeMap, BridgeService, QuotaInfo, lock, providers};
use crate::{
    runtime::{http::CurlTransport, quota_pi::Provider, usage},
    session::SingleSession,
};
use std::sync::{Mutex, Weak};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Omp,
    Pi(Provider),
}

type Index = BTreeMap<String, QuotaInfo>;

#[derive(Clone)]
struct Target {
    session: Weak<SingleSession>,
    model: String,
    provider: String,
}

impl Target {
    fn publish(&self, index: &Index) {
        if let Some(session) = self.session.upgrade() {
            session.replace_model_quota(&self.model, index.get(&self.provider).cloned());
        }
    }
}

#[derive(Default)]
struct Slot {
    running: bool,
    identity: Option<[u8; 32]>,
    retry_at: i64,
    index: Arc<Index>,
    waiting: BTreeMap<String, Target>,
}

/// 每种受支持的来源最多一个工作线程。只持有请求会话的弱引用，不遍历运行时或凭据列表。
#[derive(Default)]
pub(in crate::bridge::service) struct Scoped(Arc<Mutex<BTreeMap<Source, Slot>>>);

fn provider(model: &str) -> Option<String> {
    let (id, name) = model.split_once('/')?;
    (!id.is_empty() && !name.is_empty()).then(|| id.to_ascii_lowercase())
}

impl Scoped {
    pub(super) fn picker(&self, refresh: bool) -> Option<QuotaInfo> {
        if refresh {
            self.request(Source::Omp, String::new(), None);
        }
        lock(&self.0).get(&Source::Omp)?.index.get("").cloned()
    }

    pub(super) fn refresh(&self, tool: &str, session: &Arc<SingleSession>) {
        let model = session.config().model;
        let Some(id) = provider(&model) else {
            return;
        };
        let source = match tool {
            "omp" => Source::Omp,
            "pi" => match Provider::from_id(&id) {
                Some(p) => Source::Pi(p),
                None => return,
            },
            _ => return,
        };
        self.request(source, id, Some((session, model)));
    }

    fn request(&self, source: Source, id: String, target: Option<(&Arc<SingleSession>, String)>) {
        let now = BridgeService::now_ms();
        let target = target.map(|(session, model)| {
            (
                session.sid(),
                Target {
                    session: Arc::downgrade(session),
                    model,
                    provider: id.clone(),
                },
            )
        });
        let mut slots = lock(&self.0);
        let slot = slots.entry(source).or_default();
        if source == Source::Omp && now < slot.retry_at {
            let index = Arc::clone(&slot.index);
            drop(slots);
            if let Some((_, target)) = target {
                target.publish(&index);
            }
            return;
        }
        if let Some((sid, target)) = target {
            if slot.waiting.len() >= 256 && !slot.waiting.contains_key(&sid) {
                return;
            }
            slot.waiting.insert(sid, target);
        }
        if slot.running {
            return;
        }
        slot.running = true;
        drop(slots);
        let shared = Arc::clone(&self.0);
        let task = std::thread::Builder::new()
            .name("model-quota".into())
            .spawn(move || Self(shared).run(source, id));
        if task.is_err() {
            lock(&self.0).remove(&source);
        }
    }

    fn run(&self, source: Source, id: String) {
        let now = BridgeService::now_ms();
        let login = match source {
            Source::Omp => None,
            Source::Pi(p) => p.login(&id, now),
        };
        let identity = login.as_ref().map(|auth| auth.identity);
        let (cached, invalidated) = {
            let mut slots = lock(&self.0);
            let slot = slots.entry(source).or_default();
            let changed = slot.identity != identity;
            let invalidated = if changed && !slot.index.is_empty() {
                slot.index = Arc::default();
                slot.waiting.values().cloned().collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (!changed && now < slot.retry_at, invalidated)
        };
        // 不持有缓存锁进入会话。换号后先撤销旧值，再等待新请求。
        for target in invalidated {
            target.publish(&Index::new());
        }
        let fresh = if cached {
            None
        } else {
            match source {
                Source::Omp => {
                    providers::cli_usage("omp").and_then(|raw| usage::omp_index(&raw, now))
                }
                Source::Pi(p) => login.and_then(|auth| {
                    let quota = auth.fetch(&CurlTransport::default(), now)?;
                    // 请求期间退出或切换账户时，旧响应不得进入缓存。
                    let current = p.login(&id, BridgeService::now_ms())?;
                    (current.identity == auth.identity).then(|| BTreeMap::from([(id, quota)]))
                }),
            }
        };
        let (waiting, index) = {
            let mut slots = lock(&self.0);
            let slot = slots.entry(source).or_default();
            if !cached {
                slot.retry_at = now + if fresh.is_some() { 60_000 } else { 30_000 };
                slot.identity = identity;
                slot.index = Arc::new(fresh.unwrap_or_default());
            }
            slot.running = false;
            (std::mem::take(&mut slot.waiting), Arc::clone(&slot.index))
        };
        for target in waiting.into_values() {
            target.publish(&index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionSpec;
    #[test]
    fn one_cli_snapshot_serves_only_the_matching_model() -> Result<(), &'static str> {
        let cache = Scoped::default();
        let raw=br#"{"reports":[{"provider":"one","metadata":{"planType":"a"}},{"provider":"two","metadata":{"planType":"b"}}]}"#;
        let index = usage::omp_index(raw, 100).ok_or("missing index")?;
        lock(&cache.0).insert(
            Source::Omp,
            Slot {
                index: Arc::new(index),
                retry_at: i64::MAX,
                ..Default::default()
            },
        );
        let session = Arc::new(SingleSession::new(
            SessionSpec {
                tool: "omp".into(),
                ..Default::default()
            },
            1,
        ));
        for (model, plan) in [
            ("one/a", Some("a")),
            ("two/b", Some("b")),
            ("custom-one/a", None),
        ] {
            session.configure(model, "", 1);
            cache.refresh("omp", &session);
            assert_eq!(
                session.config().quota.as_ref().map(|q| q.plan.as_str()),
                plan
            );
        }
        Ok(())
    }
}
