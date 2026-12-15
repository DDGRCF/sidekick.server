//! 同一历史源的并发读取合并与不同源并行。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sidekick_core::frames::Message;
use sidekick_core::history::HistoryError;
use sidekick_core::history::incremental::{IncrementalState, TranscriptCache};

type TResult = Result<(), Box<dyn std::error::Error>>;

/// 每行一条消息的极简状态机（只用于并发计数）。
#[derive(Default)]
struct CountingState {
    lines: usize,
}

impl IncrementalState for CountingState {
    fn prepare_append(&mut self) {}

    fn consume(&mut self, line: &str) -> Result<(), HistoryError> {
        if !line.trim().is_empty() {
            self.lines += 1;
        }
        Ok(())
    }

    fn snapshot(&mut self) -> Vec<Message> {
        (1..=self.lines as u64)
            .map(|seq| Message {
                seq,
                id: format!("m{seq}"),
                ..Default::default()
            })
            .collect()
    }
}

fn temp_dir(tag: &str) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("sk-conc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_lines(path: &std::path::Path, count: usize) -> TResult {
    let mut body = String::new();
    for index in 0..count {
        body.push_str(&format!("line-{index}\n"));
    }
    std::fs::write(path, body)?;
    Ok(())
}

#[test]
fn concurrent_reads_of_one_transcript_parse_once() -> TResult {
    let dir = temp_dir("one")?;
    let path = dir.join("a.jsonl");
    write_lines(&path, 2000)?;

    let cache = Arc::new(TranscriptCache::new());
    let factories = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let cache = Arc::clone(&cache);
        let factories = Arc::clone(&factories);
        let barrier = Arc::clone(&barrier);
        let path = path.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            cache.messages("codex", &path, || {
                factories.fetch_add(1, Ordering::SeqCst);
                Box::new(CountingState::default())
            })
        }));
    }
    let mut lengths = Vec::new();
    for handle in handles {
        let messages = handle.join().map_err(|_| "thread panicked")?;
        lengths.push(messages?.len());
    }
    assert_eq!(lengths, vec![2000, 2000, 2000, 2000]);
    assert_eq!(
        factories.load(Ordering::SeqCst),
        1,
        "同一文件并发读取只允许一次解析"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn distinct_transcripts_parse_independently() -> TResult {
    let dir = temp_dir("two")?;
    let path_a = dir.join("a.jsonl");
    let path_b = dir.join("b.jsonl");
    write_lines(&path_a, 1000)?;
    write_lines(&path_b, 1500)?;

    let cache = Arc::new(TranscriptCache::new());
    let factories = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for (path, expected) in [(path_a.clone(), 1000usize), (path_b.clone(), 1500usize)] {
        let cache = Arc::clone(&cache);
        let factories = Arc::clone(&factories);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            cache
                .messages("codex", &path, || {
                    factories.fetch_add(1, Ordering::SeqCst);
                    Box::new(CountingState::default())
                })
                .map(|messages| (messages.len(), expected))
        }));
    }
    for handle in handles {
        let (len, expected) = handle.join().map_err(|_| "thread panicked")??;
        assert_eq!(len, expected);
    }
    assert_eq!(factories.load(Ordering::SeqCst), 2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
