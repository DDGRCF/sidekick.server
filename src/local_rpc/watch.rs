//! 实时订阅、取消与事件帧转换。
use super::{
    ControlRequest, ControlResponse, Duration, Ordering, Part, Role, SocketServer,
    SubscriptionRecv, ToolCallStatus, UnixStream, message_anchor, rpc_anchor, session_to_json,
    tool_output, write_response, write_response_value,
};

impl SocketServer {
    pub(super) fn watch_rpc(&self, conn: &mut UnixStream, req: &ControlRequest) {
        let Some(handle) = self.backend.rpc_session(&req.id) else {
            let _ = write_response(
                conn,
                &ControlResponse::plain_error("RPC session ended or changed"),
            );
            return;
        };
        if !handle.is_live() || (!req.conv.is_empty() && req.conv != handle.conversation_id()) {
            let _ = write_response(
                conn,
                &ControlResponse::plain_error("RPC session ended or changed"),
            );
            return;
        }
        // 读端只探测断开，不派生会在订阅结束后继续阻塞的辅助线程。
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let reset = req.after != 0 && rpc_anchor(&handle, req).is_none();
        let after = if reset { 0 } else { req.after };
        let mut subscription = handle.subscribe_window(after, 40, false);
        let mut ack = ControlResponse {
            ok: true,
            session: Some(handle.proto_session()),
            reset,
            ..Default::default()
        };
        if write_response(conn, &ack).is_err() {
            return;
        }
        ack.ok = false;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            let mut probe = [PollFd::new(&*conn, PollFlags::IN)];
            match poll(&mut probe, Some(&Timespec::default())) {
                Ok(0) | Err(rustix::io::Errno::INTR) => {}
                _ => return,
            }
            match subscription.recv_timeout(Duration::from_millis(50)) {
                SubscriptionRecv::Timeout => {}
                SubscriptionRecv::Closed => return,
                SubscriptionRecv::Event(ev) => {
                    let Some(frame) = watch_frame(&ev) else {
                        return;
                    };
                    if write_response_value(conn, &frame).is_err() {
                        return;
                    }
                    if matches!(ev, crate::session::Event::Reset) {
                        // 硬上限丢事件后重拉尾部快照：客户端按 reset 帧清空视图，
                        // 随后收到快照与实时事件，不会静默丢消息。
                        subscription = handle.subscribe_window(0, 40, false);
                    }
                }
            }
        }
    }
}
fn role_watch_name(role: Role) -> String {
    match role {
        Role::User => "USER".to_owned(),
        Role::Assistant => "ASSISTANT".to_owned(),
        Role::System => "SYSTEM".to_owned(),
        Role::Tool => "TOOL".to_owned(),
        Role::Unspecified => "ROLE_UNSPECIFIED".to_owned(),
        Role::Unknown(value) => value.to_string(),
    }
}

fn tool_status_watch_name(status: ToolCallStatus) -> String {
    let name = match status {
        ToolCallStatus::Unspecified => "TOOL_CALL_STATUS_UNSPECIFIED",
        ToolCallStatus::Pending => "TOOL_CALL_STATUS_PENDING",
        ToolCallStatus::Running => "TOOL_CALL_STATUS_RUNNING",
        ToolCallStatus::Completed => "TOOL_CALL_STATUS_COMPLETED",
        ToolCallStatus::Failed => "TOOL_CALL_STATUS_FAILED",
        ToolCallStatus::Unknown(_) => return String::new(),
    };
    name.strip_prefix("TOOL_CALL_STATUS_")
        .unwrap_or(name)
        .to_ascii_lowercase()
}

pub(super) fn watch_frame(ev: &crate::session::Event) -> Option<serde_json::Value> {
    let mut frame = serde_json::Map::new();
    frame.insert("ok".to_owned(), serde_json::Value::Bool(true));
    match ev {
        crate::session::Event::Reset => {
            frame.insert("reset".to_owned(), serde_json::Value::Bool(true));
        }
        crate::session::Event::Message(message) => {
            let mut texts: Vec<String> = Vec::new();
            let mut is_result = false;
            for part in &message.parts {
                match part {
                    Part::Text(text) => texts.push(text.text.clone()),
                    Part::ToolCall(call) => {
                        texts.push(format!(
                            "› {} · {}",
                            call.name,
                            tool_status_watch_name(call.status)
                        ));
                    }
                    Part::ToolResult(result) => {
                        is_result = true;
                        texts.push(tool_output(result, 320));
                    }
                    Part::SystemEvent(event) => texts.push(event.title.clone()),
                    Part::Media(_) => texts.push("[Attachment]".to_owned()),
                    Part::Thinking(_) | Part::Empty => {}
                }
            }
            if is_result {
                frame.insert("result".to_owned(), serde_json::Value::Bool(true));
            }
            frame.insert(
                "seq".to_owned(),
                serde_json::Value::Number(message.seq.into()),
            );
            frame.insert(
                "anchor".to_owned(),
                serde_json::Value::String(message_anchor(message)),
            );
            frame.insert(
                "role".to_owned(),
                serde_json::Value::String(role_watch_name(message.role)),
            );
            frame.insert(
                "text".to_owned(),
                serde_json::Value::String(texts.join("\n")),
            );
        }
        crate::session::Event::Draft(draft) => {
            frame.insert("draft".to_owned(), serde_json::Value::Bool(draft.active));
            frame.insert(
                "text".to_owned(),
                serde_json::Value::String(draft.text.clone()),
            );
            frame.insert(
                "status".to_owned(),
                serde_json::Value::String(draft.status.clone()),
            );
        }
        crate::session::Event::Request(request) => {
            frame.insert("request_id".into(), request.request_id.clone().into());
            frame.insert(
                "request".to_owned(),
                serde_json::Value::String(request.title.clone()),
            );
            frame.insert(
                "resolved".to_owned(),
                serde_json::Value::Bool(request.resolved),
            );
        }
        crate::session::Event::Updated(session) => {
            frame.insert("session".to_owned(), session_to_json(session));
        }
        crate::session::Event::Config(config) => {
            frame.insert(
                "running".to_owned(),
                serde_json::Value::Bool(config.is_running),
            );
        }
        crate::session::Event::Closed(_) => return None,
    }
    Some(serde_json::Value::Object(frame))
}
