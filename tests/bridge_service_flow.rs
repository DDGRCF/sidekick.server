//! Service 流程：Hello 组装、会话缓存与目标解析。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::bridge::service_flow::{
    BASE_CAPABILITIES, ConversationCache, NATIVE_PTY_CAPABILITY, SessionListCache, ToolSpec,
    build_hello, resolve_input_target, resolve_stream_target,
};
use sidekick_core::frames::{Backend, Conversation, QuotaInfo, Session};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn session(
    id: &str,
    tool: &str,
    conv: Option<(&str, &str)>,
    live: bool,
    activity_ms: i64,
) -> Session {
    Session {
        id: id.to_owned(),
        tool: tool.to_owned(),
        conversation: conv.map(|(id, provider)| {
            Box::new(Conversation {
                id: id.to_owned(),
                provider: provider.to_owned(),
                resumable: true,
            })
        }),
        live,
        last_activity_unix_ms: activity_ms,
        ..Default::default()
    }
}

#[test]
fn hello_lists_tools_workspaces_and_capabilities() -> TResult {
    let tools = vec![
        ToolSpec {
            name: "codex".to_owned(),
            installed: true,
            structured_history: true,
        },
        ToolSpec {
            name: "agy".to_owned(),
            installed: false,
            structured_history: false,
        },
    ];
    let mut quotas = BTreeMap::new();
    quotas.insert(
        "antigravity".to_owned(),
        QuotaInfo {
            plan: "pro".to_owned(),
            windows: Vec::new(),
            summary: "充足".to_owned(),
            updated_unix_ms: 123,
        },
    );
    let workspaces = vec!["/home/me/proj".to_owned(), "/srv/app/".to_owned()];
    let hello = build_hello("bridge-1", &tools, &quotas, &workspaces, true);
    assert_eq!(hello.agent, "bridge-1");
    assert!(!hello.capabilities.iter().any(|cap| cap == "open_in_nvim"));
    assert_eq!(hello.capabilities.len(), BASE_CAPABILITIES.len() + 1);
    assert!(
        hello
            .capabilities
            .iter()
            .any(|cap| cap == CHAT_IDENTITY_CAP)
    );
    assert!(
        hello
            .capabilities
            .iter()
            .any(|cap| cap == NATIVE_PTY_CAPABILITY)
    );
    // 工具：codex 无额度；agy 归一化到 antigravity 后带额度。
    assert_eq!(hello.tools.len(), 2);
    assert_eq!(hello.tools[0].name, "codex");
    assert!(hello.tools[0].installed);
    assert!(hello.tools[0].structured_history);
    assert!(hello.tools[0].quota.is_none());
    assert_eq!(hello.tools[1].name, "agy");
    assert!(!hello.tools[1].installed);
    let quota = hello.tools[1].quota.as_ref().ok_or("应有额度")?;
    assert_eq!(quota.plan, "pro");
    // 工作区名称取末段。
    assert_eq!(hello.workspaces.len(), 2);
    assert_eq!(hello.workspaces[0].name, "proj");
    assert_eq!(hello.workspaces[1].name, "app");

    // 无 tmux 时不加 native_pty_v1。
    let hello = build_hello("agent", &[], &BTreeMap::new(), &[], false);
    assert_eq!(hello.capabilities.len(), BASE_CAPABILITIES.len());
    assert!(
        !hello
            .capabilities
            .iter()
            .any(|cap| cap == NATIVE_PTY_CAPABILITY)
    );
    Ok(())
}

#[test]
fn session_cache_ttl_and_invalidation() -> TResult {
    let mut cache = SessionListCache::new();
    assert!(cache.get(0).is_none());
    let sessions = vec![session("s1", "codex", None, true, 10)];
    cache.put(1000, &sessions);
    // TTL 内命中（499ms）。
    assert_eq!(cache.get(1499).map(|list| list.len()), Some(1));
    // 到 500ms 过期。
    assert!(cache.get(1500).is_none());
    // 失效后立即无缓存。
    cache.invalidate();
    assert!(cache.get(1001).is_none());
    // 刷新写入覆盖旧值。
    cache.put(2000, &sessions);
    assert!(cache.get(2100).is_some());
    cache.put(2200, &[]);
    assert_eq!(cache.get(2300).map(|list| list.len()), Some(0));
    Ok(())
}

#[test]
fn conversation_cache_ignores_empty() {
    let mut cache = ConversationCache::new();
    assert!(cache.is_empty());
    cache.remember("", "c1");
    cache.remember("s1", "");
    assert!(cache.is_empty());
    cache.remember("s1", "c1");
    assert_eq!(cache.get("s1"), "c1");
    assert_eq!(cache.get("missing"), "");
    assert_eq!(cache.len(), 1);
    // 覆盖已有绑定。
    cache.remember("s1", "c2");
    assert_eq!(cache.get("s1"), "c2");
}

#[test]
fn input_target_reroutes_to_owner() -> TResult {
    // 同会话两条：live 的胜出。
    let dead = session("a", "codex", Some(("c1", "")), false, 9_000_000_000);
    let live = session("b", "codex", Some(("c1", "")), true, 0);
    let sessions = vec![dead, live];
    assert_eq!(resolve_input_target("a", &sessions), "b");
    assert_eq!(resolve_input_target("b", &sessions), "b");

    // 不同会话、无会话、空会话、provider 归一化不同都返回原 id。
    let other = session("c", "codex", Some(("c2", "")), true, 100);
    let sessions = vec![session("x", "codex", Some(("c9", "")), false, 1), other];
    assert_eq!(resolve_input_target("x", &sessions), "x");
    assert_eq!(resolve_input_target("missing", &sessions), "missing");
    let bare = vec![
        session("n", "codex", None, true, 1),
        session("e", "codex", Some(("", "")), true, 2),
    ];
    assert_eq!(resolve_input_target("n", &bare), "n");
    assert_eq!(resolve_input_target("e", &bare), "e");
    // 别名归一化后同组（agy → antigravity）。
    let first = session("p1", "agy", Some(("c7", "antigravity")), false, 0);
    let mut second = session("p2", "antigravity", Some(("c7", "antigravity")), false, 0);
    second.attached_locally = true;
    let sessions = vec![first, second];
    assert_eq!(resolve_input_target("p1", &sessions), "p2");
    Ok(())
}

#[test]
fn stream_target_sources() -> TResult {
    let raw = vec![
        session("dup", "codex", Some(("c1", "")), false, 0),
        session("owner", "codex", Some(("c1", "")), true, 0),
        session("rec", "claude", Some(("c2", "claude")), true, 0),
        session("fresh", "pi", None, true, 0),
    ];
    let remembered = |sid: &str| {
        if sid == "fresh" {
            "c9".to_owned()
        } else {
            String::new()
        }
    };

    // 空 id → invalid。
    let target = resolve_stream_target("", &raw, None, &remembered);
    assert_eq!(target.source, "invalid");
    assert!(target.conv_id.is_empty());

    // runtime 命中 → rpc（空 conv 也带来源）。
    let target = resolve_stream_target("dup", &raw, Some("c-rt"), &remembered);
    assert_eq!(target.source, "rpc");
    assert_eq!(target.canonical, "dup");
    assert_eq!(target.conv_id, "c-rt");
    let target = resolve_stream_target("dup", &raw, Some(""), &remembered);
    assert_eq!(target.source, "rpc");
    assert!(target.conv_id.is_empty());

    // 未知会话。
    let target = resolve_stream_target("ghost", &raw, None, &remembered);
    assert_eq!(target.source, "unknown-session");

    // 重复会话 → 规范化为归属者并取归属者会话 id。
    let target = resolve_stream_target("dup", &raw, None, &remembered);
    assert_eq!(target.source, "dedupe-owner");
    assert_eq!(target.canonical, "owner");
    assert_eq!(target.conv_id, "c1");

    // 会话记录绑定。
    let target = resolve_stream_target("owner", &raw, None, &remembered);
    assert_eq!(target.source, "session-record");
    assert_eq!(target.canonical, "owner");
    assert_eq!(target.conv_id, "c1");

    // 粘性缓存。
    let target = resolve_stream_target("fresh", &raw, None, &remembered);
    assert_eq!(target.source, "sticky-cache");
    assert_eq!(target.conv_id, "c9");

    // 未绑定。
    let target = resolve_stream_target("fresh", &raw, None, &|_| String::new());
    assert_eq!(target.source, "unbound");
    assert!(target.conv_id.is_empty());

    // 死会话依旧能被解析（由 dedupe 决定归属）。
    let dead_only = vec![session("dead", "codex", Some(("c5", "")), false, 0)];
    let target = resolve_stream_target("dead", &dead_only, None, &remembered);
    assert_eq!(target.source, "session-record");
    assert_eq!(target.canonical, "dead");
    let _ = Backend::Rpc;
    Ok(())
}
