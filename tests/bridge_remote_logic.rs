//! `remote.go` 纯逻辑：超时表、摘要、订阅计划与事件/草稿盖章。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use sidekick_core::bridge::remote_logic::{
    CHAT_IDENTITY_CAP, ChatSeqTracker, EventStamp, fnv64, frame_timeout, plan_subscribe,
    user_message_event,
};
use sidekick_core::frames::{
    FrameBody, GetSessionConfigRequest, KeysRequest, ListSessionsRequest, Message, Role,
    SessionEvent, SessionEventKind, StartSessionRequest, Stream, StreamingDraft,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn caps_with_identity() -> BTreeMap<String, bool> {
    let mut caps = BTreeMap::new();
    caps.insert(CHAT_IDENTITY_CAP.to_owned(), true);
    caps
}

#[test]
fn timeout_table_matches_baseline() {
    assert_eq!(frame_timeout(None), Duration::ZERO);
    assert_eq!(
        frame_timeout(Some(&FrameBody::Subscribe(Default::default()))),
        Duration::ZERO
    );
    // 长任务 120 秒。
    assert_eq!(
        frame_timeout(Some(&FrameBody::StartSession(
            StartSessionRequest::default()
        ))),
        Duration::from_secs(120)
    );
    assert_eq!(
        frame_timeout(Some(&FrameBody::HandoverSession(Default::default()))),
        Duration::from_secs(120)
    );
    assert_eq!(
        frame_timeout(Some(&FrameBody::CompactSession(Default::default()))),
        Duration::from_secs(120)
    );
    assert_eq!(
        frame_timeout(Some(&FrameBody::BtwQuery(Default::default()))),
        Duration::from_secs(120)
    );
    // 15 秒档位。
    for body in [
        FrameBody::StopSession(Default::default()),
        FrameBody::InterruptTurn(Default::default()),
        FrameBody::SetSessionConfig(Default::default()),
        FrameBody::GetSessionConfig(GetSessionConfigRequest::default()),
        FrameBody::GetAgentDefault(Default::default()),
        FrameBody::SetAgentDefault(Default::default()),
        FrameBody::ClearAgentDefault(Default::default()),
        FrameBody::RespondRuntimeRequest(Default::default()),
        FrameBody::Keys(KeysRequest::default()),
        FrameBody::Presence(Default::default()),
        FrameBody::Unsubscribe(Default::default()),
        FrameBody::BrowseHostDirs(Default::default()),
        FrameBody::AddWorkspace(Default::default()),
    ] {
        assert_eq!(
            frame_timeout(Some(&body)),
            Duration::from_secs(15),
            "{body:?}"
        );
    }
    // 默认 30 秒。
    assert_eq!(
        frame_timeout(Some(&FrameBody::ListSessions(
            ListSessionsRequest::default()
        ))),
        Duration::from_secs(30)
    );
}

#[test]
fn fnv64_vectors() {
    assert_eq!(fnv64(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv64(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(fnv64(b"foobar"), 0x85944171f73967e8);
    // 不同输入不同结果。
    assert_ne!(fnv64(b"screen-1"), fnv64(b"screen-2"));
}

#[test]
fn subscribe_plan_variants() {
    let plan = plan_subscribe(&[Stream::Messages, Stream::Screen]);
    assert!(plan.want_messages && plan.want_screen);
    assert!(!plan.notify_only, "内容流存在时不是仅通知模式");

    let plan = plan_subscribe(&[Stream::Notify]);
    assert!(plan.notify_only);

    // notify + 内容流 → 内容流优先。
    let plan = plan_subscribe(&[Stream::Notify, Stream::Pty]);
    assert!(plan.want_pty && plan.want_notify);
    assert!(!plan.notify_only);

    let plan = plan_subscribe(&[Stream::Notify, Stream::Messages]);
    assert!(!plan.notify_only);

    // 空与未知枚举。
    let plan = plan_subscribe(&[]);
    assert_eq!(plan, Default::default());
    let plan = plan_subscribe(&[Stream::Unknown(99), Stream::Unspecified]);
    assert_eq!(plan, Default::default());
}

#[test]
fn chat_seq_requires_announced_capability() -> TResult {
    let mut tracker = ChatSeqTracker::new();
    let mut event = user_message_event("s1", 1, "c1");
    // 未收到 Hello → 拒绝且不盖章。
    assert_eq!(
        tracker.stamp_event("p1", &mut event),
        EventStamp::RefusedNoCapability
    );
    assert_eq!(event.event_seq, 0);
    assert!(tracker.state("p1", "s1").is_none());

    // 声明能力后可以发送。
    tracker.record_hello("p1", caps_with_identity());
    assert!(tracker.has_chat_identity("p1"));
    assert!(!tracker.has_chat_identity("p2"));
    assert_eq!(tracker.stamp_event("p1", &mut event), EventStamp::Emitted);
    assert_eq!(event.event_seq, 1);
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.event_seq, 1);
    assert_eq!(state.turn_id, "1");
    Ok(())
}

#[test]
fn event_seq_turn_and_reset_transitions() -> TResult {
    let mut tracker = ChatSeqTracker::new();
    tracker.record_hello("p1", caps_with_identity());

    // 两条用户消息事件：event_seq 递增，turn_id 跟随消息 seq。
    let mut first = user_message_event("s1", 5, "c1");
    assert_eq!(tracker.stamp_event("p1", &mut first), EventStamp::Emitted);
    let mut second = user_message_event("s1", 9, "c1");
    assert_eq!(tracker.stamp_event("p1", &mut second), EventStamp::Emitted);
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.event_seq, 2);
    assert_eq!(state.turn_id, "9");
    assert_eq!(state.draft_rev, 0);

    // reset 清空 turn_id 与修订号。
    let mut draft = StreamingDraft::default();
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.revision, 1);
    let mut reset = SessionEvent {
        session_id: "s1".to_owned(),
        event_seq: 0,
        kind: Some(SessionEventKind::Reset(true)),
    };
    assert_eq!(tracker.stamp_event("p1", &mut reset), EventStamp::Emitted);
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.event_seq, 3);
    assert!(state.turn_id.is_empty());
    assert_eq!(state.draft_rev, 0);

    // 用户消息缺少 conversation_id：计数器照常递增但事件被拒。
    let mut unstamped = SessionEvent {
        session_id: "s1".to_owned(),
        event_seq: 0,
        kind: Some(SessionEventKind::Message(Message {
            seq: 12,
            role: Role::User,
            ..Default::default()
        })),
    };
    assert_eq!(
        tracker.stamp_event("p1", &mut unstamped),
        EventStamp::RefusedUnstampedMessage
    );
    assert_eq!(unstamped.event_seq, 4);
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.turn_id, "12");
    // 非用户消息不改变回合。
    let mut assistant = SessionEvent {
        session_id: "s1".to_owned(),
        event_seq: 0,
        kind: Some(SessionEventKind::Message(Message {
            seq: 13,
            role: Role::Assistant,
            conversation_id: "c1".to_owned(),
            ..Default::default()
        })),
    };
    assert_eq!(
        tracker.stamp_event("p1", &mut assistant),
        EventStamp::Emitted
    );
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.event_seq, 5);
    assert_eq!(state.turn_id, "12");
    Ok(())
}

#[test]
fn drafts_are_stamped_monotonically() -> TResult {
    let mut tracker = ChatSeqTracker::new();
    tracker.record_hello("p1", caps_with_identity());

    // 回合未开（无事件）：用 event_seq+1 占位。
    let mut draft = StreamingDraft::default();
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.turn_id, "1");
    assert_eq!(draft.revision, 1);

    let mut draft = StreamingDraft::default();
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.turn_id, "1");
    assert_eq!(draft.revision, 2);

    // 用户消息开启新回合后，修订号重新从 1 开始。
    let mut user = user_message_event("s1", 4, "c1");
    assert_eq!(tracker.stamp_event("p1", &mut user), EventStamp::Emitted);
    let mut draft = StreamingDraft::default();
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.turn_id, "4");
    assert_eq!(draft.revision, 1);

    for seq in [2, 4] {
        let mut replay = user_message_event("s1", seq, "c1");
        assert_eq!(tracker.stamp_event("p1", &mut replay), EventStamp::Emitted);
    }
    // advance_turn_seq 只在更大时生效，seq=0 忽略。
    tracker.advance_turn_seq("p1", "s1", 4);
    tracker.advance_turn_seq("p1", "s1", 0);
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.draft_rev, 1, "相同 seq 不应重置修订号");
    tracker.advance_turn_seq("p1", "s1", 7);
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.turn_id, "7");
    assert_eq!(state.draft_rev, 0);
    Ok(())
}

#[test]
fn peers_are_isolated() -> TResult {
    let mut tracker = ChatSeqTracker::new();
    tracker.record_hello("p1", caps_with_identity());
    tracker.record_hello("p2", caps_with_identity());
    let mut event = user_message_event("s1", 1, "c1");
    assert_eq!(tracker.stamp_event("p1", &mut event), EventStamp::Emitted);
    assert_eq!(event.event_seq, 1);
    let mut event = user_message_event("s1", 1, "c1");
    assert_eq!(tracker.stamp_event("p2", &mut event), EventStamp::Emitted);
    assert_eq!(event.event_seq, 1, "不同对端独立计数");
    // 对端声明能力为 false 同样拒绝。
    let mut caps = BTreeMap::new();
    caps.insert(CHAT_IDENTITY_CAP.to_owned(), false);
    tracker.record_hello("p3", caps);
    let mut event = user_message_event("s1", 1, "c1");
    assert_eq!(
        tracker.stamp_event("p3", &mut event),
        EventStamp::RefusedNoCapability
    );
    Ok(())
}

#[test]
fn real_user_replaces_larger_provisional_turn() -> TResult {
    let mut tracker = ChatSeqTracker::new();
    tracker.record_hello("p1", caps_with_identity());
    for _ in 0..3 {
        let mut event = SessionEvent {
            session_id: "s1".into(),
            kind: Some(SessionEventKind::Reset(true)),
            ..Default::default()
        };
        assert_eq!(tracker.stamp_event("p1", &mut event), EventStamp::Emitted);
    }
    let mut draft = StreamingDraft::default();
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.turn_id, "4");
    let mut user = user_message_event("s1", 1, "c1");
    assert_eq!(tracker.stamp_event("p1", &mut user), EventStamp::Emitted);
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.turn_id, "1");
    assert_eq!(draft.revision, 1);
    Ok(())
}

#[test]
fn bind_conversation_clears_turn_but_keeps_event_seq() -> TResult {
    let mut tracker = ChatSeqTracker::new();
    tracker.record_hello("p1", caps_with_identity());
    tracker.bind_conversation("p1", "s1", "conv-a".to_owned());
    let mut event = user_message_event("s1", 7, "conv-a");
    assert_eq!(tracker.stamp_event("p1", &mut event), EventStamp::Emitted);
    assert_eq!(event.event_seq, 1);
    let mut draft = StreamingDraft {
        active: true,
        ..Default::default()
    };
    tracker.stamp_draft("p1", "s1", &mut draft);
    assert_eq!(draft.turn_id, "7");
    let revision = draft.revision;

    // 同一对话重复绑定不清空轮次。
    tracker.bind_conversation("p1", "s1", "conv-a".to_owned());
    let state = tracker.state("p1", "s1").ok_or("应有状态")?;
    assert_eq!(state.turn_id, "7");
    assert_eq!(state.draft_rev, revision);

    // 换对话：轮次清空（下一个草稿用新临时轮次，修订从 1 开始），event_seq 继续。
    tracker.bind_conversation("p1", "s1", "conv-b".to_owned());
    let mut draft_b = StreamingDraft {
        active: true,
        ..Default::default()
    };
    tracker.stamp_draft("p1", "s1", &mut draft_b);
    assert_eq!(draft_b.revision, 1);
    assert_eq!(draft_b.turn_id, "2", "临时轮次取 event_seq + 1");
    let mut event_b = SessionEvent {
        session_id: "s1".to_owned(),
        kind: Some(SessionEventKind::Reset(true)),
        ..Default::default()
    };
    assert_eq!(tracker.stamp_event("p1", &mut event_b), EventStamp::Emitted);
    assert_eq!(event_b.event_seq, 2, "换对话不重置连接事件号");
    Ok(())
}
