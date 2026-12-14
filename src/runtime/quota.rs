//! 额度快照缓存，对照基线 `internal/runtime/quota_cache.go`。
//!
//! 缓存回答两个问题：「现在有没有可用快照」和「现在能不能去刷新」。规则：
//! - 有快照且未过期 → 直接返回；
//! - 没快照或已过期 → 只在退避到期且没有在途刷新时启动一次后台刷新，
//!   **调用方从不阻塞**（第一次调用通常拿到 `None`，下一次轮询才有值）；
//! - 刷新失败保留上一次可用值，但退避计时照走，避免对故障 Provider 打爆。
//!
//! 时钟由构造方注入（返回 Unix 毫秒），因此 TTL 与退避都能用确定性测试覆盖。

use std::sync::{Arc, Mutex};

use crate::frames::QuotaInfo;

/// 注入式时钟。
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 额度缓存。克隆只复制句柄，共享同一份状态。
pub struct QuotaCache {
    clock: Clock,
    inner: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    quota: Option<QuotaInfo>,
    fetched_ms: Option<i64>,
    last_attempt_ms: Option<i64>,
    in_flight: bool,
}

impl Clone for QuotaCache {
    fn clone(&self) -> Self {
        Self {
            clock: Arc::clone(&self.clock),
            inner: Arc::clone(&self.inner),
        }
    }
}

impl QuotaCache {
    /// 用注入时钟创建空缓存。
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            inner: Arc::new(Mutex::new(State::default())),
        }
    }

    /// 读取当前快照；过期时按需触发一次刷新。
    ///
    /// `fetch` 只在需要刷新时调用一次，返回 `None` 表示 Provider 暂时不可用
    /// （保留旧值并开始退避）。`background == false` 时同步执行（测试与回放用），
    /// 为 `true` 时起线程刷新，调用方立即拿到旧快照。
    pub fn get(
        &self,
        ttl_ms: i64,
        retry_after_ms: i64,
        background: bool,
        fetch: impl FnOnce() -> Option<QuotaInfo> + Send + 'static,
    ) -> Option<QuotaInfo> {
        let now_ms = (self.clock)();
        let (cached, warm) = {
            let mut state = lock(&self.inner);
            let cached = state.quota.clone();
            let stale = match (state.quota.is_some(), state.fetched_ms) {
                (false, _) => match state.last_attempt_ms {
                    None => true,
                    Some(attempt) => now_ms.saturating_sub(attempt) >= retry_after_ms,
                },
                (true, None) => true,
                (true, Some(fetched)) => now_ms.saturating_sub(fetched) >= ttl_ms,
            };
            // 失败过的刷新同样受退避约束：上次尝试必须早于上次成功，或已过退避。
            let retry_ok = match (state.last_attempt_ms, state.fetched_ms) {
                (None, _) => true,
                (Some(attempt), Some(fetched)) => {
                    attempt <= fetched || now_ms.saturating_sub(attempt) >= retry_after_ms
                }
                (Some(attempt), None) => now_ms.saturating_sub(attempt) >= retry_after_ms,
            };
            let warm = stale && retry_ok && !state.in_flight;
            if warm {
                state.in_flight = true;
            }
            (cached, warm)
        };
        if !warm {
            return cached;
        }
        if background {
            let inner = Arc::clone(&self.inner);
            let clock = Arc::clone(&self.clock);
            std::thread::spawn(move || {
                let fetched = fetch();
                store(&inner, clock(), fetched);
            });
            return cached;
        }
        let fetched = fetch();
        store(&self.inner, (self.clock)(), fetched);
        cached
    }

    /// 当前快照（不触发刷新）。
    pub fn peek(&self) -> Option<QuotaInfo> {
        lock(&self.inner).quota.clone()
    }

    /// 是否有在途刷新。
    pub fn in_flight(&self) -> bool {
        lock(&self.inner).in_flight
    }
}

/// 记录一次刷新结果：`None` 只推进退避，不清空旧值。
fn store(inner: &Mutex<State>, now_ms: i64, fetched: Option<QuotaInfo>) {
    let mut state = lock(inner);
    state.last_attempt_ms = Some(now_ms);
    if let Some(quota) = fetched {
        state.quota = Some(quota);
        state.fetched_ms = Some(now_ms);
    }
    state.in_flight = false;
}

/// 合并额度时只接受更新的观测（`updated_unix_ms` 更大）。
pub fn merge_newer(
    out: &mut std::collections::BTreeMap<String, QuotaInfo>,
    tool: &str,
    quota: Option<&QuotaInfo>,
) {
    let Some(quota) = quota else {
        return;
    };
    match out.get(tool) {
        Some(existing) if existing.updated_unix_ms >= quota.updated_unix_ms => {}
        _ => {
            out.insert(tool.to_owned(), quota.clone());
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
