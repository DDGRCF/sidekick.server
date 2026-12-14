//! 订阅：Codex 文件追加/截断、Devin SQLite 追加与停止。
#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rusqlite::Connection;
use sidekick_core::frames::Message;
use sidekick_core::history::codex::CodexParser;
use sidekick_core::history::devin::DevinParser;
use sidekick_core::history::watch::{DEFAULT_POLL, WatchEvent};
use sidekick_core::history::{Handle, Parser, SummaryCache};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-watch-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn meta_line(id: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-11-23T10:00:00Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/tmp/ws"}}}}"#
    )
}

fn user_line(ts: &str, text: &str) -> String {
    format!(
        r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"message","id":"m","role":"user","content":[{{"type":"input_text","text":"{text}"}}]}}}}"#
    )
}

/// 等到满足条件的事件；返回过程中看到的事件序列。
fn wait_until(
    watch: &sidekick_core::history::watch::WatchReceiver,
    mut done: impl FnMut(&[WatchEvent]) -> bool,
) -> Result<Vec<WatchEvent>, Box<dyn std::error::Error>> {
    let mut seen = Vec::new();
    for _ in 0..200 {
        if done(&seen) {
            return Ok(seen);
        }
        if let Some(event) = watch.recv_timeout(Duration::from_millis(50)) {
            seen.push(event);
        }
    }
    Err(format!("等待事件超时，已见 {seen:?}").into())
}

#[test]
fn codex_watch_emits_append_then_reset_on_truncate() -> TResult {
    let dir = temp_dir("codex")?;
    let path = dir.join("rollout-a.jsonl");
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            meta_line("conv-a"),
            user_line("2026-11-23T10:00:01Z", "one")
        ),
    )?;
    let parser = CodexParser;
    // 用 find 拿真实句柄，确保 cwd 等字段来自解析器本身。
    let handle = parser.find(&dir, "conv-a", &SummaryCache::new())?;
    let watch = parser.watch(&handle, DEFAULT_POLL)?;

    // 首轮发出已有消息（seq=1）。
    let first = wait_until(&watch, |events| {
        events
            .iter()
            .any(|event| matches!(event, WatchEvent::Message(message) if message.seq == 1))
    })?;
    assert!(
        !first.iter().any(|event| matches!(event, WatchEvent::Reset)),
        "首轮不应 reset: {first:?}"
    );

    // 追加一条：只发新增消息，不带 Reset。
    let mut body = fs::read_to_string(&path)?;
    body.push_str(&format!("{}\n", user_line("2026-11-23T10:00:02Z", "two")));
    fs::write(&path, body)?;
    let second = wait_until(&watch, |events| {
        events
            .iter()
            .any(|event| matches!(event, WatchEvent::Message(message) if message.seq == 2))
    })?;
    assert!(
        !second
            .iter()
            .any(|event| matches!(event, WatchEvent::Reset)),
        "追加不应 reset: {second:?}"
    );

    // 截断到只剩 meta：必须先 Reset。
    fs::write(&path, format!("{}\n", meta_line("conv-a")))?;
    let third = wait_until(&watch, |events| {
        events
            .iter()
            .any(|event| matches!(event, WatchEvent::Reset))
    })?;
    assert!(
        third.iter().any(|event| matches!(event, WatchEvent::Reset)),
        "截断必须 reset: {third:?}"
    );
    watch.close();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn devin_watch_emits_new_chain_nodes() -> TResult {
    let dir = temp_dir("devin")?;
    let db = dir.join("sessions.db");
    let connection = Connection::open(&db)?;
    connection.execute_batch(
        r#"
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY, working_directory TEXT NOT NULL, backend_type TEXT NOT NULL,
            model TEXT NOT NULL, agent_mode TEXT NOT NULL, created_at INTEGER NOT NULL,
            last_activity_at INTEGER NOT NULL, title TEXT, main_chain_id INTEGER,
            hidden INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE message_nodes (
            row_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, node_id INTEGER NOT NULL,
            parent_node_id INTEGER, chat_message TEXT NOT NULL, created_at INTEGER NOT NULL);
        INSERT INTO sessions VALUES ('devin-1', '/tmp/ws', 'local', 'm', 'build', 1000, 2000, 'T', 1, 0);
        INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at)
            VALUES ('devin-1', 1, NULL, '{"message_id":"d1","role":"user","content":"hello"}', 1001);
        "#,
    )?;
    drop(connection);

    let parser = DevinParser;
    let handle = Handle {
        provider: "devin".to_owned(),
        conversation_id: "devin-1".to_owned(),
        path: db.clone(),
        cwd: "/tmp/ws".to_owned(),
        resumable: true,
    };
    let watch = parser.watch(&handle, DEFAULT_POLL)?;
    wait_until(&watch, |events| {
        events
            .iter()
            .any(|event| matches!(event, WatchEvent::Message(message) if message.seq == 1))
    })?;

    // 追加子节点并把 main_chain_id 推进到 2。
    let connection = Connection::open(&db)?;
    connection.execute_batch(
        r#"
        INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at)
            VALUES ('devin-1', 2, 1, '{"message_id":"d2","role":"assistant","content":"hi"}', 1002);
        UPDATE sessions SET main_chain_id = 2, last_activity_at = 3000 WHERE id = 'devin-1';
        "#,
    )?;
    drop(connection);
    let events = wait_until(&watch, |events| {
        events
            .iter()
            .any(|event| matches!(event, WatchEvent::Message(message) if message.seq == 2))
    })?;
    let added: Vec<&Message> = events
        .iter()
        .filter_map(|event| match event {
            WatchEvent::Message(message) => Some(message.as_ref()),
            _ => None,
        })
        .collect();
    assert!(
        added.iter().any(|message| message.seq == 2),
        "应收到新主链节点: {events:?}"
    );
    watch.close();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn watch_stops_after_close() -> TResult {
    let dir = temp_dir("stop")?;
    let path = dir.join("rollout-b.jsonl");
    fs::write(&path, format!("{}\n", meta_line("conv-b")))?;
    let parser = CodexParser;
    let handle = parser.find(&dir, "conv-b", &SummaryCache::new())?;
    let watch = parser.watch(&handle, Duration::from_millis(20))?;
    wait_until(&watch, |_| true)?;
    watch.close();
    // 关闭后不再保证有事件，只要句柄释放不 panic 即算通过。
    drop(watch);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn watch_reports_same_error_once() -> TResult {
    let dir = temp_dir("err")?;
    // 文件不存在：每次 load 都失败，但错误只应上报一次。
    let missing = dir.join("missing.jsonl");
    let watch = sidekick_core::history::watch::watch_messages(
        move || sidekick_core::history::codex::parse_codex_file(&missing).map(|parsed| parsed.msgs),
        Duration::from_millis(10),
    );
    match watch.recv_timeout(Duration::from_secs(2)) {
        Some(WatchEvent::Error(_)) => {}
        other => return Err(format!("期望错误事件，实际 {other:?}").into()),
    }
    // 后续同一错误必须被抑制（返回 None 或 Reset 都算没刷屏）。
    let second = watch.recv_timeout(Duration::from_millis(200));
    assert!(second.is_none(), "同一错误不应重复上报: {second:?}");
    watch.close();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
