//! Agent 驱动接口：一行子进程输出 ↔ 会话事件。
//!
//! 驱动只做协议翻译，不持有进程、不改状态机；这样每个 Provider 的协议差异
//! （codex app-server、claude stream-json、pi rpc、ACP）都收敛在各自的实现里，
//! 生命周期与事件广播共用 [`crate::runtime::AgentSession`]。

use crate::runtime::DriverEvent;

/// 一个 Provider 的行协议驱动。
pub trait Driver: Send {
    /// 供编排层向下转型（例如 CodexSession 需要读写 thread/turn 状态）。
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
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
    fn response_key(&mut self, _line: &str) -> Option<String> {
        None
    }

    /// 翻译一行子进程输出（已去掉首尾空白）。
    ///
    /// 无法识别的行必须返回空列表而不是报错：Agent 的日志/提示行很常见。
    fn on_line(&mut self, line: &str) -> Vec<DriverEvent>;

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
