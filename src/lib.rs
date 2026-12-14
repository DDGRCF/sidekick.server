//! Sidekick 的 Rust 实验核心。
//!
//! 首个迁移单元为会话身份。此包暂不启动服务、不访问用户状态。
//! 已提供 SID 路径规整、哈希生成与解析。
#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// 会话身份 SID 的路径规整、生成与解析。
pub mod sid;
