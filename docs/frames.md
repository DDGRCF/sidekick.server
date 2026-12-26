# V3 帧覆盖表

当前规则见[协议与模块设计](design-v3.md)。表中共 63 个编号，V2 旧验证记录不能作为 V3 验收结果。V3 数据样本从旧向量按新字段布局迁移，未做独立客户端互验。

| 编号 | 字段 | 类型 | 证据 |
|---|---|---|---|
| 10 | `hello` | `Hello` | 待 V3 联调 |
| 11 | `error` | `Error` | 新增 `ERROR_CODE_TIMED_OUT=7`（慢请求预算到期）；慢帧异步分发见 `tests/bridge_dispatch.rs` |
| 12 | `ack` | `Ack` | 待 V3 联调 |
| 20 | `list_sessions` | `ListSessionsRequest` | 待 V3 联调 |
| 21 | `sessions` | `ListSessionsResponse` | 待 V3 联调 |
| 22 | `list_history` | `ListHistoryRequest` | 待 V3 联调 |
| 23 | `history` | `ListHistoryResponse` | 待 V3 联调 |
| 24 | `get_messages` | `GetMessagesRequest` | `anchor`（`MessageAnchor{seq,message_id}`）仅在首屏 before_seq=0 可省略，其余请求缺失或显式空锚点返回 `INVALID_ARGUMENT`（全新协议，不兼容旧客户端）；用例见 `tests/frames.rs`、`tests/history_registry.rs`、`tests/bridge_remote_anchor.rs` |
| 25 | `messages` | `GetMessagesResponse` | `reset_reason` 新增 `RESET_REASON_HISTORY_REWRITE=2`（携带当前尾窗）；`tests/bridge_remote_anchor.rs` |
| 30 | `subscribe` | `SubscribeRequest` | 待 V3 联调 |
| 31 | `unsubscribe` | `UnsubscribeRequest` | 待 V3 联调 |
| 32 | `event` | `SessionEvent` | 待 V3 联调 |
| 40 | `input` | `InputRequest` | delivery 字段 4 由 input_delivery_v1 协商。tests/frames.rs 验证旧字节及 steer、queue 往返 |
| 41 | `keys` | `KeysRequest` | 待 V3 联调 |
| 42 | `start_session` | `StartSessionRequest` | 待 V3 联调 |
| 43 | `session_started` | `StartSessionResponse` | 待 V3 联调 |
| 44 | `stop_session` | `StopSessionRequest` | 待 V3 联调 |
| 50 | `presence` | `Presence` | 待 V3 联调 |
| 51 | `get_media` | `GetMediaRequest` | 主仓库 tests/standalone.py 通过本地 CLI 验证分块帧往返和文件一致性，远端待联调 |
| 52 | `media` | `GetMediaResponse` | 主仓库 tests/standalone.py 通过本地 CLI 验证分块帧往返和文件一致性，远端待联调 |
| 53 | `list_files` | `ListFilesRequest` | 待 V3 联调 |
| 54 | `files` | `ListFilesResponse` | 待 V3 联调 |
| 55 | `list_commands` | `ListCommandsRequest` | 待 V3 联调 |
| 56 | `commands` | `ListCommandsResponse` | 待 V3 联调 |
| 57 | `upload_media` | `UploadMediaRequest` | 主仓库 tests/standalone.py 通过本地 CLI 验证分块帧往返和文件一致性，远端待联调 |
| 58 | `upload_media_resp` | `UploadMediaResponse` | 主仓库 tests/standalone.py 通过本地 CLI 验证分块帧往返和文件一致性，远端待联调 |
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
| 90 | `agent_maintenance` | `AgentMaintenanceRequest` | 版本检查、安装或原地重启 |
| 91 | `agent_maintenance_resp` | `AgentMaintenanceResponse` | 版本或恢复后的会话 |
| 92 | `desktop_preview` | `DesktopPreviewRequest` | 连接内只读启动或组合请求画面和键鼠授权、重选、轮询切屏或调节画质、答复、忘记与停止 |
| 93 | `desktop_preview_resp` | `DesktopPreviewResponse` | 预览状态、来源数量、记忆状态及视频协商 |
| 94 | `rig` | `RigRequest` | 工作区消息、推荐、记忆管理和会话转出，按轮次与会话身份校验 |
| 95 | `rig_resp` | `RigResponse` | Rig 隔离模拟测试覆盖调用快照、工作区记忆和转出 |

### Rig 项目技能

任务扩展沿用帧 94 和 95。RigRequest.plan 11 用于 schedule、pause、resume、cancel，task_key 12 用于 locate。新计划 id 与 revision 留空，修改时按原 id 和 revision 比较后替换。next_at 和 anchor 以 Unix 秒为单位。tasks 只返回目录下的计划和执行快照，不携带审批凭证。

RigResponse.tasks_supported 14 表示任务功能可用，plans 15 和 tasks 16 由 tasks 或管理操作回送。Android 在 Hello 声明 rig_alerts_v1 后，可收到 id 和 reply_to 均为零的独立 RigResponse.alert 17。通知只带 key、kind、event_id。task_cwd 18 仅由 locate 返回，current_key 19 供打开通知时对照 live state，审批必须使用当前轮最新的 approval_id。

RigRequest 字段 10 skill 只用于自动协作的 send。空值保留自动选择。空闲 state 的 RigResponse 字段 13 skills 是重复 RigSkill，字段 1 为目录名，字段 2 为简短说明。旧 Bridge 不提供列表，客户端不显示选择入口。

### NativeStart 从 Pi 终端切回

Hello 的 pi_terminal_return_v1 表示可以在 NativeStart 的字段 1 传 source_terminal_id。必须是同一工作区的活动 Pi 终端，resume_conversation_id 留空。Bridge 从终端实例读取实际的会话号和落盘状态，已落盘时恢复该历史，否则创建空会话。返回 SessionStarted 中的真实 RPC 标识。客户端收到成功后替换路由。未声明能力时保留原终端并提示升级，禁止拿旧会话号发起新建。普通新建与历史恢复不传来源终端。

Rust、Android 和 iOS 对应的 remote.proto SHA-256 为 ca3350774a8579e122537522fea4c5f0b5643ed418ef8e6bd49ab2ae320f72d0。
