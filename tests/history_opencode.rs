//! OpenCode SQLite：会话列表过滤、btw 隐藏、消息/部件拆解与用量读取。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[path = "support/sqlite.rs"]
mod sqlite;
use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::opencode::{OpenCodeParser, context_usage};
use sidekick_core::history::{HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-oc-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// 按基线 `createTestOpencodeDB` 建测试库。
fn create_db(db_path: &Path) -> TResult {
    sqlite::apply(
        db_path,
        r#"
        CREATE TABLE session (
            id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, parent_id TEXT, title TEXT,
            time_created INTEGER, time_updated INTEGER, time_archived INTEGER, model TEXT, agent TEXT);
        CREATE TABLE message (
            id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
        CREATE TABLE part (
            id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);

        INSERT INTO session VALUES ('ses_real', 'p', '/tmp/proj', NULL, 'Real conversation', 1000, 9000, NULL, '{}', 'build');
        INSERT INTO session VALUES ('ses_btw', 'p', '/tmp/proj', NULL, 'sidekick btw', 2000, 9500, NULL, '{}', 'build');
        INSERT INTO session VALUES ('ses_child', 'p', '/tmp/proj', 'ses_real', 'Subagent', 1000, 9100, NULL, '{}', 'build');
        INSERT INTO session VALUES ('ses_old', 'p', '/tmp/other', NULL, 'Archived', 500, 600, 700, '{}', 'build');

        INSERT INTO message VALUES ('msg_u1', 'ses_real', 1001, 1001, '{"role":"user","time":{"created":1001}}');
        INSERT INTO message VALUES ('msg_a1', 'ses_real', 1002, 1003,
            '{"role":"assistant","model":{"providerID":"opencode","modelID":"free"},"time":{"created":1002},"tokens":{"input":120,"output":30,"cache":{"read":10,"write":5}}}');
        INSERT INTO part VALUES ('prt_1', 'msg_u1', 'ses_real', 1001, 1001, '{"type":"text","text":"list files"}');
        INSERT INTO part VALUES ('prt_2', 'msg_a1', 'ses_real', 1002, 1002, '{"type":"step-start"}');
        INSERT INTO part VALUES ('prt_3', 'msg_a1', 'ses_real', 1002, 1002, '{"type":"reasoning","text":"need shell"}');
        INSERT INTO part VALUES ('prt_4', 'msg_a1', 'ses_real', 1002, 1002,
            '{"type":"tool","tool":"bash","callID":"call-1","state":{"status":"completed","input":{"command":"ls"},"output":"a.txt"}}');
        INSERT INTO part VALUES ('prt_5', 'msg_a1', 'ses_real', 1003, 1003, '{"type":"text","text":"done"}');
        "#,
    )?;
    Ok(())
}

#[test]
fn opencode_list_find_and_messages() -> TResult {
    let dir = temp_dir("main")?;
    let db = dir.join("opencode.db");
    create_db(&db)?;

    let parser = OpenCodeParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&db, &cache)?;
    assert_eq!(entries.len(), 2);
    let child = entries
        .iter()
        .find(|e| e.parent_id == "ses_real")
        .ok_or("缺少子会话")?;
    assert_eq!(
        child.relation,
        sidekick_core::frames::HistoryRelation::Subagent
    );
    assert!(!child.conversation.as_ref().ok_or("缺少编号")?.resumable);
    assert!(!parser.find(&db, "ses_child", &cache)?.resumable);
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|e| e.parent_id.is_empty())
        .collect();
    assert_eq!(
        entries[0].conversation.as_ref().map(|c| c.id.as_str()),
        Some("ses_real")
    );
    assert_eq!(entries[0].cwd, "/tmp/proj");
    assert_eq!(entries[0].title, "Real conversation");
    assert_eq!(entries[0].updated_unix_ms, 9000);

    let handle = parser.find(&db, "ses_real", &cache)?;
    assert_eq!(handle.cwd, "/tmp/proj");
    assert!(handle.resumable);
    for bad in ["ses_btw", "bogus", "ses_missing"] {
        match parser.find(&db, bad, &cache) {
            Err(HistoryError::NotFound) => {}
            Err(other) => return Err(format!("{bad} 期望 NotFound, 实际 {other}").into()),
            Ok(_) => return Err(format!("{bad} 必须被拒绝").into()),
        }
    }

    let (messages, more) = parser.messages(&handle, 0, 0, 50, &TranscriptCache::new())?;
    assert!(!more);
    assert_eq!(messages.len(), 3, "msgs={messages:?}");
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[2].role, Role::Tool, "工具结果拆成独立消息");
    match &messages[2].parts[0] {
        Part::ToolResult(result) => {
            assert_eq!(result.call_id, "call-1");
            assert_eq!(result.output, "a.txt");
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    let mut thinking = 0;
    let mut call = 0;
    let mut text = 0;
    for part in &messages[1].parts {
        match part {
            Part::Thinking(thinking_part) => {
                thinking += 1;
                assert_eq!(thinking_part.text, "need shell");
            }
            Part::ToolCall(tool_call) => {
                call += 1;
                assert_eq!(tool_call.call_id, "call-1");
                assert_eq!(tool_call.name, "bash");
                assert_eq!(tool_call.input_json, r#"{"command":"ls"}"#);
                assert_eq!(tool_call.status, ToolCallStatus::Completed);
            }
            Part::Text(_) => text += 1,
            other => return Err(format!("意外部件: {other:?}").into()),
        }
    }
    assert_eq!((thinking, call, text), (1, 1, 1));
    assert_eq!(messages[1].model, "opencode/free");

    let (tail, more) = parser.messages(&handle, 0, 0, 2, &TranscriptCache::new())?;
    assert!(more);
    assert_eq!(tail[0].seq, 2);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn opencode_usage_reads_latest_non_empty_tokens() -> TResult {
    let dir = temp_dir("usage")?;
    let db = dir.join("opencode.db");
    create_db(&db)?;
    // 追加一条更新的 assistant 行但 token 全为 0：应被跳过。
    sqlite::apply(
        &db,
        "INSERT INTO message VALUES ('msg_a2', 'ses_real', 1004, 1004, '{\"role\":\"assistant\",\"model\":{\"providerID\":\"opencode\",\"modelID\":\"free\"},\"time\":{\"created\":1004},\"tokens\":{\"total\":0}}')",
    )?;

    let usage = context_usage(&db, "ses_real");
    let Some((provider, model, usage)) = usage else {
        return Err("应读到用量".into());
    };
    assert_eq!(provider, "opencode");
    assert_eq!(model, "free");
    assert_eq!(
        usage.used_tokens, 165,
        "input+output+cache.read+cache.write"
    );
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.percent, -1);
    assert!(context_usage(&db, "ses_missing").is_none());
    assert!(context_usage(&dir.join("missing.db"), "ses_real").is_none());
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn opencode_roots_follow_explicit_and_env() {
    let parser = OpenCodeParser;
    let cfg = ToolCfg {
        root: "/tmp/explicit.db".to_owned(),
        ..Default::default()
    };
    assert_eq!(parser.roots(&cfg), vec![PathBuf::from("/tmp/explicit.db")]);

    let mut cfg = ToolCfg {
        home: "/home/r".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/home/r/.local/share/opencode/opencode.db")]
    );
    cfg.env
        .insert("XDG_DATA_HOME".to_owned(), "/xdg/data".to_owned());
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/xdg/data/opencode/opencode.db")]
    );
    cfg.env
        .insert("OPENCODE_DATA".to_owned(), "/opencode/data".to_owned());
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/opencode/data/opencode.db")]
    );
}
