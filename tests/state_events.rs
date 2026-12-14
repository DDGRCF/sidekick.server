//! 原生 hook 事件尾读与活动分类对照测试（P1.3 events）。
//!
//! 对照 Go 基线 `internal/state/events_test.go`。活动枚举对应 proto 的
//! `SessionActivity` 数值；时间全部注入，不依赖执行机器时钟。
#![forbid(unsafe_code)]

mod common;

use sidekick_core::state::events::{
    SessionActivity, read_native_activity, read_native_activity_with_extra,
};

const NOW_MS: i64 = 1_796_137_200_000; // 2026-12-01T15:00:00Z

#[test]
fn native_activity_matches_go_cases() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("events")?;
    let state = tmp.path().join("state");
    tmp.write(
        "state/events/claude-c1.jsonl",
        "{\"hookEventName\":\"SessionStart\",\"timestamp\":\"2026-12-01T14:58:00Z\"}\n\
         {\"hookEventName\":\"PreToolUse\",\"toolName\":\"bash\",\"timestamp\":\"2026-12-01T14:59:50Z\"}\n",
    )
    ?;
    let got = read_native_activity(&state, "claude", "c1", NOW_MS).ok_or("对应会话应有原生活动")?;
    assert_eq!(got.activity, SessionActivity::Working);
    assert_eq!(got.status_text, "运行 bash");
    assert_eq!(got.activity.proto_value(), 2);

    tmp.write(
        "state/events/pi-p1.events.jsonl",
        "{\"type\":\"ui_prompt_start\",\"timestamp\":\"2026-12-01T14:59:40Z\"}\n",
    )?;
    let got = read_native_activity(&state, "pi", "p1", NOW_MS).ok_or("对应会话应有原生活动")?;
    assert_eq!(got.activity, SessionActivity::WaitingInput);

    tmp.write(
        "state/events/agy-unknown.jsonl",
        "{\"conversationId\":\"conv-a\",\"hookEventName\":\"PreInvocation\",\"timestamp\":\"2026-12-01T14:59:55Z\"}\n\
         {\"conversationId\":\"conv-b\",\"hookEventName\":\"PostInvocation\",\"timestamp\":\"2026-12-01T14:59:58Z\"}\n\
         {\"conversationId\":\"conv-c\",\"hookEventName\":\"PreInvocation\",\"timestamp\":\"2026-12-01T14:59:50Z\"}\n\
         {\"conversationId\":\"conv-c\",\"hookEventName\":\"Stop\",\"timestamp\":\"2026-12-01T14:59:59Z\"}\n",
    )
    ?;
    assert_eq!(
        read_native_activity(&state, "antigravity", "conv-a", NOW_MS)
            .ok_or("对应会话应有原生活动")?
            .activity,
        SessionActivity::Working
    );
    let got_b = read_native_activity(&state, "antigravity", "conv-b", NOW_MS)
        .ok_or("对应会话应有原生活动")?;
    assert_eq!(
        got_b.activity,
        SessionActivity::Working,
        "PostInvocation 应仍为 WORKING"
    );
    assert_eq!(got_b.status_text, "执行工具中…");
    assert_eq!(
        read_native_activity(&state, "antigravity", "conv-c", NOW_MS)
            .ok_or("对应会话应有原生活动")?
            .activity,
        SessionActivity::Idle
    );
    // 反向别名：用 agy 查询 antigravity 前缀共享文件同样过滤。
    assert_eq!(
        read_native_activity(&state, "agy", "conv-a", NOW_MS)
            .ok_or("对应会话应有原生活动")?
            .activity,
        SessionActivity::Working
    );

    // 陈旧 WORKING（>15 分钟）降级为 IDLE 且清空状态文本。
    tmp.write(
        "state/events/codex-old.jsonl",
        "{\"hookEventName\":\"UserPromptSubmit\",\"timestamp\":\"2026-12-01T14:00:00Z\"}\n",
    )?;
    let stale =
        read_native_activity(&state, "codex", "old", NOW_MS).ok_or("对应会话应有原生活动")?;
    assert_eq!(stale.activity, SessionActivity::Idle);
    assert_eq!(stale.status_text, "");

    // 共享 unknown 文件按 session_id 过滤（非 agy 工具同样适用）。
    tmp.write(
        "state/events/codex-unknown.jsonl",
        "{\"session_id\":\"cx-1\",\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"shell\",\"timestamp\":\"2026-12-01T14:59:50Z\"}\n\
         {\"session_id\":\"cx-2\",\"hook_event_name\":\"Stop\",\"timestamp\":\"2026-12-01T14:59:55Z\"}\n",
    )
    ?;
    let got =
        read_native_activity(&state, "codex", "cx-1", NOW_MS).ok_or("对应会话应有原生活动")?;
    assert_eq!(
        (got.activity, got.status_text.as_str()),
        (SessionActivity::Working, "运行 shell")
    );
    assert_eq!(
        read_native_activity(&state, "codex", "cx-2", NOW_MS)
            .ok_or("对应会话应有原生活动")?
            .activity,
        SessionActivity::Idle
    );
    Ok(())
}

#[test]
fn native_activity_extra_paths_and_pi_dir() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("events-extra")?;
    let state = tmp.path().join("state");
    let recent_ms = NOW_MS - 10_000;
    let stale_ms = NOW_MS - 20 * 60_000;
    let extra = tmp.write(
        "managed-pi.events.jsonl",
        &format!(
            "{{\"ts\":{recent_ms},\"type\":\"tool_execution_start\",\"toolName\":\"bash\"}}\n"
        ),
    )?;
    let got = read_native_activity_with_extra(
        &state,
        "pi",
        "pi-managed",
        std::slice::from_ref(&extra),
        NOW_MS,
    )
    .ok_or("对应会话应有原生活动")?;
    assert_eq!(got.activity, SessionActivity::Working);
    assert_eq!(got.status_text, "运行 bash");
    assert_eq!(got.updated_ms, recent_ms, "数字 ts（毫秒）应原样使用");

    tmp.write(
        "state/pi/pi-dir-conv.events.jsonl",
        &format!("{{\"ts\":{stale_ms},\"type\":\"tool_execution_start\",\"toolName\":\"bash\"}}\n"),
    )?;
    assert_eq!(
        read_native_activity(&state, "pi", "pi-dir-conv", NOW_MS)
            .ok_or("对应会话应有原生活动")?
            .activity,
        SessionActivity::Idle,
        "数字 ts 过期同样降级"
    );
    tmp.write(
        "state/pi/pi-end-conv.events.jsonl",
        &format!("{{\"ts\":{recent_ms},\"type\":\"agent_end\"}}\n"),
    )?;
    assert_eq!(
        read_native_activity(&state, "pi", "pi-end-conv", NOW_MS)
            .ok_or("对应会话应有原生活动")?
            .activity,
        SessionActivity::Idle
    );
    Ok(())
}

#[test]
fn native_activity_classification_and_timestamp_edges() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("events-edge")?;
    let state = tmp.path().join("state");
    // PermissionRequest（带/不带工具名）、秒级字符串时间戳、RFC3339 纳秒、未知事件跳过。
    tmp.write(
        "state/events/claude-perm.jsonl",
        "{\"hookEventName\":\"BogusEvent\",\"timestamp\":\"2026-12-01T14:59:00Z\"}\n\
         {\"hookEventName\":\"PermissionRequest\",\"timestamp\":1796137140}\n",
    )?;
    let got =
        read_native_activity(&state, "claude", "perm", NOW_MS).ok_or("对应会话应有原生活动")?;
    assert_eq!(got.activity, SessionActivity::WaitingApproval);
    assert_eq!(got.status_text, "等待审批");
    assert_eq!(got.updated_ms, 1_796_137_140_000, "秒级数值应乘以 1000");

    tmp.write(
        "state/events/claude-nano.jsonl",
        "{\"hookEventName\":\"Stop\",\"timestamp\":\"2026-12-01T15:00:00.123456789+01:00\"}\n",
    )?;
    let got =
        read_native_activity(&state, "claude", "nano", NOW_MS).ok_or("对应会话应有原生活动")?;
    // 15:00+01:00 = 14:00Z（NOW_MS 15:00Z 减 1 小时），加 .123 秒。
    assert_eq!(got.updated_ms, 1_796_133_600_123);

    // 空参数与不存在的工具均无活动；仅未知事件的文件也没有活动。
    assert!(read_native_activity(&state, "", "", NOW_MS).is_none());
    assert!(read_native_activity(state.as_path(), "claude", "missing", NOW_MS).is_none());
    tmp.write(
        "state/events/claude-weird.jsonl",
        "not json\n{\"hookEventName\":123}\n{\"unknown\":true}\n",
    )?;
    assert!(
        read_native_activity(&state, "claude", "weird", NOW_MS).is_none(),
        "坏行与未知事件应全部跳过"
    );

    // 枚举数值与 proto 对齐。
    for (activity, value) in [
        (SessionActivity::Unspecified, 0),
        (SessionActivity::Idle, 1),
        (SessionActivity::Working, 2),
        (SessionActivity::WaitingApproval, 3),
        (SessionActivity::WaitingInput, 4),
        (SessionActivity::Error, 5),
    ] {
        assert_eq!(activity.proto_value(), value);
    }
    Ok(())
}
