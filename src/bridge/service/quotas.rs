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
        let tool = crate::runtime::local_thinking::canonical_tool(&session.tool());
        let Some((ttl, retry)) = providers::cache_policy(&tool) else {
            return;
        };
        let cache = self.quotas.channel(&tool);
        let weak = Arc::downgrade(agent);
        let registry = Arc::downgrade(&self.agents);
        let cached = cache.get(ttl, retry.max(15_000), true, move || {
            let agent = weak.upgrade()?;
            if agent.is_closed() {
                return None;
            }
            let quota = fetch(&tool, &agent, Self::now_ms())?;
            // 同一工具只发起一次查询。返回时再取订阅者，覆盖查询期间新加入的会话。
            let agents: Vec<_> = registry
                .upgrade()
                .map(|all| {
                    lock(&all)
                        .values()
                        .map(super::ManagedAgent::agent)
                        .collect()
                })
                .unwrap_or_default();
            distribute(
                &tool,
                &quota,
                agents
                    .iter()
                    .filter(|peer| !peer.is_closed())
                    .map(|peer| peer.session()),
            );
            Some(quota)
        });
        if let Some(quota) = cached {
            session.set_quota(quota);
        }
    }
}

fn fetch(tool: &str, agent: &AgentSession, now: i64) -> Option<QuotaInfo> {
    let http = crate::net::outbound::CurlTransport::default();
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

fn distribute(
    tool: &str,
    quota: &QuotaInfo,
    sessions: impl IntoIterator<Item = Arc<crate::session::SingleSession>>,
) {
    for session in sessions {
        if crate::runtime::local_thinking::canonical_tool(&session.tool()) == tool {
            session.set_quota(quota.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, QuotaInfo, distribute};
    use crate::session::{SessionSpec, SingleSession};

    #[test]
    fn quota_reaches_each_session_of_the_same_tool_only() -> Result<(), Box<dyn std::error::Error>>
    {
        let sessions = ["agy", "antigravity", "codex"].map(|tool| {
            Arc::new(SingleSession::new(
                SessionSpec {
                    tool: tool.into(),
                    ..Default::default()
                },
                1,
            ))
        });
        let quota = QuotaInfo {
            updated_unix_ms: 12,
            summary: "available".into(),
            ..Default::default()
        };
        distribute("antigravity", &quota, sessions.clone());
        for session in &sessions[..2] {
            assert_eq!(session.config().quota.as_deref(), Some(&quota));
        }
        assert!(sessions[2].config().quota.is_none());
        Ok(())
    }
}
