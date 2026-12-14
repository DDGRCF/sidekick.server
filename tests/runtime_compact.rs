//! 上下文压缩：格式化、截断、自动批准判定与 `SingleSession` 压缩状态机。
#![forbid(unsafe_code)]

use sidekick_core::frames::{ContextUsage, RuntimeMode, SessionConfig};
use sidekick_core::runtime::compact::{
    COMPACT_BUSY_DETAIL, CompactError, compact_completed_detail, format_compact_token_count,
    should_auto_approve_for_mode, truncate_runes,
};
use sidekick_core::runtime::local_mode::{
    map_claude_permission_mode, map_codex_approval_policy, runtime_mode_to_string,
};
use sidekick_core::runtime::local_thinking::clamp_thinking_level;
use sidekick_core::session::{SessionSpec, SingleSession};

fn session() -> SingleSession {
    SingleSession::new(SessionSpec::default(), 0)
}

#[test]
fn token_counts_use_compact_units() {
    assert_eq!(format_compact_token_count(0), "0");
    assert_eq!(format_compact_token_count(999), "999");
    assert_eq!(format_compact_token_count(1_000), "1k");
    assert_eq!(format_compact_token_count(1_250), "1.2k");
    assert_eq!(format_compact_token_count(1_999), "1.9k");
    assert_eq!(format_compact_token_count(1_000_000), "1M");
    assert_eq!(format_compact_token_count(1_250_000), "1.2M");
}

#[test]
fn truncation_counts_characters() {
    assert_eq!(truncate_runes("  abc  ", 10), "abc");
    assert_eq!(truncate_runes("中文测试文本", 3), "中文…");
    assert_eq!(truncate_runes("abc", 1), "…");
    assert_eq!(truncate_runes("abc", 0), "abc");
    assert_eq!(truncate_runes("   ", 5), "");
}

#[test]
fn completed_detail_prefers_token_delta() {
    assert_eq!(
        compact_completed_detail(1_200, 800, "忽略指令"),
        "1.2k → 800"
    );
    assert_eq!(
        compact_completed_detail(1_000, 1_000, "  只压缩测试  "),
        "已按要求压缩（只压缩测试）"
    );
    assert_eq!(compact_completed_detail(0, 0, ""), "");
    assert_eq!(
        compact_completed_detail(0, 500, "写点东西"),
        "已按要求压缩（写点东西）"
    );
}

#[test]
fn auto_approval_follows_mode_and_tool_class() {
    // 全权模式放行一切。
    assert!(should_auto_approve_for_mode(
        RuntimeMode::FullAccess,
        "anything"
    ));
    // 只读工具在任何模式都放行。
    for mode in [
        RuntimeMode::ApprovalRequired,
        RuntimeMode::Auto,
        RuntimeMode::AutoAcceptEdits,
    ] {
        assert!(should_auto_approve_for_mode(mode, " Read "), "{mode:?}");
        assert!(should_auto_approve_for_mode(mode, "grep"), "{mode:?}");
    }
    // 写类工具只在自动模式放行。
    assert!(!should_auto_approve_for_mode(
        RuntimeMode::ApprovalRequired,
        "edit"
    ));
    assert!(should_auto_approve_for_mode(RuntimeMode::Auto, "edit"));
    assert!(should_auto_approve_for_mode(
        RuntimeMode::AutoAcceptEdits,
        "apply_patch"
    ));
    // 未知工具默认不放行。
    assert!(!should_auto_approve_for_mode(RuntimeMode::Auto, "shell"));
}

#[test]
fn mode_strings_match_baseline() {
    assert_eq!(
        runtime_mode_to_string(RuntimeMode::AutoAcceptEdits),
        "auto-accept-edits"
    );
    assert_eq!(runtime_mode_to_string(RuntimeMode::Auto), "auto");
    assert_eq!(
        runtime_mode_to_string(RuntimeMode::FullAccess),
        "full-access"
    );
    assert_eq!(
        runtime_mode_to_string(RuntimeMode::ApprovalRequired),
        "approval-required"
    );

    assert_eq!(
        map_claude_permission_mode(RuntimeMode::AutoAcceptEdits),
        "acceptEdits"
    );
    assert_eq!(
        map_claude_permission_mode(RuntimeMode::FullAccess),
        "bypassPermissions"
    );
    assert_eq!(
        map_claude_permission_mode(RuntimeMode::ApprovalRequired),
        "default"
    );

    assert_eq!(map_codex_approval_policy(RuntimeMode::FullAccess), "never");
    assert_eq!(map_codex_approval_policy(RuntimeMode::Auto), "on-request");
    assert_eq!(
        map_codex_approval_policy(RuntimeMode::AutoAcceptEdits),
        "on-request"
    );
    assert_eq!(
        map_codex_approval_policy(RuntimeMode::ApprovalRequired),
        "untrusted"
    );
}

#[test]
fn thinking_level_clamping_prefers_nearest_up_then_down() {
    let allowed = vec!["off".to_owned(), "low".to_owned(), "high".to_owned()];
    // 命中且返回列表里的写法。
    assert_eq!(clamp_thinking_level(" LOW ", &allowed), "low");
    // 向上取最近。
    assert_eq!(clamp_thinking_level("medium", &allowed), "high");
    // 超出上限向下取最近。
    assert_eq!(clamp_thinking_level("max", &allowed), "high");
    // 未知级别取第一项。
    assert_eq!(clamp_thinking_level("turbo", &allowed), "off");
    // 空列表原样返回。
    assert_eq!(clamp_thinking_level(" medium ", &[]), " medium ");
}

#[test]
fn compaction_lifecycle_writes_system_events() -> Result<(), Box<dyn std::error::Error>> {
    let session = session();
    // 先塞一条上下文用量，压缩前 token 数应取自它。
    let mut config = session.config();
    config.context_usage = Some(Box::new(ContextUsage {
        used_tokens: 1_500,
        max_tokens: 200_000,
        ..Default::default()
    }));
    session.update_config(config, 0);

    let (seq, compact_id) = session.begin_compact("m", "总结一下")?;
    assert!(seq > 0);
    assert_eq!(compact_id, "compact-1");
    assert!(session.is_compact_active());
    assert!(session.config().is_running, "压缩期间应标记 running");

    let message = session.message_by_seq(seq).ok_or("应有系统消息")?;
    assert_eq!(message.role, sidekick_core::frames::Role::System);
    match &message.parts[0] {
        sidekick_core::frames::Part::SystemEvent(event) => {
            assert_eq!(event.kind, "compact_started");
            assert_eq!(event.detail, "总结一下");
            assert!(!event.is_error);
        }
        other => return Err(format!("期望系统事件，得到 {other:?}").into()),
    }

    // 压缩中再次请求：Busy。
    assert_eq!(session.begin_compact("m", "again"), Err(CompactError::Busy));
    assert_eq!(COMPACT_BUSY_DETAIL, CompactError::Busy.to_string());

    session.finish_compact("m", "", 400);
    assert!(!session.is_compact_active());
    assert!(!session.config().is_running);
    let message = session.message_by_seq(seq).ok_or("系统消息仍在")?;
    match &message.parts[0] {
        sidekick_core::frames::Part::SystemEvent(event) => {
            assert_eq!(event.kind, "compact_completed");
            // 1.5k → 400
            assert_eq!(event.detail, "1.5k → 400");
            assert!(!event.is_error);
        }
        other => return Err(format!("期望系统事件，得到 {other:?}").into()),
    }

    // 未开始时 finish 是空操作。
    session.finish_compact("m", "", 0);

    // 失败路径。
    let (seq, _) = session.begin_compact("m", "")?;
    session.finish_compact("m", "出错啦", 0);
    let message = session.message_by_seq(seq).ok_or("系统消息仍在")?;
    match &message.parts[0] {
        sidekick_core::frames::Part::SystemEvent(event) => {
            assert_eq!(event.kind, "compact_failed");
            assert_eq!(event.detail, "出错啦");
            assert!(event.is_error);
        }
        other => return Err(format!("期望系统事件，得到 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn compaction_rejects_running_turn_and_closed_session() -> Result<(), Box<dyn std::error::Error>> {
    let busy = session();
    busy.set_running(true, 0);
    assert_eq!(busy.begin_compact("m", ""), Err(CompactError::Busy));
    busy.set_running(false, 0);

    let closed = session();
    closed.close("done", 0);
    assert_eq!(closed.begin_compact("m", ""), Err(CompactError::Closed));
    assert_eq!(
        CompactError::Closed.to_string(),
        "会话已关闭，无法压缩上下文"
    );
    Ok(())
}

#[test]
fn compact_before_tokens_only_set_once() -> Result<(), Box<dyn std::error::Error>> {
    let session = session();
    let _ = session.begin_compact("m", "")?;
    session.set_compact_before_tokens(0);
    session.set_compact_before_tokens(100);
    session.set_compact_before_tokens(999);
    session.finish_compact("m", "", 0);
    // 只有首次有效值参与文案（没有指令时不显示）。
    let messages = session.messages(0, 10);
    assert_eq!(messages.len(), 1);
    Ok(())
}

#[test]
fn next_id_is_monotonic() {
    let session = session();
    assert_eq!(session.next_id("turn"), "turn-1");
    assert_eq!(session.next_id("turn"), "turn-2");
    assert_eq!(session.next_id("compact"), "compact-3");
}

/// 构造最小会话配置（编译期确认字段可写）。
#[test]
fn config_defaults_are_mutable() {
    let config = SessionConfig {
        model: "m".to_owned(),
        ..Default::default()
    };
    assert_eq!(config.model, "m");
}
