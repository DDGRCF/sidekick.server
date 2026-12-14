//! 适配器状态机：Pi 累积器、Codex lifecycle 与结构化批量翻译。
#![forbid(unsafe_code)]

use sidekick_core::agentstream::adapters::{
    CodexLifecycle, PiStreamAccumulator, events_for_message, join_ordered_blocks,
    parse_pi_sideband_line, resolve_pi_events_path, translate_watch_events, trim_thinking_tail,
};
use sidekick_core::frames::{Message, Part, Role, TextPart};
use sidekick_core::history::watch::WatchEvent;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn lines(raw: &[&str]) -> Vec<String> {
    raw.iter().map(|line| (*line).to_owned()).collect()
}

#[test]
fn resolves_sideband_paths() {
    assert_eq!(
        resolve_pi_events_path("/tmp/s.json", "", ""),
        "/tmp/s.events.jsonl"
    );
    assert_eq!(
        resolve_pi_events_path("/tmp/s.events.jsonl", "", ""),
        "/tmp/s.events.jsonl"
    );
    assert_eq!(
        resolve_pi_events_path("/tmp/s.log", "", ""),
        "/tmp/s.log.events.jsonl"
    );
    assert_eq!(
        resolve_pi_events_path("", "/state", "conv-1"),
        "/state/pi/conv-1.events.jsonl"
    );
    assert_eq!(resolve_pi_events_path("", "", "conv-1"), "");
}

#[test]
fn parses_sideband_lines() -> TResult {
    let Some(event) = parse_pi_sideband_line(
        r#"{"type":"text_delta","role":"assistant","model":"m1","contentIndex":2,"delta":"hi"}"#,
    ) else {
        return Err("应解析".into());
    };
    assert_eq!(event.kind, "text_delta");
    assert_eq!(event.role, "assistant");
    assert_eq!(event.model, "m1");
    assert_eq!(event.content_index, 2);
    assert_eq!(event.delta, "hi");
    assert!(parse_pi_sideband_line(r#"{"type":""}"#).is_none());
    assert!(parse_pi_sideband_line("not json").is_none());
    Ok(())
}

#[test]
fn block_join_and_thinking_trim() {
    let mut blocks = std::collections::BTreeMap::new();
    blocks.insert(2, "second".to_owned());
    blocks.insert(0, "first".to_owned());
    blocks.insert(1, "   ".to_owned());
    assert_eq!(join_ordered_blocks(&blocks), "first\n\nsecond");
    assert_eq!(join_ordered_blocks(&std::collections::BTreeMap::new()), "");
    assert_eq!(trim_thinking_tail("short", 10), "short");
    assert_eq!(trim_thinking_tail("abcdef", 3), "…def");
}

#[test]
fn pi_accumulator_streams_and_settles() -> TResult {
    let mut accumulator = PiStreamAccumulator::new();
    // 开始回合。
    let snapshots = accumulator.apply_lines(lines(&[r#"{"type":"agent_start"}"#]));
    assert_eq!(snapshots.len(), 1);
    assert!(snapshots[0].active);
    assert_eq!(snapshots[0].status, "思考中…");

    // 思考增量。
    let snapshots = accumulator.apply_lines(lines(&[
        r#"{"type":"thinking_delta","contentIndex":0,"delta":"想一想"}"#,
    ]));
    assert_eq!(snapshots[0].thinking, "想一想");

    // 正文增量（两个块，按下标拼接）。
    let snapshots = accumulator.apply_lines(lines(&[
        r#"{"type":"text_start","contentIndex":1}"#,
        r#"{"type":"text_delta","contentIndex":1,"delta":"第一段"}"#,
        r#"{"type":"text_start","contentIndex":0}"#,
        r#"{"type":"text_delta","contentIndex":0,"delta":"第二段"}"#,
    ]));
    let Some(last) = snapshots.last() else {
        return Err("应有快照".into());
    };
    assert!(last.active);
    assert_eq!(last.status, "正在生成回复…");
    assert_eq!(last.text, "第二段\n\n第一段");

    // 工具开始/结束。
    let snapshots = accumulator.apply_lines(lines(&[
        r#"{"type":"tool_execution_start","toolName":"read"}"#,
    ]));
    assert_eq!(
        snapshots.last().map(|snap| snap.status.clone()),
        Some("正在运行工具 read…".to_owned())
    );
    let snapshots = accumulator.apply_lines(lines(&[r#"{"type":"tool_execution_end"}"#]));
    assert_eq!(
        snapshots.last().map(|snap| snap.status.clone()),
        Some("思考中…".to_owned())
    );

    // 回合结束：边界强制冲刷并清空文案。
    let snapshots = accumulator.apply_lines(lines(&[r#"{"type":"agent_settled"}"#]));
    assert_eq!(snapshots.len(), 1);
    assert!(!snapshots[0].active);
    assert!(snapshots[0].text.is_empty());
    assert!(!accumulator.active());

    // 相同事件不重复广播。
    assert!(
        accumulator
            .apply_lines(lines(&[r#"{"type":"agent_settled"}"#]))
            .is_empty()
    );
    Ok(())
}

#[test]
fn pi_accumulator_handles_noise_and_assistant_message_end() {
    let mut accumulator = PiStreamAccumulator::new();
    // 无效行被忽略。
    assert!(
        accumulator
            .apply_lines(lines(&["", "not json", r#"{"type":"unknown"}"#]))
            .is_empty()
    );
    // 非助手 message_start 不重置。
    assert!(
        accumulator
            .apply_lines(lines(&[r#"{"type":"message_start","role":"user"}"#]))
            .is_empty()
    );
    // 助手 message_end 清空块但不改活跃状态。
    let _ = accumulator.apply_lines(lines(&[
        r#"{"type":"agent_start"}"#,
        r#"{"type":"text_start","contentIndex":0}"#,
        r#"{"type":"text_delta","contentIndex":0,"delta":"草稿"}"#,
    ]));
    let _ = accumulator.apply_lines(lines(&[r#"{"type":"message_end","role":"assistant"}"#]));
    let snapshot = accumulator.snapshot();
    assert!(snapshot.text.is_empty(), "助手结束后应清空正文块");
    assert!(snapshot.active, "但回合仍在进行");
    // `content` 型结束事件覆盖增量结果。
    let _ = accumulator.apply_lines(lines(&[
        r#"{"type":"text_end","contentIndex":0,"content":"完整"}"#,
    ]));
    assert_eq!(accumulator.snapshot().text, "完整");
}

#[test]
fn codex_lifecycle_sequences() -> TResult {
    let mut lifecycle = CodexLifecycle::new("codex");
    // 模型来自 turn_context。
    assert!(
        lifecycle
            .apply_line(r#"{"type":"turn_context","payload":{"model":"gpt-6"}}"#)
            .is_none()
    );
    assert_eq!(lifecycle.model(), "gpt-6");
    // 回合开始。
    let draft = lifecycle
        .apply_line(r#"{"type":"event_msg","payload":{"type":"task_started"}}"#)
        .ok_or("应有草稿")?;
    assert!(draft.active);
    assert_eq!(draft.status, "思考中…");
    assert_eq!(draft.model, "gpt-6");
    // 推理累积。
    let draft = lifecycle
        .apply_line(r#"{"type":"event_msg","payload":{"type":"agent_reasoning","text":"第一步"}}"#)
        .ok_or("应有草稿")?;
    assert_eq!(draft.thinking, "第一步");
    let draft = lifecycle
        .apply_line(
            r#"{"type":"event_msg","payload":{"type":"agent_reasoning","message":"第二步"}}"#,
        )
        .ok_or("应有草稿")?;
    assert_eq!(draft.thinking, "第一步\n第二步");
    // 执行命令。
    let draft = lifecycle
        .apply_line(r#"{"type":"event_msg","payload":{"type":"exec_command_begin"}}"#)
        .ok_or("应有草稿")?;
    assert_eq!(draft.status, "正在运行命令…");
    // 助手消息正文。
    let draft = lifecycle
        .apply_line(r#"{"type":"event_msg","payload":{"type":"agent_message","message":"好了"}}"#)
        .ok_or("应有草稿")?;
    assert_eq!(draft.status, "正在生成回复…");
    assert_eq!(draft.text, "好了");
    // 结束。
    let draft = lifecycle
        .apply_line(r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#)
        .ok_or("应有草稿")?;
    assert!(!draft.active);
    assert!(draft.thinking.is_empty());
    // 无关记录与坏 JSON。
    assert!(lifecycle.apply_line(r#"{"type":"other"}"#).is_none());
    assert!(lifecycle.apply_line("nope").is_none());
    assert!(
        lifecycle
            .apply_line(r#"{"type":"event_msg","payload":{"type":"agent_message","message":"  "}}"#)
            .is_none()
    );
    Ok(())
}

fn message(role: Role, text: &str) -> Message {
    Message {
        role,
        model: "m1".to_owned(),
        parts: vec![Part::Text(TextPart {
            text: text.to_owned(),
        })],
        ..Default::default()
    }
}

#[test]
fn structured_translation_emits_message_and_draft() -> TResult {
    let events = translate_watch_events(
        &[
            WatchEvent::Message(Box::new(message(Role::User, "帮我改"))),
            WatchEvent::Reset,
            WatchEvent::Error("boom".to_owned()),
        ],
        "fallback",
    );
    // 用户消息 → 消息 + 活跃草稿；随后 reset 与 error。
    assert_eq!(events.len(), 4);
    assert!(events[0].message.is_some());
    let draft = events[1].draft.clone().ok_or("应有草稿")?;
    assert!(draft.active);
    assert_eq!(draft.model, "m1");
    assert!(events[2].reset);
    assert_eq!(events[3].error.as_deref(), Some("boom"));

    // 默认模型回填。
    let mut no_model = message(Role::Assistant, "完成");
    no_model.model.clear();
    let events = translate_watch_events(&[WatchEvent::Message(Box::new(no_model))], "fallback");
    assert_eq!(
        events[1].draft.as_ref().map(|draft| draft.model.clone()),
        Some("fallback".to_owned())
    );

    // 便捷入口与批量翻译等价。
    let direct = events_for_message(&message(Role::User, "hi"), "fallback");
    assert_eq!(direct.len(), 2);
    assert!(direct[0].message.is_some());
    Ok(())
}
