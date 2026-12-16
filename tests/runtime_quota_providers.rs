//! Provider 额度缓存接线：分通道、TTL、退避、不支持的工具。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

use serde_json::Value;
use sidekick_core::frames::{QuotaInfo, QuotaWindow};
use sidekick_core::runtime::http::{HttpRequest, HttpResponse, HttpTransport};
use sidekick_core::runtime::quota::Clock;
use sidekick_core::runtime::quota_acp::AcpStdio;
use sidekick_core::runtime::quota_providers::{
    ProviderQuotas, QuotaSources, cache_policy, fetch_for_tool, supports as provider_supports,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-qp-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn snapshot(percent: i32, updated_unix_ms: i64) -> QuotaInfo {
    QuotaInfo {
        plan: "plan".to_owned(),
        windows: vec![QuotaWindow {
            label: "5h".to_owned(),
            used_percent: percent,
            window_minutes: 300,
            resets_at_unix_sec: 0,
        }],
        summary: String::new(),
        updated_unix_ms,
    }
}

fn clock_ref(now: Arc<AtomicI64>) -> Clock {
    Arc::new(move || now.load(Ordering::SeqCst))
}

#[test]
fn policy_covers_four_providers() {
    assert_eq!(cache_policy("opencode"), Some((60_000, 0)));
    assert_eq!(cache_policy("devin"), Some((60_000, 0)));
    assert_eq!(cache_policy("claude"), Some((60_000, 0)));
    // Grok 要驱动整个 ACP 进程，失败后额外退避 30s。
    assert_eq!(cache_policy("grok"), Some((60_000, 30_000)));
    // 别名归一化。
    assert_eq!(cache_policy("agy"), Some((60_000, 0)));
    assert_eq!(cache_policy("codex"), Some((60_000, 0)));
    assert!(!provider_supports("pi"));
    assert!(provider_supports("claude"));
}

#[test]
fn channels_are_independent_and_cached_until_ttl() {
    let now = Arc::new(AtomicI64::new(0));
    let quotas = ProviderQuotas::new(clock_ref(now.clone()));
    let calls = Arc::new(AtomicU32::new(0));

    // 首次：没有快照，触发一次刷新，调用方拿到 None。
    let first = quotas.get("claude", false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(snapshot(10, 1))
        }
    });
    assert!(first.is_none());
    assert_eq!(
        quotas.peek("claude").map(|info| info.updated_unix_ms),
        Some(1)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // TTL 内不再刷新，直接返回缓存。
    now.store(30_000, Ordering::SeqCst);
    let second = quotas.get("claude", false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(snapshot(99, 2))
        }
    });
    assert_eq!(second.map(|info| info.updated_unix_ms), Some(1));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 过了 TTL：刷新一次，返回上一次的值。
    now.store(70_000, Ordering::SeqCst);
    let third = quotas.get("claude", false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(snapshot(99, 2))
        }
    });
    assert_eq!(third.map(|info| info.updated_unix_ms), Some(1));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        quotas.peek("claude").map(|info| info.updated_unix_ms),
        Some(2)
    );

    // 另一个 Provider 是独立通道。
    assert!(quotas.peek("devin").is_none());
    assert!(!quotas.in_flight("devin"));
}

#[test]
fn failed_refresh_keeps_previous_and_backs_off() {
    let now = Arc::new(AtomicI64::new(0));
    let quotas = ProviderQuotas::new(clock_ref(now.clone()));
    quotas.get("grok", false, || Some(snapshot(40, 1)));
    assert_eq!(
        quotas.peek("grok").map(|info| info.updated_unix_ms),
        Some(1)
    );

    // 失败刷新：保留旧值，但退避 30s 内不再尝试。
    now.store(70_000, Ordering::SeqCst);
    let calls = Arc::new(AtomicU32::new(0));
    quotas.get("grok", false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            None
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        quotas.peek("grok").map(|info| info.updated_unix_ms),
        Some(1)
    );

    // 退避未过：不调用。
    now.store(80_000, Ordering::SeqCst);
    quotas.get("grok", false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            None
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 退避到期：再尝试一次。
    now.store(100_000, Ordering::SeqCst);
    quotas.get("grok", false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(snapshot(50, 5))
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        quotas.peek("grok").map(|info| info.updated_unix_ms),
        Some(5)
    );
}

#[test]
fn unsupported_tool_never_fetches() {
    let now = Arc::new(AtomicI64::new(0));
    let quotas = ProviderQuotas::new(clock_ref(now));
    let called = Arc::new(AtomicU32::new(0));
    let value = quotas.get("unknown", false, {
        let called = Arc::clone(&called);
        move || {
            called.fetch_add(1, Ordering::SeqCst);
            Some(snapshot(1, 1))
        }
    });
    assert!(value.is_none());
    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert!(quotas.peek("unknown").is_none());
}

struct StubHttp {
    status: u16,
    body: Vec<u8>,
    seen: std::rc::Rc<std::cell::RefCell<Vec<HttpRequest>>>,
}

impl HttpTransport for StubHttp {
    fn request(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.seen.borrow_mut().push(request.clone());
        Ok(HttpResponse {
            status: self.status,
            body: self.body.clone(),
        })
    }
}

struct StubAcp {
    result: serde_json::Value,
}

impl AcpStdio for StubAcp {
    fn call(&self, _binary: &Path, _args: &[String], _method: &str) -> Result<Value, String> {
        Ok(self.result.clone())
    }
}

#[test]
fn fetch_for_tool_dispatches_and_returns_none_without_credentials() -> TResult {
    let home = temp_home("fetch")?;
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let http = StubHttp {
        status: 200,
        body: Vec::new(),
        seen: seen.clone(),
    };
    let acp = StubAcp {
        result: serde_json::json!({"subscription_tier": "Free"}),
    };
    let sources = QuotaSources {
        http: &http,
        acp: &acp,
        home: home.clone(),
    };

    // 没有凭据：四个 Provider 都不报额度，也不发请求。
    for tool in ["opencode", "devin", "claude", "grok"] {
        assert!(fetch_for_tool(tool, &sources, 0).is_none(), "{tool}");
    }
    assert!(seen.borrow().is_empty());
    assert!(fetch_for_tool("codex", &sources, 0).is_none());

    // Claude 有凭据就能抓到用量。
    let path = home.join(".claude/.credentials.json");
    std::fs::create_dir_all(path.parent().ok_or("父目录")?)?;
    std::fs::write(
        &path,
        r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"","expiresAt":0,"subscriptionType":"max"}}"#,
    )?;
    let http = StubHttp {
        status: 200,
        body: br#"{"five_hour":{"utilization":12}}"#.to_vec(),
        seen: seen.clone(),
    };
    let sources = QuotaSources {
        http: &http,
        acp: &acp,
        home: home.clone(),
    };
    let info = fetch_for_tool("claude", &sources, 7).ok_or("claude 应抓到额度")?;
    assert_eq!(info.updated_unix_ms, 7);
    assert_eq!(info.plan, "max");
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
