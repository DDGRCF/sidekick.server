//! 会话清单扫描：合并、补齐、活动细化与排序。
#![forbid(unsafe_code)]

use sidekick_core::bridge::session_scan::{
    ScanContext, backend_name, list_sessions_sorted, scan_sessions_raw,
};
use sidekick_core::frames::{Backend, Conversation as FrameConversation, Session, SessionActivity};
use sidekick_core::mux::Session as MuxSession;
use sidekick_core::state::events::{NativeActivity, SessionActivity as StateActivity};
use sidekick_core::state::{Conversation as StateConversation, Record};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn attach_zero(_: &str) -> i64 {
    0
}

fn no_conv(_: &str, _: i64) -> String {
    String::new()
}

fn no_remembered(_: &str) -> String {
    String::new()
}

fn no_activity(_: &str, _: &str, _: &[String]) -> Option<NativeActivity> {
    None
}

fn base_ctx(records: &[Record]) -> ScanContext<'_> {
    ScanContext {
        state_records: records,
        remote_pty_attach_count: &attach_zero,
        resolve_conv_from_pid: &no_conv,
        remembered_conversation: &no_remembered,
        native_activity: &no_activity,
    }
}

fn mux(id: &str, tool: &str, cwd: &str, pid: i64) -> MuxSession {
    MuxSession {
        id: id.to_owned(),
        tool: tool.to_owned(),
        cwd: cwd.to_owned(),
        instance_id: String::new(),
        attached_locally: true,
        attached_count: 1,
        last_activity_unix_ms: 1_000,
        windows: 1,
        pane_id: "%0".to_owned(),
        pane_pid: pid,
        dead: false,
        backend: Backend::Tmux,
    }
}

fn record(key: &str, tool: &str, conv: &str) -> Record {
    Record {
        key: key.to_owned(),
        tool: tool.to_owned(),
        cwd: "/work/rec".to_owned(),
        instance_id: "inst9".to_owned(),
        title: "记录标题".to_owned(),
        conversation: Some(StateConversation {
            id: conv.to_owned(),
            provider: tool.to_owned(),
            resumable: true,
            data: Default::default(),
        }),
        forked_from: None,
        runtime_pid: 0,
        mod_time: None,
    }
}

#[test]
fn merges_runtime_and_mux_without_duplicates() -> TResult {
    let runtime_session = Session {
        id: "rt-1".to_owned(),
        tool: "codex".to_owned(),
        live: true,
        ..Default::default()
    };
    let sessions = vec![
        mux("rt-1", "codex", "/dup", 1),
        mux("mux-1", "claude", "/w", 2),
    ];
    let context = base_ctx(&[]);
    let result = scan_sessions_raw(&[runtime_session], &sessions, &context);
    assert_eq!(result.sessions.len(), 2);
    assert_eq!(result.sessions[0].id, "rt-1");
    assert_eq!(result.sessions[1].id, "mux-1");
    // mux 会话默认 idle；attached_count 1 > 0 个远程 PTY → 本地附着为真。
    assert_eq!(result.sessions[1].activity, SessionActivity::Idle);
    assert!(result.sessions[1].attached_locally);
    assert!(result.sessions[1].live);
    Ok(())
}

#[test]
fn state_record_fills_metadata_and_control_path() -> TResult {
    let mut rec = record("mux-1", "codex", "conv-1");
    rec.conversation.as_mut().ok_or("应有会话")?.data.insert(
        "control".to_owned(),
        serde_json::Value::String("/tmp/state/control.json".to_owned()),
    );
    let mut mux_session = mux("mux-1", "codex", "/mux/cwd", 10);
    mux_session.dead = true; // 死 pane：live 为假，但仍出现在列表里
    let activity = NativeActivity {
        activity: StateActivity::Working,
        status_text: "正在处理…".to_owned(),
        updated_ms: 1234,
    };
    let activity_probe = |tool: &str, conv: &str, extra: &[String]| {
        assert_eq!(tool, "codex");
        assert_eq!(conv, "conv-1");
        assert_eq!(extra, vec!["/tmp/state/control.events.jsonl".to_owned()]);
        Some(activity.clone())
    };
    let mut context = base_ctx(std::slice::from_ref(&rec));
    context.native_activity = &activity_probe;
    let result = scan_sessions_raw(&[], &[mux_session], &context);
    let session = result.sessions.first().ok_or("应有会话")?.clone();
    assert!(!session.live, "死 pane 不算 live");
    assert_eq!(session.cwd, "/work/rec", "状态记录的 cwd 覆盖 mux");
    assert_eq!(session.title, "记录标题");
    assert_eq!(session.instance_id, "inst9");
    let conversation = session.conversation.ok_or("应有会话")?;
    assert_eq!(conversation.id, "conv-1");
    assert_eq!(session.activity, SessionActivity::Working);
    assert_eq!(session.status_text, "正在处理…");
    assert_eq!(session.activity_since_unix_ms, 1234);
    Ok(())
}

#[test]
fn shell_sessions_get_terminal_title() -> TResult {
    let context = base_ctx(&[]);
    let sessions = vec![
        mux("sh-1", "shell", "/home/me/project", 1),
        mux("sh-2", "shell", "", 2),
    ];
    let result = scan_sessions_raw(&[], &sessions, &context);
    assert_eq!(result.sessions[0].title, "终端 · project");
    assert_eq!(result.sessions[1].title, "终端 · ~");
    Ok(())
}

#[test]
fn conversation_falls_back_to_pid_then_remembered() -> TResult {
    let from_pid = |tool: &str, pid: i64| {
        assert_eq!(tool, "claude");
        if pid == 77 {
            "from-pid".to_owned()
        } else {
            String::new()
        }
    };
    let remembered = |sid: &str| {
        if sid == "mux-2" {
            "remembered".to_owned()
        } else {
            String::new()
        }
    };
    let mut context = base_ctx(&[]);
    context.resolve_conv_from_pid = &from_pid;
    context.remembered_conversation = &remembered;
    let sessions = vec![
        mux("mux-1", "claude", "/w", 77),
        mux("mux-2", "claude", "/w", 88),
        mux("mux-3", "claude", "/w", 99),
    ];
    let result = scan_sessions_raw(&[], &sessions, &context);
    assert_eq!(
        result.sessions[0]
            .conversation
            .as_ref()
            .map(|c| c.id.as_str()),
        Some("from-pid")
    );
    assert_eq!(
        result.sessions[1]
            .conversation
            .as_ref()
            .map(|c| c.id.as_str()),
        Some("remembered")
    );
    assert!(result.sessions[2].conversation.is_none());
    // 新绑定按发现顺序记录。
    assert_eq!(
        result.new_bindings,
        vec![
            ("mux-1".to_owned(), "from-pid".to_owned()),
            ("mux-2".to_owned(), "remembered".to_owned()),
        ]
    );
    Ok(())
}

#[test]
fn attach_local_respects_remote_pty_count() -> TResult {
    let remotes = |sid: &str| if sid == "mux-1" { 2 } else { 0 };
    let mut context = base_ctx(&[]);
    context.remote_pty_attach_count = &remotes;
    let mut one = mux("mux-1", "codex", "/w", 1);
    one.attached_locally = false;
    one.attached_count = 2; // 2 > 2 为假 → 本地未附着
    let mut two = mux("mux-2", "codex", "/w", 2);
    two.attached_locally = false;
    two.attached_count = 3; // 3 > 0 → 本地附着
    let mut zero = mux("mux-3", "codex", "/w", 3);
    zero.attached_locally = false;
    zero.attached_count = 0; // 不覆盖原值
    let result = scan_sessions_raw(&[], &[one, two, zero], &context);
    assert!(!result.sessions[0].attached_locally);
    assert!(result.sessions[1].attached_locally);
    assert!(!result.sessions[2].attached_locally);
    Ok(())
}

#[test]
fn list_sorts_and_dedupes() -> TResult {
    let make = |id: &str, conv: &str, activity_ms: i64, live: bool| Session {
        id: id.to_owned(),
        tool: "codex".to_owned(),
        live,
        last_activity_unix_ms: activity_ms,
        conversation: Some(Box::new(FrameConversation {
            id: conv.to_owned(),
            provider: "codex".to_owned(),
            resumable: true,
        })),
        ..Default::default()
    };
    let sessions = list_sessions_sorted(vec![
        make("old", "c1", 100, true),
        make("new", "c1", 500, true),
        make("other", "c2", 300, true),
    ]);
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].id, "new", "最新活动的会话排最前");
    assert_eq!(sessions[1].id, "other");
    assert_eq!(backend_name(Backend::Tmux), "tmux");
    assert_eq!(backend_name(Backend::Zellij), "zellij");
    assert_eq!(backend_name(Backend::Rpc), "rpc");
    assert_eq!(backend_name(Backend::Unknown(9)), "unknown");
    Ok(())
}
