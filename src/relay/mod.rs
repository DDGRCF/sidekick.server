//! Relay HTTP/WS 服务骨架：把 [`crate::auth::handlers::AuthServer`]、
//! [`crate::relayhub::Hub`] 与 [`crate::net`] 接起来。

pub mod server;
