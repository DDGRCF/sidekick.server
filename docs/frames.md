# V3 帧覆盖表

当前规则见[协议与模块设计](design-v3.md)。表中 57 个编号沿用基线，V2 旧验证记录不能作为 V3 验收结果。V3 数据样本从旧向量按新字段布局迁移，未做独立客户端互验。

| 编号 | 字段 | 类型 | 证据 |
|---|---|---|---|
| 10 | `hello` | `Hello` | 待 V3 联调 |
| 11 | `error` | `Error` | 新增 `ERROR_CODE_TIMED_OUT=7`（慢请求预算到期）；慢帧异步分发见 `tests/bridge_dispatch.rs` |
| 12 | `ack` | `Ack` | 待 V3 联调 |
| 20 | `list_sessions` | `ListSessionsRequest` | 待 V3 联调 |
| 21 | `sessions` | `ListSessionsResponse` | 待 V3 联调 |
| 22 | `list_history` | `ListHistoryRequest` | 待 V3 联调 |
| 23 | `history` | `ListHistoryResponse` | 待 V3 联调 |
| 24 | `get_messages` | `GetMessagesRequest` | `anchor`（`MessageAnchor{seq,message_id}`）必填并校验历史链，缺失/空返回 `INVALID_ARGUMENT`（全新协议，不兼容旧客户端）；用例见 `tests/frames.rs`、`tests/history_registry.rs`、`tests/bridge_remote_anchor.rs` |
| 25 | `messages` | `GetMessagesResponse` | `reset_reason` 新增 `RESET_REASON_HISTORY_REWRITE=2`（携带当前尾窗）；`tests/bridge_remote_anchor.rs` |
| 30 | `subscribe` | `SubscribeRequest` | 待 V3 联调 |
| 31 | `unsubscribe` | `UnsubscribeRequest` | 待 V3 联调 |
| 32 | `event` | `SessionEvent` | 待 V3 联调 |
| 40 | `input` | `InputRequest` | 待 V3 联调 |
| 41 | `keys` | `KeysRequest` | 待 V3 联调 |
| 42 | `start_session` | `StartSessionRequest` | 待 V3 联调 |
| 43 | `session_started` | `StartSessionResponse` | 待 V3 联调 |
| 44 | `stop_session` | `StopSessionRequest` | 待 V3 联调 |
| 50 | `presence` | `Presence` | 待 V3 联调 |
| 51 | `get_media` | `GetMediaRequest` | 待 V3 联调 |
| 52 | `media` | `GetMediaResponse` | 待 V3 联调 |
| 53 | `list_files` | `ListFilesRequest` | 待 V3 联调 |
| 54 | `files` | `ListFilesResponse` | 待 V3 联调 |
| 55 | `list_commands` | `ListCommandsRequest` | 待 V3 联调 |
| 56 | `commands` | `ListCommandsResponse` | 待 V3 联调 |
| 57 | `upload_media` | `UploadMediaRequest` | 待 V3 联调 |
| 58 | `upload_media_resp` | `UploadMediaResponse` | 待 V3 联调 |
| 59 | `handover_session` | `HandoverSessionRequest` | 待 V3 联调 |
| 60 | `handover_session_resp` | `HandoverSessionResponse` | 待 V3 联调 |
| 61 | `get_session_config` | `GetSessionConfigRequest` | 待 V3 联调 |
| 62 | `session_config` | `SessionConfig` | 待 V3 联调 |
| 63 | `set_session_config` | `SetSessionConfigRequest` | 待 V3 联调 |
| 64 | `respond_runtime_request` | `RespondRuntimeRequest` | 待 V3 联调 |
| 65 | `interrupt_turn` | `InterruptTurnRequest` | 待 V3 联调 |
| 66 | `get_workspace_context` | `GetWorkspaceContextRequest` | 待 V3 联调 |
| 67 | `workspace_context` | `WorkspaceContext` | 待 V3 联调 |
| 68 | `open_in_nvim` | `OpenInNvimRequest` | 待 V3 联调 |
| 69 | `open_in_nvim_resp` | `OpenInNvimResponse` | 待 V3 联调 |
| 70 | `list_dir` | `ListDirRequest` | 待 V3 联调 |
| 71 | `list_dir_resp` | `ListDirResponse` | 待 V3 联调 |
| 72 | `read_file` | `ReadFileRequest` | 待 V3 联调 |
| 73 | `read_file_resp` | `ReadFileResponse` | 待 V3 联调 |
| 74 | `btw_query` | `BtwQueryRequest` | 待 V3 联调 |
| 75 | `btw_query_resp` | `BtwQueryResponse` | 待 V3 联调 |
| 76 | `compact_session` | `CompactSessionRequest` | 待 V3 联调 |
| 77 | `compact_session_resp` | `CompactSessionResponse` | 待 V3 联调 |
| 78 | `browse_host_dirs` | `BrowseHostDirsRequest` | 待 V3 联调 |
| 79 | `browse_host_dirs_resp` | `BrowseHostDirsResponse` | 待 V3 联调 |
| 80 | `add_workspace` | `AddWorkspaceRequest` | 待 V3 联调 |
| 81 | `add_workspace_resp` | `AddWorkspaceResponse` | 待 V3 联调 |
| 82 | `pty_write` | `PtyWriteRequest` | 待 V3 联调 |
| 83 | `pty_resize` | `PtyResizeRequest` | 待 V3 联调 |
| 84 | `switch_to_terminal` | `SwitchToTerminalRequest` | 待 V3 联调 |
| 85 | `switch_to_terminal_resp` | `SwitchToTerminalResponse` | 待 V3 联调 |
| 86 | `get_agent_default` | `GetAgentDefaultRequest` | 待 V3 联调 |
| 87 | `agent_default_resp` | `AgentDefaultResponse` | 待 V3 联调 |
| 88 | `set_agent_default` | `SetAgentDefaultRequest` | 待 V3 联调 |
| 89 | `clear_agent_default` | `ClearAgentDefaultRequest` | 待 V3 联调 |
