//! 慢请求异步分发：Relay 读循环只做校验与快帧，慢帧交给有界 worker 池。
//!
//! 设计见 `docs/design-v3.md`「A2 慢任务与心跳」。要点：
//! - 每连接队列按条数与字节双上限，满时立即回 `UNAVAILABLE`；
//! - 每个慢请求按 `frame_timeout` 取截止时间，过期由读循环回 `TIMED_OUT`；
//! - 同会话慢操作按键串行，跨会话并行；
//! - 结果按 `连接实例键`（`peer_id#N`）匹配，旧连接的结果直接丢弃；
//! - 只有一个写者：结果回到读循环后由它写出。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use crate::bridge::service_logic::ServiceError;
use crate::frames::{ErrorCode, Frame, FrameBody};
use crate::local_rpc::LocalError;

use super::RemoteHandler;

/// 每连接最多排队的慢请求条数。
pub const MAX_QUEUED_REQUESTS: usize = 16;
/// 每连接最多排队的字节数（按编码后大小估算）。
pub const MAX_QUEUED_BYTES: usize = 1024 * 1024;
/// 全局慢请求 worker 数（并发上限）。
pub const WORKER_COUNT: usize = 4;

/// 慢帧分类：磁盘解析、启动握手、子进程、文件与工作区读取。
pub fn is_slow(body: &FrameBody) -> bool {
    matches!(
        body,
        FrameBody::ListSessions(_)
            | FrameBody::ListHistory(_)
            | FrameBody::GetMessages(_)
            | FrameBody::GetMedia(_)
            | FrameBody::ListFiles(_)
            | FrameBody::ListDir(_)
            | FrameBody::ReadFile(_)
            | FrameBody::GetWorkspaceContext(_)
            | FrameBody::ListCommands(_)
            | FrameBody::RespondRuntimeRequest(_)
            | FrameBody::StartSession(_)
            | FrameBody::SwitchToTerminal(_)
            | FrameBody::HandoverSession(_)
            | FrameBody::CompactSession(_)
            | FrameBody::Rig(_)
            | FrameBody::BtwQuery(_)
            | FrameBody::BrowseHostDirs(_)
            | FrameBody::AddWorkspace(_)
            | FrameBody::OpenInNvim(_)
            | FrameBody::UploadMedia(_)
    )
}

/// 同会话串行键：键相同的慢操作按入队顺序执行。
pub fn session_key(body: &FrameBody) -> String {
    match body {
        FrameBody::GetMessages(request) => {
            format!("conv:{}:{}", request.tool, request.conversation_id)
        }
        FrameBody::ListHistory(request) => format!("hist:{}:{}", request.tool, request.cwd),
        FrameBody::StartSession(request) => format!("start:{}:{}", request.tool, request.cwd),
        FrameBody::GetMedia(request) => format!("media:{}", request.media_id),
        FrameBody::ListFiles(request) => format!("files:{}", request.session_id),
        FrameBody::ListDir(request) => format!("files:{}", request.session_id),
        FrameBody::ReadFile(request) => format!("read:{}", request.session_id),
        FrameBody::GetWorkspaceContext(request) => {
            format!("workspace:{}", request.session_id)
        }
        FrameBody::ListCommands(request) => format!("commands:{}", request.session_id),
        FrameBody::HandoverSession(request) => {
            format!("handover:{}", request.source_session_id)
        }
        FrameBody::RespondRuntimeRequest(request) => format!("session:{}", request.session_id),
        FrameBody::SwitchToTerminal(request) => format!("session:{}", request.session_id),
        FrameBody::CompactSession(request) => format!("session:{}", request.session_id),
        FrameBody::Rig(request) if request.action == "suggest" => {
            format!("rig-suggest:{}", request.cwd)
        }
        FrameBody::Rig(request) => format!("rig:{}", request.cwd),
        FrameBody::BtwQuery(request) => format!("btw:{}", request.session_id),
        FrameBody::BrowseHostDirs(_) | FrameBody::AddWorkspace(_) => "workspace-admin".to_owned(),
        FrameBody::OpenInNvim(request) => format!("editor:{}", request.session_id),
        FrameBody::UploadMedia(request) => format!("upload:{}", request.upload_id),
        _ => "global".to_owned(),
    }
}

struct Job {
    instance: String,
    request: Frame,
    session: String,
    deadline: Instant,
    bytes: usize,
}

struct State {
    queue: VecDeque<Job>,
    bytes: usize,
    results: VecDeque<(String, Frame)>,
    pending: BTreeMap<(String, u64), Instant>,
    busy: BTreeSet<String>,
    closed: bool,
}

/// 慢请求分发器：按 Handler 共享固定 worker 池。
pub struct Dispatcher {
    handler: std::sync::Weak<RemoteHandler>,
    pub(crate) ready: Arc<tokio::sync::Notify>,
    state: Arc<(Mutex<State>, Condvar)>,
    timeout_override: Option<std::time::Duration>,
}

impl Dispatcher {
    /// 启动 worker 池。分发器与 `handler` 同生命周期（重连时复用）。
    pub fn start(handler: Arc<RemoteHandler>) -> Arc<Self> {
        Self::start_with_timeout(handler, None)
    }

    /// 用统一预算启动（测试与受限环境用；`None` 表示按帧类型取 `frame_timeout`）。
    pub fn start_with_timeout(
        handler: Arc<RemoteHandler>,
        timeout_override: Option<std::time::Duration>,
    ) -> Arc<Self> {
        let state = Arc::new((
            Mutex::new(State {
                queue: VecDeque::new(),
                bytes: 0,
                results: VecDeque::new(),
                pending: BTreeMap::new(),
                busy: BTreeSet::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let handler = Arc::downgrade(&handler);
        let ready = Arc::new(tokio::sync::Notify::new());
        for _ in 0..WORKER_COUNT {
            let handler = handler.clone();
            let ready = ready.clone();
            let state = Arc::clone(&state);
            std::thread::spawn(move || worker_loop(handler, state, ready));
        }
        Arc::new(Self {
            handler,
            ready,
            state,
            timeout_override,
        })
    }

    /// 提交一个慢请求；队列满或分发器已关闭时返回错误（由调用方转成错误帧）。
    pub fn submit(&self, instance: &str, request: Frame) -> Result<(), LocalError> {
        let bytes = request.encoded_len();
        let body = request
            .body
            .as_ref()
            .ok_or_else(|| LocalError::invalid("frame body is required"))?;
        let session = session_key(body);
        let timeout = self
            .timeout_override
            .unwrap_or_else(|| crate::bridge::remote_logic::frame_timeout(Some(body)));
        let mut state = lock(&self.state.0);
        if state.closed {
            return Err(LocalError::unavailable("connection closed"));
        }
        if state.pending.len() >= MAX_QUEUED_REQUESTS || state.bytes + bytes > MAX_QUEUED_BYTES {
            return Err(LocalError::unavailable("request queue full"));
        }
        let deadline = Instant::now() + timeout;
        state.bytes += bytes;
        state
            .pending
            .insert((instance.to_owned(), request.id), deadline);
        state.queue.push_back(Job {
            instance: instance.to_owned(),
            request,
            session,
            deadline,
            bytes,
        });
        self.state.1.notify_all();
        Ok(())
    }

    /// 取出该连接已完成的响应与已超时的错误帧；旧实例的结果被丢弃。
    pub fn drain(&self, instance: &str, now: Instant) -> Vec<Frame> {
        let mut out: Vec<Frame> = Vec::new();
        let mut state = lock(&self.state.0);
        let expired: Vec<u64> = state
            .pending
            .iter()
            .filter(|((owner, _), deadline)| owner == instance && **deadline <= now)
            .map(|((_, id), _)| *id)
            .collect();
        state
            .pending
            .retain(|(owner, id), _| owner != instance || !expired.contains(id));
        for id in expired {
            out.push(self.timeout_frame(id));
        }
        let mut keep: VecDeque<(String, Frame)> = VecDeque::new();
        while let Some((owner, frame)) = state.results.pop_front() {
            let reply_to = frame.reply_to;
            if owner == instance {
                if state
                    .pending
                    .remove(&(instance.to_owned(), reply_to))
                    .is_some()
                {
                    out.push(frame);
                }
            } else {
                keep.push_back((owner, frame));
            }
        }
        state.results = keep;
        out
    }

    /// 连接断开：取消该实例所有未完成请求，之后回送的结果一并丢弃。
    pub fn cancel_instance(&self, instance: &str) {
        let mut state = lock(&self.state.0);
        state.results.retain(|(owner, _)| owner != instance);
        state.pending.retain(|(owner, _), _| owner != instance);
        state.queue.retain(|job| job.instance != instance);
        state.bytes = state.queue.iter().map(|job| job.bytes).sum();
        self.state.1.notify_all();
    }

    /// 队列中等待与执行中的请求数（诊断与测试）。
    pub fn in_flight(&self) -> usize {
        lock(&self.state.0).pending.len()
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        lock(&self.state.0).pending.values().copied().min()
    }

    fn timeout_frame(&self, reply_to: u64) -> Frame {
        super::error_frame(
            reply_to,
            self.handler
                .upgrade()
                .map_or(0, |owner| owner.next_event_id()),
            &ServiceError {
                code: ErrorCode::TimedOut,
                message: "request timed out".to_owned(),
            },
        )
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        lock(&self.state.0).closed = true;
        self.state.1.notify_all();
    }
}

fn worker_loop(
    handler: std::sync::Weak<RemoteHandler>,
    state: Arc<(Mutex<State>, Condvar)>,
    ready: Arc<tokio::sync::Notify>,
) {
    loop {
        let job = {
            let mut guard = lock(&state.0);
            loop {
                if guard.closed {
                    return;
                }
                // 在同一临界区领取任务并占键。相同会话保持 FIFO，其它会话可越过被阻塞的键。
                if let Some(index) = guard
                    .queue
                    .iter()
                    .position(|job| !guard.busy.contains(&job.session))
                    && let Some(job) = guard.queue.remove(index)
                {
                    guard.bytes = guard.bytes.saturating_sub(job.bytes);
                    if !guard
                        .pending
                        .contains_key(&(job.instance.clone(), job.request.id))
                    {
                        continue;
                    }
                    guard.busy.insert(job.session.clone());
                    break job;
                }
                guard = wait(&state.1, guard);
            }
        };
        let request_id = job.request.id;
        let response = if Instant::now() >= job.deadline {
            None
        } else {
            let Some(owner) = handler.upgrade() else {
                return;
            };
            owner.process(&job.instance, job.request)
        };
        let mut guard = lock(&state.0);
        guard.busy.remove(&job.session);
        state.1.notify_all();
        let finished = Instant::now() > job.deadline;
        if !guard.closed
            && guard
                .pending
                .contains_key(&(job.instance.clone(), request_id))
            && !finished
            && let Some(frame) = response
        {
            guard.results.push_back((job.instance, frame));
            drop(guard);
            ready.notify_one();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar
        .wait(guard)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
