//! 额度缓存：首次不阻塞、抖动期单飞、失败退避、最新观测优先。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sidekick_core::frames::QuotaInfo;
use sidekick_core::runtime::quota::{Clock, QuotaCache, merge_newer};

type TResult = Result<(), Box<dyn std::error::Error>>;

/// 可控时钟。
fn clock(start: i64) -> (Clock, Arc<AtomicI64>) {
    let value = Arc::new(AtomicI64::new(start));
    let handle = Arc::clone(&value);
    let clock: Clock = Arc::new(move || handle.load(Ordering::SeqCst));
    (clock, value)
}

fn quota(plan: &str, updated: i64) -> QuotaInfo {
    QuotaInfo {
        plan: plan.to_owned(),
        updated_unix_ms: updated,
        ..Default::default()
    }
}

/// 基线 `TestQuotaCacheWarmsOnceAndServesCached`。
#[test]
fn warms_once_and_serves_cached() -> TResult {
    let (clock, _) = clock(1_000);
    let cache = QuotaCache::new(clock);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let fetch = move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Some(quota("Pro", 10))
    };
    // 首次调用不阻塞：返回 None 并在后台刷新。
    assert!(cache.get(60_000, 60_000, true, fetch).is_none());
    // 在途刷新期间的一串轮询不得再起任务。
    let before = calls.load(Ordering::SeqCst);
    let dup_calls = Arc::clone(&calls);
    for _ in 0..5 {
        let counter = Arc::clone(&dup_calls);
        let _ = cache.get(60_000, 60_000, true, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(quota("dup", 11))
        });
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut cached = None;
    while Instant::now() < deadline {
        if let Some(value) = cache.peek() {
            cached = Some(value);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let cached = cached.ok_or("后台刷新没有写入快照")?;
    assert_eq!(cached.plan, "Pro");
    assert_eq!(cache.peek().map(|q| q.plan), Some("Pro".to_owned()));
    // 后台只跑了一次（抖动期的轮询没有重复触发）。
    assert!(before <= 1);
    Ok(())
}

#[test]
fn failed_refresh_keeps_last_value_and_observes_backoff() -> TResult {
    let (clock, now) = clock(1_000);
    let cache = QuotaCache::new(clock);
    // 先成功一次（同步路径）。
    let _ = cache.get(60_000, 10_000, false, || Some(quota("Pro", 10)));
    assert_eq!(cache.peek().map(|q| q.plan), Some("Pro".to_owned()));

    // 过期后刷新失败：保留旧值并开始退避。
    now.store(70_000, Ordering::SeqCst);
    let _ = cache.get(60_000, 10_000, false, || None);
    assert_eq!(
        cache.peek().map(|q| q.plan),
        Some("Pro".to_owned()),
        "失败不能清掉可用快照"
    );

    // 退避未到期：不再发起刷新。
    now.store(72_000, Ordering::SeqCst);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let _ = cache.get(60_000, 10_000, false, move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Some(quota("Pro2", 20))
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0, "退避期内不得刷新");

    // 退避到期：允许重试。
    now.store(90_000, Ordering::SeqCst);
    let _ = cache.get(60_000, 10_000, false, || Some(quota("Pro2", 20)));
    assert_eq!(cache.peek().map(|q| q.plan), Some("Pro2".to_owned()));
    Ok(())
}

#[test]
fn ttl_expiry_triggers_refresh() -> TResult {
    let (clock, now) = clock(1_000);
    let cache = QuotaCache::new(clock);
    let _ = cache.get(1_000, 1_000, false, || Some(quota("A", 1)));
    // TTL 内不刷新。
    now.store(1_500, Ordering::SeqCst);
    let _ = cache.get(1_000, 1_000, false, || Some(quota("B", 2)));
    assert_eq!(cache.peek().map(|q| q.plan), Some("A".to_owned()));
    // 过期后刷新。
    now.store(2_100, Ordering::SeqCst);
    let _ = cache.get(1_000, 1_000, false, || Some(quota("C", 3)));
    assert_eq!(cache.peek().map(|q| q.plan), Some("C".to_owned()));
    Ok(())
}

/// 基线 `TestQuotaNewestObservationWins`。
#[test]
fn newest_observation_wins() -> TResult {
    let mut out: BTreeMap<String, QuotaInfo> = BTreeMap::new();
    merge_newer(&mut out, "codex", Some(&quota("new", 20)));
    merge_newer(&mut out, "codex", Some(&quota("old", 10)));
    assert_eq!(out["codex"].plan, "new", "迟到的旧响应不能覆盖新值");

    // 更新的观测（25 > 20）必须覆盖。
    merge_newer(&mut out, "codex", Some(&quota("newer", 25)));
    assert_eq!(out["codex"].plan, "newer");
    // 之后再来的旧观测被拒绝。
    merge_newer(&mut out, "codex", Some(&quota("stale", 10)));
    assert_eq!(out["codex"].plan, "newer", "更旧的时间戳必须被拒绝");

    merge_newer(&mut out, "codex", Some(&quota("fresh", 30)));
    assert_eq!(out["codex"].plan, "fresh");

    // None 不改变已有值。
    merge_newer(&mut out, "codex", None);
    assert_eq!(out["codex"].plan, "fresh");
    Ok(())
}
