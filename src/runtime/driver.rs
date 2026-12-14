//! Agent 驱动接口：一行子进程输出 ↔ 会话事件。
//!
//! 驱动只做协议翻译，不持有进程、不改状态机；这样每个 Provider 的协议差异
//! （codex app-server、claude stream-json、pi rpc、ACP）都收敛在各自的实现里，
//! 生命周期与事件广播共用 [`crate::runtime::AgentSession`]。

use crate::runtime::DriverEvent;

/// 一个 Provider 的行协议驱动。
pub trait Driver: Send {
    /// 启动握手帧（例如 `initialize` 请求）；不需要握手时返回 `None`。
    fn handshake(&mut self) -> Option<String> {
        None
    }

    /// 翻译一行子进程输出（已去掉首尾空白）。
    ///
    /// 无法识别的行必须返回空列表而不是报错：Agent 的日志/提示行很常见。
    fn on_line(&mut self, line: &str) -> Vec<DriverEvent>;

    /// 把用户提示编码成要写入 stdin 的一行。
    fn encode_prompt(&mut self, text: &str) -> String;

    /// 取消当前轮次；不支持时返回 `None`。
    fn encode_interrupt(&mut self) -> Option<String> {
        None
    }

    /// 关闭握手；不支持时返回 `None`（随后进程会被 kill）。
    fn encode_close(&mut self) -> Option<String> {
        None
    }
}
