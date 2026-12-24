//! 单会话事件状态机: 快照交接、分页、确认与重放、慢订阅者、草稿与终态、通知隔离。
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::time::{Duration, Instant};

use sidekick_core::frames::*;
use sidekick_core::session::{
    LiveStreamState, PeerSessionSequencer, SessionSpec, SingleSession, Subscription,
    SubscriptionRecv, message_reply_preview, paginate_messages_before,
};

type TResult = Result<(), Box<dyn std::error::Error>>;
const NOW: i64 = 1_700_000_000_000;

fn spec() -> SessionSpec {
    SessionSpec {
        sid: "pi ordering".to_owned(),
        tool: "pi".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        instance_id: String::new(),
        conversation_id: "conv-1".to_owned(),
        title: String::new(),
        runtime_mode: RuntimeMode::ApprovalRequired,
        state_dir: None,
    }
}

fn new_session() -> SingleSession {
    SingleSession::new(spec(), NOW)
}

fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_owned(),
    })
}

fn append_text(s: &SingleSession, role: Role, id: &str, text: &str) -> Message {
    s.append_message(role, id, "", vec![text_part(text)], NOW)
        .unwrap_or_default()
}

fn recv_event(s: &Subscription, timeout: Duration) -> Option<sidekick_core::session::Event> {
    match s.recv_timeout(timeout) {
        SubscriptionRecv::Event(ev) => Some(ev),
        SubscriptionRecv::Closed => None,
        SubscriptionRecv::Timeout => None,
    }
}

/// 读取直到收集到 n 个 Message 事件(跳过 Config 等快照事件)。
fn collect_messages(s: &Subscription, n: usize) -> Vec<u64> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seqs = Vec::new();
    while seqs.len() < n && Instant::now() < deadline {
        if let Some(sidekick_core::session::Event::Message(m)) =
            recv_event(s, Duration::from_millis(200))
        {
            seqs.push(m.seq);
        }
    }
    seqs
}

#[test]
fn subscribe_backlog_precedes_live_events() -> TResult {
    let s = new_session();
    append_text(&s, Role::User, "", "one");
    append_text(&s, Role::Assistant, "", "two");
    let sub = s.subscribe_window(0, 0, false);
    // 快照排空前立即追加的实时消息必须排在 backlog 之后。
    append_text(&s, Role::Assistant, "", "three");
    let seqs = collect_messages(&sub, 3);
    assert_eq!(seqs, vec![1, 2, 3]);
    Ok(())
}

#[test]
fn pending_draft_is_flushed_before_commit() -> TResult {
    let s = new_session();
    let sub = s.subscribe_window(0, 0, false);
    s.update_draft_coalesced(
        StreamingDraft {
            active: true,
            text: "a".to_owned(),
            ..Default::default()
        },
        NOW,
    );
    s.update_draft_coalesced(
        StreamingDraft {
            active: true,
            text: "ab".to_owned(),
            ..Default::default()
        },
        NOW,
    );
    append_text(&s, Role::Assistant, "", "ab");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut order: Vec<String> = Vec::new();
    while order.len() < 3 && Instant::now() < deadline {
        if let Some(ev) = recv_event(&sub, Duration::from_millis(200)) {
            match ev {
                sidekick_core::session::Event::Message(_) => order.push("message".to_owned()),
                sidekick_core::session::Event::Draft(d) => order.push(format!("draft:{}", d.text)),
                _ => {}
            }
        }
    }
    assert_eq!(order, vec!["draft:a", "draft:ab", "message"]);
    Ok(())
}

#[test]
fn close_flushes_queued_events_then_ends() -> TResult {
    let s = new_session();
    let sub = s.subscribe_window(0, 0, false);
    append_text(&s, Role::Assistant, "", "tail");
    s.close("done", NOW);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_message = false;
    let mut saw_closed = false;
    while !saw_closed && Instant::now() < deadline {
        match sub.recv_timeout(Duration::from_millis(200)) {
            SubscriptionRecv::Event(sidekick_core::session::Event::Message(_)) => {
                saw_message = true
            }
            SubscriptionRecv::Event(sidekick_core::session::Event::Closed(c)) => {
                assert!(saw_message, "Closed 必须在已排队消息之后");
                assert_eq!(c.reason, "done");
                saw_closed = true;
            }
            SubscriptionRecv::Event(_) => {}
            SubscriptionRecv::Closed => break,
            SubscriptionRecv::Timeout => {}
        }
    }
    assert!(saw_closed, "必须送到 Closed 而非直接断开");
    // 终态后通道关闭
    assert!(matches!(
        sub.recv_timeout(Duration::from_secs(2)),
        SubscriptionRecv::Closed
    ));
    Ok(())
}

#[test]
fn reused_call_id_does_not_overwrite_history() -> TResult {
    let s = new_session();
    let first = append_text(&s, Role::Assistant, "call_1-call", "old turn");
    assert_eq!(first.seq, 1);
    let same = match s.update_message(
        1,
        Role::Assistant,
        "call_1-call",
        "",
        vec![text_part("same id, same turn")],
        NOW,
    ) {
        Some(m) => m,
        None => return Err("update returned None".into()),
    };
    assert_eq!(same.seq, 1);
    let stale = match s.update_message(
        1,
        Role::Assistant,
        "call_2-call",
        "",
        vec![text_part("new turn")],
        NOW,
    ) {
        Some(m) => m,
        None => return Err("stale update returned None".into()),
    };
    assert_eq!(stale.seq, 2, "id 冲突时必须追加新消息");
    let all = s.messages(0, 0);
    assert_eq!(all.len(), 2);
    match &all[0].parts[0] {
        Part::Text(t) => assert_eq!(t.text, "same id, same turn", "历史不得被改写"),
        other => return Err(format!("unexpected part {other:?}").into()),
    }
    Ok(())
}

#[test]
fn replay_window_and_recovery() -> TResult {
    for (after, tail, first) in [(0u64, 2u32, 9u64), (2, 2, 3), (0, 0, 1), (10, 2, 11)] {
        let s = new_session();
        for _ in 0..10 {
            append_text(&s, Role::User, "", "history");
        }
        let sub = s.subscribe_window(after, tail, false);
        append_text(&s, Role::User, "", "live");
        s.close("done", NOW);
        let mut next = first;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match sub.recv_timeout(Duration::from_millis(200)) {
                SubscriptionRecv::Event(sidekick_core::session::Event::Message(m)) => {
                    assert_eq!(m.seq, next, "after={after} tail={tail}");
                    next += 1;
                }
                SubscriptionRecv::Closed => break,
                _ => {
                    if Instant::now() >= deadline {
                        break;
                    }
                }
            }
        }
        assert_eq!(next, 12, "after={after} tail={tail}: 消息缺失");
    }
    Ok(())
}

#[test]
fn pagination_history_semantics_all_sizes() -> TResult {
    for n in [0usize, 1, 99, 100, 500, 501, 1201, 10000] {
        let msgs: Vec<Message> = (1..=n as u64)
            .map(|seq| Message {
                seq,
                ..Default::default()
            })
            .collect();
        let seqs = |page: &[Message]| -> Vec<u64> { page.iter().map(|m| m.seq).collect() };
        // 默认尾部 100
        let (page, more) = paginate_messages_before(&msgs, 0, 0, 0);
        let tail_start = if n > 100 { n - 100 + 1 } else { 1 };
        if n == 0 {
            assert!(page.is_empty() && !more, "n=0 应为空页");
        } else {
            assert_eq!(
                seqs(&page).first(),
                Some(&(tail_start as u64)),
                "n={n} 默认尾页"
            );
            assert_eq!(seqs(&page).last(), Some(&(n as u64)), "n={n} 默认尾页末尾");
            assert_eq!(more, n > 100, "n={n} has_more");
        }
        // 严格升序
        let mut prev = 0u64;
        for m in &page {
            assert!(m.seq > prev, "n={n} 必须严格升序");
            prev = m.seq;
        }
        if n >= 1201 {
            // V2 验收例子: 1201 条 first take 500 得 702..1201; before=702 得 202..701; after=1200 仅 1201
            if n == 1201 {
                let (p500, more500) = paginate_messages_before(&msgs, 0, 0, 500);
                assert_eq!(seqs(&p500).first(), Some(&702));
                assert_eq!(seqs(&p500).last(), Some(&1201));
                assert!(more500);
                let (p_before, more_before) = paginate_messages_before(&msgs, 0, 702, 500);
                assert_eq!(seqs(&p_before).first(), Some(&202));
                assert_eq!(seqs(&p_before).last(), Some(&701));
                assert!(more_before);
                let (p_after, more_after) = paginate_messages_before(&msgs, 1200, 0, 500);
                assert_eq!(seqs(&p_after), vec![1201]);
                assert!(!more_after);
                // 上限 500: limit=10000 截到 500
                let (p_cap, _) = paginate_messages_before(&msgs, 0, 0, 10000);
                assert_eq!(p_cap.len(), 500);
            }
        }
    }
    // 双游标时 before 优先(history 语义: 忽略 after)
    let msgs: Vec<Message> = (1..=10u64)
        .map(|seq| Message {
            seq,
            ..Default::default()
        })
        .collect();
    let (page, _) = paginate_messages_before(&msgs, 8, 7, 3);
    assert_eq!(
        page.iter().map(|m| m.seq).collect::<Vec<_>>(),
        vec![4, 5, 6],
        "before_seq 优先"
    );
    Ok(())
}

#[test]
fn session_messages_page_mirrors_go_window() -> TResult {
    let s = SingleSession::new(
        SessionSpec {
            sid: "pi 9999".to_owned(),
            ..spec()
        },
        NOW,
    );
    for i in 0..10 {
        append_text(
            &s,
            Role::Assistant,
            "",
            &String::from_utf8(vec![b'a' + i]).unwrap_or_default(),
        );
    }
    let (msgs, more, latest) = s.messages_page(0, 0, 4);
    assert_eq!(
        (msgs.len(), msgs[0].seq, msgs[3].seq, more, latest),
        (4, 7, 10, true, 10)
    );
    let (msgs, more, latest) = s.messages_page(10, 0, 500);
    assert!(
        msgs.is_empty() && !more && latest == 10,
        "追平不得误报 reset"
    );
    let (msgs, more, latest) = s.messages_page(6, 0, 2);
    assert_eq!((msgs[0].seq, msgs[1].seq, more, latest), (7, 8, true, 10));
    let (msgs, more, _) = s.messages_page(0, 7, 3);
    assert_eq!((msgs[0].seq, msgs[2].seq, more), (4, 6, true));
    let (msgs, more, _) = s.messages_page(0, 4, 5);
    assert_eq!((msgs.len(), msgs[0].seq, more), (3, 1, false));
    // reset 判定: after > latest 且空页
    assert!(sidekick_core::session::page_is_reset(11, &[], 10));
    assert!(!sidekick_core::session::page_is_reset(10, &[], 10));
    Ok(())
}

#[test]
fn notify_only_isolates_content_but_keeps_lifecycle() -> TResult {
    let s = new_session();
    append_text(&s, Role::User, "", "secret body");
    let notify = s.subscribe_window(0, 0, true);
    let full = s.subscribe_window(0, 0, false);
    append_text(&s, Role::Assistant, "", "another secret");
    s.open_request(
        RuntimeRequest {
            request_id: "r1".to_owned(),
            kind: RuntimeRequestKind::Approval,
            title: "approve".to_owned(),
            ..Default::default()
        },
        NOW,
    );
    // notify 只应看到 Config 与 Request, 不应看到 Message/Draft 正文
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_request = false;
    while Instant::now() < deadline && !saw_request {
        match notify.recv_timeout(Duration::from_millis(200)) {
            SubscriptionRecv::Event(sidekick_core::session::Event::Message(_)) => {
                return Err("notify-only 订阅泄漏了消息正文".into());
            }
            SubscriptionRecv::Event(sidekick_core::session::Event::Draft(d)) => {
                assert!(
                    d.text.is_empty() && d.thinking.is_empty(),
                    "notify 草稿必须剥离正文"
                );
            }
            SubscriptionRecv::Event(sidekick_core::session::Event::Request(r)) => {
                assert_eq!(r.request_id, "r1");
                saw_request = true;
            }
            _ => {}
        }
    }
    assert!(saw_request, "notify 应收到生命周期请求事件");
    // 全量订阅不受影响, 能看到消息
    let seqs = collect_messages(&full, 2);
    assert_eq!(seqs, vec![1, 2]);
    Ok(())
}

#[test]
fn slow_subscriber_does_not_block_fast_subscriber() -> TResult {
    let s = new_session();
    let slow = s.subscribe_window(0, 0, false);
    let fast = s.subscribe_window(0, 0, false);
    for _ in 0..300 {
        append_text(&s, Role::User, "", "x");
    }
    // fast 不读 slow 也能完整收齐
    let seqs = collect_messages(&fast, 300);
    assert_eq!(seqs.len(), 300);
    assert_eq!(*seqs.first().ok_or("empty")?, 1);
    assert_eq!(*seqs.last().ok_or("empty")?, 300);
    // slow 开始读后最终一致且保序
    let seqs = collect_messages(&slow, 300);
    assert_eq!(seqs.len(), 300);
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
    Ok(())
}

#[test]
fn sequencer_stamps_drafts_and_continues_across_resubscribe() -> TResult {
    // 对照 draft_stamp_test: 无先行消息时草稿仍须带 turn 与递增 revision
    let mut seqer = PeerSessionSequencer::new();
    let f1 = seqer.draft_frame(
        "codex abc 12345678",
        StreamingDraft {
            active: true,
            text: "partial".to_owned(),
            ..Default::default()
        },
    )?;
    let drafts1 = match &f1.body {
        Some(FrameBody::Event(ev)) => match &ev.kind {
            Some(SessionEventKind::Draft(d)) => d.clone(),
            _ => return Err("expected draft frame".into()),
        },
        _ => return Err("expected event frame".into()),
    };
    assert_ne!(drafts1.revision, 0);
    assert!(!drafts1.turn_id.is_empty());
    // 同轮 revision 单调、turn 不变
    let f2 = seqer.draft_frame(
        "codex abc 12345678",
        StreamingDraft {
            active: true,
            text: "partial2".to_owned(),
            ..Default::default()
        },
    )?;
    let d2 = match &f2.body {
        Some(FrameBody::Event(ev)) => match &ev.kind {
            Some(SessionEventKind::Draft(d)) => d.clone(),
            _ => return Err("expected draft".into()),
        },
        _ => return Err("expected event".into()),
    };
    assert!(d2.revision > drafts1.revision);
    assert_eq!(d2.turn_id, drafts1.turn_id);
    // 重订阅后同一 sequencer 的 event_seq 继续递增而非回退
    let before = seqer.event_seq();
    let mut ev = SessionEvent {
        session_id: "s".to_owned(),
        kind: Some(SessionEventKind::Reset(true)),
        ..Default::default()
    };
    seqer.apply_event(&mut ev);
    assert_eq!(ev.event_seq, before + 1);
    Ok(())
}

#[test]
fn resubscribe_stamps_current_user_turn() -> TResult {
    // 对照 TestStreamRPCSessionResubscribeStampsCurrentUserTurn
    let mut seqer = PeerSessionSequencer::with_state(4, "3", 9);
    seqer.advance_turn_seq(15);
    let mut draft = StreamingDraft {
        active: true,
        status: "思考中…".to_owned(),
        model: "gpt-5".to_owned(),
        ..Default::default()
    };
    seqer.stamp_draft(&mut draft);
    assert_eq!(draft.turn_id, "15");
    assert_eq!(draft.revision, 1);
    Ok(())
}

#[test]
fn live_stream_state_draft_lifecycle() -> TResult {
    // 移植 streaming_draft_test 三例
    let mut st = LiveStreamState::new(true, "pi");
    assert!(
        st.begin_prompt("/model", "pi").is_none(),
        "/model 不应开草稿"
    );
    let d = st
        .begin_prompt("你好", "pi")
        .ok_or("expected thinking draft")?;
    assert!(d.active && d.text.is_empty() && d.model == "pi");
    // 重复空草稿抑制
    assert!(
        st.on_agent_draft(&StreamingDraft {
            active: true,
            status: "思考中…".to_owned(),
            model: "deepseek/deepseek-v4.1-flash".to_owned(),
            ..Default::default()
        })
        .is_none()
    );
    let d = st
        .on_agent_draft(&StreamingDraft {
            active: true,
            thinking: "先分析需求".to_owned(),
            status: "思考中…".to_owned(),
            model: "deepseek/deepseek-v4.1-flash".to_owned(),
            ..Default::default()
        })
        .ok_or("expected thinking draft")?;
    assert_eq!(d.thinking, "先分析需求");
    let d = st
        .on_committed_message(&Message {
            seq: 2,
            role: Role::Assistant,
            model: "deepseek/deepseek-v4.1-flash".to_owned(),
            parts: vec![text_part("你好，这是纯结构化流式正文。")],
            ..Default::default()
        })
        .ok_or("expected clear draft")?;
    assert!(!d.active && d.text.is_empty());
    // 提交后迟到同文草稿被抑制
    assert!(
        st.on_agent_draft(&StreamingDraft {
            active: true,
            text: "你好，这是纯结构化流式正文。".to_owned(),
            ..Default::default()
        })
        .is_none()
    );
    Ok(())
}

#[test]
fn live_stream_state_stays_active_across_tool_step() -> TResult {
    let mut st = LiveStreamState::new(true, "pi");
    let _ = st.begin_prompt("检查并修复测试", "pi");
    let emit = st.on_committed_message(&Message {
        seq: 2,
        role: Role::Assistant,
        model: "m".to_owned(),
        parts: vec![
            text_part("我先运行单测排查问题。"),
            Part::ToolCall(ToolCallPart {
                call_id: "c1".to_owned(),
                name: "bash".to_owned(),
                input_json: "{\"command\":\"go test ./...\"}".to_owned(),
                status: ToolCallStatus::Running,
            }),
        ],
        ..Default::default()
    });
    assert!(emit.is_none(), "中间工具步不得清草稿");
    let emit = st.on_committed_message(&Message {
        seq: 4,
        role: Role::Assistant,
        model: "m".to_owned(),
        parts: vec![text_part("所有测试已通过。")],
        ..Default::default()
    });
    match emit {
        Some(d) => assert!(!d.active),
        None => return Err("final prose should clear draft".into()),
    }
    Ok(())
}

#[test]
fn tool_update_preserves_name_and_input() -> TResult {
    let s = new_session();
    let start = s
        .append_message(
            Role::Assistant,
            "",
            "",
            vec![Part::ToolCall(ToolCallPart {
                call_id: "edit-1".to_owned(),
                name: "edit".to_owned(),
                input_json: "{\"filePath\":\"main.kt\"}".to_owned(),
                status: ToolCallStatus::Running,
            })],
            NOW,
        )
        .ok_or("append failed")?;
    // 局部更新只给状态, 缺省 name/input 不得消失
    let updated = s
        .apply_tool_call_update(
            start.seq,
            "edit-1",
            ToolCallPart {
                call_id: "edit-1".to_owned(),
                name: String::new(),
                input_json: String::new(),
                status: ToolCallStatus::Completed,
            },
            NOW,
        )
        .ok_or("tool update failed")?;
    match &updated.parts[0] {
        Part::ToolCall(tc) => {
            assert_eq!(tc.name, "edit");
            assert_eq!(tc.input_json, "{\"filePath\":\"main.kt\"}");
            assert_eq!(tc.status, ToolCallStatus::Completed);
        }
        other => return Err(format!("unexpected part {other:?}").into()),
    }
    // 结果只配对一次: 追加一条 ToolResult, 按 call_id 计数应为 1
    append_text(&s, Role::User, "", "ignored");
    let with_result = s
        .append_message(
            Role::Tool,
            "",
            "",
            vec![Part::ToolResult(ToolResultPart {
                call_id: "edit-1".to_owned(),
                output: "ok".to_owned(),
                is_error: false,
                truncated: false,
            })],
            NOW,
        )
        .ok_or("result append failed")?;
    let _ = with_result;
    let all = s.messages(0, 0);
    let results: Vec<&Message> = all
        .iter()
        .filter(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, Part::ToolResult(r) if r.call_id == "edit-1"))
        })
        .collect();
    assert_eq!(results.len(), 1, "工具结果只能配对一次");
    Ok(())
}

#[test]
fn input_confirmation_is_not_commit_and_same_text_twice() -> TResult {
    let s = new_session();
    let p1 = s.begin_input("req-1", "same text");
    let p2 = s.begin_input("req-2", "same text");
    // 确认阶段尚未提交: 不应出现用户消息
    assert!(s.messages(0, 0).is_empty(), "begin_input 不得提前写历史");
    let m1 = s.commit_input(p1, NOW).ok_or("commit1 failed")?;
    let m2 = s.commit_input(p2, NOW).ok_or("commit2 failed")?;
    assert_ne!(m1.seq, m2.seq);
    assert_eq!(m1.id, "req-1");
    assert_eq!(m2.id, "req-2");
    assert_eq!(s.messages(0, 0).len(), 2, "同文两次须是两条独立消息");
    // 未提交的 pending 被丢弃不应产生消息(模拟送达未明时不得盲目重提)
    let _p3 = s.begin_input("req-3", "never committed");
    assert_eq!(s.messages(0, 0).len(), 2);
    Ok(())
}

#[test]
fn disconnect_and_resubscribe_replays_without_duplicates() -> TResult {
    let s = new_session();
    append_text(&s, Role::User, "", "one");
    let sub = s.subscribe_window(0, 0, false);
    let got = collect_messages(&sub, 1);
    assert_eq!(got, vec![1]);
    drop(sub);
    append_text(&s, Role::Assistant, "", "two");
    append_text(&s, Role::Assistant, "", "three");
    append_text(&s, Role::Assistant, "", "four");
    // 非零游标从断点补齐, 不重放已读 1
    let sub2 = s.subscribe_window(1, 0, false);
    let got = collect_messages(&sub2, 3);
    assert_eq!(got, vec![2, 3, 4]);
    Ok(())
}

#[test]
fn message_reply_preview_and_running_transitions() -> TResult {
    let m = Message {
        role: Role::Assistant,
        parts: vec![text_part(
            "**你好** [链接](https://example.invalid/x) `code`",
        )],
        ..Default::default()
    };
    let preview = message_reply_preview(&m, 180);
    assert!(preview.contains("你好"), "preview={preview:?}");
    assert!(preview.contains("链接"), "preview={preview:?}");
    assert!(!preview.contains("**"), "preview={preview:?}");
    // set_running(true) 只发 Config; false 先 Updated 后 Config
    let s = new_session();
    let sub = s.subscribe_window(0, 0, false);
    // 排空快照 Config
    let _ = recv_event(&sub, Duration::from_millis(500));
    s.set_running(true, NOW + 1);
    match recv_event(&sub, Duration::from_secs(2)) {
        Some(sidekick_core::session::Event::Config(c)) => {
            assert!(c.is_running);
            assert_eq!(c.turn_started_unix_ms, NOW + 1);
        }
        other => return Err(format!("expected Config, got {other:?}").into()),
    }
    s.set_running(false, NOW + 2);
    match recv_event(&sub, Duration::from_secs(2)) {
        Some(sidekick_core::session::Event::Updated(_)) => {}
        other => return Err(format!("expected Updated first, got {other:?}").into()),
    }
    match recv_event(&sub, Duration::from_secs(2)) {
        Some(sidekick_core::session::Event::Config(c)) => assert!(!c.is_running),
        other => return Err(format!("expected Config second, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn event_seq_gap_is_detectable_distinct_from_message_seq() -> TResult {
    // event_seq 跳号而消息 seq 连续: 客户端可据此触发补齐, 两套序号不得混用
    let mut seqer = PeerSessionSequencer::new();
    let mut seen_events: HashSet<u64> = HashSet::new();
    let mut prev_event = 0u64;
    for seq in 1..=3u64 {
        let mut msg = sample_message_pub(seq);
        msg.conversation_id = "conv-1".to_owned();
        let frame = seqer.event_frame(SessionEvent {
            session_id: "s".to_owned(),
            kind: Some(SessionEventKind::Message(msg)),
            ..Default::default()
        })?;
        let ev = match &frame.body {
            Some(FrameBody::Event(ev)) => ev.clone(),
            _ => return Err("expected event".into()),
        };
        assert_eq!(ev.event_seq, prev_event + 1);
        assert!(seen_events.insert(ev.event_seq));
        prev_event = ev.event_seq;
        if let Some(SessionEventKind::Message(m)) = &ev.kind {
            assert_eq!(m.seq, seq);
        }
    }
    // 模拟跳号: 手工构造 event_seq=10 的帧, 校验函数应能指出缺口起点
    let gap_frame = Frame {
        version: ProtocolVersion::V3,
        id: 0,
        reply_to: 0,
        body: Some(FrameBody::Event(SessionEvent {
            session_id: "s".to_owned(),
            event_seq: 10,
            kind: Some(SessionEventKind::Message(sample_message_pub(4))),
        })),
    };
    assert!(sidekick_core::session::event_seq_gap(
        prev_event, &gap_frame
    ));
    Ok(())
}

fn sample_message_pub(seq: u64) -> Message {
    Message {
        seq,
        id: format!("m{seq}"),
        role: Role::Assistant,
        parts: vec![text_part("x")],
        conversation_id: "conv-1".to_owned(),
        ..Default::default()
    }
}

#[test]
fn set_quota_keeps_newest_observation_and_broadcasts() -> TResult {
    let session = new_session();
    let sub = session.subscribe_window(0, 0, false);
    // 先塞入一个较新的快照。
    let newer = sidekick_core::frames::QuotaInfo {
        plan: "Pro".to_owned(),
        updated_unix_ms: 20,
        ..Default::default()
    };
    assert!(session.set_quota(newer.clone()), "首次必须写入");
    // 迟到的旧快照被拒绝。
    let older = sidekick_core::frames::QuotaInfo {
        plan: "Free".to_owned(),
        updated_unix_ms: 10,
        ..Default::default()
    };
    assert!(!session.set_quota(older), "旧快照必须被拒绝");
    assert_eq!(
        session
            .config()
            .quota
            .as_ref()
            .map(|quota| quota.plan.clone()),
        Some("Pro".to_owned())
    );

    // 配置事件要广播出去（订阅者能看到 running/model 等最新状态）。
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_config = false;
    while !saw_config && Instant::now() < deadline {
        if let Some(ev) = recv_event(&sub, Duration::from_millis(50))
            && matches!(ev, sidekick_core::session::Event::Config(_))
        {
            saw_config = true;
        }
    }
    assert!(saw_config, "额度更新必须广播 Config 事件");

    // 关闭后不再接受写入。
    session.close("done", NOW);
    assert!(!session.set_quota(newer));
    Ok(())
}

#[test]
fn replay_resets_out_of_range_cursors_and_caps_tail() -> TResult {
    use sidekick_core::session::Event;
    let session = new_session();
    for _ in 0..502 {
        append_text(&session, Role::User, "", "history");
    }
    for (after, tail, reset, first) in [
        (503, 2, true, 501),
        (1, 2, true, 501),
        (2, 1, false, 3),
        (0, 999, false, 3),
        (0, 0, false, 403),
    ] {
        let sub = session.subscribe_window(after, tail, false);
        let next = || sub.recv_timeout(Duration::from_secs(2));
        assert!(matches!(next(), SubscriptionRecv::Event(Event::Config(_))));
        if reset {
            assert!(matches!(next(), SubscriptionRecv::Event(Event::Reset)));
        }
        assert!(matches!(next(),SubscriptionRecv::Event(Event::Message(m)) if m.seq==first));
    }
    Ok(())
}

#[test]
fn messages_page_anchor_detects_rewrite_without_false_positives() -> TResult {
    use sidekick_core::history::MessageAnchor;

    let s = new_session();
    let user = append_text(&s, Role::User, "u1", "hi");
    let tool = s
        .append_message(
            Role::Assistant,
            "a2",
            "",
            vec![Part::ToolCall(ToolCallPart {
                call_id: "call-1".to_owned(),
                name: "edit".to_owned(),
                input_json: "{}".to_owned(),
                status: ToolCallStatus::Running,
            })],
            NOW,
        )
        .ok_or("append tool call failed")?;
    let anchor = MessageAnchor {
        seq: user.seq,
        message_id: user.id.clone(),
    };
    // 锚点匹配：正常增量。
    let (page, more, latest, rewritten) = s.messages_page_anchored(0, 0, 100, Some(&anchor));
    assert!(!rewritten);
    assert!(!more);
    assert_eq!(latest, tool.seq);
    assert_eq!(page.len(), 2);

    // 同轮工具状态推进（同 seq 同 id，只改 parts）不能当成改写。
    let updated = s
        .apply_tool_call_update(
            tool.seq,
            "call-1",
            ToolCallPart {
                call_id: "call-1".to_owned(),
                name: String::new(),
                input_json: String::new(),
                status: ToolCallStatus::Completed,
            },
            NOW,
        )
        .ok_or("tool update failed")?;
    assert_eq!(updated.id, tool.id, "同轮更新保留 id");
    let (_, _, _, rewritten) = s.messages_page_anchored(1, 0, 100, Some(&anchor));
    assert!(!rewritten, "工具状态推进不使锚点失效");

    // 旧链锚点（id 不同）→ 改写：返回尾窗而不是旧游标窗口。
    let stale = MessageAnchor {
        seq: 1,
        message_id: "old-u1".to_owned(),
    };
    let (tail, more, latest, rewritten) = s.messages_page_anchored(0, 0, 1, Some(&stale));
    assert!(rewritten);
    assert!(more, "尾窗之前还有消息");
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].seq, 2, "尾窗永远取当前链末尾");
    assert_eq!(tail[0].id, "a2");
    assert_eq!(latest, 2);

    // 锚点 seq 不存在 → 改写；未携带锚点（seq 0）→ 兼容旧行为。
    let missing = MessageAnchor {
        seq: 9,
        message_id: "x".to_owned(),
    };
    let (_, _, _, rewritten) = s.messages_page_anchored(0, 0, 10, Some(&missing));
    assert!(rewritten);
    let empty = MessageAnchor::default();
    let (_, _, _, rewritten) = s.messages_page_anchored(0, 0, 10, Some(&empty));
    assert!(!rewritten);
    Ok(())
}

#[test]
fn seeded_history_anchor_survives_tail_pagination() -> TResult {
    use sidekick_core::history::MessageAnchor;

    let s = new_session();
    let seed: Vec<Message> = (1..=550)
        .map(|index| Message {
            seq: 0,
            id: format!("m{index}"),
            role: Role::User,
            parts: vec![text_part(&format!("msg {index}"))],
            ..Default::default()
        })
        .collect();
    s.seed_messages(seed, NOW);
    let anchor = MessageAnchor {
        seq: 550,
        message_id: "m550".to_owned(),
    };
    // 恢复后 after=10 / before=31 / limit=20 都返回 11..30, latest=550。
    for (after, before) in [(10, 0), (0, 31)] {
        let (page, _, latest, rewritten) =
            s.messages_page_anchored(after, before, 20, Some(&anchor));
        assert!(!rewritten);
        assert_eq!(latest, 550);
        assert_eq!(
            (page.first().map(|m| m.seq), page.last().map(|m| m.seq)),
            (Some(11), Some(30))
        );
    }
    // 追平：after=550 空页且 latest=550，不误报 500 缺口重置。
    let (page, more, latest, rewritten) = s.messages_page_anchored(550, 0, 20, Some(&anchor));
    assert!(page.is_empty() && !more && !rewritten);
    assert_eq!(latest, 550);
    Ok(())
}

#[test]
fn agy_idle_snapshot_never_replays_an_active_draft() {
    let s = SingleSession::new(
        SessionSpec {
            tool: "antigravity".into(),
            ..spec()
        },
        NOW,
    );
    s.set_running(true, NOW);
    s.update_draft_coalesced(
        StreamingDraft {
            active: true,
            status: "正在执行".into(),
            ..Default::default()
        },
        NOW,
    );
    for notify in [false, true] {
        let sub = s.subscribe_window(0, 0, notify);
        assert!(matches!(
            sub.try_recv(),
            SubscriptionRecv::Event(sidekick_core::session::Event::Config(c)) if c.is_running
        ));
        assert!(matches!(
            sub.try_recv(),
            SubscriptionRecv::Event(sidekick_core::session::Event::Draft(d)) if d.active
        ));
    }
    s.set_running(false, NOW + 1);
    for notify in [false, true] {
        let sub = s.subscribe_window(0, 0, notify);
        assert!(matches!(
            sub.try_recv(),
            SubscriptionRecv::Event(sidekick_core::session::Event::Config(c)) if !c.is_running
        ));
        assert!(matches!(sub.try_recv(), SubscriptionRecv::Timeout));
    }
}

#[test]
fn request_title_does_not_replace_manual_title_or_survive_rebinding() {
    let session = new_session();
    append_text(&session, Role::User, "1", "继续");
    append_text(&session, Role::User, "2", "检查登录");
    append_text(&session, Role::User, "3", "其他任务");
    assert_eq!(session.proto_session().title, "检查登录");
    session.set_conversation_id("bound", 0);
    session.set_conversation_id("another", 0);
    assert_ne!(session.proto_session().title, "检查登录");

    let manual = SingleSession::new(
        SessionSpec {
            title: "手动".into(),
            ..spec()
        },
        0,
    );
    append_text(&manual, Role::User, "4", "检查登录");
    assert_eq!(manual.proto_session().title, "手动");
}

#[test]
fn preview_long_reply_preserves_unicode_and_markup_boundaries() {
    let mut m = Message {
        role: Role::Assistant,
        parts: vec![text_part(&format!(
            "## 你好  👋\n> **abc** ![图](a) [链](b)\n{}",
            "word ".repeat(400_000)
        ))],
        ..Default::default()
    };
    assert_eq!(message_reply_preview(&m, 12), "你好 👋 abc 图…");
    m.parts = vec![text_part("  1. hello "), text_part("世界")];
    assert_eq!(message_reply_preview(&m, 8), "hello 世界");
    assert_eq!(message_reply_preview(&m, 1), "…");
    m.parts = vec![text_part("起 [跨\n行](url) \n```rs\n`甲`\n```")];
    assert_eq!(message_reply_preview(&m, 180), "起 跨 行 甲");
}
