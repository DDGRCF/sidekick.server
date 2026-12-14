//! 历史模块纯函数：分页窗口、预览清洗、时间戳归一化与 harness 信封剥离。
#![forbid(unsafe_code)]

use serde_json::json;
use sidekick_core::frames::{Message, Part, Role, TextPart};
use sidekick_core::history::{
    MAX_PREVIEW_RUNES, ToolCfg, clean_user_prompt, env_or, expand_home, last_preview, paginate,
    parse_timestamp, preview, truncate_output,
};

fn message(seq: u64, role: Role, text: &str) -> Message {
    Message {
        seq,
        role,
        parts: vec![Part::Text(TextPart {
            text: text.to_owned(),
        })],
        ..Default::default()
    }
}

fn numbered(count: u64) -> Vec<Message> {
    (1..=count)
        .map(|seq| Message {
            seq,
            ..Default::default()
        })
        .collect()
}

fn seqs(messages: &[Message]) -> Vec<u64> {
    messages.iter().map(|m| m.seq).collect()
}

#[test]
fn paginate_mirrors_go_window_cases() {
    let messages = numbered(10);

    // 首屏：无游标返回最新一页，仍按旧到新排列。
    let (page, more) = paginate(&messages, 0, 0, 4);
    assert_eq!(seqs(&page), vec![7, 8, 9, 10]);
    assert!(more, "尾部之后仍有更早历史");

    // 回填：before_seq 逐页向更早翻。
    let (page, more) = paginate(&messages, 0, 7, 3);
    assert_eq!(seqs(&page), vec![4, 5, 6]);
    assert!(more);

    // 最老一页不再有更多历史。
    let (page, more) = paginate(&messages, 0, 4, 5);
    assert_eq!(seqs(&page), vec![1, 2, 3]);
    assert!(!more);

    // 前进游标仍然是实时尾部。
    let (page, more) = paginate(&messages, 8, 0, 5);
    assert_eq!(seqs(&page), vec![9, 10]);
    assert!(!more);

    // 空历史不 panic 也不谎报更多。
    let (page, more) = paginate(&[], 0, 0, 10);
    assert!(page.is_empty() && !more);
}

#[test]
fn paginate_handles_sparse_sequences_and_limit_caps() {
    let messages = numbered(10);
    // limit=0 取 100, 上限 500。
    let (page, _) = paginate(&messages, 0, 0, 0);
    assert_eq!(page.len(), 10);
    let (page, _) = paginate(&messages, 0, 0, 10_000);
    assert_eq!(page.len(), 10);

    let sparse = vec![
        Message {
            seq: 2,
            ..Default::default()
        },
        Message {
            seq: 5,
            ..Default::default()
        },
        Message {
            seq: 8,
            ..Default::default()
        },
    ];
    // 与基线 TestTranscriptWindowSparse 一致：缺号时按 seq 比较而非下标。
    for (after, before, want, want_more) in [
        (0u64, 0u64, 8u64, true),
        (0, 7, 5, true),
        (0, 5, 2, false),
        (2, 0, 5, true),
        (6, 0, 8, false),
    ] {
        let (page, more) = paginate(&sparse, after, before, 1);
        assert_eq!(page.len(), 1, "after={after} before={before}");
        assert_eq!(page[0].seq, want, "after={after} before={before}");
        assert_eq!(more, want_more, "after={after} before={before}");
    }
}

#[test]
fn preview_strips_ansi_markdown_and_caps_runes() {
    assert_eq!(preview("\u{1b}[31mred\u{1b}[0m text"), "red text");
    assert_eq!(
        preview("## Title\n- item *bold* `code`"),
        "Title - item bold code"
    );
    assert_eq!(preview("  spaced\n\tout  "), "spaced out");
    // 7 个井号不构成标题（与基线正则 `#{1,6}\s+` 一致）。
    assert_eq!(preview("####### keep"), "####### keep");
    let long = "字".repeat(MAX_PREVIEW_RUNES + 40);
    assert_eq!(preview(&long).chars().count(), MAX_PREVIEW_RUNES);
}

#[test]
fn truncate_output_respects_utf8_boundary() {
    let exact = "a".repeat(64 * 1024);
    let (kept, truncated) = truncate_output(&exact);
    assert_eq!(kept.len(), 64 * 1024);
    assert!(!truncated);

    let mut mixed = "a".repeat(64 * 1024 - 1);
    mixed.push('错');
    mixed.push_str("tail");
    let (kept, truncated) = truncate_output(&mixed);
    assert!(truncated);
    assert!(kept.len() <= 64 * 1024);
    assert!(kept.chars().all(|c| c == 'a'), "截断不能留半个字符");
}

#[test]
fn parse_timestamp_normalizes_rfc3339_seconds_and_millis() {
    assert_eq!(
        parse_timestamp(&json!("2026-11-26T10:00:00Z")),
        1_795_687_200_000
    );
    assert_eq!(
        parse_timestamp(&json!("2026-11-26T10:00:00.123456789Z")),
        1_795_687_200_123
    );
    assert_eq!(
        parse_timestamp(&json!("2026-11-26T10:00:00+08:00")),
        1_795_658_400_000
    );
    assert_eq!(parse_timestamp(&json!(1_793_440_100)), 1_793_440_100_000);
    assert_eq!(
        parse_timestamp(&json!(1_793_440_100_000i64)),
        1_793_440_100_000
    );
    assert_eq!(parse_timestamp(&json!("")), 0);
    assert_eq!(parse_timestamp(&json!("not a date")), 0);
    assert_eq!(parse_timestamp(&json!("2026-13-01T00:00:00Z")), 0);
    assert_eq!(parse_timestamp(&json!(null)), 0);
}

#[test]
fn last_preview_skips_tool_and_empty_text() {
    let messages = vec![
        message(1, Role::User, "first ask"),
        Message {
            seq: 2,
            role: Role::Assistant,
            parts: vec![Part::Thinking(Default::default())],
            ..Default::default()
        },
        message(3, Role::Tool, "tool noise"),
        message(4, Role::Assistant, "## final answer"),
    ];
    assert_eq!(last_preview(&messages), "final answer");
    assert_eq!(last_preview(&[]), "");
    assert_eq!(last_preview(&[message(1, Role::Tool, "only tool")]), "");
}

#[test]
fn clean_user_prompt_strips_harness_envelopes() {
    // 基线 fast_index_test 的两条断言。
    assert_eq!(
        clean_user_prompt("<environment_context>\n<cwd>/home/r</cwd>\n</environment_context>"),
        ""
    );
    assert_eq!(
        clean_user_prompt(
            "<system-reminder>ignore</system-reminder>\nFix the login bug\n<ide_opened_file>foo.kt</ide_opened_file>"
        ),
        "Fix the login bug"
    );
    // USER_REQUEST 内层正文优先。
    assert_eq!(
        clean_user_prompt(
            "<USER_REQUEST>\nReal ask\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>"
        ),
        "Real ask"
    );
    // permissions instructions 与 t3_code_* 也要剥掉。
    assert_eq!(
        clean_user_prompt(
            "<permissions instructions>\nallow all\n</permissions instructions>\nkeep me\n<t3_code_abc>meta</t3_code_abc>"
        ),
        "keep me"
    );
    assert_eq!(clean_user_prompt("plain text"), "plain text");
    assert_eq!(clean_user_prompt("   "), "");
}

#[test]
fn tool_cfg_env_and_home_expansion_are_injected() {
    let mut cfg = ToolCfg::with_root("/tmp/root");
    cfg.env
        .insert("CODEX_HOME".to_owned(), "/injected/codex".to_owned());
    assert_eq!(env_or(&cfg, "CODEX_HOME"), "/injected/codex");
    // 未注入且进程环境也没有时为空串（不伪造默认值）。
    assert_eq!(env_or(&cfg, "SIDEKICK_HISTORY_DEFINITELY_UNSET"), "");

    assert_eq!(expand_home("~/x", "/home/r"), "/home/r/x");
    assert_eq!(expand_home("~", "/home/r"), "/home/r");
    assert_eq!(expand_home("/abs", "/home/r"), "/abs");
    assert_eq!(expand_home("~/x", ""), "~/x");
}
