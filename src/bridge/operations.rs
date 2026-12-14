//! 变更操作的语义去重（对照基线 `operations.go`）。
//!
//! 去重键由请求本身推导（恢复目标会话、目标会话、交接源），比客户端生成的
//! operation id 更强：**每个**客户端都受保护，包括隧道重连后完全不知道上次
//! 尝试的客户端。两层保护：
//!
//! 1. 在途共享：首次执行还在跑时，重复请求附挂上去共享同一个结局，不会开出
//!    第二个 agent/nvim/mux 窗口（这正是重复 zellij 窗口的成因）；
//! 2. 成功缓存（可选 TTL）：回复被隧道丢掉的短时间重试直接重放结果；失败**从不**
//!    缓存，因为「没发生」的操作应当重试。
//!
//! 会话停止时，指向它的成功缓存会被失效，避免重放已死的会话描述符。

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};

/// 缓存条目。
#[derive(Debug, Default)]
struct Entry {
    /// 是否已完成。
    done: bool,
    /// 结果（按操作类型由调用方断言）。
    result: Option<Result<Arc<dyn std::any::Any + Send + Sync>, String>>,
    /// 成功缓存的过期时间（Unix 毫秒，0 表示在途）。
    expires_at_ms: i64,
    /// 结果引用的会话 id（失效用）。
    session_id: String,
}

/// 语义去重注册表。
#[derive(Debug, Default)]
pub struct OpRegistry {
    ops: Mutex<HashMap<String, Arc<EntryState>>>,
}

#[derive(Debug, Default)]
struct EntryState {
    state: Mutex<Entry>,
    ready: Condvar,
}

impl OpRegistry {
    /// 新建注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 每个键在缓存窗口内最多执行一次。
    ///
    /// 在途期间到达的调用方会等待第一个执行完成并共享其结局（`timeout_ms > 0`
    /// 时超时放弃等待）。`ttl_ms <= 0` 表示只做在途共享，不留成功缓存。
    ///
    /// # Errors
    /// 首个执行返回错误时原样传播给所有等待者（且不缓存）。
    pub fn do_once<T, F>(
        &self,
        key: &str,
        ttl_ms: i64,
        now_ms: i64,
        timeout_ms: i64,
        session_id: &str,
        action: F,
    ) -> Result<Arc<T>, String>
    where
        T: Clone + Send + Sync + 'static,
        F: FnOnce() -> Result<Arc<T>, String>,
    {
        let (state, is_leader) = {
            let mut ops = lock(&self.ops);
            if let Some(existing) = ops.get(key) {
                let should_replace = {
                    let entry = lock(&existing.state);
                    entry.done && entry.expires_at_ms != 0 && now_ms >= entry.expires_at_ms
                };
                if !should_replace {
                    (Arc::clone(existing), false)
                } else {
                    ops.remove(key);
                    let fresh = Arc::new(EntryState::default());
                    ops.insert(key.to_owned(), Arc::clone(&fresh));
                    (fresh, true)
                }
            } else {
                let fresh = Arc::new(EntryState::default());
                ops.insert(key.to_owned(), Arc::clone(&fresh));
                (fresh, true)
            }
        };
        self.evict_expired(now_ms);

        if is_leader {
            let outcome = action();
            {
                let mut entry = lock(&state.state);
                entry.done = true;
                entry.expires_at_ms = if outcome.is_ok() && ttl_ms > 0 {
                    now_ms.saturating_add(ttl_ms)
                } else {
                    0
                };
                entry.session_id = session_id.to_owned();
                entry.result = Some(match &outcome {
                    Ok(value) => {
                        let concrete: Arc<T> = Arc::clone(value);
                        let cached: Arc<dyn std::any::Any + Send + Sync> = concrete;
                        Ok(cached)
                    }
                    Err(error) => Err(error.clone()),
                });
            }
            state.ready.notify_all();
            if outcome.is_err() || ttl_ms <= 0 {
                // 失败或在途型操作立即遗忘；等待者已持有指针，不受影响。
                lock(&self.ops).remove(key);
            }
            return outcome;
        }

        // 等待首个执行完成。
        let mut entry = lock(&state.state);
        if timeout_ms > 0 {
            let timeout = std::time::Duration::from_millis(timeout_ms.max(1) as u64);
            let (guard, wait) = state
                .ready
                .wait_timeout_while(entry, timeout, |entry| !entry.done)
                .map_err(|_| "op registry poisoned".to_owned())?;
            entry = guard;
            if wait.timed_out() && !entry.done {
                return Err("operation wait timed out".to_owned());
            }
        } else {
            while !entry.done {
                entry = state
                    .ready
                    .wait(entry)
                    .map_err(|_| "op registry poisoned".to_owned())?;
            }
        }
        match &entry.result {
            Some(Ok(value)) => {
                let typed = value
                    .downcast_ref::<T>()
                    .ok_or_else(|| "op registry result type mismatch".to_owned())?;
                Ok(Arc::new(typed.clone()))
            }
            Some(Err(error)) => Err(error.clone()),
            None => Err("op registry entry missing result".to_owned()),
        }
    }

    /// 使指向该会话的成功缓存失效（会话停止后重放会给出死描述符）。
    pub fn invalidate_session(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut ops = lock(&self.ops);
        let doomed: Vec<String> = ops
            .iter()
            .filter(|(_, state)| {
                let entry = lock(&state.state);
                entry.expires_at_ms != 0 && entry.session_id == session_id
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in doomed {
            ops.remove(&key);
        }
    }

    /// 当前跟踪的键数量（测试/诊断用）。
    pub fn tracked(&self) -> usize {
        lock(&self.ops).len()
    }

    fn evict_expired(&self, now_ms: i64) {
        let mut ops = lock(&self.ops);
        let doomed: Vec<String> = ops
            .iter()
            .filter(|(_, state)| {
                let entry = lock(&state.state);
                entry.expires_at_ms != 0 && now_ms >= entry.expires_at_ms
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in doomed {
            ops.remove(&key);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
