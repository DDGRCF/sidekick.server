//! 原生 RPC Agent 进程的生命周期管理（对照基线 `internal/runtime/runtime.go`
//! 的 `Session` 接口与 `internal/agentstream` 的适配器契约）。
//!
//! 这一层只负责「进程所有权 + 行协议 + 事件落到会话状态机」：
//! - 进程由 [`AgentSession`](crate::runtime::AgentSession) 独占持有，`close()` 或析构时一定会 kill 并回收；
//! - 子进程输出按行读取，单行有上限，超过即视为协议错误并关闭会话；
//! - 驱动（[`driver::Driver`](crate::runtime::driver::Driver)）只做「一行 → 事件」与「事件 → 一行」的翻译，
//!   不碰进程、不碰状态机，方便用假驱动回放固定事件；
//! - 事件统一交给 P2 的 [`crate::session::SingleSession`]，序号、草稿合并、
//!   待决请求与订阅广播都沿用既有实现。
//!
//! 与基线的差异：没有常驻 Tokio 运行时——读线程是普通线程，写入用互斥锁串行化。

use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::frames::{
    Message, Part, Role, RuntimeRequest, SessionClosed, SessionConfig, StreamingDraft,
};
use crate::session::{SessionSpec, SingleSession};

mod a2ui;
pub mod acp;
pub mod agent_default;
pub mod btw;
pub mod claude;
pub mod codex;
pub mod commands;
pub use crate::session::compact;
mod compact_input;
mod draft_timer;
pub mod driver;
pub(crate) mod followups;
mod handshake;
mod question_timer;
mod tasks;
pub use handshake::StartupFailure;
pub(crate) mod agy_keyring;
pub(crate) mod grok;
pub mod http;
pub mod local_mode;
pub mod local_thinking;
pub mod pi;
pub mod quota;
pub mod quota_acp;
pub mod quota_claude;
pub mod quota_devin;
pub mod quota_opencode;
pub(crate) mod quota_pi;
pub mod quota_providers;
pub(crate) mod response;
pub mod standard;
pub mod timefmt;
pub mod usage;

/// 单行输出上限（与基线 scanner 缓冲一致）。
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// 运行时错误（边界处转成协议错误或本地 RPC 错误）。
#[derive(Debug)]
pub enum RuntimeError {
    /// 原生 Agent 启动或绑定会话失败。
    Startup(StartupFailure),
    /// 待发队列已满或正在取消。
    QueueUnavailable,
    /// 进程写入失败。
    Io(std::io::Error),
    /// 会话已经关闭或未启动。
    Closed,
    /// 驱动无法编码该请求。
    Unsupported(String),
    /// Agent 在预算内没有给出响应（不能据此推断输入未送达）。
    TimedOut(String),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QueueUnavailable => f.write_str("待发队列已满或已停止"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Closed => write!(f, "session is closed"),
            Self::Startup(failure) => failure.fmt(f),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::TimedOut(what) => write!(f, "timed out: {what}"),
        }
    }
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for RuntimeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// 启动一个原生 Agent 会话所需的参数。
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    /// 会话 SID。
    pub sid: String,
    /// 工具名（`codex`/`claude`/`pi`/…）。
    pub tool: String,
    /// 工作目录。
    pub cwd: String,
    /// 会话实例号。
    pub instance_id: String,
    /// 要恢复的会话 id（空表示新会话）。
    pub resume_conversation: String,
    /// 恢复时要预置的历史消息（按主链顺序）。
    pub initial_messages: Vec<Message>,
    /// 灵动时间（Unix 毫秒，注入以便测试）。
    pub now_ms: i64,
}

impl LaunchSpec {
    /// 转成会话状态机需要的规格。
    pub fn session_spec(&self) -> SessionSpec {
        SessionSpec {
            sid: self.sid.clone(),
            tool: self.tool.clone(),
            cwd: self.cwd.clone(),
            instance_id: self.instance_id.clone(),
            conversation_id: self.resume_conversation.clone(),
            ..Default::default()
        }
    }
}

/// 子进程写端（可在测试中替换）。
pub trait ChildProcess: Send {
    /// 写入一行（实现负责补换行）。
    ///
    /// # Errors
    /// 管道已关闭或写入失败时返回错误。
    fn write_line(&mut self, line: &str) -> Result<(), RuntimeError>;

    /// 终止进程（幂等）。
    ///
    /// # Errors
    /// 发送信号失败时返回错误。
    fn kill(&mut self) -> Result<(), RuntimeError>;
}

/// 一条会话事件（驱动事件落到状态机之前的形态）。
#[derive(Clone, Debug, PartialEq)]
pub enum DriverEvent {
    /// Agent 主动提供的会话名称。
    NativeTitle(String),
    /// 保留过程消息，不用它覆盖列表里的最终回复。
    Commentary(Box<Message>),
    /// 原生压缩回合结束，通知等待任务。
    CompactFinished(bool),
    /// ACP 响应已匹配并提交，推进等待中的输入。
    AcpTurnEnded(bool),
    /// 仅更新运行状态，保留已有配置。
    Running(bool),
    /// 已提交消息。
    Message(Box<Message>),
    /// 流式草稿。
    Draft(Box<StreamingDraft>),
    /// 单次上下文观测，不影响运行状态。
    Context(Box<crate::frames::ContextUsage>),
    /// 已确认的模型与选项，独立于工具运行状态。
    Options(Box<SessionConfig>),
    /// ACP 本轮没有上报用量，释放驱动锁后读取有界的转录尾部。
    ReadAcpUsage,
    /// 当前工具的账户额度观测。
    Quota(Box<crate::frames::QuotaInfo>),
    /// 驱动只报告当前模型和运行状态。
    Config(Box<SessionConfig>),
    /// 无法安全展示的 ACP 表单需显式拒绝，避免工具一直等待。
    DeclineElicitation(serde_json::Value),
    /// 正在取消时拒绝迟到的 ACP 权限请求。
    CancelPermission(serde_json::Value),
    /// 阻塞式运行时请求（审批/提问）。
    Request(Box<RuntimeRequest>),
    /// 会话元数据（对话 id、状态文本等）。
    Updated(Box<crate::frames::Session>),
    /// 历史被重写，客户端应清空缓存。
    Reset,
    /// 进程结束。
    Closed(Box<SessionClosed>),
    /// 驱动层错误（记录后关闭会话）。
    Error(String),
    /// 斜杠命令目录整体替换（空列表表示清空）。
    Commands(Vec<crate::frames::SlashCommand>),
}

/// 一个受管的原生 Agent 会话。
pub struct AgentSession {
    inner: Arc<SingleSession>,
    writer: Mutex<Option<Box<dyn ChildProcess>>>,
    driver: Mutex<Box<dyn driver::Driver>>,
    draft_timer: draft_timer::DraftTimer,
    closed: AtomicBool,
    responding: Mutex<()>,
    surface: Mutex<Option<a2ui::Surface>>,
    pub(crate) ui_binding: std::sync::OnceLock<String>,
    input_gate: Mutex<()>,
    followups: Mutex<std::collections::VecDeque<(String, followups::Target)>>,
    compact_batch: Mutex<Option<compact_input::Batch>>,
    /// 等待 JSON-RPC 响应的调用方（id → 结果通道）。
    pending: Mutex<
        std::collections::HashMap<
            String,
            std::sync::mpsc::Sender<Result<serde_json::Value, String>>,
        >,
    >,
    /// 下一个可用请求 id。
    next_id: std::sync::atomic::AtomicU64,
    /// 最近一次 Agent 声明的斜杠命令目录（整体替换语义）。
    commands: Mutex<Vec<crate::frames::SlashCommand>>,
}

impl DriverEvent {
    fn model(model: &str) -> Self {
        Self::Options(Box::new(SessionConfig {
            model: model.to_owned(),
            ..Default::default()
        }))
    }
}

impl AgentSession {
    fn allocate(
        session: Arc<SingleSession>,
        driver: Box<dyn driver::Driver>,
        writer: Option<Box<dyn ChildProcess>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: session,
            writer: Mutex::new(writer),
            driver: Mutex::new(driver),
            draft_timer: Default::default(),
            closed: AtomicBool::new(false),
            responding: Mutex::new(()),
            surface: Mutex::new(None),
            ui_binding: Default::default(),
            input_gate: Mutex::new(()),
            followups: Default::default(),
            compact_batch: Mutex::new(None),
            pending: Mutex::new(std::collections::HashMap::new()),
            next_id: std::sync::atomic::AtomicU64::new(1),
            commands: Mutex::new(Vec::new()),
        })
    }

    /// 启动会话：注册驱动、写入首帧（如果有）、起读线程。
    ///
    /// `output` 是子进程的标准输出；测试可以传内存中的脚本行。
    pub fn start(
        spec: LaunchSpec,
        driver: Box<dyn driver::Driver>,
        writer: Box<dyn ChildProcess>,
        mut output: Box<dyn BufRead + Send>,
    ) -> Arc<Self> {
        let now_ms = spec.now_ms;
        let session = Arc::new(SingleSession::new(spec.session_spec(), now_ms));
        if let Some(first) = spec.initial_messages.first() {
            let start = if spec.resume_conversation.is_empty() {
                1
            } else {
                first.seq.max(1)
            };
            session.seed_from(spec.initial_messages, start, now_ms);
        }
        let agent = Self::allocate(session, driver, Some(writer));

        // 驱动握手帧（例如 codex 的 initialize）。
        let handshake = {
            let mut driver = lock(&agent.driver);
            driver.handshake()
        };
        if let Some(line) = handshake
            && let Err(err) = agent.write_line(&line)
        {
            agent.apply(vec![DriverEvent::Error(err.to_string())], now_ms);
        }

        let started = std::time::Instant::now();
        let agent_thread = Arc::clone(&agent);
        std::thread::spawn(move || {
            let mut raw: Vec<u8> = Vec::new();
            loop {
                raw.clear();
                // 偶发的大工具结果不应让整个会话一直持有峰值缓冲。
                if raw.capacity() > 256 * 1024 {
                    raw.shrink_to(16 * 1024);
                }
                // 有界读取：超过上限即视为协议错误，避免无限累积。
                let read = match read_bounded_line(&mut output, &mut raw, MAX_LINE_BYTES) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(_) => break,
                };
                if read > MAX_LINE_BYTES {
                    agent_thread.apply(
                        vec![DriverEvent::Error(format!(
                            "驱动单行输出超过 {MAX_LINE_BYTES} 字节"
                        ))],
                        now_ms,
                    );
                    break;
                }
                let text = String::from_utf8_lossy(&raw);
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let event_ms = now_ms
                    .saturating_add(started.elapsed().as_millis().min(i64::MAX as u128) as i64);
                let events = match serde_json::from_str(trimmed) {
                    Ok(value) => {
                        let mut driver = lock(&agent_thread.driver);
                        if let Some(id) = driver.response_id(&value) {
                            let accepted = driver.on_response(&value, event_ms);
                            drop(driver);
                            agent_thread.apply(accepted, event_ms);
                            deliver_response(&agent_thread, &id, Ok(value));
                            continue;
                        }
                        let events = driver.on_json(value, event_ms);
                        agent_thread.draft_timer.observe(
                            &agent_thread,
                            driver.as_mut(),
                            &events,
                            event_ms,
                        );
                        events
                    }
                    Err(_) => lock(&agent_thread.driver).on_text(trimmed),
                };
                let fatal = events
                    .iter()
                    .any(|event| matches!(event, DriverEvent::Error(_) | DriverEvent::Closed(_)));
                let timed: Vec<_> = events
                    .iter()
                    .filter_map(|event| match event {
                        DriverEvent::Request(req) if !req.resolved => {
                            response::deadline(req).map(|end| (req.request_id.clone(), end))
                        }
                        _ => None,
                    })
                    .collect();
                let ended = events
                    .iter()
                    .any(|e| matches!(e, DriverEvent::Config(cfg) if !cfg.is_running));
                agent_thread.apply(events, event_ms);
                if ended && !fatal {
                    agent_thread.advance_followups();
                }
                for (id, end) in timed {
                    question_timer::schedule(&agent_thread, id, end, event_ms);
                }
                if fatal {
                    break;
                }
            }
            // 读到 EOF：进程已退出，先唤醒所有等待响应的调用方，再收尾。
            agent_thread.fail_pending("进程已退出");
            agent_thread.apply(
                vec![DriverEvent::Closed(Box::new(SessionClosed {
                    reason: "process exited".to_owned(),
                }))],
                now_ms,
            );
        });

        agent
    }

    /// 借用驱动执行一次操作（握手后写入 thread id、读取限流等）。
    pub fn with_driver<R>(&self, f: impl FnOnce(&mut dyn driver::Driver) -> R) -> R {
        let mut driver = lock(&self.driver);
        f(driver.as_mut())
    }

    /// 与输入串行，读线程无需此锁即可交付权限回执。
    pub(crate) fn idle_access_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>, RuntimeError> {
        let guard = self
            .input_gate
            .try_lock()
            .map_err(|_| RuntimeError::QueueUnavailable)?;
        if self.is_closed() {
            return Err(RuntimeError::Closed);
        }
        if self.inner.config().is_running
            || self.inner.is_compact_active()
            || !self.inner.pending_requests().is_empty()
            || lock(&self.compact_batch).is_some()
        {
            return Err(RuntimeError::QueueUnavailable);
        }
        Ok(guard)
    }

    /// 会话状态机（供上层读取快照、订阅、分页）。
    pub fn session(&self) -> Arc<SingleSession> {
        Arc::clone(&self.inner)
    }

    /// 最近一次 Agent 声明的斜杠命令目录（不可变快照）。
    pub fn commands_snapshot(&self) -> Vec<crate::frames::SlashCommand> {
        lock(&self.commands).clone()
    }

    /// 是否已经关闭。
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.inner.is_closed()
    }

    /// 把驱动事件落到状态机。
    pub fn apply(&self, events: Vec<DriverEvent>, now_ms: i64) {
        for event in events {
            match event {
                DriverEvent::AcpTurnEnded(ok) => self.advance_acp(ok, now_ms),
                DriverEvent::CompactFinished(ok) => self.compact_done(ok),
                DriverEvent::Running(running) => self.inner.set_running(running, now_ms),
                DriverEvent::NativeTitle(title) => self.inner.set_native_title(&title),
                DriverEvent::Commentary(message) => {
                    self.inner.apply_message(*message, now_ms, false)
                }
                DriverEvent::Message(message) => self.inner.apply_runtime_message(*message, now_ms),
                DriverEvent::Draft(draft) => {
                    self.inner.publish_draft(*draft, now_ms);
                }
                DriverEvent::Quota(quota) => {
                    self.inner.set_quota(*quota);
                }
                DriverEvent::Options(options) => self.inner.apply_options(*options),
                DriverEvent::ReadAcpUsage => {
                    if let Some(usage) =
                        acp::context::local_usage(&self.inner.tool(), &self.inner.conversation_id())
                    {
                        self.inner.update_context(Box::new(usage), false);
                    }
                }
                DriverEvent::Context(usage) => self.inner.update_context(usage, false),
                DriverEvent::Config(config) => {
                    self.inner
                        .update_activity(config.is_running, &config.model, now_ms);
                }
                DriverEvent::CancelPermission(id) => {
                    let reply = serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}});
                    if self.write_raw(&reply.to_string()).is_err() {
                        self.close_with_reason("无法取消 ACP 权限请求", now_ms);
                    }
                }
                DriverEvent::DeclineElicitation(id) => {
                    let reply =
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"action":"decline"}});
                    if self.write_raw(&reply.to_string()).is_err() {
                        self.close_with_reason("无法拒绝不支持的 ACP 表单", now_ms);
                    }
                }
                DriverEvent::Request(request) => {
                    if request.request_id.starts_with(a2ui::PREFIX) {
                        continue;
                    }
                    if request.resolved {
                        self.inner.resolve_request(&request.request_id, now_ms);
                    } else {
                        self.inner.open_request(*request, now_ms);
                    }
                }
                DriverEvent::Updated(session) => {
                    if let Some(conversation) = &session.conversation
                        && !conversation.id.is_empty()
                    {
                        if self.inner.conversation_id() != conversation.id {
                            self.cancel_ui(now_ms);
                        }
                        self.inner.set_conversation_id(&conversation.id, now_ms);
                    }
                    self.inner.set_running(
                        session.activity == crate::frames::SessionActivity::Working,
                        now_ms,
                    );
                }
                DriverEvent::Reset => {
                    // 序列号由状态机维护：重写历史时客户端会拿 reset 帧重新拉取，
                    // 这里只需把未提交草稿落盘，避免旧草稿盖住新内容。
                    self.inner.flush_draft_now();
                }
                DriverEvent::Closed(closed) => {
                    self.close_with_reason(&closed.reason, now_ms);
                }
                DriverEvent::Commands(commands) => {
                    *lock(&self.commands) = commands;
                }
                DriverEvent::Error(message) => {
                    self.close_with_reason(&format!("驱动错误: {message}"), now_ms);
                }
            }
        }
    }

    /// 唤醒所有等待响应的调用方（进程退出或会话关闭时调用）。
    pub fn fail_pending(&self, reason: &str) {
        let waiters: Vec<_> = {
            let mut pending = lock(&self.pending);
            pending.drain().map(|(_, sender)| sender).collect()
        };
        for sender in waiters {
            let _ = sender.send(Err(reason.to_owned()));
        }
    }

    /// 分配下一个 JSON-RPC 请求 id（驱动用它拼请求行）。
    pub fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// 发送一行请求并等待同 id 的响应。
    ///
    /// # Errors
    /// 会话已关闭、写入失败或超时未收到响应时返回错误。
    pub fn rpc_request(
        &self,
        line: &str,
        id: u64,
        timeout: Duration,
    ) -> Result<serde_json::Value, RuntimeError> {
        self.rpc_request_key(line, &id.to_string(), timeout)
    }

    /// 以字符串键发送请求并等待响应（Claude 的 `request_id` 就是字符串）。
    ///
    /// # Errors
    /// 会话已关闭、写入失败或超时未收到响应时返回错误。
    pub fn rpc_request_key(
        &self,
        line: &str,
        key: &str,
        timeout: Duration,
    ) -> Result<serde_json::Value, RuntimeError> {
        if self.is_closed() {
            return Err(RuntimeError::Closed);
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        lock(&self.pending).insert(key.to_owned(), sender);
        if let Err(err) = self.write_line(line) {
            lock(&self.pending).remove(key);
            return Err(err);
        }
        match receiver.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(message)) => Err(RuntimeError::Unsupported(message)),
            Err(_) => {
                lock(&self.pending).remove(key);
                Err(RuntimeError::TimedOut(format!("等待响应 {key} 超时")))
            }
        }
    }

    /// 直接写一行（驱动编排层用来发通知或响应帧）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn write_raw(&self, line: &str) -> Result<(), RuntimeError> {
        if self.is_closed() {
            return Err(RuntimeError::Closed);
        }
        self.write_line(line)
    }

    /// 发送用户提示。
    ///
    /// # Errors
    /// 会话已关闭或驱动无法编码时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), RuntimeError> {
        if self.is_closed() {
            return Err(RuntimeError::Closed);
        }
        let line = {
            let mut driver = lock(&self.driver);
            driver.encode_prompt(text)
        };
        let Some(line) = line else {
            return Err(RuntimeError::Unsupported(
                "该驱动必须通过编排层发送提示".to_owned(),
            ));
        };
        self.write_line(&line)
    }

    /// 中断当前轮次。
    ///
    /// # Errors
    /// 会话已关闭、驱动不支持中断或写入失败时返回错误。
    pub fn interrupt(&self) -> Result<(), RuntimeError> {
        if self.is_closed() {
            return Err(RuntimeError::Closed);
        }
        let line = {
            let mut driver = lock(&self.driver);
            driver
                .encode_interrupt()
                .ok_or_else(|| RuntimeError::Unsupported("interrupt".to_owned()))?
        };
        self.write_line(&line)
    }

    /// 关闭会话：先发关闭帧，再 kill 进程，最后落终态。
    pub fn close(&self, reason: &str) {
        let line = {
            let mut driver = lock(&self.driver);
            driver.encode_close()
        };
        if let Some(line) = line {
            let _ = self.write_line(&line);
        }
        if let Some(mut child) = lock(&self.writer).take() {
            let _ = child.kill();
        }
        self.close_with_reason(reason, 0);
    }

    fn close_with_reason(&self, reason: &str, now_ms: i64) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.fail_pending(reason);
        self.cancel_followups();
        if let Some(mut child) = lock(&self.writer).take() {
            let _ = child.kill();
        }
        if let Some(batch) = lock(&self.compact_batch).take() {
            self.inner
                .finish_compact(&self.inner.config().model, "会话已关闭", 0);
            self.report_batch(&batch, "未发送");
        }
        if acp::AcpSpec::for_tool(&self.inner.tool()).is_some() {
            self.drain_acp(now_ms);
        }
        self.inner.close(reason, now_ms);
    }

    fn write_line(&self, line: &str) -> Result<(), RuntimeError> {
        let mut guard = lock(&self.writer);
        let Some(child) = guard.as_mut() else {
            return Err(RuntimeError::Closed);
        };
        child.write_line(line)
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        if let Some(mut child) = lock(&self.writer).take() {
            let _ = child.kill();
        }
    }
}

/// 读一行，最多 `limit + 1` 字节；返回实际读取字节数（0 表示 EOF）。
fn read_bounded_line<R: BufRead + ?Sized>(
    reader: &mut R,
    out: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(total);
        }
        let take = available
            .len()
            .min(limit.saturating_add(1).saturating_sub(total));
        if let Some(newline) = available[..take].iter().position(|byte| *byte == b'\n') {
            out.extend_from_slice(&available[..=newline]);
            let consumed = newline + 1;
            reader.consume(consumed);
            return Ok(total + consumed);
        }
        out.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if total > limit {
            return Ok(total);
        }
    }
}

/// 把响应交给等待者；没有等待者时丢弃（迟到或重复的响应属正常情况）。
fn deliver_response(agent: &AgentSession, id: &str, value: Result<serde_json::Value, String>) {
    let sender = lock(&agent.pending).remove(id);
    if let Some(sender) = sender {
        let _ = sender.send(value);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 把纯文本消息部件组装成一条消息（测试与假驱动用）。
pub fn text_message(id: &str, role: Role, text: &str, model: &str, created_ms: i64) -> Message {
    Message {
        id: id.to_owned(),
        role,
        parts: vec![Part::Text(crate::frames::TextPart {
            text: text.to_owned(),
        })],
        model: model.to_owned(),
        created_unix_ms: created_ms,
        ..Default::default()
    }
}

pub(crate) fn is_executable(candidate: &std::path::Path) -> bool {
    if !candidate.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(candidate)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}
