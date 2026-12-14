# V2 帧覆盖表

按 `Frame.body` 枚举全部 57 个分支。逐项补充方向、处理函数与成功和失败测试。请求需验证 reply_to，事件需验证 id 与事件序号适用范围，响应需验证客户端解码。不要为通过验收返回空成功。

P2 范围：57 个分支的 wire 编解码与 `validate_v2` 均已完成并与 Go 金样字节互验（`tests/frames.rs`），因此「证据」列的编解码部分是实测结果；业务处理（路由、序号、错误码、持久化）仍按阶段待迁移。

| 编号 | 字段 | 类型 | 证据 |
|---|---|---|---|
| 10 | `hello` | `Hello` | 编解码+校验已验，业务处理待迁移 |
| 11 | `error` | `Error` | 编解码+校验已验，业务处理待迁移 |
| 12 | `ack` | `Ack` | 编解码+校验已验，业务处理待迁移 |
| 20 | `list_sessions` | `ListSessionsRequest` | 编解码+校验已验，业务处理待迁移 |
| 21 | `sessions` | `ListSessionsResponse` | 编解码+校验已验，业务处理待迁移 |
| 22 | `list_history` | `ListHistoryRequest` | 编解码+校验已验，业务处理待迁移 |
| 23 | `history` | `ListHistoryResponse` | 编解码+校验已验，业务处理待迁移 |
| 24 | `get_messages` | `GetMessagesRequest` | 编解码+校验已验，业务处理待迁移 |
| 25 | `messages` | `GetMessagesResponse` | 编解码+校验已验，业务处理待迁移 |
| 30 | `subscribe` | `SubscribeRequest` | 编解码+校验已验，业务处理待迁移 |
| 31 | `unsubscribe` | `UnsubscribeRequest` | 编解码+校验已验，业务处理待迁移 |
| 32 | `event` | `SessionEvent` | 编解码+校验已验，业务处理待迁移 |
| 40 | `input` | `InputRequest` | 编解码+校验已验，业务处理待迁移 |
| 41 | `keys` | `KeysRequest` | 编解码+校验已验，业务处理待迁移 |
| 42 | `start_session` | `StartSessionRequest` | 编解码+校验已验，业务处理待迁移 |
| 43 | `session_started` | `StartSessionResponse` | 编解码+校验已验，业务处理待迁移 |
| 44 | `stop_session` | `StopSessionRequest` | 编解码+校验已验，业务处理待迁移 |
| 50 | `presence` | `Presence` | 编解码+校验已验，业务处理待迁移 |
| 51 | `get_media` | `GetMediaRequest` | 编解码+校验已验，业务处理待迁移 |
| 52 | `media` | `GetMediaResponse` | 编解码+校验已验，业务处理待迁移 |
| 53 | `list_files` | `ListFilesRequest` | 编解码+校验已验，业务处理待迁移 |
| 54 | `files` | `ListFilesResponse` | 编解码+校验已验，业务处理待迁移 |
| 55 | `list_commands` | `ListCommandsRequest` | 编解码+校验已验，业务处理待迁移 |
| 56 | `commands` | `ListCommandsResponse` | 编解码+校验已验，业务处理待迁移 |
| 57 | `upload_media` | `UploadMediaRequest` | 编解码+校验已验，业务处理待迁移 |
| 58 | `upload_media_resp` | `UploadMediaResponse` | 编解码+校验已验，业务处理待迁移 |
| 59 | `handover_session` | `HandoverSessionRequest` | 编解码+校验已验，业务处理待迁移 |
| 60 | `handover_session_resp` | `HandoverSessionResponse` | 编解码+校验已验，业务处理待迁移 |
| 61 | `get_session_config` | `GetSessionConfigRequest` | 编解码+校验已验，业务处理待迁移 |
| 62 | `session_config` | `SessionConfig` | 编解码+校验已验，业务处理待迁移 |
| 63 | `set_session_config` | `SetSessionConfigRequest` | 编解码+校验已验，业务处理待迁移 |
| 64 | `respond_runtime_request` | `RespondRuntimeRequest` | 编解码+校验已验，业务处理待迁移 |
| 65 | `interrupt_turn` | `InterruptTurnRequest` | 编解码+校验已验，业务处理待迁移 |
| 66 | `get_workspace_context` | `GetWorkspaceContextRequest` | 编解码+校验已验，业务处理待迁移 |
| 67 | `workspace_context` | `WorkspaceContext` | 编解码+校验已验，业务处理待迁移 |
| 68 | `open_in_nvim` | `OpenInNvimRequest` | 编解码+校验已验，业务处理待迁移 |
| 69 | `open_in_nvim_resp` | `OpenInNvimResponse` | 编解码+校验已验，业务处理待迁移 |
| 70 | `list_dir` | `ListDirRequest` | 编解码+校验已验，业务处理待迁移 |
| 71 | `list_dir_resp` | `ListDirResponse` | 编解码+校验已验，业务处理待迁移 |
| 72 | `read_file` | `ReadFileRequest` | 编解码+校验已验，业务处理待迁移 |
| 73 | `read_file_resp` | `ReadFileResponse` | 编解码+校验已验，业务处理待迁移 |
| 74 | `btw_query` | `BtwQueryRequest` | 编解码+校验已验，业务处理待迁移 |
| 75 | `btw_query_resp` | `BtwQueryResponse` | 编解码+校验已验，业务处理待迁移 |
| 76 | `compact_session` | `CompactSessionRequest` | 编解码+校验已验，业务处理待迁移 |
| 77 | `compact_session_resp` | `CompactSessionResponse` | 编解码+校验已验，业务处理待迁移 |
| 78 | `browse_host_dirs` | `BrowseHostDirsRequest` | 编解码+校验已验，业务处理待迁移 |
| 79 | `browse_host_dirs_resp` | `BrowseHostDirsResponse` | 编解码+校验已验，业务处理待迁移 |
| 80 | `add_workspace` | `AddWorkspaceRequest` | 编解码+校验已验，业务处理待迁移 |
| 81 | `add_workspace_resp` | `AddWorkspaceResponse` | 编解码+校验已验，业务处理待迁移 |
| 82 | `pty_write` | `PtyWriteRequest` | 编解码+校验已验，业务处理待迁移 |
| 83 | `pty_resize` | `PtyResizeRequest` | 编解码+校验已验，业务处理待迁移 |
| 84 | `switch_to_terminal` | `SwitchToTerminalRequest` | 编解码+校验已验，业务处理待迁移 |
| 85 | `switch_to_terminal_resp` | `SwitchToTerminalResponse` | 编解码+校验已验，业务处理待迁移 |
| 86 | `get_agent_default` | `GetAgentDefaultRequest` | 编解码+校验已验，业务处理待迁移 |
| 87 | `agent_default_resp` | `AgentDefaultResponse` | 编解码+校验已验，业务处理待迁移 |
| 88 | `set_agent_default` | `SetAgentDefaultRequest` | 编解码+校验已验，业务处理待迁移 |
| 89 | `clear_agent_default` | `ClearAgentDefaultRequest` | 编解码+校验已验，业务处理待迁移 |
