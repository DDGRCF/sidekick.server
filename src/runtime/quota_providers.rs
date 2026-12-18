//! 按工具分派的额度抓取与缓存（把四个 Provider 接到 `QuotaCache` 上）。
//!
//! 基线的做法是每个 Provider 一个包级 `quotaCache`，TTL 都是 60s，Grok 额外有
//! 30s 失败退避（因为它要驱动一整个 ACP 进程，代价高）。这里用一个按工具分
//! 通道的 `ProviderQuotas` 表达同一件事，时钟与传输层都可注入。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::frames::QuotaInfo;
use crate::runtime::http::HttpTransport;
use crate::runtime::local_thinking::canonical_tool;
use crate::runtime::quota::QuotaCache;
use crate::runtime::quota_acp::{AcpStdio, FAILURE_RETRY_AFTER_SECS};
use crate::runtime::quota_claude::QUOTA_TTL_SECS as CLAUDE_TTL_SECS;
use crate::runtime::quota_devin::QUOTA_TTL_SECS as DEVIN_TTL_SECS;
use crate::runtime::quota_opencode::QUOTA_TTL_SECS as OPENCODE_TTL_SECS;

/// 抓取额度所需的全部外部依赖。
pub struct QuotaSources<'a> {
    /// HTTP 传输层。
    pub http: &'a dyn HttpTransport,
    /// ACP stdio 驱动。
    pub acp: &'a dyn AcpStdio,
    /// home 目录。
    pub home: PathBuf,
}

/// 一次性抓取某个工具的额度；不支持的工具返回 `None`。
///
/// `now_unix_ms` 同时作为快照时间戳与 OAuth 过期判断。
pub fn fetch_for_tool(
    tool: &str,
    sources: &QuotaSources<'_>,
    now_unix_ms: i64,
) -> Option<QuotaInfo> {
    match canonical_tool(tool).as_str() {
        "opencode" => crate::runtime::quota_opencode::fetch_quota(
            sources.http,
            &crate::runtime::quota_opencode::data_dir(&sources.home),
            now_unix_ms,
        ),
        "devin" => {
            crate::runtime::quota_devin::fetch_quota(sources.http, &sources.home, now_unix_ms)
        }
        "claude" => {
            crate::runtime::quota_claude::fetch_quota(sources.http, &sources.home, now_unix_ms)
        }
        "grok" => crate::runtime::quota_acp::fetch_quota(
            sources.acp,
            &BTreeMap::new(),
            &sources.home,
            now_unix_ms,
        ),
        _ => None,
    }
}

/// 每个工具的 TTL（毫秒）与失败退避（毫秒）。
pub fn cache_policy(tool: &str) -> Option<(i64, i64)> {
    let ttl_secs = match canonical_tool(tool).as_str() {
        "codex" | "omp" | "antigravity" => 60,
        "opencode" => OPENCODE_TTL_SECS,
        "devin" => DEVIN_TTL_SECS,
        "claude" => CLAUDE_TTL_SECS,
        "grok" => crate::runtime::quota_acp::QUOTA_TTL_SECS,
        _ => return None,
    };
    let retry_secs = if canonical_tool(tool) == "grok" {
        FAILURE_RETRY_AFTER_SECS
    } else {
        0
    };
    Some((ttl_secs as i64 * 1000, retry_secs as i64 * 1000))
}

/// 按工具分通道的额度缓存。
#[derive(Clone)]
pub struct ProviderQuotas {
    clock: crate::runtime::quota::Clock,
    caches: Arc<Mutex<BTreeMap<String, QuotaCache>>>,
    empty: QuotaCache,
}

impl ProviderQuotas {
    /// 用注入时钟创建。
    pub fn new(clock: crate::runtime::quota::Clock) -> Self {
        Self {
            clock: Arc::clone(&clock),
            caches: Arc::new(Mutex::new(BTreeMap::new())),
            empty: QuotaCache::new(clock),
        }
    }

    /// 取该工具的缓存；不支持的工具返回持久的空缓存（永远 `None`）。
    pub fn channel(&self, tool: &str) -> QuotaCache {
        let canonical = canonical_tool(tool);
        if cache_policy(&canonical).is_none() {
            return self.empty.clone();
        }
        let mut caches = match self.caches.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(cache) = caches.get(&canonical) {
            return cache.clone();
        }
        let cache = QuotaCache::new(Arc::clone(&self.clock));
        caches.insert(canonical, cache.clone());
        cache
    }

    /// 读取快照并按需后台刷新；返回当前已知值（首次通常为 `None`）。
    ///
    /// `fetcher` 只在真正需要刷新时被调用一次。
    pub fn get(
        &self,
        tool: &str,
        background: bool,
        fetcher: impl FnOnce() -> Option<QuotaInfo> + Send + 'static,
    ) -> Option<QuotaInfo> {
        let (ttl_ms, retry_ms) = cache_policy(tool)?;
        self.channel(tool)
            .get(ttl_ms, retry_ms, background, fetcher)
    }

    /// 当前快照（不触发刷新）。
    pub fn peek(&self, tool: &str) -> Option<QuotaInfo> {
        self.channel(tool).peek()
    }

    /// 是否有在途刷新。
    pub fn in_flight(&self, tool: &str) -> bool {
        self.channel(tool).in_flight()
    }
}

/// 便捷入口：用注入依赖抓取并写入缓存，返回抓到的快照。
pub fn refresh(
    quotas: &ProviderQuotas,
    tool: &str,
    sources: &QuotaSources<'_>,
    now_unix_ms: i64,
) -> Option<QuotaInfo> {
    let fetched = fetch_for_tool(tool, sources, now_unix_ms);
    // 同步刷新以便调用方立刻看到结果（后台刷新由 `get(.., true, ..)` 负责）。
    quotas.get(tool, false, move || fetched);
    quotas.peek(tool)
}

/// 该工具是否有额度抓取实现。
pub fn supports(tool: &str) -> bool {
    cache_policy(tool).is_some()
}

/// 抓取所需依赖的默认 home（`$HOME`，缺失时用当前目录）。
pub fn default_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 该工具的候选数据目录（测试与诊断用）。
pub fn data_dirs(tool: &str, home: &Path) -> Vec<PathBuf> {
    match canonical_tool(tool).as_str() {
        "opencode" => vec![crate::runtime::quota_opencode::data_dir(home)],
        "devin" => vec![crate::runtime::quota_devin::credentials_path(home)],
        "claude" => vec![crate::runtime::quota_claude::credentials_path(home)],
        "grok" => crate::runtime::quota_acp::binary_candidates(home),
        _ => Vec::new(),
    }
}

/// CLI 使用量查询有独立时限和输出上限，不传入聊天内容。
pub(crate) fn cli_quota(tool: &str, model: &str, now: i64) -> Option<QuotaInfo> {
    use crate::runtime::usage;
    use std::io::Read;
    use std::process::{Command, Stdio};
    let (binary, limit) = match tool {
        "omp" => ("omp", usage::OMP_USAGE_TIMEOUT),
        "antigravity" => ("agy", usage::AGY_USAGE_TIMEOUT),
        _ => return None,
    };
    if binary == "agy" {
        super::agy_keyring::retry_if_needed(&default_home());
    }
    let mut child = Command::new("timeout")
        .args([
            "-k",
            "1s",
            &limit.as_secs().to_string(),
            binary,
            "usage",
            "--json",
        ])
        .current_dir(default_home())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut raw = Vec::new();
    const MAX: u64 = 1024 * 1024;
    let read = child.stdout.take()?.take(MAX + 1).read_to_end(&mut raw);
    if !child.wait().ok()?.success() || read.ok()? as u64 > MAX {
        return None;
    }
    match tool {
        "omp" => usage::parse_omp_usage_json(&raw, model, now),
        _ => usage::parse_antigravity_usage_json(&raw, model, now),
    }
}
