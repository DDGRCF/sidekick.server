//! 解析结果缓存与增量行读取（对照基线 `incremental.go` 与 `fast_index.go`
//! 的 `transcriptLRUCache`）。
//!
//! 每次翻页都整份解析几 MB 的 transcript 太浪费：缓存按「文件大小 + 修改时间」
//! 校验，命中后直接复用消息；文件只在尾部追加时（inode 未变、大小变大、断点前
//! 256 字节锚点未变）把状态机从句柄处继续消费新增的完整行。截断、替换文件或
//! 同长度改写都会让校验失败，触发整份重解析。
//!
//! 缓存是实例状态，不读进程全局。

use std::collections::HashMap;
use std::io::BufRead;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::frames::{Message, Part, ToolCallStatus};
use crate::history::HistoryError;

/// 缓存条目上限（与基线 `transcriptCacheCapacity` 一致）。
pub const TRANSCRIPT_CACHE_CAPACITY: usize = 16;
/// 缓存体积上限（与基线 `transcriptCacheBudget` 一致，24 MiB）。
pub const TRANSCRIPT_CACHE_BUDGET: i64 = 24 << 20;
/// 断点锚点长度。
const ANCHOR_BYTES: u64 = 256;
/// 单行上限（与基线 scanner 缓冲一致）。
pub(super) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// 可增量消费的解析状态。
pub trait IncrementalState: Send {
    /// 返回可移交给缓存的原始消息缓冲区。树形或需要重建的记录返回 None。
    fn message_buffer(&mut self) -> Option<&mut Vec<Message>> {
        None
    }
    /// 消费一个完整行（已去掉首尾空白）。
    ///
    /// # Errors
    /// 行内容无法解析且不该被跳过时返回错误。
    fn consume(&mut self, line: &str) -> Result<(), HistoryError>;
    /// 取独立快照，保留解析状态。可移交缓冲区的解析器由缓存直接接管正文。
    fn snapshot(&mut self) -> Vec<Message>;
}

// 调用状态由后续结果推导。追加前恢复原始值，避免重复 call_id 或跨页结果错误配对。
type OriginalStatus = (usize, usize, ToolCallStatus);
fn capture(state: &mut dyn IncrementalState) -> (Arc<Vec<Message>>, Vec<OriginalStatus>) {
    let Some(buffer) = state.message_buffer() else {
        return (Arc::new(state.snapshot()), Vec::new());
    };
    let mut messages = std::mem::take(buffer);
    let mut original = Vec::new();
    for (row, message) in messages.iter().enumerate() {
        for (column, part) in message.parts.iter().enumerate() {
            if let Part::ToolCall(call) = part {
                original.push((row, column, call.status));
            }
        }
    }
    super::tool_status::reconcile_tool_call_statuses(&mut messages);
    (Arc::new(messages), original)
}

fn restore(
    state: &mut dyn IncrementalState,
    messages: Arc<Vec<Message>>,
    original: Vec<OriginalStatus>,
) {
    if let Some(buffer) = state.message_buffer() {
        // 若有并发读者仍持有旧版本，只有此时需要复制。
        *buffer = Arc::unwrap_or_clone(messages);
        for (row, column, status) in original {
            if let Part::ToolCall(call) = &mut buffer[row].parts[column] {
                call.status = status;
            }
        }
    }
}

struct CacheEntry {
    touched: Instant,
    original: Vec<OriginalStatus>,
    messages: Arc<Vec<Message>>,
    state: Option<Box<dyn IncrementalState>>,
    size: i64,
    mod_nano: i64,
    inode: u64,
    offset: u64,
    anchor: Vec<u8>,
    cost: i64,
}

impl std::fmt::Debug for CacheEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheEntry")
            .field("messages", &self.messages.len())
            .field("size", &self.size)
            .field("mod_nano", &self.mod_nano)
            .field("inode", &self.inode)
            .field("offset", &self.offset)
            .field("cost", &self.cost)
            .finish()
    }
}

/// 在途解析门：`(完成标志, 条件变量)`。
type InflightGate = Arc<(Mutex<bool>, std::sync::Condvar)>;

/// 解析结果 LRU 缓存。
#[derive(Debug, Default)]
pub struct TranscriptCache {
    inner: Mutex<CacheInner>,
    /// 同一历史源的在途解析：并发读取合并为一次解析。
    inflight: Mutex<HashMap<String, InflightGate>>,
}

#[derive(Debug, Default)]
struct CacheInner {
    entries: HashMap<String, CacheEntry>,
    /// 访问顺序，最近使用在前。
    order: Vec<String>,
    used: i64,
}

impl TranscriptCache {
    /// 创建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前缓存条目数。
    pub fn len(&self) -> usize {
        lock(&self.inner).entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 当前估算占用字节数。
    pub fn used(&self) -> i64 {
        lock(&self.inner).used
    }

    /// 读取（或解析并缓存）一个 transcript 的消息。
    ///
    /// `new_state` 提供该 Provider 的增量状态机；追加路径会沿用缓存中的状态，
    /// 因此新消息的序号从原有序号继续。
    ///
    /// # Errors
    /// 文件读取或行消费失败时返回错误，且不会把半份结果写进缓存。
    pub fn messages<F>(
        &self,
        provider: &str,
        path: &Path,
        new_state: F,
    ) -> Result<Vec<Message>, HistoryError>
    where
        F: FnOnce() -> Box<dyn IncrementalState>,
    {
        self.snapshot(provider, path, new_state)
            .map(Arc::unwrap_or_clone)
    }

    pub(super) fn snapshot<F>(
        &self,
        provider: &str,
        path: &Path,
        new_state: F,
    ) -> Result<Arc<Vec<Message>>, HistoryError>
    where
        F: FnOnce() -> Box<dyn IncrementalState>,
    {
        self.cached(provider, path, |key| {
            self.parse_snapshot(key, path, new_state)
        })
    }

    // 树形 JSONL 追加也可能切换分支，只缓存最终消息，不保留整棵树。
    pub(super) fn tree_snapshot(
        &self,
        provider: &str,
        path: &Path,
    ) -> Result<Arc<Vec<Message>>, HistoryError> {
        self.cached(provider, path, |key| {
            let meta = std::fs::metadata(path)?;
            let messages = Arc::new(super::tree::parse_tree_file(path)?.msgs);
            let cost = estimate_cost(key, &[], &messages);
            self.put(
                key.to_owned(),
                CacheEntry {
                    touched: Instant::now(),
                    messages: Arc::clone(&messages),
                    original: Vec::new(),
                    state: None,
                    size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
                    mod_nano: mtime_nanos(&meta),
                    inode: inode_of(&meta),
                    offset: 0,
                    anchor: Vec::new(),
                    cost,
                },
            );
            Ok(messages)
        })
    }

    fn cached(
        &self,
        provider: &str,
        path: &Path,
        load: impl FnOnce(&str) -> Result<Arc<Vec<Message>>, HistoryError>,
    ) -> Result<Arc<Vec<Message>>, HistoryError> {
        let key = format!("{provider}\u{0}{}", path.display());
        loop {
            if let Some(messages) = self.peek(&key, path)? {
                return Ok(messages);
            }
            let (gate, owner) = self.acquire(&key);
            if owner {
                let result = load(&key);
                self.release(&key, &gate);
                return result;
            }
            try_wait(&gate);
        }
    }

    /// 只查缓存（不触发解析）。
    fn peek(&self, key: &str, path: &Path) -> Result<Option<Arc<Vec<Message>>>, HistoryError> {
        let meta = std::fs::metadata(path)?;
        let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
        let mod_nano = mtime_nanos(&meta);
        let inode = inode_of(&meta);
        Ok(self.hit(key, size, mod_nano, inode))
    }

    fn acquire(&self, key: &str) -> (InflightGate, bool) {
        let mut inflight = lock(&self.inflight);
        if let Some(gate) = inflight.get(key) {
            return (Arc::clone(gate), false);
        }
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        inflight.insert(key.to_owned(), Arc::clone(&gate));
        (gate, true)
    }

    fn release(&self, key: &str, gate: &InflightGate) {
        lock(&self.inflight).remove(key);
        let (done_lock, condvar) = &**gate;
        if let Ok(mut done) = done_lock.lock() {
            *done = true;
        }
        condvar.notify_all();
    }

    fn parse_snapshot<F>(
        &self,
        key: &str,
        path: &Path,
        new_state: F,
    ) -> Result<Arc<Vec<Message>>, HistoryError>
    where
        F: FnOnce() -> Box<dyn IncrementalState>,
    {
        let meta = std::fs::metadata(path)?;
        let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
        let mod_nano = mtime_nanos(&meta);
        let inode = inode_of(&meta);

        // 1) 完全命中：文件没有变化。
        if let Some(messages) = self.hit(key, size, mod_nano, inode) {
            return Ok(messages);
        }

        // 2) 追加：把条目取出（独占状态机），校验锚点后只消费新增行。
        if let Some(mut entry) = self.take_for_append(key, inode, size) {
            let anchor_now = read_anchor(path, entry.offset);
            if anchor_now == entry.anchor {
                let state = entry
                    .state
                    .as_mut()
                    .ok_or_else(|| HistoryError::Parse("missing incremental state".into()))?;
                restore(state.as_mut(), entry.messages, entry.original);
                let offset =
                    read_incremental_lines(path, entry.offset, |line| state.consume(line))?;
                let (messages, original) = capture(state.as_mut());
                let anchor = read_anchor(path, offset);
                let cost = estimate_cost(key, &anchor, &messages)
                    + std::mem::size_of_val(original.as_slice()) as i64;
                self.put(
                    key.to_owned(),
                    CacheEntry {
                        touched: Instant::now(),
                        messages: messages.clone(),
                        original,
                        state: entry.state,
                        size,
                        mod_nano,
                        inode,
                        offset,
                        anchor,
                        cost,
                    },
                );
                return Ok(messages);
            }
        }

        // 3) 冷启动、截断或同长度改写：整份解析。
        let mut state = new_state();
        let offset = read_incremental_lines(path, 0, |line| state.consume(line))?;
        let (messages, original) = capture(state.as_mut());
        let anchor = read_anchor(path, offset);
        let cost = estimate_cost(key, &anchor, &messages)
            + std::mem::size_of_val(original.as_slice()) as i64;
        self.put(
            key.to_owned(),
            CacheEntry {
                touched: Instant::now(),
                messages: messages.clone(),
                original,
                state: Some(state),
                size,
                mod_nano,
                inode,
                offset,
                anchor,
                cost,
            },
        );
        Ok(messages)
    }

    fn hit(&self, key: &str, size: i64, mod_nano: i64, inode: u64) -> Option<Arc<Vec<Message>>> {
        let mut inner = lock(&self.inner);
        let entry = inner.entries.get_mut(key)?;
        if entry.inode != inode || entry.size != size || entry.mod_nano != mod_nano {
            return None;
        }
        entry.touched = Instant::now();
        let messages = entry.messages.clone();
        inner.order.retain(|item| item != key);
        inner.order.insert(0, key.to_owned());
        Some(messages)
    }

    fn take_for_append(&self, key: &str, inode: u64, size: i64) -> Option<CacheEntry> {
        let mut inner = lock(&self.inner);
        let entry = inner.entries.get(key)?;
        entry.state.as_ref()?;
        if entry.inode != 0 && inode != 0 && entry.inode != inode {
            return None;
        }
        if size <= entry.size {
            return None;
        }
        if size <= i64::try_from(entry.offset).unwrap_or(i64::MAX) {
            return None;
        }
        let entry = inner.entries.remove(key)?;
        inner.order.retain(|item| item != key);
        inner.used -= entry.cost;
        Some(entry)
    }

    // 历史列表仍在使用时也释放长时间没有被翻页的正文。外部 Arc 快照继续有效。
    pub(super) fn expire(&self, now: Instant, idle: Duration) {
        let mut inner = lock(&self.inner);
        let mut retired = Vec::new();
        let CacheInner {
            entries,
            order,
            used,
        } = &mut *inner;
        order.retain(|key| {
            if entries
                .get(key)
                .is_some_and(|e| now.saturating_duration_since(e.touched) >= idle)
                && let Some(entry) = entries.remove(key)
            {
                *used -= entry.cost;
                retired.push(entry);
                return false;
            }
            true
        });
        drop(inner);
        drop(retired);
    }

    fn put(&self, key: String, entry: CacheEntry) {
        let cost = entry.cost;
        if cost > TRANSCRIPT_CACHE_BUDGET {
            let mut inner = lock(&self.inner);
            if let Some(previous) = inner.entries.remove(&key) {
                inner.used -= previous.cost;
                inner.order.retain(|item| item != &key);
            }
            return;
        }
        let mut inner = lock(&self.inner);
        inner.order.retain(|item| item != &key);
        inner.order.insert(0, key.clone());
        if let Some(previous) = inner.entries.insert(key, entry) {
            inner.used -= previous.cost;
        }
        inner.used += cost;
        while inner.order.len() > 1
            && (inner.order.len() > TRANSCRIPT_CACHE_CAPACITY
                || inner.used > TRANSCRIPT_CACHE_BUDGET)
        {
            let Some(oldest) = inner.order.pop() else {
                break;
            };
            if let Some(removed) = inner.entries.remove(&oldest) {
                inner.used -= removed.cost;
            }
        }
    }
}

fn try_wait(gate: &InflightGate) {
    let (done_lock, condvar) = &**gate;
    let mut done = match done_lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    while !*done {
        done = condvar
            .wait(done)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn mtime_nanos(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn inode_of(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

fn read_anchor(path: &Path, offset: u64) -> Vec<u8> {
    if offset == 0 {
        return Vec::new();
    }
    let start = offset.saturating_sub(ANCHOR_BYTES);
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buffer = vec![0u8; usize::try_from(offset - start).unwrap_or(0)];
    match file.read_exact(&mut buffer) {
        Ok(()) => buffer,
        Err(_) => Vec::new(),
    }
}

pub(crate) fn estimate_cost(key: &str, anchor: &[u8], messages: &[Message]) -> i64 {
    let mut cost = i64::try_from(key.len() + anchor.len()).unwrap_or(0);
    for message in messages {
        cost += i64::try_from(message.encoded_len()).unwrap_or(0)
            + 160
            + 128 * message.parts.len() as i64;
    }
    cost
}

/// 从 `offset` 起只消费以换行结尾的完整行，返回新偏移。
///
/// 末尾未换行的半行留在断点之后，等它写完再消费。
///
/// # Errors
/// 读取失败或单行超过 16 MiB 时返回错误。
pub fn read_incremental_lines(
    path: &Path,
    offset: u64,
    consume: impl FnMut(&str) -> Result<(), HistoryError>,
) -> Result<u64, HistoryError> {
    read_lines(path, offset, false, consume)
}

// 增量读取只接受完整行。一次性解析也读取没有换行符的末条记录。
pub(super) fn read_lines(
    path: &Path,
    offset: u64,
    include_tail: bool,
    mut consume: impl FnMut(&str) -> Result<(), HistoryError>,
) -> Result<u64, HistoryError> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = Vec::new();
    let mut reader = std::io::BufReader::new(file);
    let mut consumed = offset;
    loop {
        raw.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE_BYTES as u64 + 2)
            .read_until(b'\n', &mut raw)?;
        let complete = raw.last() == Some(&b'\n');
        if n > MAX_LINE_BYTES + usize::from(complete) {
            return Err(HistoryError::Parse(format!(
                "jsonl line exceeds {MAX_LINE_BYTES} bytes"
            )));
        }
        if n == 0 || (!complete && !include_tail) {
            break;
        }
        let text = String::from_utf8_lossy(&raw);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            consume(trimmed)?;
        }
        consumed += n as u64;
    }
    Ok(consumed)
}

#[test]
fn leased_history_restores_raw_calls_without_mutating_readers() -> Result<(), HistoryError> {
    use crate::frames::{Role, ToolCallPart, ToolResultPart};
    let mut state = super::codex::CodexState::default();
    state.parsed.msgs.push(Message {
        role: Role::Assistant,
        parts: vec![Part::ToolCall(ToolCallPart {
            call_id: "x".into(),
            name: "edit".into(),
            status: ToolCallStatus::Pending,
            ..Default::default()
        })],
        ..Default::default()
    });
    let (first, original) = capture(&mut state);
    assert!(state.parsed.msgs.is_empty());
    let status = |rows: &[Message]| match &rows[0].parts[0] {
        Part::ToolCall(call) => Some(call.status),
        _ => None,
    };
    assert_eq!(status(&first), Some(ToolCallStatus::Running));
    restore(&mut state, first.clone(), original);
    assert_eq!(status(&state.parsed.msgs), Some(ToolCallStatus::Pending));
    state.parsed.msgs.push(Message {
        parts: vec![Part::ToolResult(ToolResultPart {
            call_id: "x".into(),
            is_error: true,
            ..Default::default()
        })],
        ..Default::default()
    });
    let (second, original) = capture(&mut state);
    assert_eq!(status(&second), Some(ToolCallStatus::Failed));
    assert_eq!(status(&first), Some(ToolCallStatus::Running));
    let allocation = second.as_ptr();
    restore(&mut state, second, original);
    assert_eq!(state.parsed.msgs.as_ptr(), allocation);
    Ok(())
}

#[test]
fn cold_body_expires_without_invalidating_reader() {
    let c = TranscriptCache::new();
    let start = Instant::now();
    let messages = Arc::new(vec![Message {
        id: "held".into(),
        ..Default::default()
    }]);
    for (key, touched) in [("old", start), ("hot", start + Duration::from_secs(60))] {
        c.put(
            key.into(),
            CacheEntry {
                touched,
                messages: messages.clone(),
                original: vec![],
                state: None,
                size: 1,
                mod_nano: 2,
                inode: 3,
                offset: 0,
                anchor: vec![],
                cost: 1024,
            },
        );
    }
    c.expire(start + Duration::from_secs(90), Duration::from_secs(90));
    assert_eq!((c.len(), c.used()), (1, 1024));
    assert!(c.hit("old", 1, 2, 3).is_none());
    assert!(c.hit("hot", 1, 2, 3).is_some());
    assert_eq!(messages[0].id, "held");
}
