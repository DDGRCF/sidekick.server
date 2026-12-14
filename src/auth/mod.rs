//! Relay 认证：Ed25519 访问令牌、不透明刷新令牌与限流（对照基线 `internal/auth`）。
//!
//! 这一层只管密码学与预算：JWT 的签发/校验、令牌哈希、随机码、令牌桶限流。
//! HTTP 路由（`server.go`）与存储层在后续提交迁移。

pub mod ratelimit;
pub mod tokens;
