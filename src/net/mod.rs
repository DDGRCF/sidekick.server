//! 最小 HTTP/1.1 与 WebSocket 基础层（无第三方网络依赖）。
//!
//! Relay 与 bridge 服务端各自只需要：解析请求、按路由分发、升级为 WebSocket
//! 并收发文本/二进制帧。这里用阻塞 [`std::net::TcpStream`] 实现，保持与既有
//! 「无线程池、无 Tokio」的运行时风格一致。

pub mod http;
pub mod ws;
