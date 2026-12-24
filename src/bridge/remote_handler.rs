//! 同步远端帧分发、有界会话订阅适配与连接级协议 actor。
//!
//! 传输层通过 [`RemoteConnection`] 统一处理请求与出站事件。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::bridge::remote_frames::{ack_frame, error_frame, reply_frame};
use crate::bridge::service_logic::ServiceError;
use crate::frames::{
    ErrorCode, Frame, FrameBody, GetMessagesResponse, ListHistoryResponse, ListSessionsResponse,
    StartSessionResponse, SubscribeRequest,
};
use crate::local_rpc::LocalBackend;

const MAX_REMOTE_SUBSCRIPTIONS: usize = 32;

mod connection;
mod dispatch;
mod preview;
mod rig;
mod subscription;
pub use connection::RemoteConnection;
pub use dispatch::Dispatcher;
use subscription::SubscriptionPermit;
use subscription::{RemoteReceive, RemoteSubscription};

/// 同步处理请求帧的分发器。
pub struct RemoteHandler {
    backend: Arc<dyn LocalBackend>,
    rig: rig::Manager,
    preview_busy: Arc<std::sync::atomic::AtomicBool>,
    agent_name: String,
    next_event_id: AtomicU64,
    sequence_tracker: Arc<Mutex<crate::bridge::remote_logic::ChatSeqTracker>>,
    subscription_count: Arc<AtomicUsize>,
    dispatcher: OnceLock<Arc<Dispatcher>>,
}

impl RemoteHandler {
    /// 创建远端帧分发器。
    pub fn new(agent_name: impl Into<String>, backend: Arc<dyn LocalBackend>) -> Self {
        Self {
            rig: rig::Manager::new(backend.as_ref()),
            backend,
            preview_busy: Arc::default(),
            agent_name: agent_name.into(),
            next_event_id: AtomicU64::new(1),
            sequence_tracker: Arc::default(),
            subscription_count: Arc::new(AtomicUsize::new(0)),
            dispatcher: OnceLock::new(),
        }
    }

    // 调度器由 RelayClient 的运行期持有。掉线时继续推进，退出时停止取新任务。
    pub(crate) fn schedule_rig(&self, restore: bool) {
        self.rig.tick(&self.backend, rig::tasks::now(), restore);
    }
    pub(crate) async fn rig_changed(&self) {
        self.rig.feed.wake.notified().await;
    }

    /// 返回共享的慢请求分发器，首次调用时创建固定 worker 池。
    ///
    /// 分发器与 handler 同生命周期；Relay 重连复用同一池，连接实例键隔离迟到的回包。
    pub fn ensure_dispatcher(self: &Arc<Self>) -> Arc<Dispatcher> {
        self.dispatcher
            .get_or_init(|| Dispatcher::start(Arc::clone(self)))
            .clone()
    }

    /// 安装自定义分发器（仅首次生效）；用于测试与受限环境。
    pub fn install_dispatcher(&self, dispatcher: Arc<Dispatcher>) -> bool {
        self.dispatcher.set(dispatcher).is_ok()
    }

    /// 已安装的分发器；未安装时调用方回退到同步处理。
    pub fn dispatcher(&self) -> Option<Arc<Dispatcher>> {
        self.dispatcher.get().cloned()
    }

    /// 处理一帧请求。无应答的 Presence（`id == 0`）返回 `None`。
    pub(super) fn process(&self, peer_id: &str, request: Frame) -> Option<Frame> {
        let reply_to = request.id;
        let body = request.body?;
        let result: Option<Result<Frame, crate::local_rpc::LocalError>> = match body {
            FrameBody::Hello(hello) => {
                if !hello
                    .capabilities
                    .iter()
                    .any(|c| c == crate::session::CHAT_IDENTITY_CAPABILITY)
                {
                    return Some(self.error(
                        reply_to,
                        ErrorCode::InvalidArgument,
                        "chat_identity_v2 is required",
                    ));
                }
                self.remember_capabilities(peer_id, &hello.capabilities);
                Some(Ok(reply_frame(
                    reply_to,
                    self.next_event_id(),
                    FrameBody::Hello(self.backend.hello_info(&self.agent_name)),
                )))
            }
            FrameBody::ListSessions(request) => {
                let tool_quotas = if request.quotas_only {
                    self.backend.tool_quotas()
                } else {
                    Vec::new()
                };
                let sessions = if request.quotas_only {
                    Ok(Vec::new())
                } else {
                    self.backend.list_sessions()
                };
                Some(sessions.map(|sessions| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::Sessions(ListSessionsResponse {
                            sessions,
                            tool_quotas,
                        }),
                    )
                }))
            }
            FrameBody::ListHistory(request) => Some(
                self.backend
                    .list_history_page(
                        &request.tool,
                        &request.cwd,
                        request.limit,
                        &request.page_token,
                    )
                    .map(|(entries, next_page_token)| {
                        reply_frame(
                            reply_to,
                            self.next_event_id(),
                            FrameBody::History(ListHistoryResponse {
                                entries,
                                next_page_token,
                            }),
                        )
                    }),
            ),
            FrameBody::GetMessages(request) => {
                use crate::frames::{GetMessagesRequestCursor as Cursor, ResetReason};
                let (after, before) = match request.cursor {
                    Some(Cursor::AfterSeq(n)) if n > 0 => (n, 0),
                    Some(Cursor::BeforeSeq(n)) => (0, n),
                    _ => {
                        return Some(self.error(
                            reply_to,
                            ErrorCode::InvalidArgument,
                            "positive after_seq or before_seq required",
                        ));
                    }
                };
                let anchor = request.anchor.map(|a| crate::history::MessageAnchor {
                    seq: a.seq,
                    message_id: a.message_id,
                });
                if (anchor.is_none() && (after != 0 || before != 0))
                    || anchor
                        .as_ref()
                        .is_some_and(crate::history::MessageAnchor::is_empty)
                {
                    return Some(self.error(
                        reply_to,
                        ErrorCode::InvalidArgument,
                        "anchor with seq and message_id is required for paging",
                    ));
                }
                Some(
                    self.backend
                        .get_messages_page_anchored(
                            &request.tool,
                            &request.conversation_id,
                            after,
                            before,
                            request.limit,
                            anchor.as_ref(),
                        )
                        .map(|page| {
                            let mut messages = page.messages;
                            crate::bridge::service_logic::stamp_conversation(
                                &mut messages,
                                &request.conversation_id,
                            );
                            let reset_reason = if page.rewritten {
                                ResetReason::HistoryRewrite
                            } else if after > page.latest_seq {
                                ResetReason::CursorAhead
                            } else {
                                ResetReason::None
                            };
                            reply_frame(
                                reply_to,
                                self.next_event_id(),
                                FrameBody::Messages(GetMessagesResponse {
                                    messages,
                                    has_more: page.has_more,
                                    latest_seq: page.latest_seq,
                                    reset_reason,
                                }),
                            )
                        }),
                )
            }
            FrameBody::Input(request) => Some(
                self.backend
                    .input(&request.session_id, &request.text, request.submit)
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::Keys(request) => Some(
                self.backend
                    .keys(&request.session_id, &request.keys)
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::StartSession(request) => {
                Some(self.backend.start_remote(&request).map(|session| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::SessionStarted(StartSessionResponse {
                            session: Some(Box::new(session)),
                        }),
                    )
                }))
            }
            FrameBody::StopSession(request) => Some(
                self.backend
                    .stop_session(&request.session_id)
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::InterruptTurn(request) => Some(
                self.backend
                    .interrupt_session(&request.session_id, None)
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::RespondRuntimeRequest(request) => {
                let response = self.backend.respond_runtime_request(&request, None);
                Some(response.map(|()| ack_frame(reply_to, self.next_event_id())))
            }
            FrameBody::AgentMaintenance(request) => {
                Some(self.backend.agent_maintenance(&request).map(|result| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::AgentMaintenanceResp(result),
                    )
                }))
            }
            FrameBody::GetSessionConfig(request) => Some(
                self.backend
                    .session_config(&request.session_id)
                    .map(|config| {
                        reply_frame(
                            reply_to,
                            self.next_event_id(),
                            FrameBody::SessionConfig(config),
                        )
                    }),
            ),
            FrameBody::SetSessionConfig(request) => Some(
                self.backend
                    .set_session_config(
                        &request.session_id,
                        &request.model,
                        &request.thinking_level,
                        request.runtime_mode,
                    )
                    .map(|config| {
                        reply_frame(
                            reply_to,
                            self.next_event_id(),
                            FrameBody::SessionConfig(config),
                        )
                    }),
            ),
            FrameBody::ListCommands(request) => {
                Some(self.backend.list_commands(&request).map(|commands| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::Commands(crate::frames::ListCommandsResponse { commands }),
                    )
                }))
            }
            FrameBody::Rig(request) => {
                Some(self.rig.handle(&self.backend, request).map(|response| {
                    reply_frame(reply_to, self.next_event_id(), FrameBody::RigResp(response))
                }))
            }
            FrameBody::BtwQuery(request) => {
                Some(self.backend.btw_query(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::BtwQueryResp(response),
                    )
                }))
            }
            FrameBody::CompactSession(request) => Some(
                self.backend
                    .compact_session(&request.session_id, &request.instructions)
                    .map(|(started, status)| {
                        reply_frame(
                            reply_to,
                            self.next_event_id(),
                            FrameBody::CompactSessionResp(crate::frames::CompactSessionResponse {
                                started,
                                status,
                            }),
                        )
                    }),
            ),
            FrameBody::GetAgentDefault(request) => {
                Some(self.backend.agent_default(&request.tool).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::AgentDefaultResp(response),
                    )
                }))
            }
            FrameBody::SetAgentDefault(request) => Some(
                self.backend
                    .set_agent_default(&request.tool, &request.model, &request.thinking_level)
                    .map(|response| {
                        reply_frame(
                            reply_to,
                            self.next_event_id(),
                            FrameBody::AgentDefaultResp(response),
                        )
                    }),
            ),
            FrameBody::ClearAgentDefault(request) => Some(
                self.backend
                    .clear_agent_default(&request.tool)
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::PtyWrite(request) => Some(
                self.backend
                    .pty_write(&request.session_id, &request.data)
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::PtyResize(request) => Some(
                self.backend
                    .pty_resize(
                        &request.session_id,
                        request.cols,
                        request.rows,
                        request.force,
                    )
                    .map(|()| ack_frame(reply_to, self.next_event_id())),
            ),
            FrameBody::ListDir(request) => Some(self.backend.list_dir(&request).map(|response| {
                reply_frame(
                    reply_to,
                    self.next_event_id(),
                    FrameBody::ListDirResp(response),
                )
            })),
            FrameBody::ReadFile(request) => {
                Some(self.backend.read_file(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::ReadFileResp(response),
                    )
                }))
            }
            FrameBody::GetMedia(request) => {
                Some(self.backend.get_media(&request).map(|response| {
                    reply_frame(reply_to, self.next_event_id(), FrameBody::Media(response))
                }))
            }
            FrameBody::UploadMedia(request) => Some(
                self.backend
                    .upload_media(peer_id, &request)
                    .map(|response| {
                        reply_frame(
                            reply_to,
                            self.next_event_id(),
                            FrameBody::UploadMediaResp(response),
                        )
                    }),
            ),
            FrameBody::ListFiles(request) => {
                Some(self.backend.list_files(&request).map(|response| {
                    reply_frame(reply_to, self.next_event_id(), FrameBody::Files(response))
                }))
            }
            FrameBody::GetWorkspaceContext(request) => {
                Some(self.backend.get_workspace_context(&request).map(|context| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::WorkspaceContext(context),
                    )
                }))
            }
            FrameBody::BrowseHostDirs(request) => {
                Some(self.backend.browse_host_dirs(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::BrowseHostDirsResp(response),
                    )
                }))
            }
            FrameBody::OpenInNvim(request) => {
                Some(self.backend.open_in_nvim(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::OpenInNvimResp(response),
                    )
                }))
            }
            FrameBody::AddWorkspace(request) => {
                Some(self.backend.add_workspace(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::AddWorkspaceResp(response),
                    )
                }))
            }
            FrameBody::HandoverSession(request) => {
                Some(self.backend.handover_session(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::HandoverSessionResp(response),
                    )
                }))
            }
            FrameBody::SwitchToTerminal(request) => {
                Some(self.backend.switch_to_terminal(&request).map(|response| {
                    reply_frame(
                        reply_to,
                        self.next_event_id(),
                        FrameBody::SwitchToTerminalResp(response),
                    )
                }))
            }
            FrameBody::Presence(_) if reply_to == 0 => None,
            FrameBody::Presence(_) => Some(Ok(ack_frame(reply_to, self.next_event_id()))),
            _ => Some(Err(crate::local_rpc::LocalError::unsupported(
                "remote route is not connected to Bridge Service yet",
            ))),
        };
        result.map(|result| match result {
            Ok(response) => response,
            Err(error) => self.error(reply_to, error.code(), error.message()),
        })
    }

    /// 建立有界的会话事件订阅。传输层可循环调用 `recv_timeout` 并发送返回帧。
    /// 屏幕和原始 PTY 流目前由独立传输模块承载，因此此适配器仅接受消息/通知流。
    fn subscribe(
        &self,
        peer_id: &str,
        request: &SubscribeRequest,
        existing: Option<&RemoteSubscription>,
    ) -> Result<RemoteSubscription, crate::local_rpc::LocalError> {
        if request.streams.is_empty()
            || request.streams.iter().any(|s| {
                matches!(
                    s,
                    crate::frames::Stream::Unknown(_) | crate::frames::Stream::Unspecified
                )
            })
        {
            return Err(crate::local_rpc::LocalError::invalid(
                "explicit streams required",
            ));
        }
        let plan = crate::bridge::remote_logic::plan_subscribe(&request.streams);
        if plan.want_pty {
            return Err(crate::local_rpc::LocalError::unsupported(
                "pty subscriptions are not available in this adapter",
            ));
        }
        let handle = self
            .backend
            .rpc_session(&request.session_id)
            .ok_or_else(|| crate::local_rpc::LocalError::not_found("session not found"))?;
        let conversation = handle.conversation_id();
        if conversation.is_empty() {
            return Err(crate::local_rpc::LocalError::invalid(
                "session has no conversation identity",
            ));
        }
        let permit = if let Some(old) = existing {
            Arc::clone(&old.permit)
        } else {
            self.subscription_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    (count < MAX_REMOTE_SUBSCRIPTIONS).then_some(count + 1)
                })
                .map_err(|_| {
                    crate::local_rpc::LocalError::unavailable(
                        "remote subscription capacity reached",
                    )
                })?;
            Arc::new(SubscriptionPermit(Arc::clone(&self.subscription_count)))
        };
        lock(&self.sequence_tracker).bind_conversation(peer_id, &request.session_id, conversation);
        let notify_only = plan.notify_only;
        let subscription =
            handle.subscribe_window(request.after_seq, request.initial_tail_limit, notify_only);
        Ok(RemoteSubscription {
            backend: Arc::clone(&self.backend),
            cwd: handle.proto_session().cwd,
            session_id: request.session_id.clone(),
            handle,
            subscription,
            tracker: Arc::clone(&self.sequence_tracker),
            peer_id: peer_id.to_owned(),
            notify_only,
            permit,
        })
    }

    /// 打开 PTY 会话（STREAM_PTY 订阅前置）。
    pub(super) fn open_pty(&self, session_id: &str) -> Result<(), crate::local_rpc::LocalError> {
        self.backend.open_pty(session_id)
    }

    /// 非阻塞读取 PTY 输出（失败时由调用方丢弃订阅）。
    pub(super) fn read_pty(
        &self,
        session_id: &str,
        max: usize,
    ) -> Result<Option<(Vec<u8>, u32, u32)>, crate::local_rpc::LocalError> {
        self.backend.read_pty(session_id, max)
    }

    /// 关闭 PTY 会话（退订/断线）。
    pub(crate) fn close_pty(&self, session_id: &str) {
        self.backend.close_pty(session_id);
    }

    /// 抓取一次屏幕供 STREAM_SCREEN 订阅轮询（失败时该轮跳过）。
    pub(super) fn capture_screen(&self, session_id: &str) -> Option<crate::frames::Screen> {
        self.backend.capture_screen(session_id, 2000).ok()
    }

    fn disconnect_peer(&self, peer_id: &str) {
        lock(&self.sequence_tracker).forget_peer(peer_id);
    }

    /// 当前对端是否声明了聊天身份能力。
    fn supports_chat_identity(&self, peer_id: &str) -> bool {
        lock(&self.sequence_tracker).has_chat_identity(peer_id)
    }

    fn remember_capabilities(&self, peer_id: &str, capabilities: &[String]) {
        lock(&self.sequence_tracker).record_hello(
            peer_id,
            crate::bridge::remote_frames::capabilities_from_list(capabilities),
        );
    }

    fn validate_request_frame(&self, request: &Frame) -> Result<(), Box<Frame>> {
        let reply_to = request.id;
        if request.validate_v3().is_err() {
            return Err(Box::new(self.error(
                reply_to,
                ErrorCode::InvalidArgument,
                "invalid protocol frame",
            )));
        }
        let Some(body) = request.body.as_ref() else {
            return Err(Box::new(self.error(
                reply_to,
                ErrorCode::InvalidArgument,
                "frame body is required",
            )));
        };
        if crate::bridge::remote_frames::frame_route_name(body) == "unsupported"
            || request.reply_to != 0
            || (request.id == 0 && !matches!(body, FrameBody::Presence(_)))
        {
            return Err(Box::new(self.error(
                reply_to,
                ErrorCode::InvalidArgument,
                "invalid request body, id or reply_to",
            )));
        }
        Ok(())
    }

    fn next_event_id(&self) -> u64 {
        self.next_event_id.fetch_add(1, Ordering::Relaxed)
    }

    fn error(&self, reply_to: u64, code: ErrorCode, message: &str) -> Frame {
        error_frame(
            reply_to,
            self.next_event_id(),
            &ServiceError::new(code, message),
        )
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
