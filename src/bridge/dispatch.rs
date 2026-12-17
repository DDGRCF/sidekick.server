//! 帧串行化分派（对照基线 `dispatch.go`）。
//!
//! 共享同一「顺序键」的帧串行执行，互不相关的帧并发执行。Noise 读循环按解密
//! 顺序同步调用处理器，所以同一键上的入队顺序就是手机的发送顺序；回复靠
//! `reply_to` 关联，可以乱序完成。
//!
//! 没有它的话，一个慢 RPC（恢复会话、扫历史）会阻塞同一连接上的所有其它请求：
//! 读循环无法前进到下一帧，手机端就会看到随机的 RPC 超时，而用户的重试又可能
//! 把操作执行两次。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::frames::{Frame, FrameBody};

/// 顺序键分隔符（基线 `\x00`）。
const SEP: char = '\u{0}';

/// 分派任务闭包。
pub type DispatchJob = Arc<dyn Fn() + Send + Sync>;

/// 顺序键 → 待执行任务队列。
type KeyQueues = Arc<Mutex<HashMap<String, Vec<DispatchJob>>>>;

/// 按顺序键分派任务。
#[derive(Default)]
pub struct FrameDispatcher {
    queues: KeyQueues,
    draining: Arc<Mutex<Vec<String>>>,
}

impl FrameDispatcher {
    /// 新建分派器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 执行任务：空键完全并发，非空键按 FIFO 串行。
    ///
    /// 同一键的排空线程在队列为空时退出并移除队列；删除只在队列为空时发生，
    /// 因此并发的 `dispatch` 要么看到旧队列追加、要么在删除后新建，任务不会丢。
    pub fn dispatch(&self, key: &str, job: Box<dyn Fn() + Send + Sync>) {
        if key.is_empty() {
            std::thread::spawn(job);
            return;
        }
        let job = Arc::from(job);
        let mut spawn_drainer = false;
        {
            let mut queues = lock(&self.queues);
            let queue = queues.entry(key.to_owned()).or_default();
            queue.push(Arc::clone(&job));
            let mut draining = lock(&self.draining);
            if !draining.iter().any(|active| active == key) {
                draining.push(key.to_owned());
                spawn_drainer = true;
            }
        }
        if spawn_drainer {
            let queues = Arc::clone(&self.queues);
            let draining = Arc::clone(&self.draining);
            let key = key.to_owned();
            std::thread::spawn(move || {
                loop {
                    let next = {
                        let mut queues = lock(&queues);
                        let Some(queue) = queues.get_mut(&key) else {
                            return;
                        };
                        if queue.is_empty() {
                            queues.remove(&key);
                            let mut active = lock(&draining);
                            active.retain(|value| *value != key);
                            return;
                        }
                        Some(queue.remove(0))
                    };
                    if let Some(job) = next {
                        job();
                    }
                }
            });
        }
    }

    /// 当前活跃的顺序键数量（诊断/测试用）。
    pub fn active_keys(&self) -> usize {
        lock(&self.draining).len()
    }

    /// 指定键的排队任务数（诊断/测试用）。
    pub fn pending(&self, key: &str) -> usize {
        lock(&self.queues)
            .get(key)
            .map(Vec::len)
            .unwrap_or_default()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 给客户端请求帧分类出顺序键。
///
/// 会改动或依赖某会话状态的帧按会话串行；`StartSession` 按
/// (tool, cwd, 恢复目标) 串行，避免连点恢复时两次启动同一对话，而独立的启动
/// 仍可并行。只读或自带关联的请求（分块媒体、历史/列表查询）无需排序。
pub fn frame_order_key(frame: &Frame) -> String {
    let Some(body) = frame.body.as_ref() else {
        return String::new();
    };
    let session_key = |session_id: &str| format!("sess{SEP}{session_id}");
    match body {
        FrameBody::AgentMaintenance(m) if m.action == crate::frames::AgentAction::Restart => {
            session_key(&m.session_id)
        }
        FrameBody::Input(input) => session_key(&input.session_id),
        FrameBody::Keys(keys) => session_key(&keys.session_id),
        FrameBody::Subscribe(subscribe) => session_key(&subscribe.session_id),
        FrameBody::Unsubscribe(unsubscribe) => session_key(&unsubscribe.session_id),
        FrameBody::SetSessionConfig(config) => session_key(&config.session_id),
        FrameBody::SetAgentDefault(default) => {
            // 同一工具的写入串行，两次快速点击不会在磁盘上乱序。
            format!("agent-default{SEP}{}", default.tool.trim())
        }
        FrameBody::ClearAgentDefault(default) => {
            format!("agent-default{SEP}{}", default.tool.trim())
        }
        FrameBody::Presence(presence) => session_key(&presence.session_id),
        FrameBody::HandoverSession(handover) => session_key(&handover.source_session_id),
        FrameBody::CompactSession(compact) => session_key(&compact.session_id),
        FrameBody::PtyWrite(write) => session_key(&write.session_id),
        FrameBody::PtyResize(resize) => session_key(&resize.session_id),
        FrameBody::SwitchToTerminal(switch) => session_key(&switch.session_id),
        // StopSession / InterruptTurn 刻意不排序：卡住的会话与进行中的回合需要
        // 紧急控制信号抢占排队中的 RPC，而不是排在后面。
        // BtwQuery 同样不排序：旁白问题必须与进行中的回合并发。
        FrameBody::StartSession(start) => format!(
            "start{SEP}{}{SEP}{}{SEP}{}",
            start.tool, start.cwd, start.resume_conversation_id
        ),
        // 分块写入自带偏移，但 eof 会触发校验与收尾，因此同一上传的块必须按
        // 发送顺序生效。
        FrameBody::UploadMedia(upload) => format!("upload{SEP}{}", upload.upload_id.trim()),
        _ => String::new(),
    }
}
