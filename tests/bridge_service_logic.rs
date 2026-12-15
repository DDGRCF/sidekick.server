//! `service.go` 纯逻辑：预览清洗、活动推断、会话去重与附属助手。
#![forbid(unsafe_code)]

use sidekick_core::bridge::service_logic::{
    activity_from_last_message, apply_transcript_activity, dedupe_conversation_sessions,
    is_final_assistant_prose_message, key_name, keys_summary, live_conv_to_sid, map_mux_error,
    message_reply_preview, owner_score, proto_workspaces, resume_op_key, stamp_conversation,
};
use sidekick_core::frames::{
    Backend, Conversation, ErrorCode, Key, Message, Part, Role, Session, SessionActivity, TextPart,
    ThinkingPart, ToolCallPart, ToolCallStatus,
};
use sidekick_core::mux::MuxError;
use sidekick_core::state::events::{NativeActivity, SessionActivity as StateActivity};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_owned(),
    })
}

fn message(role: Role, parts: Vec<Part>, created: i64) -> Message {
    Message {
        role,
        parts,
        created_unix_ms: created,
        ..Default::default()
    }
}

fn session(id: &str, tool: &str, conv: Option<(&str, &str)>) -> Session {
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
        ..Default::default()
    }
}

#[test]
fn workspaces_use_last_path_segment() {
    let workspaces = proto_workspaces(&[
        "/home/me/proj".to_owned(),
        "/srv/app/".to_owned(),
        "relative".to_owned(),
    ]);
    assert_eq!(workspaces.len(), 3);
    assert_eq!(workspaces[0].name, "proj");
    assert_eq!(workspaces[1].name, "app");
    assert_eq!(workspaces[2].name, "relative");
    assert_eq!(workspaces[0].cwd, "/home/me/proj");
}

#[test]
fn reply_preview_strips_markdown() {
    let msg = message(
        Role::Assistant,
        vec![text_part(
            "## 标题\n\n- 项一 **粗体** `code` [链接](https://x)\n> 引用\n```rust\nlet x = 1;\n```\n尾 ~~删除~~",
        )],
        0,
    );
    let preview = message_reply_preview(&msg, 180);
    assert!(!preview.contains('#'), "标题标记应去掉: {preview}");
    assert!(!preview.contains("```"), "代码围栏应去掉: {preview}");
    assert!(!preview.contains("**"), "粗体应去掉: {preview}");
    assert!(!preview.contains('['), "链接应只留文字: {preview}");
    assert!(preview.contains("链接"));
    assert!(preview.contains("code"));
    assert!(preview.contains("let x = 1;"));
    assert!(!preview.contains('\n'), "应压成单行: {preview}");
    // 非助手消息无预览。
    let user = message(Role::User, vec![text_part("hi")], 0);
    assert_eq!(message_reply_preview(&user, 180), "");
    // 没有文本 part。
    let empty = message(
        Role::Assistant,
        vec![Part::Thinking(ThinkingPart::default())],
        0,
    );
    assert_eq!(message_reply_preview(&empty, 180), "");
    // 只有空白。
    let blank = message(Role::Assistant, vec![text_part("   \n ")], 0);
    assert_eq!(message_reply_preview(&blank, 180), "");
}

#[test]
fn reply_preview_truncates_by_chars() {
    let msg = message(Role::Assistant, vec![text_part("一二三四五六七八九十")], 0);
    assert_eq!(message_reply_preview(&msg, 180), "一二三四五六七八九十");
    // 超过上限：保留前 N-1 个字符加省略号。
    assert_eq!(message_reply_preview(&msg, 5), "一二三四…");
    assert_eq!(message_reply_preview(&msg, 2), "一…");
    assert_eq!(message_reply_preview(&msg, 1), "…");
    // 0 或负值按默认 180 处理。
    let long = "a".repeat(200);
    let msg = message(Role::Assistant, vec![text_part(&long)], 0);
    assert_eq!(message_reply_preview(&msg, 0).chars().count(), 180);
}

#[test]
fn final_prose_detection() {
    let prose = message(Role::Assistant, vec![text_part("done")], 0);
    assert!(is_final_assistant_prose_message(&prose));
    let with_tool = message(
        Role::Assistant,
        vec![
            text_part("calling"),
            Part::ToolCall(ToolCallPart {
                name: "read".to_owned(),
                status: ToolCallStatus::Completed,
                ..Default::default()
            }),
        ],
        0,
    );
    assert!(!is_final_assistant_prose_message(&with_tool));
    let blank = message(Role::Assistant, vec![text_part("  ")], 0);
    assert!(!is_final_assistant_prose_message(&blank));
    let user = message(Role::User, vec![text_part("hi")], 0);
    assert!(!is_final_assistant_prose_message(&user));
}

#[test]
fn activity_from_last_message_matrix() {
    let now = 1_700_000_000_000i64;
    // 用户消息：新鲜为 working，陈旧为 idle。
    let user = message(Role::User, vec![text_part("hi")], now - 1000);
    assert_eq!(
        activity_from_last_message(&user, now),
        (SessionActivity::Working, "思考中…".to_owned())
    );
    let stale = message(Role::User, vec![text_part("hi")], now - 200_000);
    assert_eq!(
        activity_from_last_message(&stale, now),
        (SessionActivity::Idle, String::new())
    );
    // 无时间戳视为新鲜。
    let no_ts = message(Role::User, vec![text_part("hi")], 0);
    assert_eq!(
        activity_from_last_message(&no_ts, now).0,
        SessionActivity::Working
    );
    // 工具消息。
    let tool = message(Role::Tool, vec![text_part("out")], now);
    assert_eq!(
        activity_from_last_message(&tool, now),
        (SessionActivity::Working, "思考下一步…".to_owned())
    );
    // 助手：跑工具。
    let running = message(
        Role::Assistant,
        vec![Part::ToolCall(ToolCallPart {
            name: " edit ".to_owned(),
            status: ToolCallStatus::Running,
            ..Default::default()
        })],
        now,
    );
    assert_eq!(
        activity_from_last_message(&running, now),
        (SessionActivity::Working, "正在运行 edit…".to_owned())
    );
    let pending_unnamed = message(
        Role::Assistant,
        vec![Part::ToolCall(ToolCallPart {
            status: ToolCallStatus::Pending,
            ..Default::default()
        })],
        now,
    );
    assert_eq!(
        activity_from_last_message(&pending_unnamed, now),
        (SessionActivity::Working, "执行工具中…".to_owned())
    );
    // 陈旧的运行工具降级为 idle。
    let stale_running = message(
        Role::Assistant,
        vec![Part::ToolCall(ToolCallPart {
            name: "edit".to_owned(),
            status: ToolCallStatus::Running,
            ..Default::default()
        })],
        now - 200_000,
    );
    assert_eq!(
        activity_from_last_message(&stale_running, now).0,
        SessionActivity::Idle
    );
    // 提问类工具等待输入（不看新鲜度）。
    for name in ["ask_user_question", "AskUserQuestion", "ask_question"] {
        let ask = message(
            Role::Assistant,
            vec![Part::ToolCall(ToolCallPart {
                name: name.to_owned(),
                status: ToolCallStatus::Completed,
                ..Default::default()
            })],
            now - 500_000,
        );
        assert_eq!(
            activity_from_last_message(&ask, now),
            (SessionActivity::WaitingInput, "等待你的选择".to_owned())
        );
    }
    // 只有思考且新鲜 → 思考中；有正文 → idle；系统 → unspecified。
    let thinking = message(
        Role::Assistant,
        vec![Part::Thinking(ThinkingPart {
            text: "嗯".to_owned(),
        })],
        now,
    );
    assert_eq!(
        activity_from_last_message(&thinking, now),
        (SessionActivity::Working, "思考中…".to_owned())
    );
    let prose = message(Role::Assistant, vec![text_part("好了")], now);
    assert_eq!(
        activity_from_last_message(&prose, now).0,
        SessionActivity::Idle
    );
    let system = message(Role::System, vec![text_part("x")], now);
    assert_eq!(
        activity_from_last_message(&system, now).0,
        SessionActivity::Unspecified
    );
}

#[test]
fn transcript_activity_upgrades_sessions() {
    let now = 1_700_000_000_000i64;
    let mut sess = session("s1", "codex", Some(("c1", "")));
    // 无原生活动：助手跑工具 → session 变 working，并回填预览与 since。
    let msg = message(
        Role::Assistant,
        vec![
            text_part("正在改"),
            Part::ToolCall(ToolCallPart {
                name: "edit".to_owned(),
                status: ToolCallStatus::Running,
                ..Default::default()
            }),
        ],
        now - 1000,
    );
    apply_transcript_activity(&mut sess, None, &msg, now);
    assert_eq!(sess.activity, SessionActivity::Working);
    assert_eq!(sess.status_text, "正在运行 edit…");
    assert_eq!(sess.activity_since_unix_ms, now - 1000);
    assert_eq!(sess.last_reply_preview, "正在改");

    // 原生活动 working + 更晚的最终散文 → idle 且清空文案。
    let mut sess = session("s1", "codex", Some(("c1", "")));
    sess.activity = SessionActivity::Working;
    sess.status_text = "执行工具中…".to_owned();
    let activity = NativeActivity {
        activity: StateActivity::Working,
        status_text: "执行工具中…".to_owned(),
        updated_ms: now - 10_000,
    };
    let prose = message(Role::Assistant, vec![text_part("完成了")], now - 5000);
    apply_transcript_activity(&mut sess, Some(&activity), &prose, now);
    assert_eq!(sess.activity, SessionActivity::Idle);
    assert!(sess.status_text.is_empty());
    assert_eq!(sess.activity_since_unix_ms, now - 5000);

    // working + 更新但仅 5 秒内（状态为执行工具中）：同样判 idle。
    let mut sess = session("s1", "codex", Some(("c1", "")));
    sess.activity = SessionActivity::Working;
    sess.status_text = "执行工具中…".to_owned();
    let activity = NativeActivity {
        activity: StateActivity::Working,
        status_text: "执行工具中…".to_owned(),
        updated_ms: now,
    };
    let prose = message(Role::Assistant, vec![text_part("完成了")], now - 4000);
    apply_transcript_activity(&mut sess, Some(&activity), &prose, now);
    assert_eq!(sess.activity, SessionActivity::Idle);

    // working + 等待输入（消息更新） → 等待输入。
    let mut sess = session("s1", "codex", Some(("c1", "")));
    sess.activity = SessionActivity::Working;
    let activity = NativeActivity {
        activity: StateActivity::Working,
        status_text: String::new(),
        updated_ms: now - 20_000,
    };
    let ask = message(
        Role::Assistant,
        vec![Part::ToolCall(ToolCallPart {
            name: "ask_user_question".to_owned(),
            status: ToolCallStatus::Running,
            ..Default::default()
        })],
        now - 1000,
    );
    apply_transcript_activity(&mut sess, Some(&activity), &ask, now);
    assert_eq!(sess.activity, SessionActivity::WaitingInput);
    assert_eq!(sess.status_text, "等待你的选择");

    // working 且状态文本是泛化文案时，用转录的具体工具名覆盖。
    let mut sess = session("s1", "codex", Some(("c1", "")));
    sess.activity = SessionActivity::Working;
    sess.status_text = "正在处理…".to_owned();
    let activity = NativeActivity {
        activity: StateActivity::Working,
        status_text: "正在处理…".to_owned(),
        updated_ms: now - 1000,
    };
    let running = message(
        Role::Assistant,
        vec![Part::ToolCall(ToolCallPart {
            name: "grep".to_owned(),
            status: ToolCallStatus::Running,
            ..Default::default()
        })],
        now,
    );
    apply_transcript_activity(&mut sess, Some(&activity), &running, now);
    assert_eq!(sess.status_text, "正在运行 grep…");

    // idle + 更晚的 working 消息 → 恢复 working。
    let mut sess = session("s1", "codex", Some(("c1", "")));
    sess.activity = SessionActivity::Idle;
    let activity = NativeActivity {
        activity: StateActivity::Idle,
        status_text: String::new(),
        updated_ms: now - 5000,
    };
    let user = message(Role::User, vec![text_part("继续")], now - 100);
    apply_transcript_activity(&mut sess, Some(&activity), &user, now);
    assert_eq!(sess.activity, SessionActivity::Working);
    assert_eq!(sess.status_text, "思考中…");
    assert_eq!(sess.activity_since_unix_ms, now - 100);

    // unspecified 消息不改变任何东西。
    let mut sess = session("s1", "codex", Some(("c1", "")));
    let before = sess.clone();
    let system = message(Role::System, vec![text_part("x")], now);
    apply_transcript_activity(&mut sess, None, &system, now);
    assert_eq!(sess, before);
}

#[test]
fn owner_score_orders_signals() {
    let mut base = session("s1", "codex", Some(("c1", "")));
    base.last_activity_unix_ms = 4_000;
    let plain = owner_score(&base);
    assert_eq!(plain, 1);
    base.live = true;
    let live_score = owner_score(&base);
    assert!(live_score > plain);
    base.live = false;
    base.backend = Backend::Rpc;
    assert!(owner_score(&base) > plain);
    base.backend = Backend::Tmux;
    base.attached_locally = true;
    assert!(owner_score(&base) > plain);
    // 活动时间被夹在低 29 位，不会压过结构信号。
    let mut huge = session("s2", "codex", None);
    huge.last_activity_unix_ms = i64::MAX / 2;
    let mut attached = session("s3", "codex", None);
    attached.attached_locally = true;
    assert!(owner_score(&huge) < owner_score(&attached));
}

#[test]
fn dedupe_keeps_best_owner_per_conversation() {
    // live 的胜过死掉的 rpc。
    let mut dead_rpc = session("a", "codex", Some(("c1", "")));
    dead_rpc.backend = Backend::Rpc;
    dead_rpc.last_activity_unix_ms = 9_000_000_000;
    let mut live_mux = session("b", "codex", Some(("c1", "")));
    live_mux.live = true;
    let sessions = dedupe_conversation_sessions(vec![dead_rpc, live_mux]);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "b");

    // provider 覆盖 tool 做分组键（别名归一化后同组）。
    let a = session("a", "claude-code", Some(("c2", "claude")));
    let mut b = session("b", "claude", Some(("c2", "claude")));
    b.attached_locally = true;
    let sessions = dedupe_conversation_sessions(vec![a, b]);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "b");

    // 无会话/空 id 不去重；不同会话不去重。
    let no_conv = session("n1", "codex", None);
    let empty_conv = session("n2", "codex", Some(("", "")));
    let other = session("o1", "codex", Some(("c9", "")));
    let sessions = dedupe_conversation_sessions(vec![no_conv, empty_conv, other]);
    assert_eq!(sessions.len(), 3);
    // 保持原顺序。
    let first = session("x", "codex", Some(("c1", "")));
    let mut second = session("y", "codex", Some(("c1", "")));
    second.live = true;
    let third = session("z", "codex", Some(("c2", "")));
    let sessions = dedupe_conversation_sessions(vec![first, second, third]);
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].id, "y");
    assert_eq!(sessions[1].id, "z");
}

#[test]
fn live_conv_map_stamp_and_keys() {
    let mut a = session("s1", "codex", Some(("c1", "")));
    a.live = true;
    let mut b = session("s2", "claude", Some(("c2", "")));
    b.live = false;
    let c = session("s3", "codex", Some(("c3", "")));
    let mut d = session("s4", "codex", Some(("", "")));
    d.live = true;
    let map = live_conv_to_sid(&[a, b, c, d]);
    assert_eq!(map.len(), 1);
    assert_eq!(map.get("codex:c1").map(String::as_str), Some("s1"));

    let mut messages = vec![
        Message {
            conversation_id: String::new(),
            ..Default::default()
        },
        Message {
            conversation_id: "keep".to_owned(),
            ..Default::default()
        },
    ];
    stamp_conversation(&mut messages, "c9");
    assert_eq!(messages[0].conversation_id, "c9");
    assert_eq!(messages[1].conversation_id, "keep");

    assert_eq!(key_name(Key::Enter), "KEY_ENTER");
    assert_eq!(key_name(Key::CtrlC), "KEY_CTRL_C");
    assert_eq!(key_name(Key::Unknown(99)), "99");
    assert_eq!(
        keys_summary(&[Key::Escape, Key::Tab, Key::Unknown(7)]),
        "KEY_ESCAPE,KEY_TAB,7"
    );
    assert_eq!(keys_summary(&[]), "");
    assert_eq!(
        resume_op_key("codex", "/w", "c1", true, false),
        "codex|/w|c1|true|false"
    );
}

#[test]
fn mux_errors_map_to_protocol_codes() {
    assert_eq!(map_mux_error(&MuxError::NotFound).code, ErrorCode::NotFound);
    assert_eq!(
        map_mux_error(&MuxError::Unsupported).code,
        ErrorCode::Unsupported
    );
    assert_eq!(
        map_mux_error(&MuxError::InvalidKey("x".to_owned())).code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        map_mux_error(&MuxError::Failed("boom".to_owned())).code,
        ErrorCode::Internal
    );
    assert_eq!(
        map_mux_error(&MuxError::Failed("boom".to_owned())).message,
        "boom"
    );
}

#[test]
fn unused_helpers_ok() -> TResult {
    // `conversation` 组装助手与结构体一致。
    let conv = sidekick_core::bridge::service_logic::conversation("c", "p", true);
    assert_eq!(conv.id, "c");
    assert!(conv.resumable);
    Ok(())
}
