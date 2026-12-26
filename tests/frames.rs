//! V3 编解码：57 个 Frame.body 分支往返、Go 金样字节、校验与未知字段。
#![forbid(unsafe_code)]

use sidekick_core::frames::*;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_owned(),
    })
}

fn sample_quota() -> QuotaInfo {
    QuotaInfo {
        plan: "plus".to_owned(),
        windows: vec![QuotaWindow {
            label: "5h".to_owned(),
            used_percent: 42,
            window_minutes: 300,
            resets_at_unix_sec: 1_700_003_600,
        }],
        summary: "Unlimited".to_owned(),
        updated_unix_ms: 1_700_000_000,
    }
}

fn sample_session() -> Session {
    Session {
        id: "codex 59bb842411d a947bb91".to_owned(),
        tool: "codex".to_owned(),
        cwd: "/home/r/Scripts/sidekick.nvim".to_owned(),
        instance_id: "a947bb91".to_owned(),
        title: "test session".to_owned(),
        conversation: Some(Box::new(Conversation {
            id: "01a03978-33ec-77e1-af76-0dae846c77ae".to_owned(),
            provider: "codex".to_owned(),
            resumable: true,
        })),
        backend: Backend::Rpc,
        live: true,
        attached_locally: true,
        last_activity_unix_ms: 1_700_000_100,
        activity: SessionActivity::Working,
        status_text: "working".to_owned(),
        activity_since_unix_ms: 1_700_000_050,
        last_reply_preview: "hello".to_owned(),
    }
}

fn sample_config() -> SessionConfig {
    SessionConfig {
        session_id: "pi abc".to_owned(),
        model: "gpt-5".to_owned(),
        thinking_level: "high".to_owned(),
        runtime_mode: RuntimeMode::Auto,
        available_models: vec![ModelOption {
            id: "gpt-5".to_owned(),
            provider: "openai".to_owned(),
            name: "GPT-5".to_owned(),
            reasoning: true,
            thinking_levels: vec!["low".to_owned(), "high".to_owned()],
            current: true,
        }],
        available_thinking_levels: vec!["low".to_owned(), "high".to_owned()],
        supported_runtime_modes: vec![
            RuntimeMode::ApprovalRequired,
            RuntimeMode::Auto,
            RuntimeMode::Unknown(99),
        ],
        supports_mid_turn_config: true,
        supports_steer: false,
        supports_interrupt: true,
        is_running: true,
        context_usage: Some(Box::new(ContextUsage {
            used_tokens: 1234,
            max_tokens: 200_000,
            percent: -1,
            input_tokens: 5000,
            output_tokens: 600,
            cache_read_tokens: 10,
            cache_write_tokens: 20,
            cost_usd: 1.5,
            has_cost: true,
        })),
        quota: Some(Box::new(sample_quota())),
        turn_started_unix_ms: 1_700_000_000,
    }
}

fn sample_message() -> Message {
    Message {
        seq: 2,
        id: "m1".to_owned(),
        role: Role::Assistant,
        parts: vec![
            text_part("hello"),
            Part::Thinking(ThinkingPart {
                text: "thinking".to_owned(),
            }),
            Part::ToolCall(ToolCallPart {
                call_id: "c1".to_owned(),
                name: "edit".to_owned(),
                input_json: "{\"filePath\":\"main.kt\"}".to_owned(),
                status: ToolCallStatus::Running,
            }),
            Part::ToolResult(ToolResultPart {
                call_id: "c1".to_owned(),
                output: "done".to_owned(),
                is_error: true,
                truncated: true,
            }),
            Part::Media(MediaPart {
                media_id: "med1".to_owned(),
                kind: MediaKind::Image,
                mime_type: "image/png".to_owned(),
                filename: "a.png".to_owned(),
                size_bytes: 99,
                width: 10,
                height: 20,
                duration_ms: 30,
                sha256_plain: vec![1, 2, 3],
                thumbnail: vec![4, 5],
                path: "/tmp/a.png".to_owned(),
            }),
            Part::SystemEvent(SystemEventPart {
                kind: "compact_completed".to_owned(),
                title: "上下文已压缩".to_owned(),
                detail: "84k -> 18k".to_owned(),
                is_error: false,
            }),
        ],
        created_unix_ms: 1_700_000_000,
        model: "gpt-5".to_owned(),
        conversation_id: "conv-1".to_owned(),
    }
}

fn sample_request() -> RuntimeRequest {
    RuntimeRequest {
        request_id: "req-1".to_owned(),
        kind: RuntimeRequestKind::Approval,
        resolved: false,
        title: "Run tool?".to_owned(),
        detail: "detail".to_owned(),
        tool_name: "bash".to_owned(),
        approval_options: vec![RuntimeRequestOption {
            id: "accept".to_owned(),
            label: "Allow".to_owned(),
            description: "d".to_owned(),
            preview: "p".to_owned(),
        }],
        questions: vec![RuntimeQuestion {
            id: "q1".to_owned(),
            header: "H".to_owned(),
            question: "Which?".to_owned(),
            options: vec![RuntimeRequestOption {
                id: "o1".to_owned(),
                label: "One".to_owned(),
                description: String::new(),
                preview: String::new(),
            }],
            multi_select: true,
            allow_custom_answer: true,
        }],
        dismissible: true,
    }
}

fn frame(body: FrameBody) -> Frame {
    Frame {
        version: ProtocolVersion::V3,
        id: 42,
        reply_to: 0,
        body: Some(body),
    }
}

fn all_frames() -> Vec<(u32, Frame)> {
    vec![
        (
            10,
            frame(FrameBody::Hello(Hello {
                agent: "sidekick-bridge/0.1.0".to_owned(),
                capabilities: vec!["chat_identity_v2".to_owned(), "extra".to_owned()],
                tools: vec![ToolInfo {
                    name: "codex".to_owned(),
                    installed: true,
                    structured_history: true,
                    quota: Some(Box::new(sample_quota())),
                }],
                workspaces: vec![Workspace {
                    cwd: "/tmp/ws".to_owned(),
                    name: "ws".to_owned(),
                }],
            })),
        ),
        (
            11,
            frame(FrameBody::Error(Error {
                code: ErrorCode::InvalidArgument,
                message: "bad input".to_owned(),
            })),
        ),
        (12, frame(FrameBody::Ack(Ack {}))),
        (
            20,
            frame(FrameBody::ListSessions(ListSessionsRequest {
                quotas_only: true,
            })),
        ),
        (
            21,
            frame(FrameBody::Sessions(ListSessionsResponse {
                sessions: vec![sample_session()],
                tool_quotas: vec![("codex".to_owned(), sample_quota())],
            })),
        ),
        (
            22,
            frame(FrameBody::ListHistory(ListHistoryRequest {
                tool: "pi".to_owned(),
                cwd: "/tmp".to_owned(),
                limit: 50,
                page_token: "tok".to_owned(),
            })),
        ),
        (
            23,
            frame(FrameBody::History(ListHistoryResponse {
                entries: vec![HistoryEntry {
                    conversation: Some(Box::new(Conversation {
                        id: "conv-1".to_owned(),
                        provider: "pi".to_owned(),
                        resumable: true,
                    })),
                    tool: "pi".to_owned(),
                    cwd: "/tmp".to_owned(),
                    title: "t".to_owned(),
                    created_unix_ms: 1,
                    updated_unix_ms: 2,
                    message_count: 3,
                    preview: "prev".to_owned(),
                    session_id: "pi abc".to_owned(),
                    ..Default::default()
                }],
                next_page_token: "next".to_owned(),
            })),
        ),
        (
            24,
            frame(FrameBody::GetMessages(GetMessagesRequest {
                tool: "pi".to_owned(),
                conversation_id: "conv-1".to_owned(),
                limit: 100,
                cursor: Some(GetMessagesRequestCursor::BeforeSeq(99)),
                anchor: None,
            })),
        ),
        (
            25,
            frame(FrameBody::Messages(GetMessagesResponse {
                messages: vec![sample_message()],
                has_more: true,
                latest_seq: 2,
                reset_reason: ResetReason::None,
            })),
        ),
        (
            30,
            frame(FrameBody::Subscribe(SubscribeRequest {
                session_id: "pi abc".to_owned(),
                streams: vec![
                    Stream::Messages,
                    Stream::Notify,
                    Stream::Pty,
                    Stream::Unknown(77),
                ],
                after_seq: 12,
                initial_tail_limit: 40,
            })),
        ),
        (
            31,
            frame(FrameBody::Unsubscribe(UnsubscribeRequest {
                session_id: "pi abc".to_owned(),
            })),
        ),
        (
            32,
            frame(FrameBody::Event(SessionEvent {
                session_id: "pi abc".to_owned(),
                event_seq: 3,
                kind: Some(SessionEventKind::Message(sample_message())),
            })),
        ),
        (
            40,
            frame(FrameBody::Input(InputRequest {
                session_id: "pi abc".to_owned(),
                text: "hello".to_owned(),
                submit: true,
                delivery: String::new(),
            })),
        ),
        (
            41,
            frame(FrameBody::Keys(KeysRequest {
                session_id: "pi abc".to_owned(),
                keys: vec![Key::Enter, Key::CtrlC],
            })),
        ),
        (
            42,
            frame(FrameBody::StartSession(StartSessionRequest {
                tool: "pi".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                resume_conversation_id: "conv-1".to_owned(),
                target: Some(StartSessionRequestTarget::Pty(PtyStart {
                    cols: 80,
                    rows: 24,
                })),
            })),
        ),
        (
            43,
            frame(FrameBody::SessionStarted(StartSessionResponse {
                session: Some(Box::new(sample_session())),
            })),
        ),
        (
            44,
            frame(FrameBody::StopSession(StopSessionRequest {
                session_id: "pi abc".to_owned(),
            })),
        ),
        (
            50,
            frame(FrameBody::Presence(Presence {
                session_id: "pi abc".to_owned(),
                source: PresenceSource::Remote,
                typing: true,
            })),
        ),
        (
            51,
            frame(FrameBody::GetMedia(GetMediaRequest {
                media_id: "med1".to_owned(),
                offset: 10,
                limit: 100,
            })),
        ),
        (
            52,
            frame(FrameBody::Media(GetMediaResponse {
                media_id: "med1".to_owned(),
                mime_type: "image/png".to_owned(),
                data: vec![9, 8, 7],
                total_size: 99,
                next_offset: 13,
                eof: true,
                sha256_plain: vec![1, 2, 3],
            })),
        ),
        (
            53,
            frame(FrameBody::ListFiles(ListFilesRequest {
                session_id: "pi abc".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                query: "ma".to_owned(),
                limit: 20,
            })),
        ),
        (
            54,
            frame(FrameBody::Files(ListFilesResponse {
                root_cwd: "/tmp/ws".to_owned(),
                files: vec![FileEntry {
                    rel_path: "main.kt".to_owned(),
                    is_dir: false,
                    size_bytes: 42,
                }],
                truncated: true,
            })),
        ),
        (
            55,
            frame(FrameBody::ListCommands(ListCommandsRequest {
                session_id: "pi abc".to_owned(),
                tool: "pi".to_owned(),
                cwd: "/tmp/ws".to_owned(),
            })),
        ),
        (
            56,
            frame(FrameBody::Commands(ListCommandsResponse {
                commands: vec![SlashCommand {
                    name: "compact".to_owned(),
                    description: "compact".to_owned(),
                    args_hint: String::new(),
                    source: SlashCommandSource::Skill,
                }],
            })),
        ),
        (
            57,
            frame(FrameBody::UploadMedia(UploadMediaRequest {
                upload_id: "u1".to_owned(),
                session_id: "pi abc".to_owned(),
                kind: MediaKind::Image,
                mime_type: "image/png".to_owned(),
                filename: "a.png".to_owned(),
                total_size: 3,
                offset: 0,
                data: vec![1, 2, 3],
                eof: true,
                sha256_plain: vec![9],
            })),
        ),
        (
            58,
            frame(FrameBody::UploadMediaResp(UploadMediaResponse {
                upload_id: "u1".to_owned(),
                next_offset: 3,
                committed: true,
                rel_path: "a.png".to_owned(),
                sha256_plain: vec![9],
            })),
        ),
        (
            59,
            frame(FrameBody::HandoverSession(HandoverSessionRequest {
                source_session_id: "pi abc".to_owned(),
                target_tool: "codex".to_owned(),
                target_session_id: "codex xyz".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                handover_note: "note".to_owned(),
                include_context: true,
            })),
        ),
        (
            60,
            frame(FrameBody::HandoverSessionResp(HandoverSessionResponse {
                target_session: Some(Box::new(sample_session())),
                handed_over_prompt: "prompt".to_owned(),
            })),
        ),
        (
            61,
            frame(FrameBody::GetSessionConfig(GetSessionConfigRequest {
                session_id: "pi abc".to_owned(),
            })),
        ),
        (62, frame(FrameBody::SessionConfig(sample_config()))),
        (
            63,
            frame(FrameBody::SetSessionConfig(SetSessionConfigRequest {
                session_id: "pi abc".to_owned(),
                model: "m2".to_owned(),
                thinking_level: "low".to_owned(),
                runtime_mode: RuntimeMode::FullAccess,
            })),
        ),
        (
            64,
            frame(FrameBody::RespondRuntimeRequest(RespondRuntimeRequest {
                session_id: "pi abc".to_owned(),
                request_id: "req-1".to_owned(),
                response: Some(RespondRuntimeRequestResponse::Answers(RuntimeAnswers {
                    items: vec![RuntimeAnswer {
                        question_id: "q1".to_owned(),
                        selected_values: vec!["o1".to_owned()],
                        custom_text: "custom".to_owned(),
                    }],
                })),
            })),
        ),
        (
            65,
            frame(FrameBody::InterruptTurn(InterruptTurnRequest {
                session_id: "pi abc".to_owned(),
            })),
        ),
        (
            66,
            frame(FrameBody::GetWorkspaceContext(GetWorkspaceContextRequest {
                session_id: "pi abc".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                include_diff: true,
            })),
        ),
        (
            67,
            frame(FrameBody::WorkspaceContext(WorkspaceContext {
                cwd: "/tmp/ws".to_owned(),
                git_branch: "main".to_owned(),
                changed_files: vec![ChangedFile {
                    path: "a.kt".to_owned(),
                    status: "M".to_owned(),
                    added: 3,
                    removed: -2,
                }],
                git_diff: "diff".to_owned(),
                nvim_connected: true,
                nvim_server: "/tmp/nvim.sock".to_owned(),
                nvim_file: "a.kt".to_owned(),
                nvim_line: 7,
                diagnostics: vec![DiagnosticItem {
                    file: "a.kt".to_owned(),
                    line: 1,
                    col: 2,
                    severity: "error".to_owned(),
                    message: "bad".to_owned(),
                    source: "lint".to_owned(),
                }],
                open_buffers: vec!["a.kt".to_owned()],
            })),
        ),
        (
            68,
            frame(FrameBody::OpenInNvim(OpenInNvimRequest {
                session_id: "pi abc".to_owned(),
                tool: "pi".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                conversation_id: "conv-1".to_owned(),
                stop_remote_rpc: true,
            })),
        ),
        (
            69,
            frame(FrameBody::OpenInNvimResp(OpenInNvimResponse {
                opened: true,
                nvim_server: "/tmp/nvim.sock".to_owned(),
                resume_command: "pi --resume conv-1".to_owned(),
                message: "ok".to_owned(),
            })),
        ),
        (
            70,
            frame(FrameBody::ListDir(ListDirRequest {
                session_id: "pi abc".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                rel_path: "src".to_owned(),
            })),
        ),
        (
            71,
            frame(FrameBody::ListDirResp(ListDirResponse {
                root_cwd: "/tmp/ws".to_owned(),
                rel_path: "src".to_owned(),
                entries: vec![DirEntry {
                    name: "main.rs".to_owned(),
                    is_dir: false,
                    size_bytes: 10,
                    mod_unix_ms: 5,
                    is_git_repo: false,
                }],
                truncated: true,
            })),
        ),
        (
            72,
            frame(FrameBody::ReadFile(ReadFileRequest {
                session_id: "pi abc".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                rel_path: "a.txt".to_owned(),
                offset: 4,
                limit: 8,
            })),
        ),
        (
            73,
            frame(FrameBody::ReadFileResp(ReadFileResponse {
                rel_path: "a.txt".to_owned(),
                total_size: 20,
                data: vec![104, 105],
                next_offset: 6,
                eof: false,
                is_binary: true,
                truncated: true,
            })),
        ),
        (
            74,
            frame(FrameBody::BtwQuery(BtwQueryRequest {
                session_id: "pi abc".to_owned(),
                tool: "pi".to_owned(),
                cwd: "/tmp/ws".to_owned(),
                conversation_id: "conv-1".to_owned(),
                question: "why?".to_owned(),
                quote_author: "user".to_owned(),
                quote_excerpt: "hi".to_owned(),
                history: vec![BtwMessage {
                    role: "user".to_owned(),
                    text: "prev".to_owned(),
                }],
            })),
        ),
        (
            75,
            frame(FrameBody::BtwQueryResp(BtwQueryResponse {
                answer: "because".to_owned(),
                model: "gpt-5".to_owned(),
                tool: "pi".to_owned(),
            })),
        ),
        (
            76,
            frame(FrameBody::CompactSession(CompactSessionRequest {
                session_id: "pi abc".to_owned(),
                instructions: "keep facts".to_owned(),
            })),
        ),
        (
            77,
            frame(FrameBody::CompactSessionResp(CompactSessionResponse {
                started: true,
                status: "started".to_owned(),
            })),
        ),
        (
            78,
            frame(FrameBody::BrowseHostDirs(BrowseHostDirsRequest {
                path: "/tmp".to_owned(),
                include_hidden: true,
            })),
        ),
        (
            79,
            frame(FrameBody::BrowseHostDirsResp(BrowseHostDirsResponse {
                current_path: "/tmp".to_owned(),
                parent_path: "/".to_owned(),
                home_path: "/home/r".to_owned(),
                dirs: vec![HostDirEntry {
                    name: "ws".to_owned(),
                    path: "/tmp/ws".to_owned(),
                    is_workspace: true,
                    is_git_repo: false,
                }],
                workspace_paths: vec!["/tmp/ws".to_owned()],
            })),
        ),
        (
            80,
            frame(FrameBody::AddWorkspace(AddWorkspaceRequest {
                parent_path: "/tmp".to_owned(),
                folder_name: "ws2".to_owned(),
                path: String::new(),
                register_workspace: true,
            })),
        ),
        (
            81,
            frame(FrameBody::AddWorkspaceResp(AddWorkspaceResponse {
                path: "/tmp/ws2".to_owned(),
                workspaces: vec![Workspace {
                    cwd: "/tmp/ws2".to_owned(),
                    name: "ws2".to_owned(),
                }],
                added: true,
                created_dir: true,
            })),
        ),
        (
            82,
            frame(FrameBody::PtyWrite(PtyWriteRequest {
                session_id: "pi abc".to_owned(),
                data: vec![27, 91, 65],
            })),
        ),
        (
            83,
            frame(FrameBody::PtyResize(PtyResizeRequest {
                session_id: "pi abc".to_owned(),
                cols: 120,
                rows: 40,
                force: true,
            })),
        ),
        (
            84,
            frame(FrameBody::SwitchToTerminal(SwitchToTerminalRequest {
                session_id: "pi abc".to_owned(),
                cols: 120,
                rows: 40,
            })),
        ),
        (
            85,
            frame(FrameBody::SwitchToTerminalResp(SwitchToTerminalResponse {
                session: Some(Box::new(sample_session())),
            })),
        ),
        (
            86,
            frame(FrameBody::GetAgentDefault(GetAgentDefaultRequest {
                tool: "pi".to_owned(),
            })),
        ),
        (
            87,
            frame(FrameBody::AgentDefaultResp(AgentDefaultResponse {
                default: Some(Box::new(AgentDefault {
                    tool: "pi".to_owned(),
                    model: "openai/gpt-5".to_owned(),
                    thinking_level: "xhigh".to_owned(),
                })),
            })),
        ),
        (
            88,
            frame(FrameBody::SetAgentDefault(SetAgentDefaultRequest {
                tool: "pi".to_owned(),
                model: "openai/gpt-5".to_owned(),
                thinking_level: "xhigh".to_owned(),
            })),
        ),
        (
            89,
            frame(FrameBody::ClearAgentDefault(ClearAgentDefaultRequest {
                tool: "pi".to_owned(),
            })),
        ),
    ]
}

fn hex_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).unwrap_or(0) as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).unwrap_or(0) as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

#[test]
fn all_57_frame_bodies_roundtrip_and_field_numbers() -> TResult {
    let frames = all_frames();
    assert_eq!(frames.len(), 57, "Frame.body 应有 57 个分支");
    let mut numbers: Vec<u32> = Vec::new();
    let mut reference = include_str!("data/v3.hex").lines();
    for (number, original) in &frames {
        let (tag, wire) = reference
            .next()
            .ok_or("缺少 V3 样本")?
            .split_once(' ')
            .ok_or("样本格式")?;
        assert_eq!(tag.parse::<u32>()?, *number);
        let bytes = hex_bytes(wire);
        assert_eq!(Frame::decode(&bytes)?, *original);
        assert_eq!(original.encode(), bytes);
        let body = original.body.as_ref().ok_or("test frame missing body")?;
        assert_eq!(body.field_number(), *number, "字段号不符: {original:?}");
        numbers.push(*number);
        let encoded = original.encode();
        assert_eq!(original.encoded_len(), encoded.len());
        let decoded = Frame::decode(&encoded)?;
        assert_eq!(&decoded, original, "往返不一致 bytes={encoded:02x?}");
        assert_eq!(decoded.encode(), encoded, "编码不确定 bytes={encoded:02x?}");
    }
    assert_eq!(reference.next(), None);
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), 57, "字段号应唯一: {numbers:?}");
    Ok(())
}

#[test]
fn session_event_all_kinds_roundtrip() -> TResult {
    let kinds = vec![
        SessionEventKind::Message(sample_message()),
        SessionEventKind::Screen(Screen {
            revision: 9,
            cols: 80,
            rows: 24,
            ansi: vec![27, 91, 81],
            cursor_row: 1,
            cursor_col: 2,
        }),
        SessionEventKind::Updated(sample_session()),
        SessionEventKind::Closed(SessionClosed {
            reason: "done".to_owned(),
        }),
        SessionEventKind::Reset(true),
        SessionEventKind::Reset(false),
        SessionEventKind::Draft(StreamingDraft {
            active: true,
            text: "partial".to_owned(),
            model: "gpt-5".to_owned(),
            thinking: "think".to_owned(),
            status: "思考中…".to_owned(),
            turn_id: "1".to_owned(),
            revision: 2,
        }),
        SessionEventKind::Dialog(InteractiveDialog {
            open: true,
            kind: "model".to_owned(),
            title: "Model".to_owned(),
            subtitle: "sub".to_owned(),
            query: "q".to_owned(),
            options: vec![InteractiveDialogOption {
                label: "gpt-5".to_owned(),
                description: "d".to_owned(),
                selected: true,
                current: false,
            }],
            selected_index: -1,
            hint: "hint".to_owned(),
            searchable: true,
        }),
        SessionEventKind::ConfigUpdated(sample_config()),
        SessionEventKind::RuntimeRequest(sample_request()),
        SessionEventKind::PtyOutput(PtyOutput {
            data: vec![1, 2, 3],
            cols: 80,
            rows: 24,
            attached_locally: true,
            reset: true,
        }),
    ];
    for kind in kinds {
        let original = frame(FrameBody::Event(SessionEvent {
            session_id: "pi abc".to_owned(),
            event_seq: 7,
            kind: Some(kind),
        }));
        let decoded = Frame::decode(&original.encode())?;
        assert_eq!(decoded, original);
    }
    Ok(())
}

#[test]
fn wire_vectors_decode_and_encode() -> TResult {
    // 基于 Go 金样的编解码样本。Ack 版本和分页字段顺序已按当前生成器调整。
    let cases: Vec<(&str, Frame)> = vec![
        ("0803102a6200", frame(FrameBody::Ack(Ack {}))),
        (
            "0802100152460a16736964656b69636b2d616e64726f69642f302e312e301210636861745f6964656e746974795f76321a0b0a05636f64657810011801220d0a072f746d702f777312027773",
            Frame {
                version: ProtocolVersion::V2,
                id: 1,
                reply_to: 0,
                body: Some(FrameBody::Hello(Hello {
                    agent: "sidekick-android/0.1.0".to_owned(),
                    capabilities: vec!["chat_identity_v2".to_owned()],
                    tools: vec![ToolInfo {
                        name: "codex".to_owned(),
                        installed: true,
                        structured_history: true,
                        quota: None,
                    }],
                    workspaces: vec![Workspace {
                        cwd: "/tmp/ws".to_owned(),
                        name: "ws".to_owned(),
                    }],
                })),
            },
        ),
        (
            "08021007c201100a0270691206636f6e762d312064180c",
            Frame {
                version: ProtocolVersion::V2,
                id: 7,
                reply_to: 0,
                body: Some(FrameBody::GetMessages(GetMessagesRequest {
                    tool: "pi".to_owned(),
                    conversation_id: "conv-1".to_owned(),
                    limit: 100,
                    cursor: Some(GetMessagesRequestCursor::AfterSeq(12)),
                    anchor: None,
                })),
            },
        ),
        (
            "08028202520a0670692061626310035246080212026d31180222261a240a0263311204656469741a167b2266696c6550617468223a226d61696e2e6b74227d20022880d095ffbc3132056770742d353a06636f6e762d31",
            Frame {
                version: ProtocolVersion::V2,
                id: 0,
                reply_to: 0,
                body: Some(FrameBody::Event(SessionEvent {
                    session_id: "pi abc".to_owned(),
                    event_seq: 3,
                    kind: Some(SessionEventKind::Message(Message {
                        seq: 2,
                        id: "m1".to_owned(),
                        role: Role::Assistant,
                        parts: vec![Part::ToolCall(ToolCallPart {
                            call_id: "c1".to_owned(),
                            name: "edit".to_owned(),
                            input_json: "{\"filePath\":\"main.kt\"}".to_owned(),
                            status: ToolCallStatus::Running,
                        })],
                        created_unix_ms: 1_700_000_000_000,
                        model: "gpt-5".to_owned(),
                        conversation_id: "conv-1".to_owned(),
                    })),
                })),
            },
        ),
        (
            "08021005f2010e0a06706920616263120201032028",
            Frame {
                version: ProtocolVersion::V2,
                id: 5,
                reply_to: 0,
                body: Some(FrameBody::Subscribe(SubscribeRequest {
                    session_id: "pi abc".to_owned(),
                    streams: vec![Stream::Messages, Stream::Notify],
                    after_seq: 0,
                    initial_tail_limit: 40,
                })),
            },
        ),
        (
            "08028202070a017310017000",
            Frame {
                version: ProtocolVersion::V2,
                id: 0,
                reply_to: 0,
                body: Some(FrameBody::Event(SessionEvent {
                    session_id: "s".to_owned(),
                    event_seq: 1,
                    kind: Some(SessionEventKind::Reset(false)),
                })),
            },
        ),
        (
            "08028202280a017310098a01200a017312016d6218080318ffffffffffffffffff0141000000000000f83f4801",
            Frame {
                version: ProtocolVersion::V2,
                id: 0,
                reply_to: 0,
                body: Some(FrameBody::Event(SessionEvent {
                    session_id: "s".to_owned(),
                    event_seq: 9,
                    kind: Some(SessionEventKind::ConfigUpdated(SessionConfig {
                        session_id: "s".to_owned(),
                        model: "m".to_owned(),
                        context_usage: Some(Box::new(ContextUsage {
                            used_tokens: 3,
                            percent: -1,
                            cost_usd: 1.5,
                            has_cost: true,
                            ..Default::default()
                        })),
                        ..Default::default()
                    })),
                })),
            },
        ),
    ];
    for (hex_text, expected) in cases {
        let bytes = hex_bytes(hex_text);
        let decoded = Frame::decode(&bytes)?;
        assert_eq!(decoded, expected, "固定样本解码不符 hex={hex_text}");
        assert_eq!(
            decoded.encode(),
            bytes,
            "Rust 编码应与固定样本逐字节一致 hex={hex_text}"
        );
    }
    Ok(())
}

#[test]
fn codec_rejects_malformed_input() -> TResult {
    // 截断 varint
    assert!(matches!(Frame::decode(&[0x08]), Err(CodecError::Truncated)));
    // 组 wire type (3) 不支持
    assert!(matches!(
        Frame::decode(&[0x0b]),
        Err(CodecError::InvalidWireType(3))
    ));
    // 已知字段 wire type 错误: hello(10) 应为 LEN=2, 给 varint=0
    match Frame::decode(&[0x08, 0x02, 0x50, 0x01]) {
        Err(CodecError::WrongWireType { .. }) => {}
        other => return Err(format!("expected WrongWireType, got {other:?}").into()),
    }
    // 非法 UTF-8 字符串: Hello.agent = 0xff
    match Frame::decode(&[0x52, 0x03, 0x0a, 0x01, 0xff]) {
        Err(CodecError::InvalidUtf8) => {}
        other => return Err(format!("expected InvalidUtf8, got {other:?}").into()),
    }
    // 溢出 varint: version 字段跟 11 个 0xff
    let mut overflow = vec![0x08];
    overflow.extend(std::iter::repeat_n(0xff, 11));
    assert!(matches!(
        Frame::decode(&overflow),
        Err(CodecError::VarintOverflow)
    ));
    // unpacked repeated enum 也应解码: KeysRequest{keys:[ENTER]} 手工字节
    let unpacked: Vec<u8> = vec![0x0a, 0x01, b's', 0x10, 0x01, 0x10, 0x0a];
    let decoded = KeysRequest::decode(&unpacked)?;
    assert_eq!(decoded.session_id, "s");
    assert_eq!(decoded.keys, vec![Key::Enter, Key::CtrlC]);
    Ok(())
}

#[test]
fn unknown_fields_and_enums_are_tolerated() -> TResult {
    let mut bytes = frame(FrameBody::Ack(Ack {})).encode();
    // 未知字段 999 varint 7: tag=999<<3=7992 -> varint b8 3e, value 07
    bytes.extend([0xb8, 0x3e, 0x07]);
    let decoded = Frame::decode(&bytes)?;
    assert_eq!(decoded.body, Some(FrameBody::Ack(Ack {})));
    // 未知枚举值保留数值
    let msg = Message {
        role: Role::Unknown(99),
        ..Default::default()
    };
    let back = Message::decode(&msg.encode())?;
    assert_eq!(back.role, Role::Unknown(99));
    Ok(())
}

#[test]
fn v3_validation_rejects_missing_identity() -> TResult {
    // 版本不是 V3
    let mut bad_version = frame(FrameBody::Ack(Ack {}));
    bad_version.version = ProtocolVersion::V1;
    assert!(matches!(
        bad_version.validate_v3(),
        Err(CodecError::VersionNotV3(_))
    ));
    // 事件缺 session_id
    let missing_sid = frame(FrameBody::Event(SessionEvent {
        session_id: String::new(),
        event_seq: 1,
        kind: Some(SessionEventKind::Reset(true)),
    }));
    assert!(matches!(
        missing_sid.validate_v3(),
        Err(CodecError::SessionIdMissing)
    ));
    // 事件缺 event_seq
    let missing_event_seq = frame(FrameBody::Event(SessionEvent {
        session_id: "s".to_owned(),
        event_seq: 0,
        kind: Some(SessionEventKind::Reset(true)),
    }));
    assert!(matches!(
        missing_event_seq.validate_v3(),
        Err(CodecError::EventSeqMissing)
    ));
    // Message 缺 conversation_id
    let mut unstamped = sample_message();
    unstamped.conversation_id.clear();
    let missing_conv = frame(FrameBody::Event(SessionEvent {
        session_id: "s".to_owned(),
        event_seq: 1,
        kind: Some(SessionEventKind::Message(unstamped)),
    }));
    assert!(matches!(
        missing_conv.validate_v3(),
        Err(CodecError::ConversationIdMissing)
    ));
    // Draft 缺 turn_id / revision
    let bad_draft = frame(FrameBody::Event(SessionEvent {
        session_id: "s".to_owned(),
        event_seq: 1,
        kind: Some(SessionEventKind::Draft(StreamingDraft {
            active: true,
            ..Default::default()
        })),
    }));
    assert!(matches!(
        bad_draft.validate_v3(),
        Err(CodecError::DraftTurnMissing)
    ));
    let bad_rev = frame(FrameBody::Event(SessionEvent {
        session_id: "s".to_owned(),
        event_seq: 1,
        kind: Some(SessionEventKind::Draft(StreamingDraft {
            active: true,
            turn_id: "1".to_owned(),
            revision: 0,
            ..Default::default()
        })),
    }));
    assert!(matches!(
        bad_rev.validate_v3(),
        Err(CodecError::DraftRevisionMissing)
    ));
    // 合法事件通过
    let ok = frame(FrameBody::Event(SessionEvent {
        session_id: "s".to_owned(),
        event_seq: 1,
        kind: Some(SessionEventKind::Message(sample_message())),
    }));
    ok.validate_v3()?;
    Ok(())
}

#[test]
fn empty_message_fields_encode_as_present_empty() -> TResult {
    // Ack{} 是 message 字段, 即使内容为空也要输出 tag+len0 (Go 金样 62 00)
    let encoded = frame(FrameBody::Ack(Ack {})).encode();
    assert!(encoded.ends_with(&[0x62, 0x00]), "bytes={encoded:02x?}");
    // 默认标量省略: 空 Hello 的内部编码为 0 字节
    assert!(Hello::default().encode().is_empty());
    Ok(())
}

#[test]
fn rejects_oversized_field_numbers() {
    // 2^32 + 1 不能截断为字段号 1（否则会被当成 Frame.version 而解码成功）。
    assert_eq!(
        Frame::decode(&[0x88, 0x80, 0x80, 0x80, 0x80, 1, 2]),
        Err(CodecError::FieldNumberOverflow(4_294_967_297))
    );
    // 恰好等于 protobuf 上限 2^29-1：作为未知字段跳过，解码成功。
    assert_eq!(
        Frame::decode(&[0xf8, 0xff, 0xff, 0xff, 0x0f, 0x00]),
        Ok(Frame::default())
    );
    // 上限 + 1：拒绝。
    assert_eq!(
        Frame::decode(&[0x80, 0x80, 0x80, 0x80, 0x10, 0x00]),
        Err(CodecError::FieldNumberOverflow(536_870_912))
    );
}

#[test]
fn message_anchor_and_history_rewrite_roundtrip() -> TResult {
    use sidekick_core::frames::{MessageAnchor, ResetReason};
    let request = GetMessagesRequest {
        tool: "codex".to_owned(),
        conversation_id: "conv-1".to_owned(),
        limit: 50,
        cursor: Some(GetMessagesRequestCursor::AfterSeq(7)),
        anchor: Some(Box::new(MessageAnchor {
            seq: 7,
            message_id: "m7".to_owned(),
        })),
    };
    let encoded = request.encode();
    let decoded = GetMessagesRequest::decode(&encoded)?;
    assert_eq!(decoded, request, "anchor 字段必须往返一致");
    assert!(!encoded.is_empty());

    // 新枚举值 2 与未知值保留。
    assert_eq!(ResetReason::HistoryRewrite.value(), 2);
    assert_eq!(ResetReason::from_value(2), ResetReason::HistoryRewrite);
    assert_eq!(ResetReason::from_value(7), ResetReason::Unknown(7));

    // 完整 Frame 往返。
    let frame = Frame {
        version: ProtocolVersion::V3,
        id: 9,
        reply_to: 0,
        body: Some(FrameBody::GetMessages(request)),
    };
    let roundtrip = Frame::decode(&frame.encode())?;
    assert_eq!(roundtrip, frame);
    Ok(())
}

#[test]
fn maintenance_request_and_result_round_trip() -> TResult {
    for body in [
        FrameBody::AgentMaintenance(AgentMaintenanceRequest {
            session_id: "s1".into(),
            conversation_id: "c1".into(),
            action: AgentAction::Install,
            target_version: "1.10.3".into(),
        }),
        FrameBody::AgentMaintenanceResp(AgentMaintenanceResponse {
            session: Some(Box::new(sample_session())),
            installed_version: "1.10.3".into(),
            ..Default::default()
        }),
    ] {
        let original = frame(body);
        assert_eq!(Frame::decode(&original.encode())?, original);
    }
    Ok(())
}

#[test]
fn history_relationship_fields_roundtrip() -> TResult {
    for relation in [HistoryRelation::Subagent, HistoryRelation::Fork] {
        let entry = HistoryEntry {
            parent_id: "p".into(),
            relation,
            ..Default::default()
        };
        let bytes = entry.encode();
        assert_eq!(bytes, [82, 1, b'p', 88, relation.value() as u8]);
        assert_eq!(HistoryEntry::decode(&bytes)?, entry);
    }
    Ok(())
}

#[test]
fn desktop_preview_signals_round_trip() -> TResult {
    for body in [
        FrameBody::DesktopPreview(DesktopPreviewRequest {
            token: "preview-1".into(),
            ice: vec!["candidate:1 1 UDP 1 192.0.2.1 1234 typ host".into()],
            video_profile: 3,
            source_index: 2,
            choose_again: true,
            h264: true,
            action: "answer".into(),
            answer: "v=0".into(),
        }),
        FrameBody::DesktopPreviewResp(DesktopPreviewResponse {
            ice: vec!["candidate:2 1 UDP 1 192.0.2.2 1234 typ host".into()],
            state: "offer".into(),
            offer: "v=0".into(),
            source_count: 3,
            remembered: true,
        }),
    ] {
        let original = frame(body);
        assert_eq!(Frame::decode(&original.encode())?, original);
    }
    Ok(())
}

#[test]
fn explicit_input_delivery_roundtrips() -> TResult {
    for delivery in ["steer", "queue"] {
        let request = InputRequest {
            session_id: "s".into(),
            text: "message".into(),
            submit: true,
            delivery: delivery.into(),
        };
        let bytes = request.encode();
        assert_eq!(bytes.len(), request.encoded_len());
        assert_eq!(InputRequest::decode(&bytes)?, request);
    }
    Ok(())
}
