//! RemoteHandler 帧构造与路由表。
#![forbid(unsafe_code)]

use sidekick_core::bridge::remote_frames::{
    ack_frame, capabilities_from_list, error_frame, event_frame, frame_route_name, reply_frame,
    supports_chat_identity,
};
use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::bridge::service_logic::ServiceError;
use sidekick_core::frames::{
    Ack, AddWorkspaceRequest, BrowseHostDirsRequest, BtwQueryRequest, ClearAgentDefaultRequest,
    CompactSessionRequest, ErrorCode, FrameBody, GetAgentDefaultRequest, GetMediaRequest,
    GetMessagesRequest, GetSessionConfigRequest, GetWorkspaceContextRequest,
    HandoverSessionRequest, Hello, InputRequest, InterruptTurnRequest, KeysRequest,
    ListCommandsRequest, ListDirRequest, ListFilesRequest, ListHistoryRequest, ListSessionsRequest,
    OpenInNvimRequest, Presence, ProtocolVersion, PtyResizeRequest, PtyWriteRequest,
    ReadFileRequest, RespondRuntimeRequest, SessionEvent, SetAgentDefaultRequest,
    SetSessionConfigRequest, StartSessionRequest, StopSessionRequest, SubscribeRequest,
    SwitchToTerminalRequest, UnsubscribeRequest, UploadMediaRequest,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn reply_stamping_rules() -> TResult {
    // 有 reply_to：版本 V3，id 为响应序号。
    let frame = ack_frame(42, 7);
    assert_eq!(frame.version, ProtocolVersion::V3);
    assert_eq!(frame.reply_to, 42);
    assert_eq!(frame.id, 7);
    assert!(matches!(frame.body, Some(FrameBody::Ack(Ack {}))));

    // 无 reply_to（异步）：分配 next_event_id。
    let frame = reply_frame(0, 9, FrameBody::Hello(Hello::default()));
    assert_eq!(frame.reply_to, 0);
    assert_eq!(frame.id, 9);
    assert_eq!(frame.version, ProtocolVersion::V3);

    // 错误帧保留错误码与文案。
    let error = ServiceError::new(ErrorCode::NotFound, "没找到");
    let frame = error_frame(5, 0, &error);
    assert_eq!(frame.reply_to, 5);
    assert_eq!(frame.id, 0);
    match frame.body {
        Some(FrameBody::Error(inner)) => {
            assert_eq!(inner.code, ErrorCode::NotFound);
            assert_eq!(inner.message, "没找到");
        }
        other => return Err(format!("应为 Error: {other:?}").into()),
    }

    // 事件帧固定 id/reply_to 为 0 且版本 V3。
    let event = SessionEvent {
        session_id: "s1".to_owned(),
        event_seq: 3,
        kind: None,
    };
    let frame = event_frame(event.clone());
    assert_eq!(frame.version, ProtocolVersion::V3);
    assert_eq!(frame.id, 0);
    assert_eq!(frame.reply_to, 0);
    match frame.body {
        Some(FrameBody::Event(inner)) => assert_eq!(inner, event),
        other => return Err(format!("应为 Event: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn route_table_covers_all_dispatched_bodies() -> TResult {
    let cases: Vec<(FrameBody, &str)> = vec![
        (FrameBody::Hello(Hello::default()), "hello"),
        (
            FrameBody::ListSessions(ListSessionsRequest::default()),
            "list_sessions",
        ),
        (
            FrameBody::ListHistory(ListHistoryRequest::default()),
            "list_history",
        ),
        (
            FrameBody::GetMessages(GetMessagesRequest::default()),
            "get_messages",
        ),
        (
            FrameBody::Subscribe(SubscribeRequest::default()),
            "subscribe",
        ),
        (
            FrameBody::Unsubscribe(UnsubscribeRequest::default()),
            "unsubscribe",
        ),
        (FrameBody::Input(InputRequest::default()), "input"),
        (FrameBody::Keys(KeysRequest::default()), "keys"),
        (
            FrameBody::StartSession(StartSessionRequest::default()),
            "start_session",
        ),
        (
            FrameBody::StopSession(StopSessionRequest::default()),
            "stop_session",
        ),
        (FrameBody::Presence(Presence::default()), "presence"),
        (FrameBody::GetMedia(GetMediaRequest::default()), "get_media"),
        (
            FrameBody::UploadMedia(UploadMediaRequest::default()),
            "upload_media",
        ),
        (
            FrameBody::HandoverSession(HandoverSessionRequest::default()),
            "handover_session",
        ),
        (
            FrameBody::ListFiles(ListFilesRequest::default()),
            "list_files",
        ),
        (FrameBody::ListDir(ListDirRequest::default()), "list_dir"),
        (FrameBody::ReadFile(ReadFileRequest::default()), "read_file"),
        (
            FrameBody::ListCommands(ListCommandsRequest::default()),
            "list_commands",
        ),
        (
            FrameBody::GetSessionConfig(GetSessionConfigRequest::default()),
            "get_session_config",
        ),
        (
            FrameBody::GetAgentDefault(GetAgentDefaultRequest::default()),
            "get_agent_default",
        ),
        (
            FrameBody::SetAgentDefault(SetAgentDefaultRequest::default()),
            "set_agent_default",
        ),
        (
            FrameBody::ClearAgentDefault(ClearAgentDefaultRequest::default()),
            "clear_agent_default",
        ),
        (
            FrameBody::SetSessionConfig(SetSessionConfigRequest::default()),
            "set_session_config",
        ),
        (
            FrameBody::RespondRuntimeRequest(RespondRuntimeRequest::default()),
            "respond_runtime_request",
        ),
        (
            FrameBody::InterruptTurn(InterruptTurnRequest::default()),
            "interrupt_turn",
        ),
        (
            FrameBody::GetWorkspaceContext(GetWorkspaceContextRequest::default()),
            "get_workspace_context",
        ),
        (
            FrameBody::OpenInNvim(OpenInNvimRequest::default()),
            "open_in_nvim",
        ),
        (FrameBody::BtwQuery(BtwQueryRequest::default()), "btw_query"),
        (
            FrameBody::CompactSession(CompactSessionRequest::default()),
            "compact_session",
        ),
        (FrameBody::PtyWrite(PtyWriteRequest::default()), "pty_write"),
        (
            FrameBody::PtyResize(PtyResizeRequest::default()),
            "pty_resize",
        ),
        (
            FrameBody::SwitchToTerminal(SwitchToTerminalRequest::default()),
            "switch_to_terminal",
        ),
        (
            FrameBody::BrowseHostDirs(BrowseHostDirsRequest::default()),
            "browse_host_dirs",
        ),
        (
            FrameBody::AddWorkspace(AddWorkspaceRequest::default()),
            "add_workspace",
        ),
    ];
    assert_eq!(cases.len(), 34, "路由表应覆盖 34 个分支");
    for (body, expected) in cases {
        assert_eq!(frame_route_name(&body), expected);
    }
    // 非请求 body（应答/事件）返回 unsupported。
    assert_eq!(
        frame_route_name(&FrameBody::Event(SessionEvent::default())),
        "unsupported"
    );
    assert_eq!(frame_route_name(&FrameBody::Ack(Ack {})), "unsupported");
    assert_eq!(
        frame_route_name(&FrameBody::Error(Default::default())),
        "unsupported"
    );
    Ok(())
}

#[test]
fn hello_capability_helpers() {
    let caps = capabilities_from_list(&["terminal".to_owned(), CHAT_IDENTITY_CAP.to_owned()]);
    assert!(supports_chat_identity(&caps));
    assert_eq!(caps.get("terminal").copied(), Some(true));
    let caps = capabilities_from_list(&["terminal".to_owned()]);
    assert!(!supports_chat_identity(&caps));
    assert!(!supports_chat_identity(&Default::default()));
}
