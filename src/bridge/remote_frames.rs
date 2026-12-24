//! `RemoteHandler` 的回复帧构造与帧路由表（对照 `remote.go` 的 `processFrame`/`reply*`）。

use crate::bridge::remote_logic::CHAT_IDENTITY_CAP;
use crate::bridge::service_logic::ServiceError;
use crate::frames::{Ack, Error, Frame, FrameBody, ProtocolVersion, SessionEvent};

/// 为响应分配单独的发送序号，reply_to 关联原请求。
pub fn reply_frame(reply_to: u64, next_event_id: u64, body: FrameBody) -> Frame {
    Frame {
        version: ProtocolVersion::V3,
        id: next_event_id,
        reply_to,
        body: Some(body),
    }
}

/// 成功应答（空 `Ack`）。
pub fn ack_frame(reply_to: u64, next_event_id: u64) -> Frame {
    reply_frame(reply_to, next_event_id, FrameBody::Ack(Ack {}))
}

/// 错误应答（带协议错误码）。
pub fn error_frame(reply_to: u64, next_event_id: u64, error: &ServiceError) -> Frame {
    reply_frame(
        reply_to,
        next_event_id,
        FrameBody::Error(Error {
            code: error.code,
            message: error.message.clone(),
        }),
    )
}

/// 服务端主动事件帧（`id == 0`）。
pub fn event_frame(event: SessionEvent) -> Frame {
    Frame {
        version: ProtocolVersion::V3,
        id: 0,
        reply_to: 0,
        body: Some(FrameBody::Event(event)),
    }
}

/// 请求帧对应的处理分支名（与 `processFrame` 的 switch 分支一一对应）。
pub fn frame_route_name(body: &FrameBody) -> &'static str {
    match body {
        FrameBody::Hello(_) => "hello",
        FrameBody::ListSessions(_) => "list_sessions",
        FrameBody::ListHistory(_) => "list_history",
        FrameBody::GetMessages(_) => "get_messages",
        FrameBody::Subscribe(_) => "subscribe",
        FrameBody::Unsubscribe(_) => "unsubscribe",
        FrameBody::Input(_) => "input",
        FrameBody::Keys(_) => "keys",
        FrameBody::StartSession(_) => "start_session",
        FrameBody::StopSession(_) => "stop_session",
        FrameBody::Presence(_) => "presence",
        FrameBody::DesktopPreview(_) => "desktop_preview",
        FrameBody::GetMedia(_) => "get_media",
        FrameBody::UploadMedia(_) => "upload_media",
        FrameBody::HandoverSession(_) => "handover_session",
        FrameBody::ListFiles(_) => "list_files",
        FrameBody::ListDir(_) => "list_dir",
        FrameBody::ReadFile(_) => "read_file",
        FrameBody::ListCommands(_) => "list_commands",
        FrameBody::AgentMaintenance(_) => "agent_maintenance",
        FrameBody::GetSessionConfig(_) => "get_session_config",
        FrameBody::GetAgentDefault(_) => "get_agent_default",
        FrameBody::SetAgentDefault(_) => "set_agent_default",
        FrameBody::ClearAgentDefault(_) => "clear_agent_default",
        FrameBody::SetSessionConfig(_) => "set_session_config",
        FrameBody::RespondRuntimeRequest(_) => "respond_runtime_request",
        FrameBody::InterruptTurn(_) => "interrupt_turn",
        FrameBody::GetWorkspaceContext(_) => "get_workspace_context",
        FrameBody::OpenInNvim(_) => "open_in_nvim",
        FrameBody::Rig(_) => "rig",
        FrameBody::BtwQuery(_) => "btw_query",
        FrameBody::CompactSession(_) => "compact_session",
        FrameBody::PtyWrite(_) => "pty_write",
        FrameBody::PtyResize(_) => "pty_resize",
        FrameBody::SwitchToTerminal(_) => "switch_to_terminal",
        FrameBody::BrowseHostDirs(_) => "browse_host_dirs",
        FrameBody::AddWorkspace(_) => "add_workspace",
        _ => "unsupported",
    }
}

/// `Hello` 声明的能力列表 → 能力位图。
pub fn capabilities_from_list(capabilities: &[String]) -> std::collections::BTreeMap<String, bool> {
    capabilities
        .iter()
        .map(|capability| (capability.clone(), true))
        .collect()
}

/// 该能力位图是否满足聊天身份要求。
pub fn supports_chat_identity(capabilities: &std::collections::BTreeMap<String, bool>) -> bool {
    capabilities
        .get(CHAT_IDENTITY_CAP)
        .copied()
        .unwrap_or(false)
}
