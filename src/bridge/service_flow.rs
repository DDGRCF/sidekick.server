//! `Service` 里可离线验证的流程逻辑：Hello 应答组装、会话缓存、
//! 会话绑定缓存与流目标/输入目标解析。

use std::collections::BTreeMap;

use crate::bridge::remote_logic::CHAT_IDENTITY_CAP;
use crate::bridge::service_logic::{SESSIONS_LIST_CACHE_TTL_MS, owner_score};
use crate::frames::{Hello, QuotaInfo, Session, ToolInfo};
use crate::runtime::local_thinking::canonical_tool;

/// 基础能力列表（顺序与基线 `HelloInfo` 一致）。
pub const BASE_CAPABILITIES: &[&str] = &[
    "terminal",
    "history",
    "media",
    "files",
    "commands",
    "rpc_runtime",
    "session_config",
    "native_access_v1",
    "agent_defaults",
    "runtime_requests",
    "workspace_context",
    "open_in_nvim",
    "agent_references",
    "workspace_manage",
    CHAT_IDENTITY_CAP,
];

/// 存在 tmux 后端时追加的能力。
pub const NATIVE_PTY_CAPABILITY: &str = "native_pty_v1";

/// 构建 Hello 所需的单个工具信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSpec {
    /// 工具名（已归一化）。
    pub name: String,
    /// 是否已安装（二进制可解析）。
    pub installed: bool,
    /// 是否有结构化历史（或由 RPC/ACP 运行时流式提供）。
    pub structured_history: bool,
}

fn workspace_name(cwd: &str) -> String {
    cwd.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(cwd)
        .to_owned()
}

/// 组装 `Hello` 应答：能力列表、工具清单（带额度）与工作区列表。
pub fn build_hello(
    agent: &str,
    tools: &[ToolSpec],
    quotas: &BTreeMap<String, QuotaInfo>,
    workspaces: &[String],
    has_tmux: bool,
) -> Hello {
    let mut capabilities: Vec<String> = BASE_CAPABILITIES
        .iter()
        .map(|cap| (*cap).to_owned())
        .collect();
    if has_tmux {
        capabilities.push(NATIVE_PTY_CAPABILITY.to_owned());
    }
    let tool_infos = tools
        .iter()
        .map(|tool| ToolInfo {
            name: tool.name.clone(),
            installed: tool.installed,
            structured_history: tool.structured_history,
            quota: quotas
                .get(&canonical_tool(&tool.name))
                .map(|quota| Box::new(quota.clone())),
        })
        .collect();
    let workspaces = workspaces
        .iter()
        .map(|cwd| crate::frames::Workspace {
            cwd: cwd.clone(),
            name: workspace_name(cwd),
        })
        .collect();
    Hello {
        agent: agent.to_owned(),
        capabilities,
        tools: tool_infos,
        workspaces,
    }
}

/// 会话列表缓存（500 毫秒 TTL）。
#[derive(Default)]
pub struct SessionListCache {
    cached: Option<(u64, Vec<Session>)>,
}

impl SessionListCache {
    /// 新建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取缓存；超过 TTL 返回 `None`。
    pub fn get(&self, now_ms: u64) -> Option<Vec<Session>> {
        match &self.cached {
            Some((at, sessions)) if now_ms.saturating_sub(*at) < SESSIONS_LIST_CACHE_TTL_MS => {
                Some(sessions.clone())
            }
            _ => None,
        }
    }

    /// 写入缓存（`now_ms` 为扫描完成时间）。
    pub fn put(&mut self, now_ms: u64, sessions: &[Session]) {
        self.cached = Some((now_ms, sessions.to_vec()));
    }

    /// 让缓存立即失效（记住新会话绑定后调用）。
    pub fn invalidate(&mut self) {
        self.cached = None;
    }
}

/// 会话绑定缓存（`session_id → conversation_id`）。
#[derive(Default)]
pub struct ConversationCache {
    resolved: BTreeMap<String, String>,
}

impl ConversationCache {
    /// 新建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记住绑定（空 id 或空会话 id 忽略）。
    pub fn remember(&mut self, session_id: &str, conv_id: &str) {
        if session_id.is_empty() || conv_id.is_empty() {
            return;
        }
        self.resolved
            .insert(session_id.to_owned(), conv_id.to_owned());
    }

    /// 查询绑定（无则空串）。
    pub fn get(&self, session_id: &str) -> String {
        self.resolved.get(session_id).cloned().unwrap_or_default()
    }

    /// 条目数（诊断/测试用）。
    pub fn len(&self) -> usize {
        self.resolved.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.resolved.is_empty()
    }
}

/// 流目标解析结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamTarget {
    /// 持有该会话的规范 session id。
    pub canonical: String,
    /// 会话 id（无绑定为空）。
    pub conv_id: String,
    /// 绑定来源：`rpc`/`session-record`/`dedupe-owner`/`sticky-cache`/`unbound`/`unknown-session`/`invalid`。
    pub source: &'static str,
}

/// 输入目标解析：把被寻址的会话映射到它的会话归属者（同会话重复时选分最高者）。
///
/// 若调用方已有 runtime 命中，应直接返回 `session_id`，不调用本函数。
pub fn resolve_input_target(session_id: &str, raw_sessions: &[Session]) -> String {
    let Some(target) = raw_sessions.iter().find(|session| session.id == session_id) else {
        return session_id.to_owned();
    };
    let Some(target_conv) = &target.conversation else {
        return session_id.to_owned();
    };
    if target_conv.id.is_empty() {
        return session_id.to_owned();
    }
    let target_tool = if target_conv.provider.is_empty() {
        target.tool.clone()
    } else {
        target_conv.provider.clone()
    };
    let canonical_target = canonical_tool(&target_tool);
    let mut best = target;
    for session in raw_sessions {
        let Some(conv) = &session.conversation else {
            continue;
        };
        if conv.id != target_conv.id {
            continue;
        }
        let tool = if conv.provider.is_empty() {
            session.tool.clone()
        } else {
            conv.provider.clone()
        };
        if canonical_tool(&tool) != canonical_target {
            continue;
        }
        if owner_score(session) > owner_score(best) {
            best = session;
        }
    }
    best.id.clone()
}

/// 解析订阅/回放/输入共用的流目标。
///
/// `rpc_conv` 为 `Some` 表示该 session id 命中原生运行时（值可能是空串）。
/// `remembered` 查询粘性绑定缓存。
pub fn resolve_stream_target(
    session_id: &str,
    raw_sessions: &[Session],
    rpc_conv: Option<&str>,
    remembered: &dyn Fn(&str) -> String,
) -> StreamTarget {
    if session_id.is_empty() {
        return StreamTarget {
            canonical: session_id.to_owned(),
            conv_id: String::new(),
            source: "invalid",
        };
    }
    if let Some(conv_id) = rpc_conv {
        return StreamTarget {
            canonical: session_id.to_owned(),
            conv_id: conv_id.to_owned(),
            source: "rpc",
        };
    }
    let Some(target) = raw_sessions.iter().find(|session| session.id == session_id) else {
        return StreamTarget {
            canonical: session_id.to_owned(),
            conv_id: String::new(),
            source: "unknown-session",
        };
    };
    let owner = resolve_input_target(session_id, raw_sessions);
    if owner != session_id {
        let conv_id = raw_sessions
            .iter()
            .find(|session| session.id == owner)
            .and_then(|session| session.conversation.as_ref())
            .map(|conversation| conversation.id.clone())
            .unwrap_or_default();
        return StreamTarget {
            canonical: owner,
            conv_id,
            source: "dedupe-owner",
        };
    }
    if let Some(conversation) = &target.conversation {
        return StreamTarget {
            canonical: session_id.to_owned(),
            conv_id: conversation.id.clone(),
            source: "session-record",
        };
    }
    let sticky = remembered(session_id);
    if !sticky.is_empty() {
        return StreamTarget {
            canonical: session_id.to_owned(),
            conv_id: sticky,
            source: "sticky-cache",
        };
    }
    StreamTarget {
        canonical: session_id.to_owned(),
        conv_id: String::new(),
        source: "unbound",
    }
}
