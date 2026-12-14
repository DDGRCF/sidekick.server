//! 会话交接：截断、引用文件、上下文收集与去重键。
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::handover::{
    MAX_HANDOVER_CONTEXT_BYTES, MAX_HANDOVER_NOTE_BYTES, MAX_HANDOVER_TURN_BYTES,
    agent_reference_markdown, collect_context_from_capture, collect_context_from_messages,
    dedupe_key, note_within_limit, ref_id_safe, reference_id, tail_utf8, truncate_utf8,
    write_agent_reference,
};
use sidekick_core::frames::{Message, Part, Role, TextPart};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-handover-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn truncation_helpers() {
    assert_eq!(truncate_utf8("short", 10), "short");
    assert_eq!(truncate_utf8("中文测试", 4), "中…", "只切在字符边界");
    assert_eq!(tail_utf8("short", 10), "short");
    assert_eq!(tail_utf8("中文测试", 4), "…\n试");
    assert!(note_within_limit("ok"));
    assert!(!note_within_limit(&"x".repeat(MAX_HANDOVER_NOTE_BYTES + 1)));
}

#[test]
fn reference_ids() -> TResult {
    assert!(ref_id_safe("abc-123_X.Y"));
    assert!(!ref_id_safe(""));
    assert!(!ref_id_safe("a/b"));
    // 合法 SID 用实例号。
    let sid =
        sidekick_core::sid::generate_sid("claude", "/tmp/repo", "/root", "/", Some("deadbeef"))?;
    assert_eq!(reference_id(&sid, "claude"), "deadbeef");
    // 两段式 SID 走 sha256 兜底（16 位十六进制前缀 8 字节）。
    let plain = sidekick_core::sid::generate_sid("claude", "/tmp/repo", "/root", "/", None)?;
    let id = reference_id(&plain, "claude");
    assert_eq!(id.len(), 16);
    assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()));
    Ok(())
}

#[test]
fn reference_markdown_has_no_conversation_content() -> TResult {
    let sid =
        sidekick_core::sid::generate_sid("claude", "/tmp/repo", "/root", "/", Some("12345678"))?;
    let body = agent_reference_markdown(
        &sid,
        "claude",
        "conv-1",
        "/home/me/repo",
        "12345678",
        Some("/home/me/.claude/conv-1.jsonl"),
    );
    assert!(body.starts_with("# Sidekick Running Agent Reference\n"));
    assert!(body.contains("- Agent: `claude`"));
    assert!(body.contains("- Provider: `claude`"));
    assert!(body.contains("- Session: `conv-1`"));
    assert!(body.contains(&format!("- Sidekick session: `{sid}`")));
    assert!(body.contains("- Instance: `12345678`"));
    assert!(body.contains("- Working directory: `/home/me/repo`"));
    assert!(body.contains("- Native conversation: `claude:conv-1`"));
    assert!(body.contains(&format!("sidekick-bridge ctl capture {sid:?}")));
    assert!(body.ends_with("```\n"));

    // 没有原生会话时使用 sid 作为 session 标识，且不写 native/data 行。
    let body = agent_reference_markdown("sid", "codex", "", "/w", "abcd", None);
    assert!(body.contains("- Session: `sid`"));
    assert!(!body.contains("Native conversation"));

    // 落盘 0600。
    let dir = temp_dir("ref")?;
    let path = write_agent_reference(&dir.to_string_lossy(), &sid, "claude", "conv-1", "/w", None)
        .ok_or("应写入引用文件")?;
    assert!(path.exists());
    assert!(
        path.to_string_lossy()
            .contains("agent-references/12345678.md")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // 无状态目录时不写。
    assert!(write_agent_reference("", "sid", "claude", "", "/w", None).is_none());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn text(role: Role, body: &str) -> Message {
    Message {
        role,
        parts: vec![Part::Text(TextPart {
            text: body.to_owned(),
        })],
        ..Default::default()
    }
}

#[test]
fn collects_last_turns_with_caps() {
    let mut messages: Vec<Message> = Vec::new();
    for index in 0..10 {
        let role = if index % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        messages.push(text(role, &format!("第 {index} 轮 {}", "x".repeat(100))));
    }
    // 空消息被跳过。
    messages.push(text(Role::User, "   "));
    let context = collect_context_from_messages(&messages);
    assert!(!context.contains("第 0 轮"), "只保留最近 6 轮");
    assert!(context.contains("第 9 轮"));
    assert!(context.contains("[USER] 第 8 轮") || context.contains("[ASSISTANT] 第 9 轮"));
    assert!(context.len() <= MAX_HANDOVER_CONTEXT_BYTES + 8);
    // 单轮长度上限。
    let single = collect_context_from_messages(&[text(Role::User, &"y".repeat(2000))]);
    // 单轮先按 600 字节截断，再拼 `[USER] ` 前缀。
    assert!(single.chars().count() <= MAX_HANDOVER_TURN_BYTES + 16);

    assert_eq!(collect_context_from_messages(&[]), "");
    assert_eq!(collect_context_from_messages(&[text(Role::User, "  ")]), "");
}

#[test]
fn capture_context_strips_ansi_and_keeps_tail() {
    let mut capture = String::new();
    for index in 0..30 {
        capture.push_str(&format!("\x1b[32mline {index}\x1b[0m\r\n"));
    }
    let context = collect_context_from_capture(&capture);
    let lines: Vec<&str> = context.lines().collect();
    assert_eq!(lines.len(), 20, "只保留最后 20 行");
    assert_eq!(lines[19], "line 29");
    assert!(!context.contains('\u{1b}'));

    // 空捕获不构成上下文（规则线按基线原样保留）。
    assert_eq!(collect_context_from_capture(""), "");

    // 超长时取尾部。
    let long = (0..400)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let context = collect_context_from_capture(&long);
    assert!(context.len() <= MAX_HANDOVER_CONTEXT_BYTES + 8);
    assert!(context.ends_with("line 399"));
}

#[test]
fn dedupe_keys_are_semantic() {
    let first = dedupe_key("s1", "codex", "", "note");
    assert_eq!(first, dedupe_key("s1", "codex", "", "note"));
    assert_ne!(first, dedupe_key("s1", "codex", "", "other"));
    assert_ne!(first, dedupe_key("s1", "claude", "", "note"));
    assert!(!write_or_none(""));
}

fn write_or_none(state_dir: &str) -> bool {
    sidekick_core::bridge::handover::write_agent_reference(
        state_dir, "sid", "claude", "", "/w", None,
    )
    .is_some()
}
