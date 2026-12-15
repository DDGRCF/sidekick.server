//! 会话清单扫描（对照基线 `Service.scanSessionsRaw` 与 `ListSessions`）。
//!
//! 把 runtime 会话与复用器会话合并成协议 `Session` 列表，用状态记录补齐
//! cwd/标题/会话绑定，并用原生活动日志细化活动状态。

use std::collections::{BTreeSet, HashMap};

use crate::bridge::pty_stream::short_dir_label;
use crate::bridge::runtime_bridge::sibling_control_file;
use crate::bridge::service_logic::{dedupe_conversation_sessions, state_to_session_activity};
use crate::frames::{Backend, Conversation, Session, SessionActivity};
use crate::mux::Session as MuxSession;
use crate::runtime::local_thinking::canonical_tool;
use crate::state::Record;
use crate::state::events::NativeActivity;

/// 扫描所需的只读外部信息（全部以闭包注入，便于离线测试）。
pub struct ScanContext<'a> {
    /// 已读取的状态记录（`state.list` 的结果）。
    pub state_records: &'a [Record],
    /// 某会话上处于远程附加状态的 PTY 数量。
    pub remote_pty_attach_count: &'a dyn Fn(&str) -> i64,
    /// 由 pane 进程 pid 反查会话 id（无则空串）。
    pub resolve_conv_from_pid: &'a dyn Fn(&str, i64) -> String,
    /// 之前记住的会话绑定（无则空串）。
    pub remembered_conversation: &'a dyn Fn(&str) -> String,
    /// 读取原生活动（tool、conv_id、额外事件路径）。
    pub native_activity: &'a NativeActivityFn<'a>,
}

/// 原生活动查询闭包签名。
pub type NativeActivityFn<'a> = dyn Fn(&str, &str, &[String]) -> Option<NativeActivity> + 'a;

/// 扫描结果：会话列表与扫描过程中新发现的绑定。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanResult {
    /// 未去重的会话清单。
    pub sessions: Vec<Session>,
    /// 需要写回缓存的 `(session_id, conversation_id)` 绑定。
    pub new_bindings: Vec<(String, String)>,
}

fn record_for<'a>(records: &'a [Record], key: &str) -> Option<&'a Record> {
    records.iter().find(|record| record.key == key)
}

/// 合并 runtime 会话与复用器会话（顺序：runtime 在前，复用器在后，按 id 去重）。
pub fn scan_sessions_raw(
    runtime_sessions: &[Session],
    mux_sessions: &[MuxSession],
    context: &ScanContext<'_>,
) -> ScanResult {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut sessions: Vec<Session> = Vec::new();
    for runtime in runtime_sessions {
        if seen.insert(runtime.id.clone()) {
            sessions.push(runtime.clone());
        }
    }
    let mut new_bindings = Vec::new();
    for mux in mux_sessions {
        if !seen.insert(mux.id.clone()) {
            continue;
        }
        let mut attached_local = mux.attached_locally;
        if mux.attached_count > 0 {
            attached_local = mux.attached_count > (context.remote_pty_attach_count)(&mux.id);
        }
        let live = !mux.dead;
        let mut proto = Session {
            id: mux.id.clone(),
            tool: mux.tool.clone(),
            cwd: mux.cwd.clone(),
            instance_id: mux.instance_id.clone(),
            backend: mux.backend,
            live,
            attached_locally: attached_local,
            last_activity_unix_ms: mux.last_activity_unix_ms,
            activity: SessionActivity::Idle,
            ..Default::default()
        };
        let mut extra_event_paths: Vec<String> = Vec::new();
        if let Some(record) = record_for(context.state_records, &mux.id) {
            if !record.cwd.is_empty() {
                proto.cwd = record.cwd.clone();
            }
            proto.title = record.title.clone();
            if proto.instance_id.is_empty() {
                proto.instance_id = record.instance_id.clone();
            }
            if let Some(conversation) = &record.conversation {
                proto.conversation = Some(Box::new(Conversation {
                    id: conversation.id.clone(),
                    provider: conversation.provider.clone(),
                    resumable: conversation.resumable,
                }));
                if let Some(control) = conversation
                    .data
                    .get("control")
                    .and_then(|value| value.as_str())
                    && !control.is_empty()
                {
                    let sibling =
                        sibling_control_file(std::path::Path::new(control), ".events.jsonl");
                    extra_event_paths.push(sibling.to_string_lossy().into_owned());
                }
            }
        }
        if proto.tool == "shell" && proto.title.is_empty() {
            proto.title = format!("终端 · {}", short_dir_label(&proto.cwd));
        }
        let has_conversation = proto
            .conversation
            .as_ref()
            .is_some_and(|conversation| !conversation.id.is_empty());
        if !has_conversation {
            let mut found = (context.resolve_conv_from_pid)(&proto.tool, mux.pane_pid);
            if found.is_empty() {
                found = (context.remembered_conversation)(&mux.id);
            }
            if !found.is_empty() {
                new_bindings.push((mux.id.clone(), found.clone()));
                proto.conversation = Some(Box::new(Conversation {
                    id: found,
                    provider: canonical_tool(&proto.tool),
                    resumable: true,
                }));
            }
        }
        let conv_id = proto
            .conversation
            .as_ref()
            .map(|conversation| conversation.id.clone())
            .unwrap_or_default();
        if (!conv_id.is_empty() || !extra_event_paths.is_empty())
            && let Some(activity) =
                (context.native_activity)(&proto.tool, &conv_id, &extra_event_paths)
        {
            proto.activity = state_to_session_activity(activity.activity);
            proto.status_text = activity.status_text.clone();
            proto.activity_since_unix_ms = activity.updated_ms;
        }
        sessions.push(proto);
    }
    ScanResult {
        sessions,
        new_bindings,
    }
}

/// 按最近活动倒序并去重同会话（`ListSessions` 的对外结果）。
pub fn list_sessions_sorted(sessions: Vec<Session>) -> Vec<Session> {
    let mut out = sessions;
    out.sort_by_key(|session| std::cmp::Reverse(session.last_activity_unix_ms));
    dedupe_conversation_sessions(out)
}

/// 会话 id → 复用的记录映射（保留接口以防调用方需要按 id 查找）。
pub fn index_by_id(sessions: &[Session]) -> HashMap<String, Session> {
    sessions
        .iter()
        .map(|session| (session.id.clone(), session.clone()))
        .collect()
}

/// 复用器后端名（诊断/日志用）。
pub fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Unspecified => "unspecified",
        Backend::Tmux => "tmux",
        Backend::Zellij => "zellij",
        Backend::Rpc => "rpc",
        Backend::Unknown(_) => "unknown",
    }
}
