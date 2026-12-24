//! Bridge 只负责核对会话、运行模型和传回证据，记忆规则在 docklet-hindsight。
use super::{Worker, lock, model};
pub(super) use docklet_hindsight::{Recall, Window};
use serde_json::Value;
use std::time::{Duration, Instant};

impl Worker {
    pub(super) fn reflect_memory(
        &self,
        query: &str,
        epoch: u64,
        window: Window,
        include_facts: bool,
    ) -> Result<Value, &'static str> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let (bank, guidance) = {
            let r = lock(&self.room);
            if r.state.stopped || r.state.epoch != epoch {
                return Err("stale memory query");
            }
            (r.bank.clone(), r.state.guidance)
        };
        let stale = || {
            let r = lock(&self.room);
            r.state.stopped || r.state.epoch != epoch || r.state.guidance != guidance
        };
        // 整个反思共享一个截止时间。检索和模型调用均在房间锁外，指导变化后连证据一起丢弃。
        let result = bank
            .memory()
            .reflect_with(query, window, include_facts, |input| {
                let cancelled = || Instant::now() >= deadline || stale();
                let raw = model::reflect(
                    &self.bin,
                    &self.dir,
                    input,
                    deadline.checked_duration_since(Instant::now())?,
                    cancelled,
                )?;
                (!cancelled()).then_some(raw)
            })
            .map_err(|_| "invalid memory query")?;
        if stale() {
            return Err("stale memory query");
        }
        Ok(result)
    }
}
