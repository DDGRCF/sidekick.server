//! 分页快照只在同一查询间共享。磁盘读取在全局缓存锁外执行。
use super::registry::{decode_offset, encode_offset};
use crate::frames::HistoryEntry;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

/// 聚合列表缓存有效期（毫秒），与基线 `historyListCacheTTL` 一致。
const LIST_CACHE_TTL_MS: i64 = 2_000;
/// 列表默认条目数。
const DEFAULT_LIST_LIMIT: u32 = 50;
/// 列表条目上限。
const MAX_LIST_LIMIT: u32 = 200;

const LIST_CACHE_KEYS: usize = 32;

const LIST_CACHE_BYTES: usize = 8 << 20;
struct Snapshot {
    entries: Vec<HistoryEntry>,
    order: Mutex<PageOrder>,
    weight: usize,
}
struct CachedList {
    snapshot: Arc<OnceLock<Snapshot>>,
    at_ms: i64,
}

#[derive(Default)]
struct PageOrder {
    indices: Vec<usize>,
    sorted: usize,
}
impl Snapshot {
    fn new(mut entries: Vec<HistoryEntry>) -> Self {
        let weight = entries
            .iter()
            .map(|e| e.encoded_len() + std::mem::size_of::<HistoryEntry>() + 104)
            .sum();
        let mut order = PageOrder::default();
        if entries.iter().any(|e| !e.parent_id.is_empty()) {
            entries.sort_by_key(|e| std::cmp::Reverse(e.updated_unix_ms));
            super::relation::sources_first(&mut entries);
        } else {
            order.indices = (0..entries.len()).collect();
        }
        Self {
            entries,
            weight,
            order: Mutex::new(order),
        }
    }
    fn page(&self, offset: usize, limit: usize) -> (Vec<HistoryEntry>, String) {
        let end = offset.saturating_add(limit).min(self.entries.len());
        if offset >= end {
            return (Vec::new(), String::new());
        }
        let next = if end < self.entries.len() {
            encode_offset(end)
        } else {
            String::new()
        };
        let mut order = lock(&self.order);
        if order.indices.is_empty() {
            return (self.entries[offset..end].to_vec(), next);
        }
        // 保留相同时间戳的原始顺序。只对将要返回的前缀排序，后续页复用已排序部分。
        if order.sorted < end {
            let start = order.sorted;
            let target = end.max(start.saturating_mul(2)).min(self.entries.len());
            let key = |i: &usize| (std::cmp::Reverse(self.entries[*i].updated_unix_ms), *i);
            if target < self.entries.len() {
                order.indices[start..].select_nth_unstable_by_key(target - start, key);
            }
            order.indices[start..target].sort_unstable_by_key(key);
            order.sorted = target;
        }
        (
            order.indices[offset..end]
                .iter()
                .map(|i| self.entries[*i].clone())
                .collect(),
            next,
        )
    }
}

#[derive(Default)]
pub(super) struct ListCache(Mutex<HashMap<String, CachedList>>);
impl ListCache {
    pub(super) fn clear(&self) {
        lock(&self.0).clear();
    }
    pub(super) fn page(
        &self,
        cache_key: String,
        limit: u32,
        token: &str,
        now_ms: i64,
        load: impl FnOnce() -> Vec<HistoryEntry>,
    ) -> (Vec<HistoryEntry>, String) {
        let limit = if limit == 0 {
            DEFAULT_LIST_LIMIT
        } else {
            limit.min(MAX_LIST_LIMIT)
        };
        let pending = {
            let mut cache = lock(&self.0);
            cache.retain(|_, entry| {
                entry.snapshot.get().is_none()
                    || (0..LIST_CACHE_TTL_MS).contains(&now_ms.saturating_sub(entry.at_ms))
            });
            if cache.len() >= LIST_CACHE_KEYS
                && !cache.contains_key(&cache_key)
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, v)| v.at_ms)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
            cache
                .entry(cache_key.clone())
                .or_insert_with(|| CachedList {
                    at_ms: now_ms,
                    snapshot: Arc::default(),
                })
                .snapshot
                .clone()
        };
        let snapshot = pending.get_or_init(|| Snapshot::new(load()));
        {
            let mut cache = lock(&self.0);
            let mut total: usize = cache
                .values()
                .filter_map(|v| v.snapshot.get())
                .map(|s| s.weight)
                .sum();
            while total > LIST_CACHE_BYTES {
                let Some((key, weight)) = cache
                    .iter()
                    .filter(|(_, v)| v.snapshot.get().is_some())
                    .min_by_key(|(k, v)| (*k == &cache_key, v.at_ms))
                    .and_then(|(key, v)| Some((key.clone(), v.snapshot.get()?.weight)))
                else {
                    break;
                };
                cache.remove(&key);
                total = total.saturating_sub(weight);
            }
        }
        snapshot.page(decode_offset(token), limit as usize)
    }
}
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pages_preserve_ties_and_share_scans() {
        let cache = ListCache::default();
        let mut entries: Vec<_> = (0..10000)
            .map(|i| HistoryEntry {
                title: i.to_string(),
                updated_unix_ms: i % 89,
                ..Default::default()
            })
            .collect();
        let mut token = String::new();
        let mut result = Vec::new();
        let mut scans = 0;
        loop {
            let (page, next) = cache.page("all".into(), 93, &token, 7, || {
                scans += 1;
                entries.clone()
            });
            result.extend(page);
            if next.is_empty() {
                break;
            }
            token = next;
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.updated_unix_ms));
        assert_eq!(scans, 1);
        assert_eq!(result, entries);
    }
}
