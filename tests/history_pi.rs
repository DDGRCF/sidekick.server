//! Pi 树状 JSONL：主链回溯（丢弃分叉）、工具结果合并、标题节点与固定样本。
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::frames::{Part, Role, ToolCallStatus};
use sidekick_core::history::incremental::TranscriptCache;
use sidekick_core::history::tree::{TreeJsonlParser, parse_tree_file};
use sidekick_core::history::{HistoryError, Parser, SummaryCache, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-pi-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn pi_baseline_fixture_flattens_main_chain() -> TResult {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/history/pi/2026-11-23_pi-conv-1.jsonl");
    let parsed = parse_tree_file(&path)?;
    assert_eq!(parsed.id, "pi-conv-1");
    assert_eq!(parsed.cwd, "/home/r/Scripts/demo");
    assert_eq!(parsed.created_ms, 1_795_435_200_000);
    assert_eq!(parsed.updated_ms, 1_795_435_206_000);
    assert_eq!(
        parsed.chain_ids,
        vec!["n1", "n2", "n3", "n4"],
        "分叉节点 n2_dead 必须丢弃"
    );
    assert_eq!(parsed.msgs.len(), 4);
    assert_eq!(parsed.title, "List files");

    assert_eq!(parsed.msgs[0].role, Role::User);
    match &parsed.msgs[0].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "List files"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }
    match &parsed.msgs[1].parts[0] {
        Part::Thinking(thinking) => assert_eq!(thinking.text, "Running ls"),
        other => return Err(format!("期望思考部件: {other:?}").into()),
    }
    match &parsed.msgs[1].parts[1] {
        Part::ToolCall(call) => {
            assert_eq!(call.call_id, "pc1");
            assert_eq!(call.name, "bash");
            assert_eq!(call.input_json, r#"{"cmd":"ls"}"#);
            assert_eq!(call.status, ToolCallStatus::Completed);
        }
        other => return Err(format!("期望工具调用: {other:?}").into()),
    }
    assert_eq!(parsed.msgs[2].role, Role::Tool);
    match &parsed.msgs[2].parts[0] {
        Part::ToolResult(result) => {
            assert_eq!(result.call_id, "pc1");
            assert_eq!(result.output, "go.mod\nmain.go");
            assert!(!result.is_error);
        }
        other => return Err(format!("期望工具结果: {other:?}").into()),
    }
    assert_eq!(parsed.msgs[3].role, Role::Assistant);
    Ok(())
}

#[test]
fn pi_list_find_and_messages() -> TResult {
    let root = temp_dir("list")?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/history/pi/2026-11-23_pi-conv-1.jsonl");
    let project = root.join("-home-r-Scripts-demo");
    fs::create_dir_all(&project)?;
    fs::copy(&fixture, project.join("2026-11-23_pi-conv-1.jsonl"))?;

    let parser = TreeJsonlParser::pi();
    let cache = SummaryCache::new();
    let entries = parser.list(&root, &cache)?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tool, "pi");
    assert_eq!(entries[0].title, "List files");
    assert_eq!(entries[0].preview, "Found go.mod and main.go.");

    let handle = parser.find(&root, "pi-conv-1", &cache)?;
    assert_eq!(handle.cwd, "/home/r/Scripts/demo");
    let (messages, more) = parser.messages(&handle, 0, 0, 10, &TranscriptCache::new())?;
    assert_eq!(messages.len(), 4);
    assert!(!more);

    match parser.find(&root, "missing", &cache) {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("期望 NotFound, 实际成功".into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn pi_title_node_wins_and_harness_prompt_is_cleaned() -> TResult {
    let root = temp_dir("title")?;
    let path = root.join("conv-title.jsonl");
    let lines = [
        r#"{"type":"session","version":3,"id":"conv-title","timestamp":"2026-11-23T12:00:00Z","cwd":"/tmp/ws"}"#,
        r####"{"type":"title","id":"t1","timestamp":"2026-11-23T12:00:01Z","title":"## Rename **this**"}"####,
        r#"{"type":"message","id":"n1","parentId":null,"timestamp":"2026-11-23T12:00:02Z","message":{"role":"user","content":[{"type":"text","text":"<environment_context>meta</environment_context>"}]}}"#,
        r#"{"type":"message","id":"n2","parentId":"n1","timestamp":"2026-11-23T12:00:03Z","message":{"role":"assistant","model":"gpt-5.1","content":"plain answer"}}"#,
    ];
    fs::write(&path, format!("{}\n", lines.join("\n")))?;
    let parsed = parse_tree_file(&path)?;
    assert_eq!(parsed.title, "Rename this");
    assert_eq!(parsed.msgs.len(), 1, "纯注入的 user 消息要丢弃");
    assert_eq!(parsed.msgs[0].role, Role::Assistant);
    match &parsed.msgs[0].parts[0] {
        Part::Text(text) => assert_eq!(text.text, "plain answer"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn pi_roots_honor_env_and_settings() -> TResult {
    let root = temp_dir("roots")?;
    let mut cfg = ToolCfg {
        home: root.to_string_lossy().to_string(),
        ..Default::default()
    };
    // 默认 ~/.pi/agent/sessions。
    assert_eq!(
        TreeJsonlParser::pi().roots(&cfg),
        vec![root.join(".pi/agent/sessions")]
    );
    // PI_CODING_AGENT_DIR 指向的 settings.json 里的 sessionDir 优先。
    let agent = root.join("agent");
    fs::create_dir_all(&agent)?;
    fs::write(
        agent.join("settings.json"),
        r#"{"sessionDir":"/custom/sessions"}"#,
    )?;
    cfg.env.insert(
        "PI_CODING_AGENT_DIR".to_owned(),
        agent.to_string_lossy().to_string(),
    );
    assert_eq!(
        TreeJsonlParser::pi().roots(&cfg),
        vec![PathBuf::from("/custom/sessions")]
    );
    // PI_CODING_AGENT_SESSION_DIR 优先级最高。
    cfg.env.insert(
        "PI_CODING_AGENT_SESSION_DIR".to_owned(),
        "/explicit/sessions".to_owned(),
    );
    assert_eq!(
        TreeJsonlParser::pi().roots(&cfg),
        vec![PathBuf::from("/explicit/sessions")]
    );
    // 显式 root 覆盖一切。
    let cfg = ToolCfg::with_root("/explicit");
    assert_eq!(
        TreeJsonlParser::pi().roots(&cfg),
        vec![PathBuf::from("/explicit")]
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn omp_roots_and_provider_name() -> TResult {
    let parser = TreeJsonlParser::omp();
    assert_eq!(parser.provider(), "omp");
    let mut cfg = ToolCfg {
        home: "/home/r".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        parser.roots(&cfg),
        vec![PathBuf::from("/home/r/.omp/agent/sessions")]
    );
    cfg.env
        .insert("OMP_SESSION_DIR".to_owned(), "/explicit/omp".to_owned());
    assert_eq!(parser.roots(&cfg), vec![PathBuf::from("/explicit/omp")]);

    // omp 与 pi 共用解析器：同一份固定样本产出相同的消息链。
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/history/pi/2026-11-23_pi-conv-1.jsonl");
    let parsed = parse_tree_file(&path)?;
    assert_eq!(parsed.chain_ids, vec!["n1", "n2", "n3", "n4"]);
    Ok(())
}

#[test]
fn tree_cache_reuses_pages_and_rebuilds_branch_after_append() -> TResult {
    use std::io::Write;
    use std::sync::Arc;
    let root = temp_dir("tree-cache")?;
    let path = root.join("cache.jsonl");
    fs::write(
        &path,
        concat!(
            r#"{"type":"session","id":"cache","cwd":"/tmp/ws"}"#,
            "\n",
            r#"{"type":"message","id":"a","message":{"role":"user","content":"hello"}}"#,
            "\n",
            r#"{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":"old"}}"#,
            "\n"
        ),
    )?;
    let parser = TreeJsonlParser::pi();
    let cache = TranscriptCache::new();
    let handle = parser.find(&root, "cache", &SummaryCache::new())?;
    let first = parser.snapshot(&handle, &cache)?;
    assert_eq!(first.len(), 2);
    assert!(Arc::ptr_eq(&first, &parser.snapshot(&handle, &cache)?));
    fs::OpenOptions::new().append(true).open(&path)?.write_all(br#"{"type":"message","id":"c","parentId":"a","message":{"role":"assistant","content":"new"}}"#)?;
    let changed = parser.snapshot(&handle, &cache)?;
    assert_eq!(changed.len(), 2);
    assert_eq!(changed[1].id, "c");
    assert_eq!(first[1].id, "b");
    fs::write(&path,br#"{"type":"message","id":"d","parentId":"d","message":{"role":"assistant","content":"loop"}}"#)?;
    let rewritten = parser.snapshot(&handle, &cache)?;
    assert_eq!(rewritten.len(), 1);
    assert_eq!(rewritten[0].id, "d");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn pi_history_preserves_examples_and_marks_unexecuted_write() -> TResult {
    let root = temp_dir("dsml")?;
    let path = root.join("text.jsonl");
    let raw = "DSML｜ calls>\n<｜DSML｜ invoke name\"write\">\n<｜DSML｜ parameter name\"content\" string\"true\"><svg>画</svg></｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>";
    let code = format!("```text\n{raw}\n```");
    let lines = [
        serde_json::json!({"type":"session","id":"text","cwd":"/tmp/ws"}),
        serde_json::json!({"type":"message","id":"u","message":{"role":"user","content":raw}}),
        serde_json::json!({"type":"message","id":"a","parentId":"u","message":{"role":"assistant","content":[{"type":"text","text":raw},{"type":"text","text":code}]}}),
    ];
    fs::write(&path, lines.map(|line| line.to_string()).join("\n"))?;
    let parsed = parse_tree_file(&path)?;
    assert_eq!(parsed.msgs.len(), 2);
    assert!(matches!(parsed.msgs[0].parts.as_slice(),[Part::Text(t)] if t.text==raw));
    assert!(
        matches!(parsed.msgs[1].parts.as_slice(),[Part::Text(t),Part::Text(example)] if t.text.contains("未执行") && t.text.contains("<svg>画</svg>") && !t.text.contains("DSML") && example.text==code)
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn pi_fork_uses_session_header_and_never_exposes_file_path() -> TResult {
    let root = temp_dir("relations")?;
    fs::write(
        root.join("fork.jsonl"),
        r#"{"type":"session","id":"fork","cwd":"/tmp","parentSession":"/private/2026-12-17T20-00-00Z_root.jsonl"}"#,
    )?;
    let entries = TreeJsonlParser::pi().list(&root, &SummaryCache::new())?;
    let fork = entries.first().ok_or("缺少派生会话")?;
    assert_eq!(fork.parent_id, "root");
    assert_eq!(fork.relation, sidekick_core::frames::HistoryRelation::Fork);
    assert!(fork.conversation.as_ref().is_some_and(|c| c.resumable));
    fs::remove_dir_all(root)?;
    Ok(())
}
