//! Sidekick 的 Rust 实验核心。
//!
//! 首个迁移单元为会话身份。此包暂不启动服务、不访问用户状态。
//! 已提供 SID 路径规整、哈希生成与解析。
//!
//! P1.3 增补状态、配置、日志与单写者锁的探测/解析/写入边界：
//! 状态与配置的读写均以显式注入的 home/环境为准，写入采用
//! 「临时文件 + 同步 + 原子重命名」，且不依赖进程全局状态。
//!
//! P2 增补 V2 编解码、单会话事件与订阅、本地 Unix socket RPC：
//! 帧编解码为标准库 protobuf wire 实现（无新依赖），事件状态机只以
//! 注入时钟驱动，本地 RPC 数据面由注入后端适配。
#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// Agent 结构化事件翻译（Pi/Codex/Claude/Antigravity/Devin），对照基线 `internal/agentstream`。
pub mod agentstream;
/// Relay 认证（Ed25519 JWT、不透明令牌、限流），对照基线 `internal/auth`。
pub mod auth;
/// Bridge 层：终端屏幕解析、媒体与远程同步（对照基线 `internal/bridge`）。
pub mod bridge;
/// 二进制入口参数解析。
pub mod cli;
/// Bridge/Relay 的 TOML 配置加载、工作区校验与原子保存。
pub mod config;
/// V2 帧类型与 protobuf wire 编解码（生成文件，见 tools/generate_frames.py）。
pub mod frames;
/// Provider 原生日志的解析基础设施（预览、时间戳、分页窗口与注入信封清洗）。
pub mod history;
mod inline_questions;
/// 本地 Unix socket 控制面与 rpc_watch 长连接。
pub mod local_rpc;
/// 结构化日志（级别过滤、文本/JSON 输出）与查询参数脱敏。
pub mod logging;
/// 终端复用器抽象（tmux / zellij），对照基线 `internal/mux`。
pub mod mux;
/// 最小 HTTP/1.1 与 WebSocket 基础层。
pub mod net;
/// L2 Noise 传输（XXpsk3/KK、分块、对端固定），对照基线 `internal/noise`。
pub mod noise;
mod platform;
/// 离线推送：端点校验、限流与 ntfy 文案。
pub mod push;
/// Relay 服务骨架（HTTP 监听与 WS 升级）。
pub mod relay;
/// Bridge 侧出站 relay 连接状态机。
pub mod relayclient;
/// Relay 的 WSS 设备路由中心，对照基线 `internal/relayhub`。
pub mod relayhub;
/// 原生 RPC Agent 进程的生命周期管理（驱动、子进程与事件落地）。
pub mod runtime;
/// 单会话事件状态机与订阅盖戳。
pub mod session;
/// 会话身份 SID 的路径规整、生成与解析。
pub mod sid;
/// Bridge 持久化会话状态与原生事件活动。
pub mod state;
/// Relay 的 SQLite 存储与迁移，对照基线 `internal/store`。
pub mod store;
/// 跨进程单写者文件锁（flock）的路径、探测与持有。
pub mod writerlock;

use std::env;
mod atomic;
mod pi_text;

/// 读取环境变量，缺失时为空字符串（与 Go `os.Getenv` 一致）。
pub(crate) fn env_str(name: &str) -> String {
    env::var(name).unwrap_or_default()
}

/// 当前用户的 home 目录（`$HOME`），缺失时为空字符串。
pub(crate) fn home_from_env() -> String {
    env_str("HOME")
}

/// 读取内核记录的真实用户标识，无需挂载 procfs。
pub(crate) fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// 按 Go `filepath.Clean` 语义词法清理 Unix 路径。
///
/// 空字符串清理为 `.`；绝对路径下根目录的 `..` 被消除，相对路径保留
/// 前导 `..`；重复斜线、`.` 组件与尾斜线被清除。不访问文件系统。
pub(crate) fn clean_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let rooted = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match stack.last() {
                Some(&"..") | None if !rooted => stack.push(".."),
                Some(_) => {
                    stack.pop();
                }
                None => {}
            },
            other => stack.push(other),
        }
    }
    if rooted {
        if stack.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", stack.join("/"))
        }
    } else if stack.is_empty() {
        ".".to_owned()
    } else {
        stack.join("/")
    }
}

/// 按 Go `filepath.Join` 语义拼接并清理（空元素忽略，绝对段不替换前序）。
pub(crate) fn join_clean(parts: &[&str]) -> String {
    let mut joined = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push('/');
        }
        joined.push_str(part);
    }
    if joined.is_empty() {
        String::new()
    } else {
        clean_path(&joined)
    }
}
