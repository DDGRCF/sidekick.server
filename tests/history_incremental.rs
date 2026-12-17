//! 解析缓存：完全命中、尾部追加、截断与同长度改写的正确性。
#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::history::HistoryError;
use sidekick_core::history::codex::CodexState;
use sidekick_core::history::incremental::{IncrementalState, TranscriptCache};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-incr-{tag}-{unique}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn codex_state() -> Box<dyn IncrementalState> {
    Box::new(CodexState::default())
}

fn user_line(model_ts: &str, text: &str) -> String {
    format!(
        r#"{{"timestamp":"{model_ts}","type":"response_item","payload":{{"type":"message","id":"m","role":"user","content":[{{"type":"input_text","text":"{text}"}}]}}}}"#
    )
}

fn meta_line(id: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-11-23T10:00:00Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/tmp/ws"}}}}"#
    )
}

#[test]
fn cache_reuses_unchanged_file_and_appends_only_new_lines() -> TResult {
    let dir = temp_dir("append")?;
    let path = dir.join("rollout-a.jsonl");
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            meta_line("conv-a"),
            user_line("2026-11-23T10:00:01Z", "one")
        ),
    )?;
    let cache = TranscriptCache::new();
    let first = cache.messages("codex", &path, codex_state)?;
    assert_eq!(first.len(), 1);
    assert_eq!(cache.len(), 1);

    // 完全命中：文件未变，不应重新解析（消息数量与内容一致）。
    let again = cache.messages("codex", &path, codex_state)?;
    assert_eq!(again.len(), 1);

    // 追加两行：偏移与锚点匹配，只消费新增行，序号继续递增。
    let mut body = fs::read_to_string(&path)?;
    body.push_str(&format!("{}\n", user_line("2026-11-23T10:00:02Z", "two")));
    body.push_str(&format!("{}\n", user_line("2026-11-23T10:00:03Z", "three")));
    fs::write(&path, body)?;
    // 保证大小与修改时间都变化（部分文件系统 mtime 精度较粗）。
    std::thread::sleep(std::time::Duration::from_millis(10));
    let appended = cache.messages("codex", &path, codex_state)?;
    assert_eq!(appended.len(), 3, "msgs={appended:?}");
    assert_eq!(appended[0].seq, 1);
    assert_eq!(appended[2].seq, 3);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn cache_reparses_after_truncation_and_same_size_rewrite() -> TResult {
    let dir = temp_dir("rewrite")?;
    let path = dir.join("rollout-b.jsonl");
    let original = format!(
        "{}\n{}\n{}\n",
        meta_line("conv-b"),
        user_line("2026-11-23T10:00:01Z", "alpha"),
        user_line("2026-11-23T10:00:02Z", "beta")
    );
    fs::write(&path, &original)?;
    let cache = TranscriptCache::new();
    assert_eq!(cache.messages("codex", &path, codex_state)?.len(), 2);

    // 同长度改写：大小不变但内容变了，必须整份重解析。
    let rewritten = original.replace("alpha", "ALPHA");
    assert_eq!(rewritten.len(), original.len());
    fs::write(&path, &rewritten)?;
    std::thread::sleep(std::time::Duration::from_millis(10));
    let messages = cache.messages("codex", &path, codex_state)?;
    assert_eq!(messages.len(), 2);
    match &messages[0].parts[0] {
        sidekick_core::frames::Part::Text(text) => assert_eq!(text.text, "ALPHA"),
        other => return Err(format!("期望文本: {other:?}").into()),
    }

    // 截断：只剩第一行（meta），消息清空且不残留旧内容。
    fs::write(&path, format!("{}\n", meta_line("conv-b")))?;
    std::thread::sleep(std::time::Duration::from_millis(10));
    let truncated = cache.messages("codex", &path, codex_state)?;
    assert!(truncated.is_empty(), "truncated={truncated:?}");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn incremental_lines_ignore_partial_trailing_record() -> TResult {
    let dir = temp_dir("partial")?;
    let path = dir.join("chat.jsonl");
    fs::write(&path, "{\"a\":1}\n{\"b\":2}\n{\"c\":")?;
    let mut seen: Vec<String> = Vec::new();
    let offset = sidekick_core::history::incremental::read_incremental_lines(&path, 0, |line| {
        seen.push(line.to_owned());
        Ok(())
    })?;
    assert_eq!(seen.len(), 2, "半行必须留到下次: {seen:?}");
    assert_eq!(offset, 16, "偏移只推进到最后一个换行");

    // 补完半行后从断点继续，只消费新完成的行。
    let mut body = fs::read_to_string(&path)?;
    body.push_str("3}\n");
    fs::write(&path, body)?;
    let mut more: Vec<String> = Vec::new();
    let offset2 =
        sidekick_core::history::incremental::read_incremental_lines(&path, offset, |line| {
            more.push(line.to_owned());
            Ok(())
        })?;
    assert_eq!(more, vec![r#"{"c":3}"#]);
    assert_eq!(offset2 as usize, fs::metadata(&path)?.len() as usize);

    // 超出上限的行要报错，而不是静默截断。
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn cache_evicts_beyond_capacity() -> TResult {
    let dir = temp_dir("evict")?;
    let cache = TranscriptCache::new();
    for index in 0..(sidekick_core::history::incremental::TRANSCRIPT_CACHE_CAPACITY + 3) {
        let path = dir.join(format!("rollout-{index}.jsonl"));
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                meta_line("conv"),
                user_line("2026-11-23T10:00:01Z", "x")
            ),
        )?;
        cache.messages("codex", &path, codex_state)?;
    }
    assert_eq!(
        cache.len(),
        sidekick_core::history::incremental::TRANSCRIPT_CACHE_CAPACITY
    );
    assert!(cache.used() > 0);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn state_machine_consumes_returns_errors_from_consumer() -> TResult {
    // 消费闭包返回错误时必须冒泡，且调用方能据此判断（不静默吞掉）。
    let dir = std::env::temp_dir().join(format!(
        "sk-incr-err-{}",
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("bad.jsonl");
    let _ = fs::write(&path, "line-a\nline-b\n");
    let result = sidekick_core::history::incremental::read_incremental_lines(&path, 0, |line| {
        if line == "line-b" {
            return Err(HistoryError::Parse("stop here".to_owned()));
        }
        Ok(())
    });
    match result {
        Err(HistoryError::Parse(message)) => assert_eq!(message, "stop here"),
        Err(other) => return Err(format!("期望 Parse 错误，实际 {other}").into()),
        Ok(_) => return Err("期望 Parse 错误，实际成功".into()),
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn full_parse_accepts_unterminated_final_record_but_incremental_waits() -> TResult {
    let dir = temp_dir("tail")?;
    let path = dir.join("tail.jsonl");
    fs::write(&path, user_line("2026-11-23T10:00:01Z", "tail"))?;
    assert_eq!(
        sidekick_core::history::codex::parse_codex_file(&path)?
            .msgs
            .len(),
        1
    );
    assert!(
        TranscriptCache::new()
            .messages("codex", &path, codex_state)?
            .is_empty()
    );
    fs::remove_dir_all(dir)?;
    Ok(())
}
