//! 原始用量快照缓存。
use super::*;
/// 保存「原始 JSON + 抓取时间」的缓存，供每次用不同活动模型重新解析。
///
/// 与 `QuotaCache` 的区别：基线对这两个 Provider 缓存的是原始字节而不是解析结果。
#[derive(Clone, Default)]
pub struct RawQuotaCache {
    state: Arc<Mutex<RawState>>,
}

#[derive(Default)]
struct RawState {
    raw: Vec<u8>,
    fetched_ms: Option<i64>,
    last_attempt_ms: Option<i64>,
    in_flight: bool,
}

/// 一次缓存读取结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedRaw {
    /// 原始负载。
    pub raw: Vec<u8>,
    /// 抓取时间（Unix 毫秒）。
    pub fetched_ms: i64,
}

impl RawQuotaCache {
    /// 创建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取缓存；过期且允许时用 `fetch` 刷新（`background` 决定是否起线程）。
    ///
    /// `fetch` 返回 `None` 表示失败：保留旧负载并开始退避。
    pub fn get(
        &self,
        now_ms: i64,
        ttl_ms: i64,
        retry_after_ms: i64,
        background: bool,
        fetch: impl FnOnce() -> Option<Vec<u8>> + Send + 'static,
    ) -> Option<CachedRaw> {
        let (cached, warm) = {
            let mut state = lock(&self.state);
            let cached = state.snapshot();
            let stale = match (state.raw.is_empty(), state.fetched_ms) {
                (false, Some(fetched)) => now_ms.saturating_sub(fetched) >= ttl_ms,
                _ => true,
            };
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
            let shared = Arc::clone(&self.state);
            std::thread::spawn(move || {
                let fetched = fetch();
                store_raw(&shared, unix_ms_now(), fetched);
            });
            return cached;
        }
        let fetched = fetch();
        store_raw(&self.state, now_ms, fetched);
        cached
    }

    /// 当前负载（不触发刷新）。
    pub fn peek(&self) -> Option<CachedRaw> {
        lock(&self.state).snapshot()
    }

    /// 是否有在途刷新。
    pub fn in_flight(&self) -> bool {
        lock(&self.state).in_flight
    }
}

impl RawState {
    fn snapshot(&self) -> Option<CachedRaw> {
        if self.raw.is_empty() {
            return None;
        }
        Some(CachedRaw {
            raw: self.raw.clone(),
            fetched_ms: self.fetched_ms.unwrap_or(0),
        })
    }
}

/// 记录一次刷新结果：`None` 只推进退避，不清空旧负载。
fn store_raw(state: &Mutex<RawState>, now_ms: i64, fetched: Option<Vec<u8>>) {
    let mut state = lock(state);
    state.last_attempt_ms = Some(now_ms);
    if let Some(raw) = fetched {
        state.raw = raw;
        state.fetched_ms = Some(now_ms);
    }
    state.in_flight = false;
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
