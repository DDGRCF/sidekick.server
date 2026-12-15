//! 注册表：聚合列表、游标分页、TTL 缓存、定位与 GetMessagesPage 语义。
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::history::registry::Registry;
use sidekick_core::history::{HistoryError, MessageAnchor, ToolCfg};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-reg-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_codex(path: &Path, id: &str, cwd: &str, ts: &str, text: &str) -> TResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = format!(
        "{}\n{}\n",
        format_args!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"{id}","cwd":"{cwd}"}}}}"#
        ),
        format_args!(
            r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"message","id":"m1","role":"user","content":[{{"type":"input_text","text":"{text}"}}]}}}}"#
        )
    );
    fs::write(path, body)?;
    Ok(())
}

fn registry(root: &Path) -> Registry {
    let cfg = ToolCfg::with_root(root.to_string_lossy().to_string());
    Registry::new(HashMap::from([("codex".to_owned(), cfg)]))
}

#[test]
fn list_history_sorts_filters_and_pages() -> TResult {
    let root = temp_dir("list")?;
    write_codex(
        &root.join("2026/11/23/rollout-a.jsonl"),
        "conv-a",
        "/tmp/ws",
        "2026-11-23T10:00:00Z",
        "older",
    )?;
    write_codex(
        &root.join("2026/11/24/rollout-b.jsonl"),
        "conv-b",
        "/tmp/ws",
        "2026-11-24T10:00:00Z",
        "newer",
    )?;
    write_codex(
        &root.join("2026/11/25/rollout-c.jsonl"),
        "conv-c",
        "/tmp/other",
        "2026-11-25T10:00:00Z",
        "elsewhere",
    )?;

    let registry = registry(&root);
    assert!(registry.supports_structured("codex"));
    // 别名必须与正式名等价（当前 antigravity 尚未注册，两者同为 false）。
    assert_eq!(
        registry.supports_structured("agy"),
        registry.supports_structured("antigravity")
    );
    assert!(registry.supports_structured("claude"));
    assert!(registry.supports_structured("grok"));
    assert!(registry.supports_structured("devin"));
    assert!(registry.supports_structured("opencode"));

    // 全部工具、全部 cwd、按 updated 降序；limit=2 分页。
    let (page, next) = registry.list_history("", "", 2, "", 1_000);
    let ids: Vec<&str> = page
        .iter()
        .filter_map(|entry| entry.conversation.as_ref().map(|c| c.id.as_str()))
        .collect();
    assert_eq!(ids, vec!["conv-c", "conv-b"]);
    assert!(!next.is_empty(), "还有第二页");

    let (page2, next2) = registry.list_history("", "", 2, &next, 1_000);
    let ids2: Vec<&str> = page2
        .iter()
        .filter_map(|entry| entry.conversation.as_ref().map(|c| c.id.as_str()))
        .collect();
    assert_eq!(ids2, vec!["conv-a"]);
    assert!(next2.is_empty(), "末页无游标");

    // cwd 过滤只保留同目录会话。
    let (same_cwd, _) = registry.list_history("codex", "/tmp/ws", 10, "", 2_000);
    assert_eq!(same_cwd.len(), 2);

    // limit 0 取默认，上限 200。
    let (all, _) = registry.list_history("", "", 0, "", 3_000);
    assert_eq!(all.len(), 3);

    // 非法游标按 0 处理，不 panic。
    let (fallback, _) = registry.list_history("", "", 1, "!!!not-base64", 4_000);
    assert_eq!(fallback.len(), 1);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn list_cache_respects_ttl_and_invalidation() -> TResult {
    let root = temp_dir("cache")?;
    write_codex(
        &root.join("rollout-a.jsonl"),
        "conv-a",
        "/tmp/ws",
        "2026-11-23T10:00:00Z",
        "hello",
    )?;
    let registry = registry(&root);
    let (first, _) = registry.list_history("codex", "", 10, "", 10_000);
    assert_eq!(first.len(), 1);

    // TTL 内删除文件仍返回缓存结果。
    fs::remove_dir_all(&root)?;
    let (cached, _) = registry.list_history("codex", "", 10, "", 10_500);
    assert_eq!(cached.len(), 1, "2 秒内应命中缓存");

    // TTL 过期后重新枚举（文件已删除）。
    let (expired, _) = registry.list_history("codex", "", 10, "", 12_100);
    assert!(expired.is_empty(), "过期后应重新扫描");

    // 重建文件，但 TTL 内仍是空结果（缓存刚在 12_100 刷新）。
    write_codex(
        &root.join("rollout-a.jsonl"),
        "conv-a",
        "/tmp/ws",
        "2026-11-23T10:00:00Z",
        "hello",
    )?;
    let (still_cached, _) = registry.list_history("codex", "", 10, "", 12_300);
    assert!(still_cached.is_empty(), "TTL 内沿用上次扫描结果");

    // 显式失效立即生效。
    registry.invalidate_list_cache();
    let (again, _) = registry.list_history("codex", "", 10, "", 12_400);
    assert_eq!(again.len(), 1);

    fs::remove_dir_all(&root)?;
    registry.invalidate_list_cache();
    let (after_invalidate, _) = registry.list_history("codex", "", 10, "", 12_500);
    assert!(after_invalidate.is_empty(), "invalidate 后必须重新枚举");
    Ok(())
}

#[test]
fn get_messages_page_reports_latest_seq_beyond_page_cap() -> TResult {
    let root = temp_dir("latest")?;
    let path = root.join("rollout-big.jsonl");
    let mut body = String::from(
        r#"{"timestamp":"2026-12-01T00:00:00Z","type":"session_meta","payload":{"id":"pi-big-1","cwd":"/tmp/proj"}}"#,
    );
    body.push('\n');
    for index in 1..=550 {
        body.push_str(&format!(
            r#"{{"timestamp":"2026-12-01T00:00:01Z","type":"response_item","payload":{{"type":"message","id":"m{index}","role":"user","content":[{{"type":"input_text","text":"msg {index}"}}]}}}}"#
        ));
        body.push('\n');
    }
    fs::write(&path, body)?;

    let registry = registry(&root);
    let (messages, more, latest, cwd) =
        registry.get_messages_page("codex", "pi-big-1", 0, 0, 40)?;
    assert_eq!(messages.len(), 40);
    assert!(more);
    assert_eq!(latest, 550, "尾页最新序号");
    assert_eq!(cwd, "/tmp/proj");

    for (after, before, first, last) in [(10, 0, 11, 30), (0, 31, 11, 30)] {
        let (page, more, latest, _) =
            registry.get_messages_page("codex", "pi-big-1", after, before, 20)?;
        assert_eq!(
            (page.first().map(|m| m.seq), page.last().map(|m| m.seq)),
            (Some(first), Some(last))
        );
        assert!(more);
        assert_eq!(latest, 550, "翻页时返回整条链的水位");
    }
    let (ahead, more, latest, _) = registry.get_messages_page("codex", "pi-big-1", 551, 0, 20)?;
    assert!(ahead.is_empty() && !more);
    assert_eq!(latest, 550);

    // 增量同步在 latest=550 时不能把 latest 报小（否则客户端会误判 reset）。
    let (idle, idle_more, idle_latest, _) =
        registry.get_messages_page("codex", "pi-big-1", 550, 0, 500)?;
    assert!(idle.is_empty());
    assert!(!idle_more);
    assert_eq!(idle_latest, 550);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn find_and_unsupported_tool_errors() -> TResult {
    let root = temp_dir("find")?;
    write_codex(
        &root.join("rollout-a.jsonl"),
        "conv-a",
        "/tmp/ws",
        "2026-11-23T10:00:00Z",
        "hello",
    )?;
    let registry = registry(&root);
    let (handle, parser) = registry.find("codex", "conv-a")?;
    assert_eq!(handle.conversation_id, "conv-a");
    assert_eq!(handle.cwd, "/tmp/ws");
    assert_eq!(parser.provider(), "codex");

    match registry.find("codex", "missing") {
        Err(HistoryError::NotFound) => {}
        Err(other) => return Err(format!("期望 NotFound, 实际 {other}").into()),
        Ok(_) => return Err("期望 NotFound, 实际成功".into()),
    }
    match registry.find("unknown-agent", "conv-a") {
        Err(HistoryError::UnsupportedTool(tool)) => assert_eq!(tool, "unknown-agent"),
        Err(other) => return Err(format!("期望 UnsupportedTool, 实际 {other}").into()),
        Ok(_) => return Err("期望 UnsupportedTool, 实际成功".into()),
    }
    assert_eq!(
        registry.providers(),
        vec![
            "codex",
            "claude",
            "pi",
            "omp",
            "grok",
            "devin",
            "antigravity",
            "opencode"
        ]
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

/// 写入 `count` 条 codex user 消息，id 为 `{prefix}{index}`（用于改写测试）。
fn write_codex_many(path: &Path, conv: &str, count: usize, prefix: &str) -> TResult {
    let mut body = format!(
        r#"{{"timestamp":"2026-12-01T00:00:00Z","type":"session_meta","payload":{{"id":"{conv}","cwd":"/tmp/proj"}}}}"#
    );
    body.push('\n');
    for index in 1..=count {
        body.push_str(&format!(
            r#"{{"timestamp":"2026-12-01T00:00:01Z","type":"response_item","payload":{{"type":"message","id":"{prefix}{index}","role":"user","content":[{{"type":"input_text","text":"msg {index}"}}]}}}}"#
        ));
        body.push('\n');
    }
    fs::write(path, body)?;
    Ok(())
}

#[test]
fn history_rewrite_anchor_tail_and_restart() -> TResult {
    let root = temp_dir("rewrite")?;
    let path = root.join("rollout-rewrite.jsonl");
    write_codex_many(&path, "conv-r", 550, "m")?;

    let first = registry(&root);
    let anchor = MessageAnchor {
        seq: 550,
        message_id: "m550".to_owned(),
    };
    // 锚点匹配：正常按游标分页，不误报改写。
    let page = first.get_messages_page_anchored("codex", "conv-r", 10, 0, 20, Some(&anchor))?;
    assert!(!page.rewritten);
    assert_eq!(
        (
            page.messages.first().map(|m| m.seq),
            page.messages.last().map(|m| m.seq)
        ),
        (Some(11), Some(30))
    );
    assert_eq!(page.latest_seq, 550);

    // 普通追加 550→551：锚点仍在，after=550 只返回新增一条。
    write_codex_many(&path, "conv-r", 551, "m")?;
    let restarted = registry(&root);
    let page =
        restarted.get_messages_page_anchored("codex", "conv-r", 550, 0, 20, Some(&anchor))?;
    assert!(!page.rewritten);
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].seq, 551);
    assert_eq!(page.latest_seq, 551);

    // 550→550 等长替换：水位不变但 id 变了 → 改写，返回当前尾窗。
    write_codex_many(&path, "conv-r", 550, "r")?;
    let replaced = registry(&root);
    let page = replaced.get_messages_page_anchored("codex", "conv-r", 10, 0, 20, Some(&anchor))?;
    assert!(page.rewritten, "等长替换必须判定为改写");
    assert_eq!(page.latest_seq, 550);
    // 尾窗 limit=20 → 531..550；旧链的 11..30 不能返回。
    assert_eq!(page.messages.len(), 20);
    assert_eq!(
        (
            page.messages.first().map(|m| m.seq),
            page.messages.last().map(|m| m.seq)
        ),
        (Some(531), Some(550))
    );
    assert!(page.has_more);
    // 用户消息在尾窗中只出现一次。
    let mut seqs: Vec<u64> = page.messages.iter().map(|m| m.seq).collect();
    seqs.dedup();
    assert_eq!(seqs.len(), 20);
    // 重启后旧请求晚到：新实例 + 旧锚点仍判定改写。
    let late = registry(&root);
    let page = late.get_messages_page_anchored("codex", "conv-r", 0, 31, 20, Some(&anchor))?;
    assert!(page.rewritten, "重启后旧分页请求不能返回新链旧段");
    assert_eq!(page.messages.last().map(|m| m.seq), Some(550));

    // 未携带锚点（旧客户端）：行为不变，按游标返回当前快照。
    let compat = replaced.get_messages_page_anchored("codex", "conv-r", 10, 0, 20, None)?;
    assert!(!compat.rewritten);
    assert_eq!(
        (
            compat.messages.first().map(|m| m.seq),
            compat.messages.last().map(|m| m.seq)
        ),
        (Some(11), Some(30))
    );

    // 550→120 截断：锚点 seq 已不存在 → 改写 + 当前尾窗。
    write_codex_many(&path, "conv-r", 120, "r")?;
    let truncated = registry(&root);
    let page = truncated.get_messages_page_anchored("codex", "conv-r", 0, 0, 40, Some(&anchor))?;
    assert!(page.rewritten, "截断后旧锚点必须判定改写");
    assert_eq!(page.latest_seq, 120);
    assert_eq!(
        (
            page.messages.first().map(|m| m.seq),
            page.messages.last().map(|m| m.seq)
        ),
        (Some(81), Some(120))
    );
    assert!(page.has_more);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
