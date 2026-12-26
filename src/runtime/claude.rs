//! Claude Code `stream-json` 驱动（对照基线 `internal/runtime/claude_rpc.go`）。
//!
//! Claude 的协议是「行 JSON + 控制通道」：
//! - 用户输入是 `{"type":"user",...}` 行；中断、初始化、权限模式切换是
//!   `control_request`（带字符串 `request_id`），对方用 `control_response` 回；
//! - 权限询问是**对方发起的** `control_request`，客户端要回同样的
//!   `request_id`；
//! - 中间过程是 `stream_event`（content_block_delta 等），最终消息在
//!   `assistant` / `user` 行里，`result` 行结束一轮。

use serde_json::{Value, json};

use crate::frames::{
    Part, Role, RuntimeMode, RuntimeRequest, SessionConfig, StreamingDraft, TextPart, ThinkingPart,
    ToolCallPart, ToolCallStatus, ToolResultPart,
};
use crate::runtime::DriverEvent;
use crate::runtime::driver::Driver;

/// 一轮结束时的用量信息。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeUsage {
    /// 输入 token。
    pub input_tokens: u64,
    /// 输出 token。
    pub output_tokens: u64,
    /// 缓存读 token。
    pub cache_read_tokens: u64,
    /// 缓存写 token。
    pub cache_creation_tokens: u64,
}

impl ClaudeUsage {
    /// 本轮总用量。
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_creation_tokens
    }
}

/// 待回复的权限/提问请求。
#[derive(Clone, Debug, PartialEq)]
pub struct PendingControl {
    /// 对方的 `request_id`（回响应必须原样带回）。
    pub request_id: String,
    /// 请求子类型（`can_use_tool`、`elicitation` 等）。
    pub subtype: String,
}

/// Claude 驱动的翻译状态。
pub struct ClaudeDriver {
    awaiting_result: bool,
    session_id: String,
    model: String,
    thinking: String,
    text: String,
    status: String,
    pacer: super::driver::DraftPacer,
    pending: std::collections::HashMap<String, PendingControl>,
    usage: ClaudeUsage,
    context: Option<crate::frames::ContextUsage>,
    cost_usd: f64,
    has_cost: bool,
    control_seq: u64,
    pending_inputs: Vec<String>,
}

impl ClaudeDriver {
    /// 以运行时模式创建驱动。
    pub fn new(_mode: RuntimeMode) -> Self {
        Self {
            awaiting_result: false,
            session_id: String::new(),
            model: String::new(),
            thinking: String::new(),
            text: String::new(),
            status: String::new(),
            pacer: Default::default(),
            pending: std::collections::HashMap::new(),
            usage: ClaudeUsage::default(),
            context: None,
            cost_usd: 0.0,
            has_cost: false,
            control_seq: 0,
            pending_inputs: Vec::new(),
        }
    }

    /// 会话 id（`system/init` 行给出）。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 当前模型。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 最近一轮的用量。
    pub fn usage(&self) -> &ClaudeUsage {
        &self.usage
    }

    /// 最近一轮的成本（美元）；没有成本信息时返回 `None`。
    pub fn cost_usd(&self) -> Option<f64> {
        if self.has_cost {
            Some(self.cost_usd)
        } else {
            None
        }
    }

    /// 待回复的控制请求。
    pub fn pending_controls(&self) -> Vec<PendingControl> {
        self.pending.values().cloned().collect()
    }

    /// 组装 `initialize` 控制请求。
    pub fn initialize_line(request_id: &str) -> String {
        json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {"subtype": "initialize"},
        })
        .to_string()
    }

    /// 组装权限模式切换请求（`ApprovalRequired` 时不需要）。
    pub fn permission_mode_line(request_id: &str, mode: RuntimeMode) -> Option<String> {
        let mode_name = Self::permission_mode(mode)?;
        Some(
            json!({
                "type": "control_request",
                "request_id": request_id,
                "request": {"subtype": "set_permission_mode", "mode": mode_name},
            })
            .to_string(),
        )
    }

    /// 运行时模式 → Claude 权限模式名。
    pub fn permission_mode(mode: RuntimeMode) -> Option<&'static str> {
        (mode != RuntimeMode::Unspecified)
            .then(|| super::local_mode::map_claude_permission_mode(mode))
    }

    fn native_access(value: &Value) -> RuntimeMode {
        [
            RuntimeMode::ApprovalRequired,
            RuntimeMode::AutoAcceptEdits,
            RuntimeMode::Auto,
            RuntimeMode::FullAccess,
        ]
        .into_iter()
        .find(|mode| Self::permission_mode(*mode) == value.as_str())
        .unwrap_or_default()
    }

    /// 组装一轮用户输入行。
    pub fn prompt_line(&mut self, text: &str) -> String {
        self.thinking = String::new();
        self.text = String::new();
        self.status.clear();
        json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "text", "text": text}]},
        })
        .to_string()
    }

    /// 组装中断请求。
    pub fn interrupt_line(request_id: &str) -> String {
        json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {"subtype": "interrupt"},
        })
        .to_string()
    }

    /// 组装控制请求的响应（权限决定/提问回答）。
    pub fn control_response_line(&self, request_id: &str, decision: &str) -> Option<String> {
        let pending = self.pending.get(request_id)?;
        Some(
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": pending.request_id,
                    "response": {"behavior": decision},
                },
            })
            .to_string(),
        )
    }

    /// 从待回复表里移除（回应或对方撤回后）。
    pub fn forget_control(&mut self, request_id: &str) {
        self.pending.remove(request_id);
    }

    fn commit_inputs(&mut self, events: &mut Vec<DriverEvent>, now_ms: i64) {
        if self.pending_inputs.is_empty() {
            return;
        }
        for text in self.pending_inputs.drain(..) {
            events.push(DriverEvent::Message(Box::new(super::text_message(
                "",
                Role::User,
                &text,
                "",
                now_ms,
            ))));
        }
        events.push(DriverEvent::Running(true));
    }

    fn current_draft(&self) -> StreamingDraft {
        StreamingDraft {
            active: true,
            text: self.text.clone(),
            thinking: self.thinking.trim().to_owned(),
            status: self.status.clone(),
            model: self.model.clone(),
            ..Default::default()
        }
    }

    fn push_draft(&self, events: &mut Vec<DriverEvent>) {
        events.push(DriverEvent::Draft(Box::new(self.current_draft())));
    }

    fn config_event(&self, running: bool) -> DriverEvent {
        DriverEvent::Config(Box::new(SessionConfig {
            is_running: running,
            model: self.model.clone(),
            ..Default::default()
        }))
    }

    /// 把内容块数组（`[{type:"text"|"thinking"|"tool_use"|"tool_result"}]`）转成部件。
    fn content_parts(&mut self, content: &Value, events: &mut Vec<DriverEvent>) {
        let Some(blocks) = content.as_array() else {
            return;
        };
        let mut parts: Vec<Part> = Vec::new();
        let mut results: Vec<ToolResultPart> = Vec::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.is_empty() {
                        parts.push(Part::Text(TextPart {
                            text: text.to_owned(),
                        }));
                    }
                }
                "thinking" => {
                    let text = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                    if !text.is_empty() {
                        parts.push(Part::Thinking(ThinkingPart {
                            text: text.to_owned(),
                        }));
                    }
                }
                "tool_use" => {
                    parts.push(Part::ToolCall(ToolCallPart {
                        call_id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        input_json: block
                            .get("input")
                            .map(|input| input.to_string())
                            .unwrap_or_default(),
                        status: ToolCallStatus::Running,
                    }));
                }
                "tool_result" => {
                    let output = match block.get("content") {
                        Some(Value::String(text)) => text.clone(),
                        Some(Value::Array(items)) => items
                            .iter()
                            .filter_map(|item| item.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    results.push(ToolResultPart {
                        call_id: block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        output,
                        is_error: block
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        truncated: false,
                    });
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            events.push(DriverEvent::Message(Box::new(crate::frames::Message {
                role: Role::Assistant,
                parts,
                model: self.model.clone(),
                ..Default::default()
            })));
        }
        for result in results {
            events.push(DriverEvent::Message(Box::new(crate::frames::Message {
                id: format!("{}-result", result.call_id),
                role: Role::Tool,
                parts: vec![Part::ToolResult(result)],
                model: self.model.clone(),
                ..Default::default()
            })));
        }
    }

    fn handle_control_request(&mut self, value: &Value, events: &mut Vec<DriverEvent>) {
        let request = value.get("request").unwrap_or(&Value::Null);
        let subtype = request.get("subtype").and_then(Value::as_str).unwrap_or("");
        let Some(request_id) = value.get("request_id").and_then(Value::as_str) else {
            return;
        };
        let title = match subtype {
            "can_use_tool" => "是否允许使用该工具？",
            "elicitation" => "需要你的回答",
            _ => "需要你的确认",
        };
        self.pending.insert(
            request_id.to_owned(),
            PendingControl {
                request_id: request_id.to_owned(),
                subtype: subtype.to_owned(),
            },
        );
        events.push(DriverEvent::Request(Box::new(RuntimeRequest {
            request_id: request_id.to_owned(),
            title: title.to_owned(),
            detail: request.to_string(),
            resolved: false,
            ..super::response::describe(
                &request["input"],
                request["tool_name"] == "AskUserQuestion",
                true,
            )
        })));
        self.status = title.to_owned();
        self.push_draft(events);
    }

    fn observe_context(&mut self, message: &Value, events: &mut Vec<DriverEvent>) {
        if let Some(model) = message["model"].as_str().filter(|m| !m.is_empty())
            && self.model != model
        {
            self.context = None;
            self.model = model.to_owned();
            events.push(DriverEvent::model(model));
        }
        let usage = &message["usage"];
        let Some(input) = usage["input_tokens"].as_u64() else {
            return;
        };
        let read = usage["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or_default();
        let write = usage["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or_default();
        let used = input.saturating_add(read).saturating_add(write);
        if used == 0 {
            return;
        }
        let window = self
            .context
            .as_ref()
            .map(|c| c.max_tokens)
            .unwrap_or_default();
        let context = crate::frames::ContextUsage {
            input_tokens: input,
            output_tokens: usage["output_tokens"].as_u64().unwrap_or_default(),
            cache_read_tokens: read,
            cache_write_tokens: write,
            ..super::usage::context(used, window)
        };
        events.push(DriverEvent::Context(Box::new(context.clone())));
        self.context = Some(context);
    }

    fn handle_stream_event(&mut self, event: &Value, events: &mut Vec<DriverEvent>, now_ms: i64) {
        let Some(event_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        match event_type {
            "content_block_delta" => {
                let delta = event.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            let first = self.text.is_empty() || self.status != "正在生成回复…";
                            self.text.push_str(text);
                            if !self.pacer.ready(false, first, now_ms) {
                                return;
                            }
                            "正在生成回复…".clone_into(&mut self.status);
                            self.push_draft(events);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                            let first = self.thinking.is_empty() || self.status != "思考中…";
                            self.thinking.push_str(text);
                            if !self.pacer.ready(true, first, now_ms) {
                                return;
                            }
                            "思考中…".clone_into(&mut self.status);
                            self.push_draft(events);
                        }
                    }
                    _ => {}
                }
            }
            "message_start" => {
                events.push(DriverEvent::Running(true));
                self.observe_context(&event["message"], events);
                self.status = "思考中…".to_owned();
                self.push_draft(events);
            }
            "message_stop" => {
                self.status.clear();
                events.push(DriverEvent::Draft(Box::new(StreamingDraft {
                    active: false,
                    ..self.current_draft()
                })));
            }
            _ => {}
        }
    }
}

/// Claude 会话编排：启动后发 `initialize` 控制请求（失败不致命，与基线一致），
/// 必要时切换权限模式。提示是普通 `user` 行，不需要等待响应。
pub struct ClaudeSession {
    agent: std::sync::Arc<crate::runtime::AgentSession>,
    timeout: std::time::Duration,
    control_seq: std::sync::atomic::AtomicU64,
}

impl ClaudeSession {
    /// 启动会话并尽力完成握手。
    ///
    /// # Errors
    /// 进程无法启动或输出端不可读时返回错误；握手失败只记录，不阻断会话。
    pub fn start(
        spec: crate::runtime::LaunchSpec,
        child: Box<dyn crate::runtime::ChildProcess>,
        stdout: Box<dyn std::io::BufRead + Send>,
        mode: RuntimeMode,
        timeout: std::time::Duration,
    ) -> Result<std::sync::Arc<Self>, crate::runtime::RuntimeError> {
        let agent = crate::runtime::AgentSession::start(
            spec,
            Box::new(ClaudeDriver::new(mode)),
            child,
            stdout,
        );
        let session = Self {
            agent,
            timeout,
            control_seq: std::sync::atomic::AtomicU64::new(0),
        };
        // 初始化失败只会少拿模型与能力信息，不影响后续对话（基线同样忽略）。
        let initialize_id = session.next_control_id("init");
        if let Ok(response) = session.agent.rpc_request_key(
            &ClaudeDriver::initialize_line(&initialize_id),
            &initialize_id,
            timeout,
        ) {
            let payload = &response["response"]["response"];
            if let Some(native) = payload.get("current_permission_mode") {
                let actual = ClaudeDriver::native_access(native);
                let mut modes = vec![
                    RuntimeMode::ApprovalRequired,
                    RuntimeMode::AutoAcceptEdits,
                    RuntimeMode::Auto,
                ];
                // 不给普通进程追加绕过审批的启动参数。
                if actual == RuntimeMode::FullAccess {
                    modes.push(actual);
                }
                session.agent.session().publish_access(actual, &modes);
            }
            if let Some(array) = payload.get("commands") {
                let specs = crate::runtime::commands::CommandSpec::parse_list(array);
                session.agent.apply(
                    vec![DriverEvent::Commands(
                        crate::runtime::commands::to_slash_commands(&specs),
                    )],
                    0,
                );
            }
        }
        Ok(std::sync::Arc::new(session))
    }

    pub(crate) fn change_access(&self, mode: RuntimeMode) -> Result<(), super::RuntimeError> {
        use super::RuntimeError;
        if self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|d| d.downcast_mut::<ClaudeDriver>())
                .is_none_or(|d| d.awaiting_result)
        }) {
            return Err(RuntimeError::QueueUnavailable);
        }
        let id = self.next_control_id("mode");
        let line = ClaudeDriver::permission_mode_line(&id, mode)
            .ok_or_else(|| RuntimeError::Unsupported("权限模式".into()))?;
        let session = self.agent.session();
        let modes = session.config().supported_runtime_modes;
        let response = self
            .agent
            .rpc_request_key(
                &line,
                &id,
                self.timeout.min(std::time::Duration::from_secs(5)),
            )
            .inspect_err(|_| session.publish_access(RuntimeMode::Unspecified, &modes))?;
        let envelope = &response["response"];
        if envelope["subtype"] != "success" {
            return Err(RuntimeError::Unsupported("Claude 拒绝权限切换".into()));
        }
        let actual = ClaudeDriver::native_access(&envelope["response"]["mode"]);
        session.publish_access(actual, &modes);
        if actual != mode {
            return Err(RuntimeError::Unsupported("Claude 未确认权限".into()));
        }
        Ok(())
    }

    /// 受管的会话状态机。
    pub fn agent(&self) -> std::sync::Arc<crate::runtime::AgentSession> {
        std::sync::Arc::clone(&self.agent)
    }

    /// 会话 id（`system/init` 行给出，可能为空）。
    pub fn session_id(&self) -> String {
        self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<ClaudeDriver>())
                .map(|driver| driver.session_id().to_owned())
                .unwrap_or_default()
        })
    }

    /// 最近一轮用量。
    pub fn usage(&self) -> ClaudeUsage {
        self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<ClaudeDriver>())
                .map(|driver| driver.usage().clone())
                .unwrap_or_default()
        })
    }

    /// 发送一轮输入（写入 `user` 行，流式结果由事件推送）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        let _guard = super::lock(&self.agent.input_gate);
        self.send_now(text)
    }

    /// 等当前轮结束后再写入，空闲时直接提交。
    ///
    /// # Errors
    /// 会话关闭、队列已满或写入失败。
    pub fn queue_prompt(
        self: &std::sync::Arc<Self>,
        text: &str,
    ) -> Result<(), super::RuntimeError> {
        self.agent.queue_input(
            text,
            super::followups::Target::Claude(std::sync::Arc::downgrade(self)),
        )
    }

    pub(super) fn send_now(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        let line = self
            .agent
            .with_driver(|driver| {
                let driver = driver.as_any_mut()?.downcast_mut::<ClaudeDriver>()?;
                if driver.pending_inputs.len() >= 8 {
                    return None;
                }
                driver.pending_inputs.push(text.to_owned());
                driver.awaiting_result = true;
                Some(driver.prompt_line(text))
            })
            .ok_or(crate::runtime::RuntimeError::QueueUnavailable)?;
        let result = self.agent.write_raw(&line);
        self.agent.with_driver(|driver| {
            if let Some(driver) = driver
                .as_any_mut()
                .and_then(|d| d.downcast_mut::<ClaudeDriver>())
            {
                if result.is_err() {
                    driver.pending_inputs.pop();
                    driver.awaiting_result = !driver.pending_inputs.is_empty();
                } else if !self.agent.session().conversation_id().is_empty() {
                    let now = super::usage::unix_ms_now();
                    let mut events = Vec::new();
                    driver.commit_inputs(&mut events, now);
                    self.agent.apply(events, now);
                }
            }
        });
        result
    }

    /// 中断当前轮次（`interrupt` 控制请求）。
    ///
    /// # Errors
    /// 会话已关闭、写入失败或对方未响应时返回错误。
    pub fn interrupt(&self) -> Result<(), crate::runtime::RuntimeError> {
        let id = self.next_control_id("interrupt");
        let line = ClaudeDriver::interrupt_line(&id);
        self.agent.rpc_request_key(&line, &id, self.timeout)?;
        Ok(())
    }

    /// 回复权限/提问请求。
    ///
    /// # Errors
    /// 请求不存在或写入失败时返回错误。
    pub fn respond(
        &self,
        request_id: &str,
        decision: &str,
    ) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.respond_decision(request_id, decision)
    }

    /// 关闭会话与子进程。
    pub fn close(&self, reason: &str) {
        self.agent.close(reason);
    }

    fn next_control_id(&self, kind: &str) -> String {
        let seq = self
            .control_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("sidekick-{kind}-{seq}")
    }
}

impl Driver for ClaudeDriver {
    fn encode_response(
        &self,
        pending: &RuntimeRequest,
        reply: &crate::frames::RespondRuntimeRequestResponse,
    ) -> Option<String> {
        use crate::frames::RespondRuntimeRequestResponse as Reply;

        let req = self.pending.get(&pending.request_id)?;
        if req.subtype != "can_use_tool" {
            return None;
        }
        let params: Value = serde_json::from_str(&pending.detail).ok()?;
        let mut input = params.get("input").cloned().unwrap_or_else(|| json!({}));
        let payload = match reply {
            Reply::Answers(a) => {
                let mut answers = serde_json::Map::new();
                for item in &a.items {
                    answers.insert(
                        item.question_id.clone(),
                        Value::String(super::response::values(item).join(", ")),
                    );
                }
                input
                    .as_object_mut()?
                    .insert("answers".into(), Value::Object(answers));
                json!({"behavior":"allow","updatedInput":input})
            }
            Reply::Approval(a) if a.decision == "accept" && a.feedback.is_empty() => {
                json!({"behavior":"allow","updatedInput":input})
            }
            Reply::Approval(a) if a.decision == "decline" => {
                json!({"behavior":"deny","message":if a.feedback.is_empty(){"Denied by user"}else{&a.feedback}})
            }
            Reply::Cancel(_) => json!({"behavior":"deny","message":"Cancelled by user"}),
            _ => return None,
        };
        Some(json!({"type":"control_response","response":{"subtype":"success","request_id":req.request_id,"response":payload}}).to_string())
    }
    fn finish_response(&mut self, id: &str) {
        self.forget_control(id);
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn response_id(&self, value: &Value) -> Option<String> {
        if value.get("type").and_then(Value::as_str) != Some("control_response") {
            return None;
        }
        value
            .get("response")
            .and_then(|response| response.get("request_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn take_deferred(&mut self) -> Option<u64> {
        std::mem::take(&mut self.pacer.deferred)
    }

    fn draft_snapshot(&mut self) -> Option<crate::frames::StreamingDraft> {
        Some(self.current_draft())
    }

    fn on_json(&mut self, value: Value, now_ms: i64) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "system"
            && matches!(
                value["subtype"].as_str(),
                Some("task_started" | "task_progress" | "task_notification")
            )
        {
            return super::tasks::claude(&value).into_iter().collect();
        }
        if let Some(session_id) = value
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.session_id = session_id.to_owned();
        }
        if matches!(
            kind,
            "assistant" | "stream_event" | "result" | "control_request"
        ) {
            self.commit_inputs(&mut events, now_ms);
        }
        match kind {
            "system" => {
                let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
                if subtype == "init"
                    && let Some(model) = value
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|model| !model.is_empty())
                {
                    self.model = model.to_owned();
                    events.push(DriverEvent::model(model));
                }
                if !self.session_id.is_empty() {
                    events.push(DriverEvent::Updated(Box::new(crate::frames::Session {
                        id: self.session_id.clone(),
                        conversation: Some(Box::new(crate::frames::Conversation {
                            id: self.session_id.clone(),
                            provider: "claude".to_owned(),
                            resumable: true,
                        })),
                        live: true,
                        ..Default::default()
                    })));
                    self.commit_inputs(&mut events, now_ms);
                }
            }
            "control_request" => self.handle_control_request(&value, &mut events),
            "control_cancel_request" => {
                if let Some(id) = value["request_id"].as_str()
                    && self.pending.remove(id).is_some()
                {
                    events.push(DriverEvent::Request(Box::new(RuntimeRequest {
                        request_id: id.to_owned(),
                        resolved: true,
                        ..Default::default()
                    })));
                }
            }
            "stream_event" => {
                self.handle_stream_event(&value["event"], &mut events, now_ms);
            }
            "assistant" => {
                let message = value.get("message").cloned().unwrap_or(Value::Null);
                events.push(DriverEvent::Running(true));
                self.observe_context(&message, &mut events);
                let content = message.get("content").cloned().unwrap_or(Value::Null);
                self.content_parts(&content, &mut events);
                self.thinking = String::new();
                self.text = String::new();
                events.push(DriverEvent::Draft(Box::new(StreamingDraft {
                    active: false,
                    ..self.current_draft()
                })));
            }
            "user" => {
                // Claude 把工具结果放在 role=user 的消息里。
                let message = value.get("message").cloned().unwrap_or(Value::Null);
                let content = message.get("content").cloned().unwrap_or(Value::Null);
                self.content_parts(&content, &mut events);
            }
            "result" => {
                self.awaiting_result = false;
                if let Some(usage) = value.get("usage") {
                    self.usage = ClaudeUsage {
                        input_tokens: usage
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        output_tokens: usage
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        cache_read_tokens: usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        cache_creation_tokens: usage
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    };
                }
                if let Some(cost) = value.get("total_cost_usd").and_then(Value::as_f64) {
                    self.cost_usd = cost;
                    self.has_cost = true;
                }
                if let Some(context) = &mut self.context {
                    if let Some(window) = value["modelUsage"][&self.model]["contextWindow"]
                        .as_u64()
                        .filter(|n| *n > 0)
                    {
                        context.max_tokens = window;
                        context.percent =
                            super::usage::compute_context_percent(context.used_tokens, window);
                    }
                    context.has_cost = self.has_cost;
                    context.cost_usd = self.cost_usd;
                    events.push(DriverEvent::Context(Box::new(context.clone())));
                }
                self.status.clear();
                events.push(DriverEvent::Draft(Box::new(StreamingDraft {
                    active: false,
                    ..self.current_draft()
                })));
                self.thinking = String::new();
                self.text = String::new();
                events.push(self.config_event(false));
                if value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    events.push(DriverEvent::Error(
                        value
                            .get("result")
                            .and_then(Value::as_str)
                            .unwrap_or("claude 轮次失败")
                            .to_owned(),
                    ));
                }
            }
            _ => {}
        }

        events
    }

    fn encode_prompt(&mut self, text: &str) -> Option<String> {
        // Claude 的 user 行不需要请求 id，可以直接写入。
        Some(self.prompt_line(text))
    }

    fn encode_interrupt(&mut self) -> Option<String> {
        self.control_seq += 1;
        Some(Self::interrupt_line(&format!(
            "sidekick-interrupt-{}",
            self.control_seq
        )))
    }
}
