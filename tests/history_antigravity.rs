//! Antigravity：summaries.db 列表、子会话过滤、step 快照原位替换与工具配对。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[path = "support/sqlite.rs"]
mod sqlite;
use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::history::antigravity::{AntigravityParser, parse_antigravity_time};
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::{HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-agy-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_transcript(root: &Path, conv_id: &str, lines: &[&str]) -> TResult {
    let dir = root
        .join("brain")
        .join(conv_id)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("transcript.jsonl"),
        format!("{}\n", lines.join("\n")),
    )?;
    Ok(())
}

/// 按基线 `createTestAntigravityRoot` 建 summaries.db。
fn create_summaries_db(root: &Path) -> TResult {
    sqlite::apply(
        root.join("conversation_summaries.db"),
        r#"
        PRAGMA journal_mode=WAL;
        CREATE TABLE conversation_summaries (
            conversation_id text PRIMARY KEY,
            title text NOT NULL DEFAULT "",
            preview text NOT NULL DEFAULT "",
            step_count integer NOT NULL DEFAULT 0,
            last_modified_time datetime NOT NULL,
            workspace_uris text NOT NULL,
            parent_conversation_id text NOT NULL DEFAULT ""
        );
        INSERT INTO conversation_summaries VALUES
            ('agy-conv-1', 'Inspect agy chat parser', 'Done!', 4, '2026-11-25 15:10:23.759842038+00:00', '["file:///home/r/Scripts/demo"]', ''),
            ('agy-sub-1', 'Subagent helper', 'Done', 1, '2026-11-25 15:10:24.000000000+00:00', '["file:///home/r/Scripts/demo"]', 'agy-conv-1');
        "#,
    )?;
    Ok(())
}

fn main_transcript() -> Vec<&'static str> {
    vec![
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:00Z","content":"<USER_REQUEST>\nHello agy\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>"}"#,
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:05Z","model":"gemini-4-neon-high","thinking":"Check files","tool_calls":[{"name":"read_file","args":{"Path":"main.go"}}]}"#,
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T15:10:06Z","content":"package main"}"#,
        r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:10Z","model":"gemini-4-neon-high","content":"Done!"}"#,
    ]
}

#[test]
fn antigravity_list_find_and_messages() -> TResult {
    let root = temp_dir("main")?;
    create_summaries_db(&root)?;
    write_transcript(&root, "agy-conv-1", &main_transcript())?;
    write_transcript(
        &root,
        "agy-sub-1",
        &[
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:01Z","content":"<USER_REQUEST>\nSub task\n</USER_REQUEST>"}"#,
        ],
    )?;

    let parser = AntigravityParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 2);
    let child = entries
        .iter()
        .find(|e| e.parent_id == "agy-conv-1")
        .ok_or("缺少子会话")?;
    assert_eq!(
        child.relation,
        sidekick_core::frames::HistoryRelation::Subagent
    );
    assert!(!child.conversation.as_ref().ok_or("缺少编号")?.resumable);
    assert!(!parser.find(&root, "agy-sub-1", &cache)?.resumable);
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|e| e.parent_id.is_empty())
        .collect();
    assert_eq!(entries[0].tool, "antigravity");
    assert_eq!(
        entries[0].conversation.as_ref().map(|c| c.id.as_str()),
        Some("agy-conv-1")
    );
    assert_eq!(entries[0].title, "Inspect agy chat parser");
    assert_eq!(entries[0].cwd, "/home/r/Scripts/demo");
    assert_eq!(entries[0].preview, "Done!");
    assert_eq!(entries[0].message_count, 4, "step_count 优先");
    assert_eq!(entries[0].updated_unix_ms, 1_795_619_423_759);

    let handle = parser.find(&root, "agy-conv-1", &cache)?;
    assert_eq!(handle.cwd, "/home/r/Scripts/demo");
    let (messages, more) = parser.messages(&handle, 0, 0, 20, &TranscriptCache::new())?;
    assert!(!more);
    assert_eq!(messages.len(), 4, "msgs={messages:?}");
    assert_eq!(messages[0].role, Role::User);
    match &messages[0].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "Hello agy", "USER_REQUEST 正文优先"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }
    match &messages[1].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "Check files"),
        other => return Err(format!("期望思考: {other:?}").into()),
    }
    match &messages[1].parts[1] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "step-1-tc-0");
            assert_eq!(call.name, "read_file");
            assert_eq!(call.input_json, r#"{"Path":"main.go"}"#);
            assert_eq!(call.status, ToolCallStatus::Completed, "GENERIC 已配对");
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    match &messages[2].parts[0] {
        Part::ToolResult(result) => {
            assert_eq!(result.call_id, "step-1-tc-0");
            assert_eq!(result.output, "package main");
            assert!(!result.is_error);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    assert_eq!(messages[3].role, Role::Assistant);
    match &messages[3].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "Done!"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }

    match parser.find(&root, "..", &cache) {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("不安全会话 id 必须拒绝".into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn antigravity_step_snapshots_replace_in_place() -> TResult {
    let root = temp_dir("steps")?;
    write_transcript(
        &root,
        "agy-1",
        &[
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:00Z","content":"first ask"}"#,
            // 同一步骤先 RUNNING 后 DONE，只保留最后快照且不额外增序。
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","created_at":"2026-11-25T15:10:01Z","tool_calls":[{"name":"run","args":null}]}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:02Z","thinking":"late thinking","tool_calls":[{"name":"run","args":"ls"}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T15:10:03Z","content":"finished"}"#,
        ],
    )?;
    let parser = AntigravityParser;
    let cache = SummaryCache::new();
    // 没有 summaries.db 时走 brain 目录回落。
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].title, "first ask");
    let handle = parser.find(&root, "agy-1", &cache)?;
    let (messages, _) = parser.messages(&handle, 0, 0, 20, &TranscriptCache::new())?;
    assert_eq!(messages.len(), 3, "msgs={messages:?}");
    match &messages[1].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "late thinking"),
        other => return Err(format!("期望最后快照的思考: {other:?}").into()),
    }
    assert_eq!(messages[1].id, "step-1", "原位替换后 id 取自 step_index");
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn antigravity_timestamps_and_roots() -> TResult {
    // 空格分隔、带/不带时区、RFC3339 与非法值。
    assert_eq!(
        parse_antigravity_time("2026-11-25 15:10:23.759842038+00:00"),
        1_795_619_423_759
    );
    assert_eq!(
        parse_antigravity_time("2026-11-25 15:10:23"),
        1_795_619_423_000
    );
    assert_eq!(
        parse_antigravity_time("2026-11-25T15:10:23Z"),
        1_795_619_423_000
    );
    assert_eq!(parse_antigravity_time(""), 0);
    assert_eq!(parse_antigravity_time("not a time"), 0);

    let parser = AntigravityParser;
    let cfg = ToolCfg {
        home: "/home/r".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/home/r/.gemini/antigravity-cli")]
    );
    let mut cfg = cfg;
    cfg.env.insert(
        "ANTIGRAVITY_APPDATA_DIR".to_owned(),
        "/custom/agy".to_owned(),
    );
    assert_eq!(parser.roots(&cfg), vec![PathBuf::from("/custom/agy")]);
    Ok(())
}

#[test]
fn antigravity_error_results_and_unpaired_calls_close() -> TResult {
    let root = temp_dir("errors")?;
    write_transcript(
        &root,
        "agy-err",
        &[
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:00Z","content":"run it"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:01Z","tool_calls":[{"name":"shell","args":{"cmd":"false"}},{"name":"shell","args":{"cmd":"true"}}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"ERROR","created_at":"2026-11-25T15:10:02Z","content":"","error":{"message":"boom"}}"#,
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:03Z","content":"next step"}"#,
        ],
    )?;
    let parser = AntigravityParser;
    let handle = parser.find(&root, "agy-err", &SummaryCache::new())?;
    let (messages, _) = parser.messages(&handle, 0, 0, 20, &TranscriptCache::new())?;
    // user、两个调用的 assistant 步、错误结果、下一步 assistant。
    assert_eq!(messages.len(), 4, "msgs={messages:?}");
    match &messages[1].parts[0] {
        Part::ToolCall(call) => assert_eq!(call.status, ToolCallStatus::Failed),
        other => return Err(format!("期望首个调用: {other:?}").into()),
    }
    match &messages[1].parts[1] {
        Part::ToolCall(call) => {
            assert_eq!(
                call.status,
                ToolCallStatus::Completed,
                "未配对的调用在下一步收尾"
            )
        }
        other => return Err(format!("期望第二个调用: {other:?}").into()),
    }
    match &messages[2].parts[0] {
        Part::ToolResult(result) => {
            assert!(result.is_error);
            assert!(result.output.contains("boom"), "错误文本必须并入输出");
        }
        other => return Err(format!("期望错误结果: {other:?}").into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
