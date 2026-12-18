//! 活动中的历史读取共享缓存。空闲后释放可重建的快照和摘要，不触碰会话与磁盘索引。
use super::{SummaryCache, incremental::TranscriptCache, list_cache::ListCache};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const IDLE: Duration = Duration::from_secs(90);

#[derive(Default)]
pub(super) struct Caches {
    pub(super) transcripts: TranscriptCache,
    pub(super) summary: SummaryCache,
    pub(super) lists: ListCache,
}

struct Lease {
    caches: Arc<Caches>,
    touched: Instant,
}

#[derive(Default)]
pub(super) struct IdleCache(Mutex<Option<Lease>>);

impl IdleCache {
    pub(super) fn get(self: &Arc<Self>) -> Arc<Caches> {
        let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(lease) = current.as_mut() {
            lease.touched = now;
            return Arc::clone(&lease.caches);
        }
        let caches = Arc::new(Caches::default());
        let weak = Arc::downgrade(self);
        // 每个注册表仅首次访问时启动一个可退出的计时器。创建失败就不驻留缓存。
        if std::thread::Builder::new()
            .name("history-idle".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(IDLE);
                    let Some(owner) = weak.upgrade() else { break };
                    if owner.sweep(Instant::now()) {
                        break;
                    }
                }
            })
            .is_ok()
        {
            *current = Some(Lease {
                caches: Arc::clone(&caches),
                touched: now,
            });
        }
        caches
    }

    pub(super) fn invalidate_list(&self) {
        let cache = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| l.caches.clone());
        if let Some(cache) = cache {
            cache.lists.clear();
        }
    }

    fn sweep(&self, now: Instant) -> bool {
        let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(lease) = current.as_ref() else {
            return true;
        };
        if now.saturating_duration_since(lease.touched) >= IDLE
            && Arc::strong_count(&lease.caches) == 1
        {
            let old = current.take();
            drop(current);
            drop(old);
            return true;
        }
        let cache = Arc::clone(&lease.caches);
        drop(current);
        cache.transcripts.expire(now, IDLE);
        false
    }
}

#[test]
fn idle_sweep_protects_active_readers_and_releases_after_use() {
    let owner = Arc::new(IdleCache::default());
    let reader = owner.get();
    let weak = Arc::downgrade(&reader);
    let now = Instant::now();
    assert!(!owner.sweep(now + IDLE));
    assert!(Arc::ptr_eq(&reader, &owner.get()));
    drop(reader);
    assert!(!owner.sweep(now));
    assert!(owner.sweep(Instant::now() + IDLE));
    assert!(weak.upgrade().is_none());
}
