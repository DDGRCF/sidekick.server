//! 每键令牌桶限流（对照基线 `ratelimit.go`）。
//!
//! 时钟由调用方注入（Unix 毫秒），因此「多久回满、何时淘汰」都能确定性测试。

use std::collections::BTreeMap;

/// 空闲桶的存活时间（毫秒）。
pub const BUCKET_IDLE_TTL_MS: i64 = 10 * 60 * 1000;
/// 桶数量上限。
pub const MAX_RATE_LIMIT_KEYS: usize = 10_000;
/// 每 256 次操作扫描一次（`0xff` 掩码）。
pub const SWEEP_INTERVAL_MASK: u64 = 0xff;

/// 单个键的令牌桶。
#[derive(Clone, Debug, Default, PartialEq)]
struct Bucket {
    tokens: f64,
    last_ms: i64,
}

/// 令牌桶限流器。
#[derive(Debug, Default)]
pub struct RateLimiter {
    rate_per_second: f64,
    burst: f64,
    operations: u64,
    buckets: BTreeMap<String, Bucket>,
}

impl RateLimiter {
    /// 用「每分钟配额 + 突发容量」构造。
    pub fn new(per_minute: i64, burst: i64) -> Self {
        Self {
            rate_per_second: per_minute as f64 / 60.0,
            burst: burst as f64,
            operations: 0,
            buckets: BTreeMap::new(),
        }
    }

    /// 该键当前是否有配额（不足时拒绝）。
    pub fn allow(&mut self, key: &str, now_ms: i64) -> bool {
        if key.is_empty() {
            return true;
        }
        self.operations = self.operations.wrapping_add(1);
        if self.operations & SWEEP_INTERVAL_MASK == 0 || self.buckets.len() >= MAX_RATE_LIMIT_KEYS {
            self.prune(now_ms);
        }
        match self.buckets.get_mut(key) {
            None => {
                self.buckets.insert(
                    key.to_owned(),
                    Bucket {
                        tokens: self.burst - 1.0,
                        last_ms: now_ms,
                    },
                );
                true
            }
            Some(bucket) => {
                let elapsed_seconds = now_ms.saturating_sub(bucket.last_ms) as f64 / 1000.0;
                bucket.last_ms = now_ms;
                bucket.tokens += elapsed_seconds * self.rate_per_second;
                if bucket.tokens > self.burst {
                    bucket.tokens = self.burst;
                }
                if bucket.tokens < 1.0 {
                    return false;
                }
                bucket.tokens -= 1.0;
                true
            }
        }
    }

    /// 跟踪的键数量（测试/诊断用）。
    pub fn tracked(&self) -> usize {
        self.buckets.len()
    }

    fn prune(&mut self, now_ms: i64) {
        self.buckets
            .retain(|_, bucket| now_ms.saturating_sub(bucket.last_ms) <= BUCKET_IDLE_TTL_MS);
        if self.buckets.len() < MAX_RATE_LIMIT_KEYS {
            return;
        }
        // 仍超上限：淘汰最久未用的桶，避免头部洪泛撑爆内存。
        if let Some(oldest) = self
            .buckets
            .iter()
            .min_by_key(|(_, bucket)| bucket.last_ms)
            .map(|(key, _)| key.clone())
        {
            self.buckets.remove(&oldest);
        }
    }
}
