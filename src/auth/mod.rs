//! Relay 认证：Ed25519 访问令牌、不透明刷新令牌与限流（对照基线 `internal/auth`）。
//!
//! 这一层负责密码学、预算与路由声明：JWT 的签发/校验、令牌哈希、随机码、
//! 令牌桶限流、路由表/重定向白名单与 TOTP 校验。HTTP 处理函数在服务层接线。

pub mod admin_ui;
pub mod handlers;
pub mod http;
pub mod ratelimit;
pub mod server;
pub mod tokens;
pub mod totp;
