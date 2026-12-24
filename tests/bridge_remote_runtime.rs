//! 远端运行时帧接线：会话配置、命令、旁白、压缩与 Agent 默认。
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sidekick_core::bridge::remote_handler::{RemoteConnection, RemoteHandler};
use sidekick_core::bridge::remote_logic::CHAT_IDENTITY_CAP;
use sidekick_core::frames::{
    AgentDefault, AgentDefaultResponse, BtwQueryRequest, BtwQueryResponse,
    ClearAgentDefaultRequest, CompactSessionRequest, CompactSessionResponse, ErrorCode, Frame,
    FrameBody, GetAgentDefaultRequest, GetSessionConfigRequest, Hello, ListCommandsRequest,
    ListCommandsResponse, ListSessionsRequest, ProtocolVersion, QuotaInfo, RuntimeMode,
    SessionConfig, SetAgentDefaultRequest, SetSessionConfigRequest, SlashCommand,
};
use sidekick_core::local_rpc::{
    AgentBackend, HistoryBackend, LocalError, SessionBackend, TerminalBackend, WorkspaceBackend,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct RuntimeBackend {
    calls: Mutex<Vec<String>>,
    session: Option<Arc<sidekick_core::session::SingleSession>>,
}

impl RuntimeBackend {
    fn record(&self, call: &str) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(call.to_owned());
        }
    }
}

impl SessionBackend for RuntimeBackend {
    fn rpc_session(&self, id: &str) -> Option<Arc<dyn sidekick_core::local_rpc::RpcSessionHandle>> {
        let session = self.session.as_ref().filter(|s| s.sid() == id)?;
        Some(Arc::new(sidekick_core::local_rpc::SessionRpcHandle::new(
            Arc::clone(session),
        )))
    }

    fn stop_session(&self, _id: &str) -> Result<(), LocalError> {
        self.record("stop");
        Ok(())
    }

    fn interrupt_session(&self, _id: &str, _conv: Option<&str>) -> Result<(), LocalError> {
        self.record("interrupt");
        Ok(())
    }

    fn list_sessions(&self) -> Result<Vec<sidekick_core::frames::Session>, LocalError> {
        Ok(Vec::new())
    }
}
impl HistoryBackend for RuntimeBackend {}
impl AgentBackend for RuntimeBackend {
    fn session_config(&self, id: &str) -> Result<SessionConfig, LocalError> {
        self.record(&format!("session_config:{id}"));
        if id != "s1" {
            return Err(LocalError::not_found("session not found"));
        }
        Ok(SessionConfig {
            session_id: id.to_owned(),
            model: "gpt-5".to_owned(),
            thinking_level: "high".to_owned(),
            ..Default::default()
        })
    }
    fn set_session_config(
        &self,
        id: &str,
        model: &str,
        thinking: &str,
        runtime_mode: RuntimeMode,
    ) -> Result<SessionConfig, LocalError> {
        self.record(&format!(
            "set_session_config:{id}:{model}:{thinking}:{:?}",
            runtime_mode
        ));
        Ok(SessionConfig {
            session_id: id.to_owned(),
            model: model.to_owned(),
            thinking_level: thinking.to_owned(),
            runtime_mode,
            ..Default::default()
        })
    }
    fn list_commands(
        &self,
        request: &ListCommandsRequest,
    ) -> Result<Vec<SlashCommand>, LocalError> {
        self.record(&format!("list_commands:{}", request.session_id));
        Ok(vec![SlashCommand {
            name: "compact".to_owned(),
            description: "压缩上下文".to_owned(),
            ..Default::default()
        }])
    }
    fn btw_query(&self, request: &BtwQueryRequest) -> Result<BtwQueryResponse, LocalError> {
        self.record(&format!("btw_query:{}", request.question));
        if request.question.trim().is_empty() {
            return Err(LocalError::invalid("question required"));
        }
        Ok(BtwQueryResponse {
            answer: "旁白答案".to_owned(),
            model: "gpt-5".to_owned(),
            tool: "codex".to_owned(),
        })
    }
    fn compact_session(&self, id: &str, instructions: &str) -> Result<(bool, String), LocalError> {
        self.record(&format!("compact:{id}:{instructions}"));
        Ok((true, "压缩已开始".to_owned()))
    }
    fn agent_default(&self, tool: &str) -> Result<AgentDefaultResponse, LocalError> {
        self.record(&format!("agent_default:{tool}"));
        Ok(AgentDefaultResponse {
            default: Some(Box::new(AgentDefault {
                tool: tool.to_owned(),
                model: "gpt-5".to_owned(),
                thinking_level: "xhigh".to_owned(),
            })),
        })
    }
    fn set_agent_default(
        &self,
        tool: &str,
        model: &str,
        thinking: &str,
    ) -> Result<AgentDefaultResponse, LocalError> {
        self.record(&format!("set_agent_default:{tool}:{model}:{thinking}"));
        Ok(AgentDefaultResponse {
            default: Some(Box::new(AgentDefault {
                tool: tool.to_owned(),
                model: model.to_owned(),
                thinking_level: thinking.to_owned(),
            })),
        })
    }
    fn clear_agent_default(&self, tool: &str) -> Result<(), LocalError> {
        self.record(&format!("clear_agent_default:{tool}"));
        Ok(())
    }
    fn tool_quotas(&self) -> Vec<(String, QuotaInfo)> {
        self.record("tool_quotas");
        vec![("codex".to_owned(), QuotaInfo::default())]
    }
}
impl TerminalBackend for RuntimeBackend {
    fn pty_write(&self, id: &str, data: &[u8]) -> Result<(), LocalError> {
        self.record(&format!("pty_write:{id}:{}", data.len()));
        if data
            .iter()
            .any(|byte| *byte < 0x20 && *byte != b'\t' && *byte != b'\n')
        {
            return Err(LocalError::unsupported(
                "raw pty control bytes require a native pty session",
            ));
        }
        Ok(())
    }
    fn pty_resize(&self, id: &str, cols: u32, rows: u32, force: bool) -> Result<(), LocalError> {
        self.record(&format!("pty_resize:{id}:{cols}:{rows}:{force}"));
        Ok(())
    }
    fn switch_to_terminal(
        &self,
        request: &sidekick_core::frames::SwitchToTerminalRequest,
    ) -> Result<sidekick_core::frames::SwitchToTerminalResponse, LocalError> {
        self.record(&format!("switch_terminal:{}", request.session_id));
        Ok(sidekick_core::frames::SwitchToTerminalResponse {
            session: Some(Box::new(sidekick_core::frames::Session {
                id: request.session_id.clone(),
                live: true,
                ..Default::default()
            })),
        })
    }
}
impl WorkspaceBackend for RuntimeBackend {
    fn list_dir(
        &self,
        request: &sidekick_core::frames::ListDirRequest,
    ) -> Result<sidekick_core::frames::ListDirResponse, LocalError> {
        self.record(&format!("list_dir:{}:{}", request.cwd, request.rel_path));
        Ok(sidekick_core::frames::ListDirResponse {
            root_cwd: request.cwd.clone(),
            rel_path: request.rel_path.clone(),
            entries: vec![sidekick_core::frames::DirEntry {
                name: "hello.txt".to_owned(),
                is_dir: false,
                size_bytes: 3,
                ..Default::default()
            }],
            truncated: false,
        })
    }
    fn read_file(
        &self,
        request: &sidekick_core::frames::ReadFileRequest,
    ) -> Result<sidekick_core::frames::ReadFileResponse, LocalError> {
        self.record(&format!("read_file:{}:{}", request.rel_path, request.limit));
        Ok(sidekick_core::frames::ReadFileResponse {
            rel_path: request.rel_path.clone(),
            total_size: 3,
            data: b"abc".to_vec(),
            next_offset: 3,
            eof: true,
            ..Default::default()
        })
    }
    fn list_files(
        &self,
        request: &sidekick_core::frames::ListFilesRequest,
    ) -> Result<sidekick_core::frames::ListFilesResponse, LocalError> {
        self.record(&format!("list_files:{}:{}", request.cwd, request.query));
        Ok(sidekick_core::frames::ListFilesResponse {
            root_cwd: request.cwd.clone(),
            files: vec![sidekick_core::frames::FileEntry {
                rel_path: "hello.txt".to_owned(),
                is_dir: false,
                size_bytes: 3,
            }],
            truncated: false,
        })
    }
    fn get_workspace_context(
        &self,
        request: &sidekick_core::frames::GetWorkspaceContextRequest,
    ) -> Result<sidekick_core::frames::WorkspaceContext, LocalError> {
        self.record(&format!("context:{}:{}", request.cwd, request.include_diff));
        Ok(sidekick_core::frames::WorkspaceContext {
            cwd: request.cwd.clone(),
            git_branch: "main".to_owned(),
            ..Default::default()
        })
    }
    fn browse_host_dirs(
        &self,
        request: &sidekick_core::frames::BrowseHostDirsRequest,
    ) -> Result<sidekick_core::frames::BrowseHostDirsResponse, LocalError> {
        self.record(&format!(
            "browse:{}:{}",
            request.path, request.include_hidden
        ));
        Ok(sidekick_core::frames::BrowseHostDirsResponse {
            current_path: "/home".to_owned(),
            home_path: "/home".to_owned(),
            workspace_paths: vec!["/home".to_owned()],
            dirs: vec![sidekick_core::frames::HostDirEntry {
                name: "ws".to_owned(),
                path: "/home/ws".to_owned(),
                is_workspace: true,
                is_git_repo: false,
            }],
            ..Default::default()
        })
    }
    fn open_in_nvim(
        &self,
        request: &sidekick_core::frames::OpenInNvimRequest,
    ) -> Result<sidekick_core::frames::OpenInNvimResponse, LocalError> {
        self.record(&format!("open_in_nvim:{}:{}", request.tool, request.cwd));
        Ok(sidekick_core::frames::OpenInNvimResponse {
            opened: true,
            nvim_server: "/tmp/nvim.sock".to_owned(),
            resume_command: "codex resume conv-1".to_owned(),
            message: String::new(),
        })
    }
}

fn frame(id: u64, body: FrameBody) -> Frame {
    Frame {
        version: ProtocolVersion::V3,
        id,
        reply_to: 0,
        body: Some(body),
    }
}

fn hello() -> Frame {
    frame(
        1,
        FrameBody::Hello(Hello {
            agent: "sidekick-android/0.1.0".to_owned(),
            capabilities: vec![CHAT_IDENTITY_CAP.to_owned()],
            ..Default::default()
        }),
    )
}

fn body_of(frame: Option<Frame>) -> Result<FrameBody, Box<dyn std::error::Error>> {
    let frame = frame.ok_or("缺少响应")?;
    frame.body.ok_or_else(|| "缺少响应 body".into())
}

#[test]
fn runtime_frames_are_routed_to_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    let mut id = 2;

    let config = match body_of(conn.process_request(frame(
        id,
        FrameBody::GetSessionConfig(GetSessionConfigRequest {
            session_id: "s1".to_owned(),
        }),
    )))? {
        FrameBody::SessionConfig(config) => config,
        other => return Err(format!("期望 SessionConfig，得到 {other:?}").into()),
    };
    assert_eq!(config.model, "gpt-5");
    id += 1;

    let updated = match body_of(conn.process_request(frame(
        id,
        FrameBody::SetSessionConfig(SetSessionConfigRequest {
            session_id: "s1".to_owned(),
            model: "gpt-6".to_owned(),
            thinking_level: "low".to_owned(),
            runtime_mode: RuntimeMode::Auto,
        }),
    )))? {
        FrameBody::SessionConfig(config) => config,
        other => return Err(format!("期望 SessionConfig，得到 {other:?}").into()),
    };
    assert_eq!(updated.model, "gpt-6");
    assert_eq!(updated.runtime_mode, RuntimeMode::Auto);
    id += 1;

    let commands = match body_of(conn.process_request(frame(
        id,
        FrameBody::ListCommands(ListCommandsRequest {
            session_id: "s1".to_owned(),
            tool: "codex".to_owned(),
            cwd: "/tmp/ws".to_owned(),
        }),
    )))? {
        FrameBody::Commands(ListCommandsResponse { commands }) => commands,
        other => return Err(format!("期望 Commands，得到 {other:?}").into()),
    };
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "compact");
    id += 1;

    let btw = match body_of(conn.process_request(frame(
        id,
        FrameBody::BtwQuery(BtwQueryRequest {
            session_id: "s1".to_owned(),
            tool: "codex".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            conversation_id: "conv-1".to_owned(),
            question: "为什么".to_owned(),
            quote_author: "me".to_owned(),
            ..Default::default()
        }),
    )))? {
        FrameBody::BtwQueryResp(response) => response,
        other => return Err(format!("期望 BtwQueryResp，得到 {other:?}").into()),
    };
    assert_eq!(btw.answer, "旁白答案");
    id += 1;

    let compact = match body_of(conn.process_request(frame(
        id,
        FrameBody::CompactSession(CompactSessionRequest {
            session_id: "s1".to_owned(),
            instructions: "压缩".to_owned(),
        }),
    )))? {
        FrameBody::CompactSessionResp(CompactSessionResponse { started, status }) => {
            (started, status)
        }
        other => return Err(format!("期望 CompactSessionResp，得到 {other:?}").into()),
    };
    assert!(compact.0);
    assert_eq!(compact.1, "压缩已开始");
    id += 1;

    let default = match body_of(conn.process_request(frame(
        id,
        FrameBody::GetAgentDefault(GetAgentDefaultRequest {
            tool: "codex".to_owned(),
        }),
    )))? {
        FrameBody::AgentDefaultResp(AgentDefaultResponse { default }) => {
            default.ok_or("缺 default")?
        }
        other => return Err(format!("期望 AgentDefaultResp，得到 {other:?}").into()),
    };
    assert_eq!(default.thinking_level, "xhigh");
    id += 1;

    let saved = match body_of(conn.process_request(frame(
        id,
        FrameBody::SetAgentDefault(SetAgentDefaultRequest {
            tool: "codex".to_owned(),
            model: "gpt-6".to_owned(),
            thinking_level: "low".to_owned(),
        }),
    )))? {
        FrameBody::AgentDefaultResp(AgentDefaultResponse { default }) => {
            default.ok_or("缺 default")?
        }
        other => return Err(format!("期望 AgentDefaultResp，得到 {other:?}").into()),
    };
    assert_eq!(saved.model, "gpt-6");
    id += 1;

    match body_of(conn.process_request(frame(
        id,
        FrameBody::ClearAgentDefault(ClearAgentDefaultRequest {
            tool: "codex".to_owned(),
        }),
    )))? {
        FrameBody::Ack(_) => {}
        other => return Err(format!("期望 Ack，得到 {other:?}").into()),
    }
    id += 1;

    // quotas_only 走 tool_quotas，而不是报不支持。
    match body_of(conn.process_request(frame(
        id,
        FrameBody::ListSessions(ListSessionsRequest { quotas_only: true }),
    )))? {
        FrameBody::Sessions(response) => {
            assert_eq!(response.tool_quotas.len(), 1);
            assert_eq!(response.tool_quotas[0].0, "codex");
        }
        other => return Err(format!("期望 Sessions，得到 {other:?}").into()),
    }

    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "session_config:s1"));
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("set_session_config:s1"))
    );
    assert!(calls.iter().any(|call| call == "btw_query:为什么"));
    assert!(calls.iter().any(|call| call == "tool_quotas"));
    Ok(())
}

#[test]
fn backend_errors_become_error_frames() -> TResult {
    let handler = Arc::new(RemoteHandler::new(
        "sidekick-bridge/0.1.0",
        Arc::new(RuntimeBackend::default()),
    ));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    match body_of(conn.process_request(frame(
        2,
        FrameBody::GetSessionConfig(GetSessionConfigRequest {
            session_id: "missing".to_owned(),
        }),
    )))? {
        FrameBody::Error(error) => assert_eq!(error.code, ErrorCode::NotFound),
        other => return Err(format!("期望 Error，得到 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn pty_frames_write_and_resize() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());

    // 文本写入 → Ack。
    match body_of(conn.process_request(frame(
        2,
        FrameBody::PtyWrite(sidekick_core::frames::PtyWriteRequest {
            session_id: "s1".to_owned(),
            data: b"ls -la".to_vec(),
        }),
    )))? {
        FrameBody::Ack(_) => {}
        other => return Err(format!("期望 Ack，得到 {other:?}").into()),
    }
    // 控制字节 → 明确拒绝，不静默错写。
    match body_of(conn.process_request(frame(
        3,
        FrameBody::PtyWrite(sidekick_core::frames::PtyWriteRequest {
            session_id: "s1".to_owned(),
            data: vec![0x03],
        }),
    )))? {
        FrameBody::Error(error) => assert_eq!(error.code, ErrorCode::Unsupported),
        other => return Err(format!("期望 Error(Unsupported)，得到 {other:?}").into()),
    }
    // 尺寸调整 → Ack。
    match body_of(conn.process_request(frame(
        4,
        FrameBody::PtyResize(sidekick_core::frames::PtyResizeRequest {
            session_id: "s1".to_owned(),
            cols: 120,
            rows: 40,
            force: true,
        }),
    )))? {
        FrameBody::Ack(_) => {}
        other => return Err(format!("期望 Ack，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "pty_write:s1:6"));
    assert!(calls.iter().any(|call| call == "pty_resize:s1:120:40:true"));
    Ok(())
}

#[test]
fn browse_frames_reach_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());

    match body_of(conn.process_request(frame(
        2,
        FrameBody::ListDir(sidekick_core::frames::ListDirRequest {
            session_id: "s1".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            rel_path: ".".to_owned(),
        }),
    )))? {
        FrameBody::ListDirResp(response) => {
            assert_eq!(response.entries.len(), 1);
            assert_eq!(response.entries[0].name, "hello.txt");
        }
        other => return Err(format!("期望 ListDirResp，得到 {other:?}").into()),
    }
    match body_of(conn.process_request(frame(
        3,
        FrameBody::ReadFile(sidekick_core::frames::ReadFileRequest {
            session_id: "s1".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            rel_path: "hello.txt".to_owned(),
            offset: 0,
            limit: 0,
        }),
    )))? {
        FrameBody::ReadFileResp(response) => {
            assert_eq!(response.data, b"abc");
            assert!(response.eof);
        }
        other => return Err(format!("期望 ReadFileResp，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "list_dir:/tmp/ws:."));
    assert!(calls.iter().any(|call| call == "read_file:hello.txt:0"));
    Ok(())
}

#[test]
fn list_files_frame_reaches_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    match body_of(conn.process_request(frame(
        2,
        FrameBody::ListFiles(sidekick_core::frames::ListFilesRequest {
            session_id: "s1".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            query: "hel".to_owned(),
            limit: 10,
        }),
    )))? {
        FrameBody::Files(response) => {
            assert_eq!(response.files.len(), 1);
            assert_eq!(response.files[0].rel_path, "hello.txt");
        }
        other => return Err(format!("期望 Files，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "list_files:/tmp/ws:hel"));
    Ok(())
}

#[test]
fn workspace_context_frame_reaches_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    match body_of(conn.process_request(frame(
        2,
        FrameBody::GetWorkspaceContext(sidekick_core::frames::GetWorkspaceContextRequest {
            session_id: "s1".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            include_diff: true,
        }),
    )))? {
        FrameBody::WorkspaceContext(context) => {
            assert_eq!(context.git_branch, "main");
            assert_eq!(context.cwd, "/tmp/ws");
        }
        other => return Err(format!("期望 WorkspaceContext，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "context:/tmp/ws:true"));
    Ok(())
}

#[test]
fn browse_host_dirs_frame_reaches_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    match body_of(conn.process_request(frame(
        2,
        FrameBody::BrowseHostDirs(sidekick_core::frames::BrowseHostDirsRequest {
            path: "/home".to_owned(),
            include_hidden: true,
        }),
    )))? {
        FrameBody::BrowseHostDirsResp(response) => {
            assert_eq!(response.current_path, "/home");
            assert_eq!(response.dirs.len(), 1);
            assert!(response.dirs[0].is_workspace);
        }
        other => return Err(format!("期望 BrowseHostDirsResp，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "browse:/home:true"));
    Ok(())
}

#[test]
fn open_in_nvim_frame_reaches_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    match body_of(conn.process_request(frame(
        2,
        FrameBody::OpenInNvim(sidekick_core::frames::OpenInNvimRequest {
            session_id: "s1".to_owned(),
            tool: "codex".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            conversation_id: "conv-1".to_owned(),
            stop_remote_rpc: true,
        }),
    )))? {
        FrameBody::OpenInNvimResp(response) => {
            assert!(response.opened);
            assert_eq!(response.nvim_server, "/tmp/nvim.sock");
        }
        other => return Err(format!("期望 OpenInNvimResp，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(
        calls
            .iter()
            .any(|call| call == "open_in_nvim:codex:/tmp/ws")
    );
    Ok(())
}

#[test]
fn switch_to_terminal_frame_reaches_backend() -> TResult {
    let backend = Arc::new(RuntimeBackend::default());
    let handler = Arc::new(RemoteHandler::new("sidekick-bridge/0.1.0", backend.clone()));
    let mut conn = RemoteConnection::new(handler, "peer-1");
    assert!(conn.process_request(hello()).is_some());
    match body_of(conn.process_request(frame(
        2,
        FrameBody::SwitchToTerminal(sidekick_core::frames::SwitchToTerminalRequest {
            session_id: "s1".to_owned(),
            cols: 80,
            rows: 24,
        }),
    )))? {
        FrameBody::SwitchToTerminalResp(response) => {
            let session = response.session.ok_or("缺 session")?;
            assert_eq!(session.id, "s1");
            assert!(session.live);
        }
        other => return Err(format!("期望 SwitchToTerminalResp，得到 {other:?}").into()),
    }
    let calls = backend.calls.lock().map_err(|_| "calls")?.clone();
    assert!(calls.iter().any(|call| call == "switch_terminal:s1"));
    Ok(())
}

#[test]
fn desktop_poll_requires_hello_and_never_restarts_a_capture() -> TResult {
    let handler = Arc::new(RemoteHandler::new(
        "test",
        Arc::new(RuntimeBackend::default()),
    ));
    let mut conn = RemoteConnection::new(handler.clone(), "peer");
    let poll = |id| {
        frame(
            id,
            FrameBody::DesktopPreview(sidekick_core::frames::DesktopPreviewRequest {
                token: "stale".into(),
                action: "poll".into(),
                ..Default::default()
            }),
        )
    };
    let FrameBody::Error(before) = body_of(conn.process_request(poll(1)))? else {
        return Err("未握手应拒绝".into());
    };
    assert_eq!(
        before.code,
        sidekick_core::frames::ErrorCode::InvalidArgument
    );
    let mut next = RemoteConnection::new(handler, "peer");
    assert!(next.process_request(hello()).is_some());
    let FrameBody::Error(after) = body_of(next.process_request(poll(2)))? else {
        return Err("重连后不得恢复预览".into());
    };
    assert_eq!(after.code, sidekick_core::frames::ErrorCode::Unavailable);
    Ok(())
}

#[test]
fn reconnect_releases_queue_and_recovers_running_turn() -> TResult {
    use sidekick_core::frames::{
        Part, Role, RuntimeRequest, SessionEventKind, Stream, SubscribeRequest, TextPart,
    };
    use sidekick_core::session::{SessionSpec, SingleSession};
    use std::time::Duration;

    let session = Arc::new(SingleSession::new(
        SessionSpec {
            sid: "s1".into(),
            conversation_id: "thread".into(),
            tool: "codex".into(),
            ..Default::default()
        },
        1,
    ));
    let backend = Arc::new(RuntimeBackend {
        session: Some(session.clone()),
        ..Default::default()
    });
    let handler = Arc::new(RemoteHandler::new("test", backend.clone()));
    let connect = |after_seq| -> Result<RemoteConnection, Box<dyn std::error::Error>> {
        let mut conn = RemoteConnection::new(handler.clone(), "device");
        conn.process_request(hello()).ok_or("缺少握手响应")?;
        let request = frame(
            2,
            FrameBody::Subscribe(SubscribeRequest {
                session_id: "s1".into(),
                streams: vec![Stream::Messages],
                after_seq,
                initial_tail_limit: 40,
            }),
        );
        assert!(matches!(
            body_of(conn.process_request(request))?,
            FrameBody::Ack(_)
        ));
        Ok(conn)
    };
    let text = |s: &str| vec![Part::Text(TextPart { text: s.into() })];
    session
        .append_message(Role::User, "q", "", text("mock"), 2)
        .ok_or("缺少首条消息")?;
    session.set_running(true, 3);
    let conn = connect(0)?;
    assert!(session.memory_usage().subscriber_queue_bytes > 0);
    drop(conn);
    assert_eq!(session.subscriber_count(), 0);
    assert_eq!(session.memory_usage().subscriber_queue_bytes, 0);
    assert!(!session.is_closed() && session.config().is_running);
    session
        .append_message(Role::Assistant, "r", "", text("offline"), 4)
        .ok_or("断网中应继续提交")?;
    session.open_request(
        RuntimeRequest {
            request_id: "pending".into(),
            ..Default::default()
        },
        5,
    );
    let mut conn = connect(1)?;
    let mut next = || -> Result<SessionEventKind, Box<dyn std::error::Error>> {
        let FrameBody::Event(ev) = body_of(conn.next_event(Duration::ZERO)?)? else {
            return Err("缺少事件".into());
        };
        assert_eq!(ev.session_id, "s1");
        ev.kind.ok_or_else(|| "缺少事件类型".into())
    };
    assert!(matches!(next()?, SessionEventKind::ConfigUpdated(c) if c.is_running));
    assert!(
        matches!(next()?, SessionEventKind::Message(m) if m.seq == 2 && m.conversation_id == "thread" && m.parts == text("offline"))
    );
    assert!(
        matches!(next()?, SessionEventKind::RuntimeRequest(r) if r.request_id == "pending" && !r.resolved)
    );
    assert!(conn.next_event(Duration::ZERO)?.is_none());
    assert!(backend.calls.lock().map_err(|_| "记录不可用")?.is_empty());
    Ok(())
}

mod common;

#[test]
fn cli_surface_replays_on_v3_and_returns_only_to_owner() -> TResult {
    use serde_json::{Value, json};
    use sidekick_core::bridge::service::BridgeService;
    use sidekick_core::config::BridgeConfig;
    use sidekick_core::frames::{
        RespondRuntimeRequest, RespondRuntimeRequestResponse, RuntimeAnswer, RuntimeAnswers,
        SessionEventKind, Stream, SubscribeRequest,
    };
    let dir = common::TempDir::new("ui-replay")?;
    let defaults = dir.write("agent-defaults.json", "{}")?;
    let backend = Arc::new(BridgeService::new(BridgeConfig {
        state_dir: dir.path().to_string_lossy().into_owned(),
        tools: vec![],
        workspaces: vec![],
        ..Default::default()
    })?);
    let input: Value = serde_json::from_str(include_str!("data/a2ui.json"))?;
    let state = backend.ui("", "", &input)?;
    let sid = state["sessionId"].as_str().ok_or("missing session")?;
    let handler = Arc::new(RemoteHandler::new("test", backend.clone()));
    let reconnect = || -> Result<_, Box<dyn std::error::Error>> {
        let mut conn = RemoteConnection::new(handler.clone(), "test-ui");
        conn.process_request(hello()).ok_or("missing hello")?;
        let subscribe = frame(
            2,
            FrameBody::Subscribe(SubscribeRequest {
                session_id: sid.into(),
                streams: vec![Stream::Messages],
                initial_tail_limit: 40,
                ..Default::default()
            }),
        );
        assert!(matches!(
            body_of(conn.process_request(subscribe))?,
            FrameBody::Ack(_)
        ));
        while let Some(frame) = conn.next_event(std::time::Duration::ZERO)? {
            let wire = Frame::decode(&frame.encode())?;
            if let Some(FrameBody::Event(e)) = wire.body
                && let Some(SessionEventKind::RuntimeRequest(r)) = e.kind
            {
                assert!(!r.resolved);
                let detail: Value = serde_json::from_str(&r.detail)?;
                assert_eq!(
                    detail["a2ui"][1]["updateComponents"]["components"],
                    input["components"]
                );
                return Ok((conn, r.request_id));
            }
        }
        Err("missing surface".into())
    };
    let (first, id) = reconnect()?;
    drop(first);
    let (mut phone, request_id) = reconnect()?;
    assert_eq!(id, request_id);
    let reply = RespondRuntimeRequest {
        session_id: sid.into(),
        request_id,
        response: Some(RespondRuntimeRequestResponse::Answers(RuntimeAnswers {
            items: vec![
                RuntimeAnswer {
                    question_id: "scope".into(),
                    selected_values: vec!["files".into()],
                    ..Default::default()
                },
                RuntimeAnswer {
                    question_id: "branch".into(),
                    custom_text: "test".into(),
                    ..Default::default()
                },
                RuntimeAnswer {
                    question_id: "_action".into(),
                    selected_values: vec!["run".into()],
                    ..Default::default()
                },
            ],
        })),
    };
    let body = FrameBody::RespondRuntimeRequest(reply);
    assert!(matches!(
        body_of(phone.process_request(frame(3, body.clone())))?,
        FrameBody::Ack(_)
    ));
    assert!(matches!(
        body_of(phone.process_request(frame(4, body)))?,
        FrameBody::Error(_)
    ));
    let mut poll = json!({"op":"poll","ticket":state["ticket"],"revision":1});
    let result = backend.ui("", "", &poll)?;
    assert_eq!(result["event"]["action"]["name"], "plan");
    assert_eq!(result["event"]["action"]["context"]["branch"], "test");
    poll["op"] = "close".into();
    backend.ui("", "", &poll)?;
    assert!(backend.rpc_session(sid).is_none());
    // A temporary surface must leave no resumable session or preference changes.
    assert_eq!(std::fs::read_to_string(defaults)?, "{}");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}
