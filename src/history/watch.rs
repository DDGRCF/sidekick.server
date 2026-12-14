//! 消息轮询订阅（对照基线 `watch.go` 与各 Provider 的 `Watch`）。
//!
//! 基线用 fsnotify + 短 ticker 双保险；这里只保留轮询，理由：轮询不引入新依赖、
//! 不会漏掉 inode 替换/WAL 提交这类 fsnotify 覆盖不全的事件，代价是延迟等于一个
//! 轮询周期（默认 120ms，与 Devin 的基线节奏一致）。
//!
//! 语义与基线一致：
//! - 消息 id 前缀被改写或数量变少（截断、换分支、主链切换）→ 先发 `Reset`；
//! - 其余情况只补发「新增或内容变化」的消息，并回看 16 条以避免漏掉同 seq 改写；
//! - 读取失败发 `Error` 事件并继续下一轮，不静默吞掉。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::frames::Message;
use crate::history::HistoryError;

/// 默认轮询周期。
pub const DEFAULT_POLL: Duration = Duration::from_millis(120);
/// 事件队列上限（与基线 channel 缓冲 32 一致）。
const EVENT_CAPACITY: usize = 32;
/// 回看条数：消息变多时从 `已发送条数 - 16` 开始比对。
const REWIND: usize = 16;
/// 触发回看所需的最小消息量。
const REWIND_MIN_MESSAGES: usize = 24;
/// 触发回看所需的最小已发送量。
const REWIND_MIN_SENT: usize = 16;

/// 订阅事件。
#[derive(Clone, Debug, PartialEq)]
pub enum WatchEvent {
    /// 新增或内容变化的已提交消息。
    Message(Box<Message>),
    /// 历史被重写（截断、换分支、主链切换），客户端需丢弃缓存并重拉。
    Reset,
    /// 读取失败的原因（字符串化，避免把错误类型泄漏到跨线程边界）。
    Error(String),
}

/// 订阅句柄：丢弃或调用 [`WatchReceiver::close`] 后后台线程退出。
pub struct WatchReceiver {
    receiver: Receiver<WatchEvent>,
    stop: Arc<AtomicBool>,
}

impl WatchReceiver {
    /// 等待下一个事件；超时返回 `None`。
    pub fn recv_timeout(&self, timeout: Duration) -> Option<WatchEvent> {
        match self.receiver.recv_timeout(timeout) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    /// 停止后台轮询（幂等）。
    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for WatchReceiver {
    fn drop(&mut self) {
        self.close();
    }
}

/// 计算消息摘要（用编码后的 wire 字节做 SHA-256），用于检测同 seq 改写。
fn digest(message: &Message) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(message.encode());
    hasher.finalize().into()
}

/// 开始轮询：`load` 返回当前全部消息（已按主链排好序）。
///
/// `load` 在后台线程按 `poll` 周期反复调用，因此必须只做只读操作。
pub fn watch_messages<S>(load: S, poll: Duration) -> WatchReceiver
where
    S: Fn() -> Result<Vec<Message>, HistoryError> + Send + 'static,
{
    let (sender, receiver) = sync_channel::<WatchEvent>(EVENT_CAPACITY);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut previous_ids: Vec<String> = Vec::new();
        let mut last_error: Option<String> = None;
        let mut sent: std::collections::HashMap<u64, [u8; 32]> = std::collections::HashMap::new();
        let mut initialised = false;
        loop {
            if thread_stop.load(Ordering::SeqCst) {
                return;
            }
            match load() {
                Ok(messages) => {
                    last_error = None;
                    let ids: Vec<String> =
                        messages.iter().map(|message| message.id.clone()).collect();
                    let prefix_matches = ids.len() >= previous_ids.len()
                        && previous_ids
                            .iter()
                            .zip(ids.iter())
                            .all(|(previous, current)| previous == current);
                    let truncated =
                        initialised && (!prefix_matches || messages.len() < previous_ids.len());
                    if truncated {
                        sent.clear();
                        if sender.send(WatchEvent::Reset).is_err() {
                            return;
                        }
                    }
                    let start = if !truncated
                        && messages.len() > REWIND_MIN_MESSAGES
                        && previous_ids.len() > REWIND_MIN_SENT
                    {
                        previous_ids.len() - REWIND
                    } else {
                        0
                    };
                    for message in messages.iter().skip(start) {
                        let current = digest(message);
                        let unchanged = sent
                            .get(&message.seq)
                            .map(|previous| *previous == current)
                            .unwrap_or(false);
                        if unchanged {
                            continue;
                        }
                        sent.insert(message.seq, current);
                        if sender
                            .send(WatchEvent::Message(Box::new(message.clone())))
                            .is_err()
                        {
                            return;
                        }
                    }
                    previous_ids = ids;
                    initialised = true;
                }
                Err(err) => {
                    let text = err.to_string();
                    // 同一错误只发一次：文件被删或库被移走后不该每轮刷屏。
                    if last_error.as_deref() != Some(text.as_str()) {
                        if sender.send(WatchEvent::Error(text.clone())).is_err() {
                            return;
                        }
                        last_error = Some(text);
                    }
                    // 读失败不等于历史变了：保持既有基线，等下一轮重试。
                    initialised = true;
                }
            }
            std::thread::sleep(poll);
        }
    });
    WatchReceiver { receiver, stop }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{Message, Part, Role, TextPart};

    fn message(seq: u64, id: &str, text: &str) -> Message {
        Message {
            seq,
            id: id.to_owned(),
            role: Role::Assistant,
            parts: vec![Part::Text(TextPart {
                text: text.to_owned(),
            })],
            ..Default::default()
        }
    }

    fn emitter(state: Arc<std::sync::Mutex<Vec<Message>>>) -> WatchReceiver {
        watch_messages(
            move || Ok(state.lock().map(|guard| guard.clone()).unwrap_or_default()),
            Duration::from_millis(10),
        )
    }

    #[test]
    fn emits_new_messages_and_resets_on_truncation() -> Result<(), Box<dyn std::error::Error>> {
        let state = Arc::new(std::sync::Mutex::new(vec![message(1, "m1", "one")]));
        let watch = emitter(Arc::clone(&state));
        // 首轮会把已有消息全部发出。
        let mut seen = 0;
        while seen < 1 {
            match watch.recv_timeout(Duration::from_secs(2)) {
                Some(WatchEvent::Message(_)) => seen += 1,
                Some(WatchEvent::Error(err)) => return Err(err.into()),
                Some(WatchEvent::Reset) => return Err("首轮不应 reset".into()),
                None => return Err("等待首轮消息超时".into()),
            }
        }
        // 追加一条：只补发新增。
        state
            .lock()
            .map_err(|_| "锁中毒")?
            .push(message(2, "m2", "two"));
        match watch.recv_timeout(Duration::from_secs(2)) {
            Some(WatchEvent::Message(message)) => assert_eq!(message.seq, 2),
            Some(WatchEvent::Error(err)) => return Err(err.into()),
            Some(WatchEvent::Reset) => return Err("追加不应 reset".into()),
            None => return Err("等待追加消息超时".into()),
        }
        // 截断到 1 条：必须先 Reset（先到的若仍是消息则继续等到 Reset）。
        state.lock().map_err(|_| "锁中毒")?.truncate(1);
        let mut saw_reset = false;
        for _ in 0..100 {
            match watch.recv_timeout(Duration::from_millis(100)) {
                Some(WatchEvent::Reset) => {
                    saw_reset = true;
                    break;
                }
                Some(WatchEvent::Error(err)) => return Err(err.into()),
                Some(WatchEvent::Message(_)) | None => {}
            }
        }
        assert!(saw_reset, "截断后必须收到 reset");
        watch.close();
        Ok(())
    }

    #[test]
    fn reports_load_errors_without_dying() -> Result<(), Box<dyn std::error::Error>> {
        let attempts = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&attempts);
        let watch = watch_messages(
            move || {
                if flag.swap(false, Ordering::SeqCst) {
                    Err(HistoryError::Parse("boom".to_owned()))
                } else {
                    Ok(vec![message(1, "m1", "ok")])
                }
            },
            Duration::from_millis(10),
        );
        match watch.recv_timeout(Duration::from_secs(2)) {
            Some(WatchEvent::Error(message)) => assert!(message.contains("boom")),
            other => return Err(format!("期望错误事件，实际 {other:?}").into()),
        }
        match watch.recv_timeout(Duration::from_secs(2)) {
            Some(WatchEvent::Message(message)) => assert_eq!(message.seq, 1),
            other => return Err(format!("错误后应继续轮询，实际 {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn same_sequence_rewrite_is_reemitted() -> Result<(), Box<dyn std::error::Error>> {
        let state = Arc::new(std::sync::Mutex::new(vec![message(1, "m1", "before")]));
        let watch = emitter(Arc::clone(&state));
        match watch.recv_timeout(Duration::from_secs(2)) {
            Some(WatchEvent::Message(message)) => assert_eq!(message.seq, 1),
            other => return Err(format!("期望首条消息，实际 {other:?}").into()),
        }
        // 同 id 同 seq 但正文改写：摘要变化必须重发。
        {
            let mut guard = state.lock().map_err(|_| "锁中毒")?;
            guard[0] = message(1, "m1", "after");
        }
        let rewritten = watch.recv_timeout(Duration::from_secs(2));
        match rewritten {
            Some(WatchEvent::Message(message)) => match &message.parts[0] {
                crate::frames::Part::Text(text) => assert_eq!(text.text, "after"),
                other => return Err(format!("期望文本: {other:?}").into()),
            },
            Some(WatchEvent::Reset) => return Err("同 id 改写不应 reset".into()),
            Some(WatchEvent::Error(err)) => return Err(err.into()),
            None => return Err("等待改写消息超时".into()),
        }
        Ok(())
    }
}
