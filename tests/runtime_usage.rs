//! 用量与额度汇总：百分比、窗口标签、Codex rollout、Antigravity/OMP 负载、转录快照。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

use sidekick_core::runtime::usage::{
    RawQuotaCache, antigravity_transcript_path, choose_non_empty, compute_context_percent,
    format_quota_window_label, infer_antigravity_context_window, infer_claude_context_window,
    omp_provider_label, parse_antigravity_usage_json, parse_codex_rollout_rate_limits,
    parse_omp_usage_json, read_antigravity_transcript_snapshot,
    read_claude_transcript_snapshot_from_path, read_codex_transcript_snapshot_from_path,
    read_latest_codex_rollout_quota, read_transcript_snapshot,
    split_antigravity_model_and_thinking,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-usage-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write(root: &Path, rel: &str, body: &str) -> TResult {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

#[test]
fn context_percent_and_window_labels() {
    assert_eq!(compute_context_percent(0, 0), -1);
    assert_eq!(compute_context_percent(50, 200), 25);
    assert_eq!(compute_context_percent(199, 200), 100);
    assert_eq!(compute_context_percent(1, 1_000_000), 0);
    assert_eq!(choose_non_empty(" a ", "b"), "a");
    assert_eq!(choose_non_empty("  ", " b "), "b");

    assert_eq!(format_quota_window_label(0, "5h"), "5h");
    assert_eq!(format_quota_window_label(0, ""), "窗口");
    assert_eq!(format_quota_window_label(5 * 24 * 60, ""), "5d");
    assert_eq!(format_quota_window_label(300, ""), "5h");
    assert_eq!(format_quota_window_label(90, ""), "90m");
}

#[test]
fn context_window_inference() {
    assert_eq!(infer_claude_context_window(""), 0);
    assert_eq!(infer_claude_context_window("claude-sonnet-5-5"), 200_000);
    assert_eq!(
        infer_claude_context_window("claude-opus-5-5[1m]"),
        1_000_000
    );
    assert_eq!(infer_claude_context_window("gpt-6"), 0);
    assert_eq!(infer_antigravity_context_window("gemini-3-pro"), 1_000_000);
    assert_eq!(infer_antigravity_context_window("claude-x"), 200_000);
    assert_eq!(infer_antigravity_context_window("unknown"), 0);
}

#[test]
fn splits_model_suffix() {
    assert_eq!(
        split_antigravity_model_and_thinking("gpt-5.1-codex-high"),
        ("gpt-5.1-codex".to_owned(), "high".to_owned())
    );
    assert_eq!(
        split_antigravity_model_and_thinking(" gemini-3-pro-low "),
        ("gemini-3-pro".to_owned(), "low".to_owned())
    );
    assert_eq!(
        split_antigravity_model_and_thinking("plain"),
        ("plain".to_owned(), String::new())
    );
    // 只有后缀时前缀为空，不拆。
    assert_eq!(
        split_antigravity_model_and_thinking("-high"),
        ("-high".to_owned(), String::new())
    );
}

#[test]
fn codex_rollout_rate_limits() -> TResult {
    let root = temp_dir("codex")?;
    let body = concat!(
        r#"{"timestamp":"2026-12-14T08:00:00.250Z","payload":{"type":"event"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-14T08:30:00.000Z","payload":{"rate_limits":{"plan_type":"pro","primary":{"used_percent":12.6,"window_minutes":300,"resets_at":1797227400},"secondary":{"used_percent":55,"window_minutes":10080,"resets_at":1797814800},"credits":{"has_credits":true,"unlimited":false,"balance":"12.50"}}}}"#,
        "\n",
        r#"{"timestamp":"2026-12-14T08:31:00.000Z","payload":{"type":"noise"}}"#,
        "\n",
    );
    write(&root, "rollout.jsonl", body)?;
    let quota =
        parse_codex_rollout_rate_limits(&root.join("rollout.jsonl"), 42).ok_or("应解析出额度")?;
    assert_eq!(quota.plan, "pro");
    assert_eq!(quota.windows.len(), 2);
    assert_eq!(quota.windows[0].label, "5h");
    assert_eq!(quota.windows[0].used_percent, 13);
    assert_eq!(quota.windows[1].label, "7d");
    assert_eq!(quota.summary, "12.50");
    // 时间戳带毫秒。
    assert_eq!(quota.updated_unix_ms, 1_797_237_000_000);

    // 只有 unlimited credits 时摘要为 Unlimited。
    write(
        &root,
        "unlimited.jsonl",
        r#"{"timestamp":"2026-12-14T08:30:00Z","payload":{"rate_limits":{"credits":{"has_credits":true,"unlimited":true}}}}"#,
    )?;
    let quota =
        parse_codex_rollout_rate_limits(&root.join("unlimited.jsonl"), 0).ok_or("应解析出额度")?;
    assert_eq!(quota.summary, "Unlimited");

    // 空文件 / 没有 rate_limits 都是 None。
    write(&root, "empty.jsonl", "")?;
    assert!(parse_codex_rollout_rate_limits(&root.join("empty.jsonl"), 0).is_none());
    write(&root, "plain.jsonl", "{\"payload\":{}}\n")?;
    assert!(parse_codex_rollout_rate_limits(&root.join("plain.jsonl"), 0).is_none());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn latest_rollout_prefers_newest_file_with_limits() -> TResult {
    let root = temp_dir("rollout-latest")?;
    write(
        &root,
        ".codex/sessions/old/rollout-old.jsonl",
        r#"{"payload":{"rate_limits":{"plan_type":"old","primary":{"used_percent":1,"window_minutes":300}}}}"#,
    )?;
    write(
        &root,
        ".codex/sessions/new/rollout-new.jsonl",
        "{\"payload\":{}}\n",
    )?;
    // 最新文件没有 limits，应继续找下一个。
    let quota = read_latest_codex_rollout_quota(&root).ok_or("应回落到旧文件")?;
    assert_eq!(quota.plan, "old");

    let empty = temp_dir("rollout-none")?;
    assert!(read_latest_codex_rollout_quota(&empty).is_none());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&empty);
    Ok(())
}

#[test]
fn antigravity_usage_groups() -> TResult {
    assert!(
        parse_antigravity_usage_json(
            br#"{"command":{"data":{"groups":[{"buckets":[{"window":"weekly"}]}]}}}"#,
            "",
            1
        )
        .is_none(),
        "缺失额度不能显示为耗尽"
    );
    let payload = br#"{"status":"ok","command":{"name":"usage","data":{"groups":[
        {"name":"gemini","buckets":[
            {"id":"weekly-1","name":"Weekly","window":"weekly","remaining_fraction":0.25,"reset_time":"2026-12-21T00:00:00Z"},
            {"id":"5h-1","name":"Five Hour","window":"5h","remaining_fraction":0.9,"reset_time":"2026-12-14T13:00:00Z"}
        ]},
        {"name":"claude","buckets":[
            {"id":"b1","name":"daily","window":"daily","remaining_fraction":2.0}
        ]}
    ]}}}"#;
    let quota = parse_antigravity_usage_json(payload, "gemini-3-pro", 5).ok_or("应解析出额度")?;
    assert_eq!(quota.updated_unix_ms, 5);
    // 活动模型是 gemini：Gemini 组在前，组内 5h 先于 7d。
    assert_eq!(quota.windows[0].label, "Gemini 5h");
    assert_eq!(quota.windows[0].used_percent, 10);
    assert_eq!(quota.windows[1].label, "Gemini 7d");
    assert_eq!(quota.windows[1].used_percent, 75);
    assert_eq!(quota.windows[2].label, "Claude/GPT daily");
    // remaining_fraction 超界被夹到 1。
    assert_eq!(quota.windows[2].used_percent, 0);

    // 活动模型是 claude：第三方组排前面。
    let quota =
        parse_antigravity_usage_json(payload, "claude-opus-5-5", 0).ok_or("应解析出额度")?;
    assert_eq!(quota.windows[0].label, "Claude/GPT daily");

    assert!(parse_antigravity_usage_json(b"{}", "", 0).is_none());
    assert!(parse_antigravity_usage_json(b"", "", 0).is_none());
    Ok(())
}

#[test]
fn omp_usage_reports_and_plan_guard() -> TResult {
    let payload = br#"{"generatedAt":100,"reports":[
        {"provider":"anthropic","fetchedAt":200,"metadata":{"planType":"max"},
         "limits":[
            {"id":"a1","label":"Daily","window":{"id":"day","label":"Daily","durationMs":86400000,"resetsAt":1797227400000},
             "amount":{"used":50,"limit":100}},
            {"id":"a2","label":"Hourly","window":{"id":"h","label":"Hourly","durationMs":3600000,"resetsAt":1797227400000},
             "amount":{"usedFraction":0.25}}
         ]},
        {"provider":"openai","metadata":{"planType":"plus"},
         "limits":[{"id":"b1","label":"Weekly","amount":{"remainingFraction":0.4}}]}
    ]}"#;
    // 活动模型是 anthropic：只显示 Anthropic 自己的窗口。
    let quota =
        parse_omp_usage_json(payload, "anthropic/claude-sonnet-5-5", 0).ok_or("应解析出额度")?;
    assert_eq!(quota.plan, "max");
    // 组内按 durationMs 升序：1h 在前。
    assert_eq!(quota.windows[0].label, "Claude h");
    assert_eq!(quota.windows[0].used_percent, 25);
    assert_eq!(quota.windows[1].label, "Claude day");
    assert_eq!(quota.windows.len(), 2);
    let other = parse_omp_usage_json(payload, "openai/model", 0).ok_or("OpenAI")?;
    assert_eq!(other.windows.len(), 1);
    assert_eq!(other.windows[0].used_percent, 60);
    assert!(parse_omp_usage_json(payload, "openai-codex/model", 0).is_none());
    let ambiguous = br#"{"reports":[{"provider":"p","metadata":{"planType":"one"}},{"provider":"p","metadata":{"planType":"two"}}]}"#;
    assert!(parse_omp_usage_json(ambiguous, "p/model", 0).is_none());
    let partial = br#"{"reports":[{"provider":"p","metadata":{"planType":"one"}}],"accountsWithoutUsage":[{"provider":"p"}]}"#;
    assert!(parse_omp_usage_json(partial, "p/model", 0).is_none());
    assert!(parse_omp_usage_json(payload, "/model", 0).is_none());

    // 全局选择器（无模型）且有多份报告：不敢宣称套餐名。
    let quota = parse_omp_usage_json(payload, "", 0).ok_or("应解析出额度")?;
    assert_eq!(quota.plan, "");
    // updated 取报告里最大的 fetchedAt。
    assert_eq!(quota.updated_unix_ms, 200);

    assert!(parse_omp_usage_json(br#"{"reports":[]}"#, "", 0).is_none());
    assert!(parse_omp_usage_json(b"", "", 0).is_none());
    Ok(())
}

#[test]
fn omp_provider_labels() {
    assert_eq!(omp_provider_label("openai-codex"), "Codex");
    assert_eq!(omp_provider_label("anthropic"), "Claude");
    assert_eq!(omp_provider_label("google-gemini"), "Gemini");
    assert_eq!(omp_provider_label("github-copilot"), "Copilot");
    assert_eq!(omp_provider_label(""), "");
    assert_eq!(omp_provider_label(" custom "), "custom");
}

#[test]
fn agy_transcript_keeps_model_boundaries_and_large_tool_results() -> TResult {
    let root = temp_dir("agy-late")?;
    let path = root.join("transcript.jsonl");
    let old = r#"{"type":"PLANNER_RESPONSE","model":"old","input_tokens":42}"#;
    let new = r#"{"type":"PLANNER_RESPONSE","model":"new"}"#;
    std::fs::write(&path, format!("{old}\n{new}\n"))?;
    let snapshot = read_transcript_snapshot("antigravity", &path);
    assert_eq!(snapshot.model, "new");
    assert!(snapshot.usage.is_none(), "旧模型的计数不能移给新模型");
    std::fs::write(&path, format!("{old}\n{}\n", "x".repeat(300_000)))?;
    let snapshot = read_transcript_snapshot("antigravity", &path);
    assert_eq!(snapshot.usage.ok_or("工具输出遮挡了用量")?.used_tokens, 42);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn antigravity_transcript_snapshot() -> TResult {
    let root = temp_dir("agy-transcript")?;
    let path = antigravity_transcript_path(&root, "conv-1").ok_or("路径应合法")?;
    let body = concat!(
        r#"{"type":"PLANNER_RESPONSE","model":"gpt-5.1-codex-high","input_tokens":10,"output_tokens":5,"cache_read_tokens":0}"#,
        "\n",
        r#"{"type":"OTHER","model":"ignored"}"#,
        "\n",
        r#"{"type":"PLANNER_RESPONSE","model":"gpt-5.1-codex-high","input_tokens":1200,"output_tokens":30,"cache_read_tokens":800}"#,
        "\n",
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, body)?;
    let snapshot = read_antigravity_transcript_snapshot(&root, "conv-1");
    assert_eq!(snapshot.model, "gpt-5.1-codex");
    assert_eq!(snapshot.thinking, "high");
    let usage = snapshot.usage.ok_or("应有用量")?;
    assert_eq!(usage.used_tokens, 2000);
    assert_eq!(usage.input_tokens, 1200);
    assert_eq!(usage.cache_read_tokens, 800);
    // gpt 模型推断不出窗口，percent 为 -1。
    assert_eq!(usage.max_tokens, 0);
    assert_eq!(usage.percent, -1);

    // 路径穿越被拒绝。
    assert!(antigravity_transcript_path(&root, "../etc").is_none());
    assert!(antigravity_transcript_path(&root, " ").is_none());
    let empty = read_antigravity_transcript_snapshot(&root, "missing");
    assert!(empty.usage.is_none() && empty.model.is_empty());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn codex_and_claude_transcript_snapshots() -> TResult {
    let root = temp_dir("snapshots")?;
    write(
        &root,
        "codex.jsonl",
        concat!(
            r#"{"type":"turn_context","payload":{"model":"gpt-6.1-codex","effort":"medium"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":200000,"last_token_usage":{"input_tokens":100,"cached_input_tokens":900,"output_tokens":7,"total_tokens":1000}}}}"#,
            "\n",
        ),
    )?;
    let snapshot = read_codex_transcript_snapshot_from_path(&root.join("codex.jsonl"));
    assert_eq!(snapshot.model, "gpt-6.1-codex");
    assert_eq!(snapshot.thinking, "medium");
    let usage = snapshot.usage.ok_or("应有用量")?;
    assert_eq!(usage.used_tokens, 1000);
    assert_eq!(usage.cache_read_tokens, 900);
    assert_eq!(usage.max_tokens, 200_000);
    assert_eq!(usage.percent, 1);

    write(
        &root,
        "claude.jsonl",
        concat!(
            r#"{"type":"assistant","message":{"model":"<synthetic>","usage":{"input_tokens":1}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"model":"claude-sonnet-5-5","usage":{"input_tokens":1000,"cache_read_input_tokens":500,"cache_creation_input_tokens":100,"output_tokens":40}}}"#,
            "\n",
        ),
    )?;
    let snapshot = read_claude_transcript_snapshot_from_path(&root.join("claude.jsonl"));
    assert_eq!(snapshot.model, "claude-sonnet-5-5");
    assert_eq!(snapshot.thinking, "");
    let usage = snapshot.usage.ok_or("应有用量")?;
    assert_eq!(usage.used_tokens, 1600);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.max_tokens, 200_000);
    assert_eq!(usage.percent, 1);

    // 按工具分派；不支持的工具有空快照。
    assert_eq!(
        read_transcript_snapshot("codex", &root.join("codex.jsonl")).model,
        "gpt-6.1-codex"
    );
    assert!(
        read_transcript_snapshot("pi", &root.join("codex.jsonl"))
            .model
            .is_empty()
    );
    // 缺失文件不 panic。
    assert!(
        read_transcript_snapshot("claude", &root.join("nope.jsonl"))
            .usage
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn raw_cache_ttl_backoff_and_background() {
    let now = Arc::new(AtomicI64::new(0));
    let cache = Arc::new(RawQuotaCache::new());
    let calls = Arc::new(AtomicU32::new(0));

    let first = cache.get(0, 60_000, 15_000, false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(b"{\"a\":1}".to_vec())
        }
    });
    assert!(first.is_none(), "首次调用返回缓存值（此时为空）");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        cache.peek().map(|cached| cached.raw),
        Some(b"{\"a\":1}".to_vec())
    );

    // TTL 内不再刷新。
    now.store(10_000, Ordering::SeqCst);
    let cached = cache.get(10_000, 60_000, 15_000, false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(b"{\"a\":2}".to_vec())
        }
    });
    assert_eq!(cached.map(|value| value.raw), Some(b"{\"a\":1}".to_vec()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 过期后刷新失败：保留旧负载。
    let cached = cache.get(70_000, 60_000, 15_000, false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            None
        }
    });
    assert_eq!(cached.map(|value| value.raw), Some(b"{\"a\":1}".to_vec()));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 退避期内不再尝试。
    cache.get(80_000, 60_000, 15_000, false, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            None
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 后台刷新：立即返回旧值，成功写入后可见。
    let cached = cache.get(100_000, 60_000, 15_000, true, {
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(b"{\"a\":3}".to_vec())
        }
    });
    assert_eq!(cached.map(|value| value.raw), Some(b"{\"a\":1}".to_vec()));
    for _ in 0..100 {
        if cache.peek().map(|value| value.raw) == Some(b"{\"a\":3}".to_vec()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        cache.peek().map(|value| value.raw),
        Some(b"{\"a\":3}".to_vec())
    );
    assert!(!cache.in_flight());
}

#[test]
fn tail_reader_keeps_last_bytes() -> TResult {
    let root = temp_dir("tail")?;
    write(&root, "big.txt", &"x".repeat(100))?;
    let tail = sidekick_core::runtime::usage::read_file_tail(&root.join("big.txt"), 10)
        .ok_or("应读到尾部")?;
    assert_eq!(tail.len(), 10);
    assert!(sidekick_core::runtime::usage::read_file_tail(&root.join("missing.txt"), 10).is_none());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn resume_context_behind_large_tool_output() -> TResult {
    let root = temp_dir("long-codex")?;
    let count = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":200000,"last_token_usage":{"total_tokens":50000}}}}"#;
    write(
        &root,
        "thread.jsonl",
        &format!("{count}\n{}\n", "x".repeat(300_000)),
    )?;
    let snap = read_codex_transcript_snapshot_from_path(&root.join("thread.jsonl"));
    assert_eq!(snap.usage.ok_or("missing context")?.percent, 25);
    std::fs::remove_dir_all(root)?;
    Ok(())
}
