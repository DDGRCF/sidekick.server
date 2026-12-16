//! 只对已接入的运行时刷新账户指标。配置查询和列表不等待外部 I/O。
use super::{AgentSession, Arc, BridgeService, lock};
use crate::frames::QuotaInfo;
use crate::runtime::{quota::merge_newer, quota_providers as providers};
use std::collections::BTreeMap;

impl BridgeService {
    pub(super) fn quota_snapshots(&self, refresh: bool) -> BTreeMap<String, QuotaInfo> {
        let agents: Vec<_> = lock(&self.agents)
            .values()
            .map(super::ManagedAgent::agent)
            .collect();
        let mut out = BTreeMap::new();
        for tool in &self.config.tools {
            merge_newer(&mut out, tool, self.quotas.peek(tool).as_ref());
        }
        for agent in agents {
            let session = agent.session();
            let tool = session.tool();
            let config = session.config();
            merge_newer(&mut out, &tool, config.quota.as_deref());
            if refresh && !agent.is_closed() {
                self.refresh_quota(&agent);
            }
        }
        out
    }

    pub(super) fn refresh_quota(&self, agent: &Arc<AgentSession>) {
        let session = agent.session();
        let tool = session.tool();
        let Some((ttl, retry)) = providers::cache_policy(&tool) else {
            return;
        };
        let cache = self.quotas.channel(&tool);
        let weak = Arc::downgrade(agent);
        let cached = cache.get(ttl, retry.max(15_000), true, move || {
            let agent = weak.upgrade()?;
            if agent.is_closed() {
                return None;
            }
            let quota = fetch(&tool, &agent, Self::now_ms())?;
            agent.session().set_quota(quota.clone());
            Some(quota)
        });
        if let Some(quota) = cached {
            session.set_quota(quota);
        }
    }
}

fn fetch(tool: &str, agent: &AgentSession, now: i64) -> Option<QuotaInfo> {
    let http = crate::runtime::http::CurlTransport::default();
    match tool {
        "codex" => crate::runtime::codex::read_account_quota(agent, now),
        "claude" => crate::runtime::quota_claude::observe(&http, &providers::default_home(), now),
        "omp" | "antigravity" => providers::cli_quota(tool, &agent.session().config().model, now),
        _ => providers::fetch_for_tool(
            tool,
            &providers::QuotaSources {
                home: providers::default_home(),
                http: &http,
                acp: &crate::runtime::quota_acp::ProcessAcpStdio,
            },
            now,
        ),
    }
}
