//! Agent 驱动接口：一行子进程输出 ↔ 会话事件。
//!
//! 驱动只做协议翻译，不持有进程、不改状态机；这样每个 Provider 的协议差异
//! （codex app-server、claude stream-json、pi rpc、ACP）都收敛在各自的实现里，
//! 生命周期与事件广播共用 [`crate::runtime::AgentSession`]。

use crate::runtime::DriverEvent;
use serde_json::Value;

/// 已累积的内容由各驱动持有，连续同类增量只在需要发布时生成完整快照。
#[derive(Debug, Default)]
pub(super) struct DraftPacer {
    last: Option<(bool, i64)>,
    pub(super) deferred: Option<u64>,
}

impl DraftPacer {
    pub(super) fn ready(&mut self, thinking: bool, first: bool, now_ms: i64) -> bool {
        self.deferred = None;
        if now_ms != i64::MIN
            && !first
            && let Some((kind, ms)) = self.last
            && kind == thinking
            && let elapsed = now_ms.saturating_sub(ms)
            && (0..40).contains(&elapsed)
        {
            self.deferred = Some((40 - elapsed) as u64);
            return false;
        }
        self.last = Some((thinking, now_ms));
        true
    }
}

/// 一个 Provider 的行协议驱动。
pub trait Driver: Send {
    /// 供编排层向下转型（例如 CodexSession 需要读写 thread/turn 状态）。
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// 取走距离上一帧截止时间的剩余毫秒数，不复制草稿正文。
    fn take_deferred(&mut self) -> Option<u64> {
        None
    }

    /// 定时器持有驱动锁时读取尚未提交的完整草稿。
    fn draft_snapshot(&mut self) -> Option<crate::frames::StreamingDraft> {
        None
    }

    /// 启动握手帧（例如 `initialize` 请求）；不需要握手时返回 `None`。
    fn handshake(&mut self) -> Option<String> {
        None
    }

    /// 如果该行是关于某个请求的响应，返回该请求的键。
    ///
    /// Codex 用数字 JSON-RPC id，Claude 用字符串 `request_id`，所以键统一为字符串。
    /// 返回 `Some(key)` 的行会被交给正在等待该键的调用方，而不是当成事件；
    /// 默认 `None` 表示该驱动没有请求/响应语义（纯事件流）。
    fn response_key(&mut self, line: &str) -> Option<String> {
        self.response_id(&serde_json::from_str(line).ok()?)
    }

    /// 从已解析的 JSON 读取响应键，不重复解析大消息。
    fn response_id(&self, _value: &Value) -> Option<String> {
        None
    }

    /// 响应与下一条通知之间的有序提交点。只产生事件，不能等待其他 RPC。
    fn on_response(&mut self, _value: &Value, _now_ms: i64) -> Vec<DriverEvent> {
        Vec::new()
    }

    /// 翻译一行子进程输出（已去掉首尾空白）。
    ///
    /// 无法识别的行必须返回空列表而不是报错：Agent 的日志/提示行很常见。
    fn on_line(&mut self, line: &str) -> Vec<DriverEvent> {
        match serde_json::from_str(line) {
            // 单行接口没有事件时钟，直接返回完整快照。
            Ok(value) => self.on_json(value, i64::MIN),
            Err(_) => self.on_text(line),
        }
    }

    /// 已解析的通知或服务端请求；时间单位为毫秒。
    fn on_json(&mut self, _value: Value, _now_ms: i64) -> Vec<DriverEvent> {
        Vec::new()
    }

    /// 供纯文本驱动消费非 JSON 行。
    fn on_text(&mut self, _line: &str) -> Vec<DriverEvent> {
        Vec::new()
    }

    /// 把用户提示编码成要写入 stdin 的一行。
    ///
    /// 返回 `None` 表示该驱动必须通过编排层（带请求 id 并用 `rpc_request` 等待
    /// 响应）发送提示，直接写一行会产生缺 id 的非法请求。
    fn encode_prompt(&mut self, text: &str) -> Option<String>;

    /// 编码已校验的单次答复，成功写入后由调用方清理关联。
    fn encode_response(
        &self,
        _pending: &crate::frames::RuntimeRequest,
        _reply: &crate::frames::RespondRuntimeRequestResponse,
    ) -> Option<String> {
        None
    }

    /// 清除成功写入的请求。
    fn finish_response(&mut self, _id: &str) {}

    /// 取消当前轮次；不支持时返回 `None`。
    fn encode_interrupt(&mut self) -> Option<String> {
        None
    }

    /// 关闭握手；不支持时返回 `None`（随后进程会被 kill）。
    fn encode_close(&mut self) -> Option<String> {
        None
    }
}

#[test]
fn burst_deadline_is_relative_to_last_emission() {
    let mut pacer = DraftPacer::default();
    assert!(pacer.ready(false, true, 100));
    assert!(!pacer.ready(false, false, 139));
    assert_eq!(pacer.deferred.take(), Some(1));
    assert!(pacer.ready(false, false, 140));
    assert!(pacer.ready(true, false, 141));
}
