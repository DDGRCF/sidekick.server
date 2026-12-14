//! 会话串线诊断日志（对照基线 `chat_trace.go`）。
//!
//! 「另一个会话/对话的回复渲染进了错误的转录」这类问题在手机屏幕上无法定位：
//! 等用户看到时，消息已经穿过 relay → subscribe → replay → 草稿仲裁 → Android
//! Room。这里让每一个「决定帧归属哪个会话」的跳点都留痕，一次 grep 就能重建
//! 一条消息的路由决策。
//!
//! 级别策略：
//! - Info：路由决策（订阅目标、输入重定向、对话绑定、回放窗口、订阅代数、重置）。
//! - Debug：逐消息/逐草稿的流量；`SIDEKICK_CHAT_TRACE=1` 时提到 Info，
//!   不必把整个守护进程降到 debug。

use crate::logging::{Level, LogValue, Logger};

/// 打开逐消息一档流量的环境变量。
pub const TRACE_ENV: &str = "SIDEKICK_CHAT_TRACE";

/// 环境变量是否要求把逐消息流量提到 Info。
pub fn chat_trace_verbose() -> bool {
    match std::env::var(TRACE_ENV) {
        Ok(raw) => matches!(
            raw.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// 诊断日志入口。
///
/// 不持有全局 logger：调用方注入，方便测试断言输出。
pub struct ChatTrace {
    logger: Logger,
    verbose: bool,
}

impl ChatTrace {
    /// 用给定 logger 构造；`verbose` 决定逐消息流量走 Info 还是 Debug。
    pub fn new(logger: Logger) -> Self {
        Self {
            logger,
            verbose: chat_trace_verbose(),
        }
    }

    /// 强制指定 verbose（测试用）。
    pub fn with_verbose(logger: Logger, verbose: bool) -> Self {
        Self { logger, verbose }
    }

    /// 路由决策（Info）。
    pub fn info(&self, area: &str, attrs: &[(&str, LogValue<'_>)]) {
        let _ = self
            .logger
            .log(Level::Info, &format!("[chat] {area}"), attrs);
    }

    /// 逐消息流量（verbose 时 Info，否则 Debug）。
    pub fn debug(&self, area: &str, attrs: &[(&str, LogValue<'_>)]) {
        let level = if self.verbose {
            Level::Info
        } else {
            Level::Debug
        };
        let _ = self.logger.log(level, &format!("[chat] {area}"), attrs);
    }

    /// 异常但可继续的情况（Warn）。
    pub fn warn(&self, area: &str, attrs: &[(&str, LogValue<'_>)]) {
        let _ = self
            .logger
            .log(Level::Warn, &format!("[chat] {area}"), attrs);
    }
}

/// 截断标识符到 12 字节以内，让日志行保持可 grep、不换行。
///
/// 基线按字节截断（Go 的 `id[:12]`），这里同样按字节，但只在字符边界上切，
/// 避免多字节标识符产生非法 UTF-8。
pub fn short_id(id: &str) -> &str {
    if id.len() <= 12 {
        return id;
    }
    let mut end = 0;
    for (index, ch) in id.char_indices() {
        let next = index + ch.len_utf8();
        if next > 12 {
            break;
        }
        end = next;
    }
    &id[..end]
}

/// 取最小（`lowest`）或最大的 seq；空集合返回 0。
pub fn seq_of(messages: &[crate::frames::Message], lowest: bool) -> u64 {
    let mut out = 0;
    for (index, message) in messages.iter().enumerate() {
        if index == 0 || (lowest && message.seq < out) || (!lowest && message.seq > out) {
            out = message.seq;
        }
    }
    out
}

/// 统计窗口内发出的帧数（含回放与就地工具更新），不保留消息内容。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RpcTraceWindow {
    /// 见过的最大 seq。
    pub high: u64,
    /// 用户消息数。
    pub users: u32,
    /// 文本片段数。
    pub texts: u32,
    /// 工具调用片段数。
    pub tools: u32,
    /// 草稿数。
    pub drafts: u32,
}

impl RpcTraceWindow {
    /// 累计一条消息。
    pub fn observe(&mut self, message: &crate::frames::Message) {
        self.high = self.high.max(message.seq);
        if message.role == crate::frames::Role::User {
            self.users += 1;
            return;
        }
        for part in &message.parts {
            match part {
                crate::frames::Part::Text(_) => self.texts += 1,
                crate::frames::Part::ToolCall(_) => self.tools += 1,
                _ => {}
            }
        }
    }

    /// 累计一次草稿。
    pub fn count_draft(&mut self) {
        self.drafts += 1;
    }

    /// 落一条汇总日志并清空计数；没有任何流量时静默。
    pub fn flush(&mut self, trace: &ChatTrace, peer: &str, session_id: &str, reason: &str) {
        if self.high == 0 && self.drafts == 0 {
            return;
        }
        trace.info(
            "rpc.window",
            &[
                ("peer", LogValue::Str(short_id(peer))),
                ("sid", LogValue::Str(short_id(session_id))),
                ("reason", LogValue::Str(reason)),
                ("maxSeq", LogValue::U64(self.high)),
                ("userFrames", LogValue::U32(self.users)),
                ("textParts", LogValue::U32(self.texts)),
                ("toolFrames", LogValue::U32(self.tools)),
                ("drafts", LogValue::U32(self.drafts)),
            ],
        );
        *self = Self::default();
    }
}
