//! 新建面板按已安装的工具刷新账户指标，聊天只刷新当前运行时。配置查询和列表不等待外部 I/O。
pub(super) mod scoped;
use super::{AgentSession, Arc, BridgeService, lock};
use crate::frames::QuotaInfo;
use crate::runtime::local_thinking::canonical_tool;
use crate::runtime::{quota::merge_newer, quota_providers as providers};
use std::collections::{BTreeMap, BTreeSet};

impl BridgeService {
    pub(super) fn quota_snapshots(&self, refresh: bool) -> BTreeMap<String, QuotaInfo> {
        let agents: Vec<_> = lock(&self.agents)
            .values()
            .map(super::ManagedAgent::agent)
            .collect();
        let mut out = BTreeMap::new();
        let mut active = BTreeSet::new();
        for agent in agents {
            if agent.is_closed() {
                continue;
            }
            let session = agent.session();
            let tool = canonical_tool(&session.tool());
            if matches!(tool.as_str(), "pi" | "omp") {
                continue;
            }
            let config = session.config();
            merge_newer(&mut out, &tool, config.quota.as_deref());
            if refresh && active.insert(tool) {
                self.refresh_quota(&agent);
            }
        }
        for name in &self.config.tools {
            let tool = canonical_tool(name);
            if tool == "omp" {
                let quota = self
                    .scoped_quotas
                    .picker(refresh && super::executable_available("omp"));
                merge_newer(&mut out, &tool, quota.as_ref());
                continue;
            }
            merge_newer(&mut out, &tool, self.quotas.peek(&tool).as_ref());
            if refresh
                && !active.contains(&tool)
                && supports_idle(&tool)
                && super::executable_available(&super::binary_for_tool(&tool))
            {
                self.request_quota(tool, None);
            }
        }
        out
    }

    pub(super) fn refresh_quota(&self, agent: &Arc<AgentSession>) {
        let session = agent.session();
        let tool = canonical_tool(&session.tool());
        if matches!(tool.as_str(), "pi" | "omp") {
            self.scoped_quotas.refresh(&tool, &session);
            return;
        }
        if let Some(quota) = self.request_quota(tool, Some(agent)) {
            session.set_quota(quota);
        }
    }

    fn request_quota(&self, tool: String, agent: Option<&Arc<AgentSession>>) -> Option<QuotaInfo> {
        let (ttl, retry) = providers::cache_policy(&tool)?;
        let cache = self.quotas.channel(&tool);
        let weak = agent.map(Arc::downgrade);
        let registry = Arc::downgrade(&self.agents);
        cache.get(ttl, retry.max(30_000), true, move || {
            let agent = weak
                .and_then(|owner| owner.upgrade())
                .filter(|a| !a.is_closed());
            let quota = fetch(&tool, agent.as_deref(), Self::now_ms())?;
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
        })
    }
}

// 不为额度启动 Codex 会话、扫描对话正文或拉起 Grok ACP 进程。
fn supports_idle(tool: &str) -> bool {
    matches!(
        tool,
        "devin" | "claude" | "opencode" | "antigravity" | "omp"
    )
}

fn fetch(tool: &str, agent: Option<&AgentSession>, now: i64) -> Option<QuotaInfo> {
    let http = crate::net::outbound::CurlTransport::default();
    match tool {
        "codex" => crate::runtime::codex::read_account_quota(agent?, now),
        "claude" => crate::runtime::quota_claude::observe(&http, &providers::default_home(), now),
        "antigravity" => {
            let model = agent
                .map(|a| a.session().config().model)
                .unwrap_or_default();
            crate::runtime::usage::parse_antigravity_usage_json(
                &providers::cli_usage(tool)?,
                &model,
                now,
            )
        }
        "grok" if agent.is_none() => None,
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
    fn picker_can_refresh_installed_providers_without_a_session() {
        for tool in ["devin", "claude", "opencode", "agy", "omp"] {
            let key = super::canonical_tool(tool);
            assert!(
                super::supports_idle(&key) && super::providers::supports(&key),
                "{tool} 应可独立查询"
            );
        }
        for tool in ["pi", "shell", "codex", "grok"] {
            assert!(!super::supports_idle(tool), "{tool} 不应隐式启动会话");
        }
    }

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
