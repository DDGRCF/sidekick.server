//! Claude Code 解析：summary 标题、tool_result 归类、注入信封清洗、固定样本对照。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::history::claude::{ClaudeParser, parse_claude_file};
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::{HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-claude-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn claude_baseline_fixture_parses_with_tool_pairing() -> TResult {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/history/claude/claude-conv-1.jsonl");
    let parsed = parse_claude_file(&path)?;
    assert_eq!(parsed.id, "claude-conv-1");
    assert_eq!(parsed.cwd, "/home/r/Scripts/demo");
    assert_eq!(parsed.title, "Fix auth bug", "summary 记录优先");
    assert_eq!(parsed.created_ms, 1_795_431_600_000);
    assert_eq!(parsed.updated_ms, 1_795_431_604_000);
    assert_eq!(parsed.msgs.len(), 4, "msgs={:?}", parsed.msgs);

    assert_eq!(parsed.msgs[0].role, Role::User);
    assert_eq!(parsed.msgs[1].role, Role::Assistant);
    match &parsed.msgs[1].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "Inspecting auth.go"),
        other => return Err(format!("期望思考部件: {other:?}").into()),
    }
    match &parsed.msgs[1].parts[1] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "tu_1");
            assert_eq!(call.name, "read");
            assert_eq!(call.status, ToolCallStatus::Completed);
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    // 只含 tool_result 的 user 记录归为 TOOL。
    assert_eq!(parsed.msgs[2].role, Role::Tool);
    match &parsed.msgs[2].parts[0] {
        Part::ToolResult(result) => {
            assert_eq!(result.call_id, "tu_1");
            assert_eq!(result.output, "func Verify() bool { return true }");
            assert!(!result.is_error);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    assert_eq!(parsed.msgs[3].role, Role::Assistant);
    assert_eq!(
        sidekick_core::history::last_preview(&parsed.msgs),
        "Auth looks good."
    );
    Ok(())
}

#[test]
fn claude_list_find_and_messages() -> TResult {
    let root = temp_dir("list")?;
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/history/claude/claude-conv-1.jsonl");
    let project = root.join("-home-r-Scripts-demo");
    fs::create_dir_all(&project)?;
    fs::copy(&fixture, project.join("claude-conv-1.jsonl"))?;

    let parser = ClaudeParser;
    let cache = SummaryCache::new();
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tool, "claude");
    assert_eq!(entries[0].title, "Fix auth bug");
    assert_eq!(entries[0].preview, "Auth looks good.");

    let handle = parser.find(&root, "claude-conv-1", &cache)?;
    assert_eq!(handle.cwd, "/home/r/Scripts/demo");
    let (messages, more) = parser.messages(&handle, 0, 0, 10, &TranscriptCache::new())?;
    assert_eq!(messages.len(), 4);
    assert!(!more);

    let (tail, more) = parser.messages(&handle, 0, 0, 2, &TranscriptCache::new())?;
    assert_eq!(tail.len(), 2);
    assert!(more);
    assert_eq!(tail[0].seq, 3, "尾页取最新两条");

    match parser.find(&root, "nope", &cache) {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("期望 NotFound, 实际成功".into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn claude_cleans_harness_envelope_and_skips_meta_records() -> TResult {
    let root = temp_dir("clean")?;
    let path = root.join("conv-clean.jsonl");
    let lines = [
        r#"{"type":"user","uuid":"u1","sessionId":"conv-clean","cwd":"/tmp/ws","timestamp":"2026-11-23T11:00:00Z","message":{"role":"user","content":"<environment_context><cwd>/home/r</cwd></environment_context>"}}"#,
        r#"{"type":"user","uuid":"u2","sessionId":"conv-clean","cwd":"/tmp/ws","timestamp":"2026-11-23T11:00:01Z","isMeta":true,"message":{"role":"user","content":"meta record"}}"#,
        r#"{"type":"user","uuid":"u3","sessionId":"conv-clean","cwd":"/tmp/ws","timestamp":"2026-11-23T11:00:02Z","message":{"role":"user","content":"Real question"}}"#,
        r#"{"type":"assistant","uuid":"u4","sessionId":"conv-clean","cwd":"/tmp/ws","timestamp":"2026-11-23T11:00:03Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"Answer"}]}}"#,
    ];
    fs::write(&path, format!("{}\n", lines.join("\n")))?;

    let parsed = parse_claude_file(&path)?;
    assert_eq!(
        parsed.msgs.len(),
        2,
        "注入与 meta 记录都要丢弃: {:?}",
        parsed.msgs
    );
    assert_eq!(parsed.msgs[0].role, Role::User);
    match &parsed.msgs[0].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "Real question"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }
    assert_eq!(
        parsed.title, "Real question",
        "无 summary 时回落首条用户文本"
    );
    assert_eq!(parsed.msgs[1].model, "claude-sonnet-4-6");
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn claude_user_record_with_text_and_tool_result_stays_user() -> TResult {
    let root = temp_dir("mixed")?;
    let path = root.join("conv-mixed.jsonl");
    let line = r#"{"type":"user","uuid":"u1","sessionId":"conv-mixed","cwd":"/tmp/ws","timestamp":"2026-11-23T11:00:00Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_9","content":"ok"},{"type":"text","text":"and also check this"}]}}"#;
    fs::write(&path, format!("{line}\n"))?;
    let parsed = parse_claude_file(&path)?;
    assert_eq!(parsed.msgs.len(), 1);
    assert_eq!(
        parsed.msgs[0].role,
        Role::User,
        "混合记录不是纯 tool_result"
    );
    assert_eq!(parsed.msgs[0].parts.len(), 2);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn claude_roots_follow_root_and_home() {
    let mut cfg = ToolCfg::with_root("/explicit/claude");
    assert_eq!(
        ClaudeParser.roots(&cfg),
        vec![PathBuf::from("/explicit/claude")]
    );
    cfg = ToolCfg::default();
    cfg.home = "/home/r".to_owned();
    assert_eq!(
        ClaudeParser.roots(&cfg),
        vec![PathBuf::from("/home/r/.claude/projects")]
    );
}

#[test]
fn claude_child_log_does_not_shadow_parent_session_id() -> TResult {
    let root = temp_dir("relations")?;
    let dir = root.join("parent/subagents");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("agent-a.jsonl"),
        r#"{"type":"assistant","sessionId":"parent","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#,
    )?;
    let cache = SummaryCache::new();
    let entries = ClaudeParser.list(&root, &cache)?;
    let child = entries.first().ok_or("缺少子会话")?;
    assert_eq!(child.parent_id, "parent");
    let id = &child.conversation.as_ref().ok_or("会话")?.id;
    assert_ne!(id, "parent");
    assert!(!ClaudeParser.find(&root, id, &cache)?.resumable);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn explicit_claude_title_wins_over_automatic_title_and_summary() {
    let mut state = sidekick_core::history::claude::ClaudeState::default();
    state.consume(r#"{"type":"ai-title","aiTitle":"自动标题"}"#);
    assert_eq!(state.parsed.title, "自动标题");
    state.consume(r#"{"type":"custom-title","customTitle":"我的标题"}"#);
    state.consume(r#"{"type":"summary","summary":"旧摘要"}"#);
    state.consume(r#"{"type":"ai-title","aiTitle":"新标题"}"#);
    assert_eq!(state.parsed.title, "我的标题");
}
