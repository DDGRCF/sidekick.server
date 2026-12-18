//! Devin SQLite：只读打开、隐藏会话过滤、主链递归回溯与工具配对。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[path = "support/sqlite.rs"]
mod sqlite;
use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::history::devin::DevinParser;
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::{HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-devin-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// 按基线 `createTestDevinDB` 建一个可写测试库（只用于测试夹具）。
fn create_db(path: &Path) -> TResult {
    sqlite::apply(
        path,
        r#"
        PRAGMA journal_mode=WAL;
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            working_directory TEXT NOT NULL,
            backend_type TEXT NOT NULL,
            model TEXT NOT NULL,
            agent_mode TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            last_activity_at INTEGER NOT NULL,
            title TEXT,
            main_chain_id INTEGER,
            hidden INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE message_nodes (
            row_id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            node_id INTEGER NOT NULL,
            parent_node_id INTEGER,
            chat_message TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        INSERT INTO sessions VALUES ('devin-conv-1', '/home/r/Scripts/demo', 'local', 'claude-opus', 'build', 1793440100, 1793440200, 'Devin demo', 4, 0);
        INSERT INTO sessions VALUES ('devin-hidden', '/home/r/Scripts/demo', 'local', 'claude-opus', 'build', 1793440100, 1793440200, 'Hidden', 1, 1);
        INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES
            ('devin-conv-1', 1, NULL, '{"message_id":"dm1","role":"user","content":"Hello Devin"}', 1793440101),
            ('devin-conv-1', 99, 1, '{"message_id":"dm_dead","role":"assistant","content":"Dead fork"}', 1793440102),
            ('devin-conv-1', 2, 1, '{"message_id":"dm2","role":"assistant","content":"","thinking":{"thinking":"Plan"},"tool_calls":[{"id":"dtc1","name":"shell","arguments":"ls","kind":"exec"}]}', 1793440103),
            ('devin-conv-1', 3, 2, '{"message_id":"dm3","role":"tool","tool_call_id":"dtc1","content":"ok"}', 1793440104),
            ('devin-conv-1', 4, 3, '{"message_id":"dm4","role":"assistant","content":"All done."}', 1793440105);
        "#,
    )?;
    Ok(())
}

#[test]
fn devin_list_find_and_messages_follow_main_chain() -> TResult {
    let dir = temp_dir("main")?;
    let db = dir.join("sessions.db");
    create_db(&db)?;

    let parser = DevinParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&db, &cache)?;
    assert_eq!(entries.len(), 1, "隐藏会话必须被过滤: {entries:?}");
    assert_eq!(entries[0].tool, "devin");
    assert_eq!(
        entries[0].conversation.as_ref().map(|c| c.id.as_str()),
        Some("devin-conv-1")
    );
    assert_eq!(entries[0].title, "Devin demo");
    assert_eq!(entries[0].cwd, "/home/r/Scripts/demo");
    assert_eq!(entries[0].created_unix_ms, 1_793_440_100_000);
    assert_eq!(entries[0].updated_unix_ms, 1_793_440_200_000);
    assert_eq!(entries[0].message_count, 4, "死分支不计入主链");
    assert_eq!(entries[0].preview, "All done.");

    let handle = parser.find(&db, "devin-conv-1", &cache)?;
    assert_eq!(handle.cwd, "/home/r/Scripts/demo");
    let (messages, more) = parser.messages(&handle, 0, 0, 50, &TranscriptCache::new())?;
    assert!(!more);
    assert_eq!(messages.len(), 4, "msgs={messages:?}");
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[1].role, Role::Assistant);
    match &messages[1].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "Plan"),
        other => return Err(format!("期望思考部件: {other:?}").into()),
    }
    match &messages[1].parts[1] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "dtc1");
            assert_eq!(call.name, "shell");
            assert_eq!(call.input_json, "ls", "字符串参数原样保留");
            assert_eq!(call.status, ToolCallStatus::Completed, "结果已配对");
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    assert_eq!(messages[2].role, Role::Tool);
    match &messages[2].parts[0] {
        Part::ToolResult(result) => assert_eq!(result.output, "ok"),
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    assert_eq!(messages[3].role, Role::Assistant);

    // 分页：尾页取最新两条。
    let (tail, more) = parser.messages(&handle, 0, 0, 2, &TranscriptCache::new())?;
    assert!(more);
    assert_eq!(tail[0].seq, 3);

    match parser.find(&db, "missing", &cache) {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("期望 NotFound, 实际成功".into()),
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn devin_summary_cache_reuses_entry_until_db_changes() -> TResult {
    let dir = temp_dir("cache")?;
    let db = dir.join("sessions.db");
    create_db(&db)?;
    let parser = DevinParser;
    let cache = SummaryCache::new();
    let first = parser.list(&db, &cache)?;
    assert_eq!(first.len(), 1);
    // 二次调用命中摘要缓存（此时标题来自库内 title，不再重算预览）。
    let second = parser.list(&db, &cache)?;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].preview, first[0].preview);

    // 库内改写标题并推进时间后，缓存必须失效。
    sqlite::apply(
        &db,
        "UPDATE sessions SET title = 'Renamed', last_activity_at = last_activity_at + 60 WHERE id = 'devin-conv-1'",
    )?;

    std::thread::sleep(std::time::Duration::from_millis(20));
    let third = parser.list(&db, &cache)?;
    assert_eq!(third[0].title, "Renamed");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn devin_roots_and_missing_database() -> TResult {
    let parser = DevinParser;
    let cfg = ToolCfg {
        home: "/home/r".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/home/r/.local/share/devin/cli/sessions.db")]
    );
    let missing = std::env::temp_dir().join("sk-devin-missing-sessions.db");
    let cache = SummaryCache::new();
    assert!(parser.list(&missing, &cache)?.is_empty(), "缺库返回空列表");
    match parser.find(&missing, "x", &cache) {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("期望 NotFound, 实际成功".into()),
    }
    Ok(())
}

#[test]
fn devin_context_uses_latest_main_chain_metrics_only() -> TResult {
    let dir = temp_dir("metrics")?;
    let db = dir.join("sessions.db");
    create_db(&db)?;
    use sidekick_core::history::devin::context_usage;
    assert!(context_usage(&db, "devin-conv-1").is_none());
    sqlite::apply(
        &db,
        r#"UPDATE message_nodes SET chat_message=json_set(chat_message,
        '$.metadata.metrics.context_input_tokens',1000,'$.metadata.metrics.output_tokens',23,
        '$.metadata.metrics.cache_read_tokens',600) WHERE node_id=2;
        UPDATE message_nodes SET chat_message=json_set(chat_message,
        '$.metadata.metrics.context_input_tokens',99999) WHERE node_id=99;"#,
    )?;
    let usage = context_usage(&db, "devin-conv-1").ok_or("missing context")?;
    assert_eq!(usage.used_tokens, 1023);
    assert_eq!(usage.percent, -1);
    assert!(context_usage(&db, "devin-hidden").is_none());
    fs::remove_dir_all(dir)?;
    Ok(())
}
