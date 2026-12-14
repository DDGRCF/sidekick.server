//! Grok Build 解析：目录布局、summary.json 摘要、reasoning 合并与安全会话 id。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::frames::{Part, Role};
use sidekick_core::history::grok::{GrokParser, parse_grok_chat_history};
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::{HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-grok-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_session(
    root: &Path,
    cwd_dir: &str,
    session_id: &str,
    summary: Option<&str>,
    chat_lines: &[&str],
) -> TResult {
    let dir = root.join(cwd_dir).join(session_id);
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("chat_history.jsonl"),
        format!("{}\n", chat_lines.join("\n")),
    )?;
    if let Some(summary) = summary {
        fs::write(dir.join("summary.json"), summary)?;
    }
    Ok(())
}

#[test]
fn grok_list_uses_summary_and_falls_back_to_chat() -> TResult {
    let root = temp_dir("list")?;
    // cwd 目录是 URL 编码的绝对路径。
    write_session(
        &root,
        "%2Fhome%2Fr%2FScripts%2Fdemo",
        "sess-1",
        Some(
            r####"{"info":{"id":"sess-1","cwd":"/home/r/Scripts/demo"},"generated_title":"## Fix **login**","session_summary":"Login fixed","created_at":"2026-11-23T12:00:00Z","last_active_at":"2026-11-23T12:05:00Z","num_chat_messages":3}"####,
        ),
        &[
            r#"{"type":"user","content":"<user_query>Fix the login bug</user_query>","timestamp":"2026-11-23T12:00:01Z"}"#,
            r#"{"type":"assistant","model_id":"grok-4","content":"Working on it","timestamp":"2026-11-23T12:00:02Z"}"#,
        ],
    )?;
    // 没有 summary.json 的会话：标题/预览/条数全部回落到聊天记录。
    write_session(
        &root,
        "%2Ftmp%2Fother",
        "sess-2",
        None,
        &[
            r#"{"type":"user","content":"Only chat history","timestamp":"2026-11-24T09:00:00Z"}"#,
            r#"{"type":"assistant","content":"fallback preview","timestamp":"2026-11-24T09:00:01Z"}"#,
        ],
    )?;

    let parser = GrokParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 2, "entries={entries:?}");
    assert_eq!(entries[0].tool, "grok");
    // sess-2 更新，排在前。
    assert_eq!(
        entries[0].conversation.as_ref().map(|c| c.id.as_str()),
        Some("sess-2")
    );
    assert_eq!(entries[0].cwd, "/tmp/other", "cwd 由 URL 解码目录名得到");
    assert_eq!(entries[0].title, "Only chat history");
    assert_eq!(entries[0].preview, "fallback preview");
    assert_eq!(entries[0].message_count, 2);

    assert_eq!(
        entries[1].conversation.as_ref().map(|c| c.id.as_str()),
        Some("sess-1")
    );
    assert_eq!(entries[1].title, "Fix login", "markdown 标记被清洗");
    assert_eq!(entries[1].preview, "Login fixed");
    assert_eq!(entries[1].created_unix_ms, 1_795_435_200_000);
    assert_eq!(entries[1].updated_unix_ms, 1_795_435_500_000);
    assert_eq!(entries[1].message_count, 3, "summary 里的条数优先");
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn grok_messages_merge_reasoning_and_pair_tools() -> TResult {
    let root = temp_dir("chat")?;
    let lines = [
        r#"{"type":"system","content":"system prompt","timestamp":"2026-11-23T12:00:00Z"}"#,
        r#"{"type":"reasoning","summary":[{"text":"thinking ahead"}],"timestamp":"2026-11-23T12:00:01Z"}"#,
        r#"{"type":"user","content":"<user_query>Run the tests</user_query>","timestamp":"2026-11-23T12:00:02Z"}"#,
        r#"{"type":"assistant","model_id":"grok-4","content":"Running","tool_calls":[{"id":"c1","name":"shell","arguments":{"cmd":"cargo test"}}],"timestamp":"2026-11-23T12:00:03Z"}"#,
        r#"{"type":"tool_result","tool_call_id":"c1","content":"all green","is_error":false,"timestamp":"2026-11-23T12:00:04Z"}"#,
        r#"{"type":"reasoning","summary":[{"text":"orphan tail"}],"timestamp":"2026-11-23T12:00:05Z"}"#,
    ];
    write_session(&root, "%2Ftmp%2Fws", "sess-1", None, &lines)?;

    let parser = GrokParser;
    let cache = SummaryCache::new();
    let handle = parser.find(&root, "sess-1", &cache)?;
    assert_eq!(handle.cwd, "/tmp/ws");
    let (messages, more) = parser.messages(&handle, 0, 0, 20, &TranscriptCache::new())?;
    assert!(!more);
    // reasoning 在 user 之前：先落成独立的思考消息，再是 user。
    // 注意：Messages 走增量状态机，与基线一致不会 flush 文件末尾的孤立 reasoning，
    // 因此这里是 4 条；冷解析（摘要回落）才会 flush 成第 5 条。
    assert_eq!(messages.len(), 4, "msgs={messages:?}");
    // reasoning 在 user 之前到达，会被挂到 user 之前的独立思考消息上。
    match &messages[0].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "thinking ahead"),
        other => return Err(format!("期望思考部件: {other:?}").into()),
    }
    assert_eq!(messages[1].role, Role::User);
    match &messages[1].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "Run the tests"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }
    assert_eq!(messages[2].role, Role::Assistant);
    match &messages[2].parts[1] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "c1");
            assert_eq!(call.name, "shell");
            assert_eq!(call.input_json, r#"{"cmd":"cargo test"}"#);
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    assert_eq!(messages[3].role, Role::Tool);
    match &messages[3].parts[0] {
        Part::ToolResult(result) => assert_eq!(result.output, "all green"),
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    // 冷解析路径（摘要回落用）会在 EOF flush 孤立 reasoning。
    let chat_path = root
        .join("%2Ftmp%2Fws")
        .join("sess-1")
        .join("chat_history.jsonl");
    let cold = parse_grok_chat_history(&chat_path, 0)?;
    assert_eq!(cold.len(), 5, "cold={cold:?}");
    match &cold[4].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "orphan tail"),
        other => return Err(format!("期望孤立思考: {other:?}").into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn grok_skips_synthetic_and_metadata_only_user_rows() -> TResult {
    let root = temp_dir("skip")?;
    let path = root.join("chat_history.jsonl");
    let lines = [
        r#"{"type":"user","content":"injected","synthetic_reason":"subagent","timestamp":"2026-11-23T12:00:00Z"}"#,
        r#"{"type":"user","content":"<user_info>meta only</user_info>","timestamp":"2026-11-23T12:00:01Z"}"#,
        r#"{"type":"user","content":"Real ask","timestamp":"2026-11-23T12:00:02Z"}"#,
    ];
    fs::write(&path, format!("{}\n", lines.join("\n")))?;
    let messages = parse_grok_chat_history(&path, 0)?;
    assert_eq!(messages.len(), 1, "msgs={messages:?}");
    assert_eq!(messages[0].role, Role::User);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn grok_rejects_unsafe_session_ids_and_honors_env() -> TResult {
    let root = temp_dir("safe")?;
    write_session(
        &root,
        "%2Ftmp%2Fws",
        "sess-1",
        None,
        &[r#"{"type":"user","content":"hi","timestamp":"2026-11-23T12:00:00Z"}"#],
    )?;
    let parser = GrokParser;
    let cache = SummaryCache::new();
    for bad in ["..", ".", "a/b", "a b"] {
        match parser.find(&root, bad, &cache) {
            Err(HistoryError::NotFound) => {}
            Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
            Ok(_) => return Err(format!("{} 必须被拒绝", bad).into()),
        }
    }
    match parser.find(&root, "missing", &cache) {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("期望 NotFound, 实际成功".into()),
    }

    let mut cfg = ToolCfg {
        home: "/home/r".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/home/r/.grok/sessions")]
    );
    cfg.env
        .insert("GROK_HOME".to_owned(), "/custom/grok".to_owned());
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/custom/grok/sessions")]
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
