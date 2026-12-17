//! 两端共用的 WebSocket 资源上限与认证请求类型。
pub mod http;
pub mod outbound;

pub(crate) const READ_BUFFER: usize = 8192;
pub(crate) const MESSAGE_LIMIT: usize = 128 * 1024;
