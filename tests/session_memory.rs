//! 长会话内存预算：消息条数/字节、订阅队列字节、慢消费者与回收。
#![forbid(unsafe_code)]

use std::time::Duration;

use sidekick_core::frames::{Part, Role, TextPart, ToolResultPart};
use sidekick_core::session::{
    Event, SESSION_MESSAGE_BYTES_BUDGET, SESSION_MESSAGE_COUNT_LIMIT, SUBSCRIBER_BYTES_BUDGET,
    SessionSpec, SingleSession, Subscription, SubscriptionRecv,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

const NOW: i64 = 1_700_000_000_000;

fn new_session() -> SingleSession {
    SingleSession::new(
        SessionSpec {
            sid: "codex abc def".to_owned(),
            tool: "codex".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            instance_id: "12345678".to_owned(),
            conversation_id: "conv-1".to_owned(),
            title: "t".to_owned(),
            ..Default::default()
        },
        NOW,
    )
}

fn append_text(s: &SingleSession, text: &str) {
    let _ = s.append_message(
        Role::User,
        "",
        "",
        vec![Part::Text(TextPart {
            text: text.to_owned(),
        })],
        NOW,
    );
}

fn append_output(s: &SingleSession, bytes: usize) {
    let _ = s.append_message(
        Role::Tool,
        "",
        "",
        vec![Part::ToolResult(ToolResultPart {
            call_id: "call-1".to_owned(),
            output: "x".repeat(bytes),
            is_error: false,
            truncated: false,
        })],
        NOW,
    );
}

#[test]
fn message_count_budget_rejects_without_renumbering() -> TResult {
    let s = new_session();
    for index in 0..SESSION_MESSAGE_COUNT_LIMIT {
        append_text(&s, &format!("m{index}"));
    }
    let memory = s.memory_usage();
    assert_eq!(memory.messages, SESSION_MESSAGE_COUNT_LIMIT);
    // 超限后拒绝继续积压，已有序号不变（不截断、不重编号）。
    assert!(
        s.append_message(
            Role::User,
            "",
            "",
            vec![Part::Text(TextPart {
                text: "overflow".to_owned()
            })],
            NOW,
        )
        .is_none(),
        "超过条数预算必须拒绝"
    );
    assert_eq!(s.latest_seq(), SESSION_MESSAGE_COUNT_LIMIT as u64);
    let all = s.messages(0, 500);
    assert_eq!(all.len(), 500);
    assert_eq!(all.first().map(|m| m.seq), Some(1));
    assert_eq!(s.memory_usage().messages, SESSION_MESSAGE_COUNT_LIMIT);
    Ok(())
}

#[test]
fn oversized_message_rejected_by_byte_budget() -> TResult {
    let s = new_session();
    // 单条输出超过 32 MiB 预算：直接拒绝，不写入也不广播。
    let oversized = SESSION_MESSAGE_BYTES_BUDGET + 1024;
    assert!(
        s.append_message(
            Role::Tool,
            "",
            "",
            vec![Part::ToolResult(ToolResultPart {
                call_id: "call-big".to_owned(),
                output: "x".repeat(oversized),
                is_error: false,
                truncated: false,
            })],
            NOW,
        )
        .is_none()
    );
    let memory = s.memory_usage();
    assert_eq!(memory.messages, 0);
    assert_eq!(memory.message_bytes, 0);
    assert_eq!(s.latest_seq(), 0);
    Ok(())
}

#[test]
fn update_message_adjusts_byte_accounting() -> TResult {
    let s = new_session();
    append_output(&s, 1024 * 1024);
    let after_append = s.memory_usage().message_bytes;
    assert!(after_append >= 1024 * 1024);
    let seq = s.latest_seq();
    let updated = s
        .update_message(
            seq,
            Role::Tool,
            "",
            "",
            vec![Part::ToolResult(ToolResultPart {
                call_id: "call-1".to_owned(),
                output: "x".repeat(2 * 1024 * 1024),
                is_error: false,
                truncated: false,
            })],
            NOW,
        )
        .ok_or("update failed")?;
    assert_eq!(updated.seq, seq, "更新不得改变序号");
    let after_grow = s.memory_usage().message_bytes;
    assert!(after_grow > after_append, "扩大输出后字节数必须增加");
    let _ = s.update_message(
        seq,
        Role::Tool,
        "",
        "",
        vec![Part::ToolResult(ToolResultPart {
            call_id: "call-1".to_owned(),
            output: "y".repeat(64),
            is_error: false,
            truncated: false,
        })],
        NOW,
    );
    assert!(
        s.memory_usage().message_bytes < after_append,
        "缩小输出后字节数必须下降"
    );
    Ok(())
}

fn read_events(sub: &Subscription, limit: usize) -> Vec<Event> {
    let mut events = Vec::new();
    while events.len() < limit {
        match sub.recv_timeout(Duration::from_millis(50)) {
            SubscriptionRecv::Event(event) => events.push(event),
            _ => break,
        }
    }
    events
}

#[test]
fn subscriber_byte_budget_drops_and_appends_reset() -> TResult {
    let s = new_session();
    let sub = s.subscribe_window(0, 100, false);
    // 慢消费者：不读队列，持续推大消息（每条约 200 KiB）。
    for index in 0..40 {
        append_output(&s, 200 * 1024);
        let _ = index;
    }
    let memory = s.memory_usage();
    eprintln!("memory={memory:?}");
    assert_eq!(memory.subscribers, 1);
    assert!(memory.subscriber_dropped > 0, "超过字节预算必须计数丢弃");
    assert!(
        memory.subscriber_queue_bytes <= SUBSCRIBER_BYTES_BUDGET + 32,
        "队列字节必须受预算约束，实际 {}",
        memory.subscriber_queue_bytes
    );
    // 客户端最终收到 Reset，可据此重拉快照。
    let events = read_events(&sub, 10_000);
    let has_reset = events.iter().any(|event| matches!(event, Event::Reset));
    assert!(has_reset, "预算丢弃后必须补 Reset");
    Ok(())
}

#[test]
fn slow_subscriber_does_not_block_others_and_is_reclaimed() -> TResult {
    let s = new_session();
    let fast_a = s.subscribe_window(0, 100, false);
    let fast_b = s.subscribe_window(0, 100, false);
    let slow = s.subscribe_window(0, 100, false);
    // slow 不读；另外两个读。
    for _ in 0..20 {
        append_output(&s, 64 * 1024);
    }
    let events_a = read_events(&fast_a, 100);
    let events_b = read_events(&fast_b, 100);
    assert!(events_a.len() >= 20, "快订阅者必须收到消息");
    assert_eq!(events_a.len(), events_b.len());
    drop(slow);
    drop(fast_a);
    drop(fast_b);
    let memory = s.memory_usage();
    assert_eq!(memory.subscribers, 0, "丢弃订阅后必须回收");
    assert_eq!(memory.subscriber_queue_bytes, 0);
    // 会话消息仍可读（预算内），旧页由 Provider 分页恢复。
    assert!(s.latest_seq() >= 20);
    Ok(())
}
