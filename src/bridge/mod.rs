//! Bridge 层：终端屏幕解析、媒体、工作区与远程同步（对照基线 `internal/bridge`）。
//!
//! 迁移顺序按依赖从少到多：先屏幕/文本解析，再媒体与上传，最后服务循环与
//! 远程同步。每个子模块都保持可离线测试（不联网、不依赖真实终端）。

pub mod agent_defaults;
pub mod agent_defaults_rpc;
pub mod btw_compact;
pub mod chat_trace;
pub mod creds;
pub mod dialog;
pub mod dispatch;
pub mod handover;
pub mod leases;
pub mod media;
pub mod media_upload;
pub mod operations;
pub mod proc_conv;
pub mod prose_tail;
pub mod pty_stream;
pub mod push_watcher;
pub mod qr;
pub mod remote_frames;
pub mod remote_handler;
pub mod remote_logic;
mod rig_provider;
pub mod rpc_socket;
pub mod runtime_bridge;
pub mod service;
pub mod service_flow;
pub mod service_logic;
pub mod session_scan;
pub mod socket;
pub mod streaming_draft;
pub mod workspace_browse;
pub mod workspace_context;
pub mod workspace_index;
pub mod workspace_manage;
