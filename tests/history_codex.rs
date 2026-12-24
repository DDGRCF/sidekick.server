//! Codex rollout 解析：harness 过滤、大文件头/尾摘要、列表/定位/分页与工具状态配对。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::history::codex::{CodexParser, parse_codex_file};
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::tool_status::reconcile_tool_call_statuses;
use sidekick_core::history::{Handle, HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;
type TDir = Result<PathBuf, Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> TDir {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-hist-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write(path: &Path, text: &str) -> TResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text)?;
    Ok(())
}

/// 基线 `TestCleanUserPromptAndCodexSystemFilter` 的等价断言。
#[test]
fn codex_filters_harness_envelopes_and_keeps_dialogue() -> TResult {
    let root = temp_dir("clean")?;
    let lines = [
        r#"{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"clean-1","cwd":"/home/r/Scripts/demo"}}"#,
        r#"{"timestamp":"2026-11-26T10:00:01Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"You are Codex..."}]}}"#,
        r#"{"timestamp":"2026-11-26T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context><cwd>/home/r</cwd></environment_context>"}]}}"#,
        r#"{"timestamp":"2026-11-26T10:00:03Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Real user question"}]}}"#,
        r#"{"timestamp":"2026-11-26T10:00:04Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Clean answer."}]}}"#,
    ];
    write(
        &root.join("rollout-20261126-clean-1.jsonl"),
        &format!("{}\n", lines.join("\n")),
    )?;

    let parser = CodexParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 1, "entries={entries:?}");
    assert_eq!(entries[0].title, "Real user question");
    assert_eq!(entries[0].tool, "codex");
    assert_eq!(
        entries[0].conversation.as_ref().map(|c| c.id.as_str()),
        Some("clean-1")
    );

    let handle = parser.find(&root, "clean-1", &cache)?;
    assert_eq!(handle.cwd, "/home/r/Scripts/demo");
    let (messages, more) = parser.messages(&handle, 0, 0, 50, &TranscriptCache::new())?;
    assert!(!more);
    assert_eq!(messages.len(), 2, "只保留 user+assistant: {messages:?}");
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[0].seq, 1);
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].seq, 2);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

/// 基线 `TestFastCodexLargeFileSummaryAndFind` 的等价断言。
#[test]
fn codex_large_file_uses_head_tail_summary() -> TResult {
    let root = temp_dir("large")?;
    let mut text = String::new();
    text.push_str(r#"{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"large-999","cwd":"/home/r/Scripts/demo"}}"#);
    text.push('\n');
    text.push_str(r#"{"timestamp":"2026-11-26T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Big rollout title"}]}}"#);
    text.push('\n');
    let pad = "x".repeat(4096);
    for _ in 0..80 {
        text.push_str(&format!(
            r#"{{"timestamp":"2026-11-26T10:00:02Z","type":"response_item","payload":{{"type":"custom_tool_call_output","call_id":"c1","output":"{pad}"}}}}"#
        ));
        text.push('\n');
    }
    text.push_str(r#"{"timestamp":"2026-11-26T10:05:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Final tail preview"}]}}"#);
    text.push('\n');
    let answer = serde_json::json!({"sidekick_answer_v1":"codex-async-call_123","questions":[{"id":"q1","question":"Continue?"}],"answers":{"q1":{"answers":["Yes"]}}});
    let tail = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":answer.to_string()}});
    text.push_str(&tail.to_string());
    text.push('\n');
    let path = root.join("rollout-large-999.jsonl");
    write(&path, &text)?;

    let parser = CodexParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 1, "entries={entries:?}");
    assert_eq!(entries[0].title, "Big rollout title");
    assert_eq!(entries[0].preview, "Final tail preview");
    assert!(
        entries[0].updated_unix_ms >= entries[0].created_unix_ms,
        "updated 不能早于 created"
    );
    let handle = parser.find(&root, "large-999", &cache)?;
    assert_eq!(handle.path, path);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn codex_messages_pair_tool_results_and_truncate_output() -> TResult {
    let root = temp_dir("tools")?;
    let big = "y".repeat(70 * 1024);
    let lines = [
        r#"{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"conv-tools","cwd":"/tmp/ws"}}"#.to_owned(),
        r#"{"timestamp":"2026-11-26T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5-codex"}}"#.to_owned(),
        r#"{"timestamp":"2026-11-26T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"run tests"}]}}"#.to_owned(),
        r#"{"timestamp":"2026-11-26T10:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","id":"c1","call_id":"call-1","name":"shell","input":{"cmd":"cargo test"}}}"#.to_owned(),
        format!(
            r#"{{"timestamp":"2026-11-26T10:00:04Z","type":"response_item","payload":{{"type":"custom_tool_call_output","call_id":"call-1","output":"{big}"}}}}"#
        ),
        r#"{"timestamp":"2026-11-26T10:00:05Z","type":"notification","payload":{"type":"usage"}}"#.to_owned(),
        r#"{"timestamp":"2026-11-26T10:00:06Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"thinking hard"}]}}"#.to_owned(),
        r#"{"timestamp":"2026-11-26T10:00:07Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"all green"}]}}"#.to_owned(),
    ];
    let path = root.join("rollout-conv-tools.jsonl");
    write(&path, &format!("{}\n", lines.join("\n")))?;

    let parsed = parse_codex_file(&path)?;
    assert_eq!(parsed.id, "conv-tools");
    assert_eq!(parsed.msgs.len(), 5, "通知事件不占序号: {:?}", parsed.msgs);
    // 序号必须连续（notification 不消耗序号）。
    for (index, message) in parsed.msgs.iter().enumerate() {
        assert_eq!(message.seq, index as u64 + 1);
    }
    assert_eq!(parsed.msgs[0].model, "gpt-5-codex", "turn_context 生效");
    // 工具调用先 RUNNING，收到结果后 COMPLETED。
    match &parsed.msgs[1].parts[0] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "call-1");
            assert_eq!(call.name, "shell");
            assert_eq!(call.status, ToolCallStatus::Completed);
            assert_eq!(call.input_json, r#"{"cmd":"cargo test"}"#);
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    match &parsed.msgs[2].parts[0] {
        Part::ToolResult(result) => {
            assert!(result.truncated, "70 KiB 输出必须截断");
            assert_eq!(result.output.len(), 64 * 1024);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    match &parsed.msgs[3].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "thinking hard"),
        other => return Err(format!("期望思考部件: {other:?}").into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn codex_find_reports_not_found() -> TResult {
    let root = temp_dir("missing")?;
    write(
        &root.join("rollout-x.jsonl"),
        r#"{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"other","cwd":"/tmp"}}"#,
    )?;
    let parser = CodexParser;
    let cache = SummaryCache::new();
    match parser.find(&root, "nope", &cache) {
        Err(HistoryError::NotFound) => {}
        other => return Err(format!("期望 NotFound: {other:?}").into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn reconcile_closes_dangling_calls_and_fails_on_error_results() -> TResult {
    let mut messages = vec![
        sidekick_core::frames::Message {
            seq: 1,
            role: Role::Assistant,
            parts: vec![Part::ToolCall(sidekick_core::frames::ToolCallPart {
                call_id: "c1".to_owned(),
                name: "shell".to_owned(),
                input_json: "{}".to_owned(),
                status: ToolCallStatus::Pending,
            })],
            ..Default::default()
        },
        sidekick_core::frames::Message {
            seq: 2,
            role: Role::Tool,
            parts: vec![Part::ToolResult(sidekick_core::frames::ToolResultPart {
                call_id: "c1".to_owned(),
                output: "boom".to_owned(),
                is_error: true,
                truncated: false,
            })],
            ..Default::default()
        },
        // 无结果的调用在对话继续时收尾为 COMPLETED。
        sidekick_core::frames::Message {
            seq: 3,
            role: Role::Assistant,
            parts: vec![Part::ToolCall(sidekick_core::frames::ToolCallPart {
                call_id: "c2".to_owned(),
                name: "grep".to_owned(),
                input_json: "{}".to_owned(),
                status: ToolCallStatus::Pending,
            })],
            ..Default::default()
        },
        sidekick_core::frames::Message {
            seq: 4,
            role: Role::Assistant,
            parts: vec![Part::Text(sidekick_core::frames::TextPart {
                text: "done".to_owned(),
            })],
            ..Default::default()
        },
    ];
    reconcile_tool_call_statuses(&mut messages);
    match &messages[0].parts[0] {
        Part::ToolCall(call) => assert_eq!(call.status, ToolCallStatus::Failed),
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    match &messages[2].parts[0] {
        Part::ToolCall(call) => assert_eq!(call.status, ToolCallStatus::Completed),
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn codex_messages_respect_pagination_window() -> TResult {
    let root = temp_dir("page")?;
    let mut lines = vec![
        r#"{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"conv-page","cwd":"/tmp/ws"}}"#.to_owned(),
    ];
    for index in 1..=30 {
        lines.push(format!(
            r#"{{"timestamp":"2026-11-26T10:00:0{}Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"msg {index}"}}]}}}}"#,
            index % 10
        ));
    }
    let path = root.join("rollout-conv-page.jsonl");
    write(&path, &format!("{}\n", lines.join("\n")))?;

    let parser = CodexParser;
    let handle = Handle {
        provider: "codex".to_owned(),
        conversation_id: "conv-page".to_owned(),
        path: path.clone(),
        cwd: "/tmp/ws".to_owned(),
        resumable: true,
    };
    let (tail, more) = parser.messages(&handle, 0, 0, 10, &TranscriptCache::new())?;
    assert_eq!(tail.len(), 10);
    assert!(more);
    assert_eq!(tail.first().map(|m| m.seq), Some(21));
    assert_eq!(tail.last().map(|m| m.seq), Some(30));

    let (back, more) = parser.messages(&handle, 0, 21, 10, &TranscriptCache::new())?;
    assert_eq!(back.first().map(|m| m.seq), Some(11));
    assert_eq!(back.last().map(|m| m.seq), Some(20));
    assert!(more);

    let (forward, more) = parser.messages(&handle, 25, 0, 10, &TranscriptCache::new())?;
    assert_eq!(forward.len(), 5);
    assert!(!more);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn tool_cfg_root_and_home_drive_codex_roots() {
    let mut cfg = ToolCfg::with_root("/explicit");
    assert_eq!(CodexParser.roots(&cfg), vec![PathBuf::from("/explicit")]);
    cfg = ToolCfg::default();
    cfg.home = "/home/r".to_owned();
    assert_eq!(
        CodexParser.roots(&cfg),
        vec![PathBuf::from("/home/r/.codex/sessions")]
    );
    cfg.env
        .insert("CODEX_HOME".to_owned(), "~/codex".to_owned());
    assert_eq!(
        CodexParser.roots(&cfg),
        vec![PathBuf::from("/home/r/codex/sessions")]
    );
}

/// 与基线固定样本逐字段对照（`internal/history/testdata/codex/...`）。
#[test]
fn codex_baseline_fixture_parses_to_normalized_messages() -> TResult {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/history/codex/rollout-20261123-codex-conv-1.jsonl");
    let parsed = parse_codex_file(&path)?;
    assert_eq!(parsed.id, "codex-conv-1");
    assert_eq!(parsed.cwd, "/home/r/Scripts/demo");
    assert_eq!(parsed.created_ms, 1_795_428_000_000);
    assert_eq!(parsed.updated_ms, 1_795_428_007_000);
    assert_eq!(parsed.title, "Explain main.go please");
    assert_eq!(
        parsed.msgs.len(),
        5,
        "event_msg 不产生消息: {:?}",
        parsed.msgs
    );
    for (index, message) in parsed.msgs.iter().enumerate() {
        assert_eq!(message.seq, index as u64 + 1);
        assert_eq!(message.model, "gpt-5.3-codex");
    }
    assert_eq!(parsed.msgs[0].role, Role::User);
    match &parsed.msgs[1].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "Reading main.go first"),
        other => return Err(format!("期望思考部件: {other:?}").into()),
    }
    match &parsed.msgs[2].parts[0] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "call_1");
            assert_eq!(call.name, "read_file");
            assert_eq!(call.input_json, r#"{"path":"main.go"}"#);
            assert_eq!(call.status, ToolCallStatus::Completed);
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    match &parsed.msgs[3].parts[0] {
        Part::ToolResult(result) => {
            assert_eq!(result.call_id, "call_1");
            assert_eq!(result.output, "package main");
            assert!(!result.truncated);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    assert_eq!(parsed.msgs[4].role, Role::Assistant);
    assert_eq!(
        sidekick_core::history::last_preview(&parsed.msgs),
        "It prints hello."
    );
    Ok(())
}

#[test]
fn media_part_accepts_base64_data_uri_only_for_images() -> TResult {
    // 1x1 透明 PNG。
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8AAAwAB/AH3n0gAAAAASUVORK5CYII=";
    let uri = format!("data:image/png;base64,{png}");

    let Some(part) = sidekick_core::history::media::build_data_media_part(&uri, "", "") else {
        return Err("应生成媒体部件".into());
    };
    match part {
        Part::Media(media) => {
            assert_eq!(media.mime_type, "image/png");
            assert_eq!(media.filename, "image.png");
            assert_eq!(media.media_id.len(), 24, "12 字节十六进制");
            assert_eq!(media.sha256_plain.len(), 32);
            assert!(!media.thumbnail.is_empty());
        }
        other => return Err(format!("期望媒体部件: {other:?}").into()),
    }
    // 非图片 mime 与非 base64 data URI 一律拒绝。
    assert!(
        sidekick_core::history::media::build_data_media_part("data:text/plain;base64,aGk=", "", "")
            .is_none()
    );
    assert!(
        sidekick_core::history::media::build_data_media_part("data:image/png,rawtext", "", "")
            .is_none()
    );
    assert!(sidekick_core::history::media::build_data_media_part("", "", "").is_none());
    // 非法 base64 拒绝。
    assert!(
        sidekick_core::history::media::build_data_media_part("data:image/png;base64,!!!", "", "")
            .is_none()
    );
    Ok(())
}

#[test]
fn async_answer_replay_handles_function_receipt_and_missing_call() -> TResult {
    use serde_json::json;
    use sidekick_core::history::codex::CodexState;
    let answer = json!({"sidekick_answer_v1":"codex-async-call_123","questions":[{"id":"q1","question":"Continue?"}],"answers":{"q1":{"answers":["Yes"]}}});
    let user = |v: &serde_json::Value| json!({"type":"message","role":"user","content":[{"type":"input_text","text":v.to_string()}]});
    let line = |payload| json!({"type":"response_item","payload":payload}).to_string();
    let mut state = CodexState::default();
    for payload in [
        json!({"type":"function_call","name":"request_user_input_async","call_id":"call_123","arguments":json!({"questions":[{"title":"Continue?","options":["Yes","No"]}]}).to_string()}),
        json!({"type":"function_call_output","call_id":"call_123","output":"{\"accepted\":true}"}),
        json!({"type":"message","role":"assistant","content":"Still working"}),
        user(&answer),
        user(&answer),
    ] {
        state.consume(&line(payload))?;
    }
    let msgs = &state.parsed.msgs;
    assert_eq!(msgs.len(), 3, "接收确认和重复回放都不能变成独立答复");
    assert!(
        matches!(&msgs[0].parts[..],[Part::ToolCall(c)] if c.name=="request_user_input" && c.input_json.contains("No"))
    );
    assert!(
        matches!(&msgs[2].parts[..],[Part::ToolResult(r)] if r.call_id=="codex-async-call_123" && r.output.contains("Yes"))
    );
    assert_eq!(msgs[2].seq, 3);
    let mut partial = CodexState::default();
    partial.consume(&line(user(&answer)))?;
    assert!(
        matches!(&partial.parsed.msgs[0].parts[..],[Part::ToolCall(c),Part::ToolResult(r)] if c.call_id==r.call_id)
    );
    assert_eq!(partial.parsed.msgs[0].role, Role::Assistant);
    assert!(partial.parsed.title.is_empty());
    partial.consume(&line(user(&json!({"sidekick_answer_v1":"codex-async-call_other","answers":{"q1":{"answers":["yes"]}}}))))?;
    assert_eq!(partial.parsed.msgs[1].role, Role::User);
    Ok(())
}

#[test]
fn codex_delegation_is_read_only_but_fork_is_independent() -> TResult {
    let root = temp_dir("relations")?;
    write(
        &root.join("child.jsonl"),
        r#"{"type":"session_meta","payload":{"id":"child","cwd":"/tmp","source":{"subagent":{"thread_spawn":{"parent_thread_id":"root"}}},"forked_from_id":"other"}}"#,
    )?;
    write(
        &root.join("fork.jsonl"),
        r#"{"type":"session_meta","payload":{"id":"fork","cwd":"/tmp","forked_from_id":"root"}}"#,
    )?;
    let cache = SummaryCache::new();
    let entries = CodexParser.list(&root, &cache)?;
    assert_eq!(entries.len(), 2);
    for entry in entries {
        assert_eq!(entry.parent_id, "root");
        let conv = entry.conversation.ok_or("会话")?;
        assert_eq!(conv.resumable, conv.id == "fork");
        assert_eq!(
            CodexParser.find(&root, &conv.id, &cache)?.resumable,
            conv.resumable
        );
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn history_preserves_commentary_but_previews_answer() -> TResult {
    let root = temp_dir("native")?;
    let path = root.join("rollout-20261126-native.jsonl");
    let lines = [
        r#"{"type":"session_meta","payload":{"id":"native","cwd":"/repo"}}"#,
        r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"继续"}}"#,
        r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"检查登录"}}"#,
        r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":"登录正常"}}"#,
        r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":"检查中"}}"#,
    ];
    write(&path, &format!("{}\n", lines.join("\n")))?;
    let entries = CodexParser.list(&root, &SummaryCache::new())?;
    let entry = entries.first().ok_or("missing history")?;
    assert_eq!(entry.title, "检查登录");
    assert_eq!(entry.preview, "登录正常");
    assert_eq!(parse_codex_file(&path)?.msgs.len(), 4);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn codex_native_name_tracks_renames_without_rollout_changes() -> TResult {
    use futures_executor::block_on;
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
    let home = temp_dir("codex-names")?;
    let root = home.join("sessions");
    write(
        &root.join("rollout-thread.jsonl"),
        concat!(
            r#"{"type":"session_meta","payload":{"id":"thread","cwd":"/ws"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"original request"}]}}"#,
            "\n",
        ),
    )?;
    let cache = SummaryCache::new();
    let title = || -> Result<String, HistoryError> {
        Ok(CodexParser.list(&root, &cache)?[0].title.clone())
    };
    assert_eq!(title()?, "original request");
    write(
        &home.join("session_index.jsonl"),
        concat!(
            r#"{"id":"thread","thread_name":"earlier"}"#,
            "\n",
            r#"{"id":"other","thread_name":"unrelated"}"#,
            "\n",
            r#"{"id":"thread","thread_name":"renamed"}"#,
            "\n",
            "{"
        ),
    )?;
    assert_eq!(title()?, "renamed");
    let mut db = block_on(SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(home.join("state_5.sqlite"))
            .create_if_missing(true),
    ))?;
    for (sql, expected) in [
        (
            "CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT, name TEXT, title TEXT)",
            "renamed",
        ),
        (
            "INSERT INTO threads VALUES ('thread', '/other', 'wrong', 'other')",
            "renamed",
        ),
        (
            "UPDATE threads SET cwd='/ws', name='native title'",
            "native title",
        ),
        ("UPDATE threads SET name='new name'", "new name"),
    ] {
        block_on(sqlx::query(sql).execute(&mut db))?;
        assert_eq!(title()?, expected);
    }
    block_on(db.close())?;
    fs::remove_dir_all(home)?;
    Ok(())
}
