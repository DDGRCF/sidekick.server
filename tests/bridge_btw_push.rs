//! 旁白/压缩校验与推送状态差分。
#![forbid(unsafe_code)]

use sidekick_core::bridge::btw_compact::{
    COMPACT_BUSY_MESSAGE, MAX_BTW_QUESTION_BYTES, MAX_COMPACT_INSTRUCTIONS_BYTES, btw_error_code,
    compact_slash_command, require_canonical_tool, validate_btw_question,
    validate_compact_instructions,
};
use sidekick_core::bridge::push_watcher::{PushWatcher, SessionObservation};
use sidekick_core::frames::{ErrorCode, RuntimeRequestKind, SessionActivity};

#[test]
fn btw_question_validation() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(validate_btw_question("  为什么  ")?, "为什么");
    let empty = validate_btw_question("   ").err().ok_or("应拒绝")?;
    assert_eq!(empty.code, ErrorCode::InvalidArgument);
    assert_eq!(empty.message, "用法：/btw <问题>");

    let huge = "x".repeat(MAX_BTW_QUESTION_BYTES + 1);
    let error = validate_btw_question(&huge).err().ok_or("应拒绝")?;
    assert_eq!(error.message, "旁白问题长度超过限制");
    Ok(())
}

#[test]
fn compact_instruction_validation_and_command() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(validate_compact_instructions("  压缩  ")?, "压缩");
    assert!(validate_compact_instructions("").is_ok());
    let huge = "y".repeat(MAX_COMPACT_INSTRUCTIONS_BYTES + 1);
    assert!(validate_compact_instructions(&huge).is_err());

    assert_eq!(compact_slash_command(""), "/compact");
    assert_eq!(
        compact_slash_command("  只保留结论 "),
        "/compact 只保留结论"
    );
    assert_eq!(
        COMPACT_BUSY_MESSAGE,
        "当前会话正在执行任务，请等待完成后再压缩上下文"
    );
    Ok(())
}

#[test]
fn btw_error_mapping_and_tool_requirement() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        btw_error_code("当前 codex 运行时暂不支持旁白单轮查询"),
        ErrorCode::Unsupported
    );
    assert_eq!(
        btw_error_code("用法：/btw <问题>"),
        ErrorCode::InvalidArgument
    );
    assert_eq!(btw_error_code("查询失败：boom"), ErrorCode::Internal);

    assert_eq!(require_canonical_tool("agy")?, "antigravity");
    assert_eq!(require_canonical_tool(" Claude ")?, "claude");
    let error = require_canonical_tool("  ").err().ok_or("应拒绝")?;
    assert_eq!(error.message, "无法识别当前会话所属 Agent 工具");
    Ok(())
}

fn observation(session_id: &str, running: bool, activity: SessionActivity) -> SessionObservation {
    SessionObservation {
        session_id: session_id.to_owned(),
        tool: "codex".to_owned(),
        activity,
        running,
        pending: Vec::new(),
    }
}

#[test]
fn first_poll_only_establishes_baseline() {
    let watcher = PushWatcher::new();
    let events = watcher.poll_once(&[observation("s1", true, SessionActivity::Working)]);
    assert!(events.is_empty());
    assert_eq!(watcher.tracked(), 1);
}

#[test]
fn emits_turn_completed_and_error_transitions() {
    let watcher = PushWatcher::new();
    watcher.poll_once(&[observation("s1", true, SessionActivity::Working)]);
    // 回合结束。
    let events = watcher.poll_once(&[observation("s1", false, SessionActivity::Idle)]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "turn_completed");
    assert_eq!(events[0].session_id, "s1");

    // 出错。
    let events = watcher.poll_once(&[observation("s1", false, SessionActivity::Error)]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "error");
    // 错误状态下持续轮询不重复推送。
    assert!(
        watcher
            .poll_once(&[observation("s1", false, SessionActivity::Error)])
            .is_empty()
    );
}

#[test]
fn emits_new_approvals_and_questions() {
    let watcher = PushWatcher::new();
    watcher.poll_once(&[observation("s1", true, SessionActivity::Working)]);
    // 新批准 + 新提问。
    let mut with_pending = observation("s1", true, SessionActivity::Working);
    with_pending.pending = vec![
        ("req-1".to_owned(), RuntimeRequestKind::Approval),
        ("req-2".to_owned(), RuntimeRequestKind::UserInput),
    ];
    let events = watcher.poll_once(&[with_pending.clone()]);
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, vec!["approval", "question"]);
    // 同样的待处理请求不重复推送。
    assert!(watcher.poll_once(&[with_pending.clone()]).is_empty());
    // 新增第三个请求才推送。
    let mut next = with_pending.clone();
    next.pending
        .push(("req-3".to_owned(), RuntimeRequestKind::Approval));
    let events = watcher.poll_once(&[next]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "approval");
}

#[test]
fn prunes_missing_sessions_and_keeps_tool() {
    let watcher = PushWatcher::new();
    watcher.poll_once(&[observation("s1", true, SessionActivity::Working)]);
    assert_eq!(watcher.tracked(), 1);
    assert!(watcher.poll_once(&[]).is_empty());
    assert_eq!(watcher.tracked(), 0, "消失的会话应被清理");

    // 工具名为空时沿用上次值。
    watcher.poll_once(&[observation("s2", true, SessionActivity::Working)]);
    let mut blank = observation("s2", false, SessionActivity::Idle);
    blank.tool.clear();
    let events = watcher.poll_once(&[blank]);
    assert_eq!(events[0].tool, "codex");
}

#[test]
fn busy_turn_completion_requires_no_pending_requests() {
    let watcher = PushWatcher::new();
    // 基线：回合进行中且已有一个待确认请求。
    let mut running_with_pending = observation("s1", true, SessionActivity::Working);
    running_with_pending.pending = vec![("req-9".to_owned(), RuntimeRequestKind::Approval)];
    assert!(
        watcher
            .poll_once(&[running_with_pending.clone()])
            .is_empty()
    );

    // running=false 但请求仍未解决：既不算回合完成，也不重复推送批准。
    let mut still_waiting = running_with_pending.clone();
    still_waiting.running = false;
    assert!(watcher.poll_once(&[still_waiting]).is_empty());
}
