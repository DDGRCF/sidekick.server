//! Codex app-server 行协议驱动（对照基线 `internal/runtime/codex_rpc.go`）。
//!
//! Codex 用 JSON-RPC over stdio：
//! - 客户端发 `initialize` → 再发 `initialized` 通知 → `thread/start` 或
//!   `thread/resume` 拿到 `thread.id` → 每轮 `turn/start`；
//! - 服务端推 `turn/started`、`item/*`、`turn/completed` 等通知；
//! - 审批与提问是**服务端发起的请求**（带 `id` 和 `method`），客户端要回一条
//!   同 id 的响应。
//!
//! 本模块只做翻译与状态记录：请求的发送/等待由
//! [`crate::runtime::AgentSession::rpc_request`] 完成，进程生命周期也归它。

mod catalog;
use std::collections::HashMap;

use crate::inline_questions;
use serde_json::{Value, json};

use crate::frames::{
    Part, Role, RuntimeMode, RuntimeRequest, StreamingDraft, ToolCallPart, ToolCallStatus,
    ToolResultPart,
};
use crate::runtime::driver::Driver;
use crate::runtime::{DriverEvent, text_message};

/// Codex 客户端标识（与基线一致）。
const CLIENT_NAME: &str = "sidekick";
/// 客户端版本。
const CLIENT_VERSION: &str = "0.1.0";
/// 占位工具调用 id 前缀（服务端没给 id 时使用）。
const ITEM_ID_PREFIX: &str = "item";

/// 服务端发起、需要客户端回复的请求。
#[derive(Clone, Debug, PartialEq)]
pub struct ServerRequest {
    /// JSON-RPC 请求 id（回响应时必须原样带回）。
    pub rpc_id: Value,
    /// 请求方法名（如 `item/commandExecution/requestApproval`）。
    pub method: String,
    /// 对应的运行时请求 id（用于 `RespondRuntimeRequest`）。
    pub request_id: String,
}

/// Codex 驱动的翻译状态。
pub struct CodexDriver {
    thread_id: String,
    turn_id: String,
    compacting: bool,
    model: String,
    thinking: String,
    text: String,
    status: String,
    pacer: super::driver::DraftPacer,
    /// 服务端请求：运行时请求 id → JSON-RPC 请求。
    server_requests: HashMap<String, ServerRequest>,
    /// 工具调用 id → 是否已经产出结果。
    calls: HashMap<String, bool>,
    /// 本轮的用量/限流信息（未消费时保留最近一次）。
    rate_limits: Option<Value>,
    request_seq: u64,
    // input_gate 串行化普通提示。内嵌问答不进入这个槽。
    pending_prompt: Option<PendingPrompt>,
    selection: Option<(String, String)>,
}

#[derive(Debug, Clone)]
struct PendingPrompt {
    id: u64,
    texts: Vec<String>,
    steering: bool,
}

impl Default for CodexDriver {
    fn default() -> Self {
        Self::new(RuntimeMode::ApprovalRequired)
    }
}

impl CodexDriver {
    /// 以指定运行时模式创建驱动。
    pub fn new(_mode: RuntimeMode) -> Self {
        Self {
            thread_id: String::new(),
            turn_id: String::new(),
            compacting: false,
            model: String::new(),
            thinking: String::new(),
            text: String::new(),
            status: String::new(),
            pacer: Default::default(),
            server_requests: HashMap::new(),
            calls: HashMap::new(),
            rate_limits: None,
            request_seq: 0,
            pending_prompt: None,
            selection: None,
        }
    }

    /// 当前 thread id（握手后由调用方写入）。
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// 记录握手得到的 thread id。
    pub fn set_thread_id(&mut self, thread_id: &str) {
        self.thread_id = thread_id.to_owned();
    }

    /// 当前轮次 id（为空表示没有进行中的轮次）。
    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// 当前模型（来自 `thread/*` 响应或通知）。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 最近一次限流信息（`account/rateLimits/updated`）。
    pub fn rate_limits(&self) -> Option<&Value> {
        self.rate_limits.as_ref()
    }

    /// 待回复的服务端请求。
    pub fn server_requests(&self) -> Vec<ServerRequest> {
        self.server_requests.values().cloned().collect()
    }

    /// 组装 `initialize` 请求行。
    pub fn initialize_line(id: u64) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {"clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION}},
        })
        .to_string()
    }

    /// 组装 `initialized` 通知行。
    pub fn initialized_line() -> String {
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}).to_string()
    }

    /// 组装 `thread/start` 请求行。
    pub fn thread_start_line(id: u64, cwd: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "thread/start",
            "params": {"cwd": cwd},
        })
        .to_string()
    }

    /// 组装 `thread/resume` 请求行。
    pub fn thread_resume_line(id: u64, thread_id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "thread/resume",
            "params": {"threadId": thread_id, "excludeTurns": true},
        })
        .to_string()
    }

    /// 从 `thread/start|resume` 的响应里取 thread id 与模型。
    pub fn apply_thread_response(&mut self, value: &Value) -> Option<String> {
        let result = value.get("result")?;
        let thread = result.get("thread").unwrap_or(result);
        let id = thread
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| thread.get("threadId").and_then(Value::as_str))?;
        self.thread_id = id.to_owned();
        if let Some(model) = result
            .get("model")
            .or_else(|| thread.get("model"))
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
        {
            self.model = model.to_owned();
        }
        Some(id.to_owned())
    }

    pub(super) fn compact_line(&mut self, id: u64) -> Option<String> {
        if !self.turn_id.is_empty() || self.thread_id.is_empty() {
            return None;
        }
        self.compacting = true;
        Some(json!({"jsonrpc":"2.0","id":id,"method":"thread/compact/start","params":{"threadId":self.thread_id}}).to_string())
    }

    pub(super) fn end_compact(&mut self) {
        self.compacting = false;
    }

    /// 组装一轮用户输入的 `turn/start` 请求行。
    pub fn turn_start_line(&mut self, id: u64, text: &str) -> String {
        let mut line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "turn/start",
            "params": {
                "threadId": self.thread_id,
                "input": [{"type": "text", "text": text}],
            },
        });
        self.apply_selection(&mut line["params"]);
        let line = line.to_string();
        // 新一轮：清空上一轮的流式缓冲。
        self.thinking.clear();
        self.text.clear();
        self.status = String::new();
        line
    }

    /// 组装 `turn/interrupt` 请求行；没有进行中的轮次时返回 `None`。
    pub fn interrupt_line(&self, id: u64) -> Option<String> {
        if self.turn_id.is_empty() {
            return None;
        }
        Some(
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "turn/interrupt",
                "params": {"threadId": self.thread_id, "turnId": self.turn_id},
            })
            .to_string(),
        )
    }

    /// 组装服务端请求的响应行（审批/提问的回复）。
    pub fn respond_line(&self, request_id: &str, decision: &str) -> Option<String> {
        let request = self.server_requests.get(request_id)?;
        Some(
            json!({
                "jsonrpc": "2.0",
                "id": request.rpc_id,
                "result": {"decision": decision},
            })
            .to_string(),
        )
    }

    /// 把已经解决的服务端请求从表里删掉（`serverRequest/resolved` 或主动回复后）。
    pub fn forget_request(&mut self, request_id: &str) {
        self.server_requests.remove(request_id);
    }

    fn next_request_id(&mut self, rpc_id: &Value) -> String {
        self.request_seq += 1;
        match rpc_id.as_u64() {
            Some(id) => format!("codex-{id}"),
            None => format!("codex-req-{}", self.request_seq),
        }
    }

    pub(super) fn answer_line(&mut self, id: u64, text: &str) -> Option<String> {
        if self.compacting || self.thread_id.is_empty() {
            return None;
        }
        let mut params = json!({"threadId":self.thread_id,"input":[{"type":"text","text":text}]});
        let method = if self.turn_id.is_empty() {
            self.apply_selection(&mut params);
            "turn/start"
        } else {
            params["expectedTurnId"] = json!(self.turn_id);
            "turn/steer"
        };
        Some(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())
    }

    fn submit_line(&mut self, id: u64, text: &str) -> String {
        let steering = !self.turn_id.is_empty();
        let line = if steering {
            self.answer_line(id, text)
                .unwrap_or_else(|| self.turn_start_line(id, text))
        } else {
            self.turn_start_line(id, text)
        };
        self.stage_prompt(id, vec![text.to_owned()], steering);
        line
    }

    pub(super) fn stage_prompt(&mut self, id: u64, texts: Vec<String>, steering: bool) {
        self.pending_prompt = Some(PendingPrompt {
            id,
            texts,
            steering,
        });
    }

    pub(super) fn discard_prompt(&mut self, id: u64) -> bool {
        self.pending_prompt.take_if(|p| p.id == id).is_some()
    }

    fn confirm_prompt(&mut self, now_ms: i64, events: &mut Vec<DriverEvent>) {
        let Some(pending) = self.pending_prompt.take() else {
            return;
        };
        for text in pending.texts {
            events.push(DriverEvent::Message(Box::new(super::text_message(
                "",
                Role::User,
                &text,
                "",
                now_ms,
            ))));
        }
        if !pending.steering {
            events.push(DriverEvent::Running(true));
        }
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

    /// 处理 `item/*` 通知：工具调用、正文增量与完成。
    fn handle_item(&mut self, method: &str, params: &Value, events: &mut Vec<DriverEvent>) {
        let item = params.get("item").unwrap_or(&Value::Null);
        match method {
            "item/started" => {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(item_type, "agentMessage" | "reasoning" | "userMessage" | "") {
                    return;
                }
                let call_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{ITEM_ID_PREFIX}-{}", self.calls.len() + 1));
                let (name, input) = normalize_started_tool(item);
                if name.is_empty() {
                    return;
                }
                self.calls.insert(call_id.clone(), false);
                self.status = "运行工具…".to_owned();
                events.push(DriverEvent::Message(Box::new(crate::frames::Message {
                    id: call_id.clone(),
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall(ToolCallPart {
                        call_id,
                        name,
                        input_json: input,
                        status: ToolCallStatus::Running,
                    })],
                    model: self.model.clone(),
                    ..Default::default()
                })));
                self.push_draft(events);
            }
            "item/completed" => {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                match item_type {
                    "agentMessage" => {
                        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                        let question = inline_questions::async_questions(item);
                        if text.trim().is_empty() && question.is_none() {
                            return;
                        }
                        self.text.clear();
                        self.status.clear();
                        events.push(DriverEvent::Draft(Box::new(StreamingDraft {
                            active: false,
                            ..self.current_draft()
                        })));
                        let mut message = text_message("", Role::Assistant, text, &self.model, 0);
                        if text.trim().is_empty() {
                            message.parts.clear();
                        }
                        if let Some((id, input)) = question {
                            if self.calls.contains_key(&id) {
                                return;
                            }
                            self.calls.insert(id.clone(), true);
                            message.parts.push(inline_questions::call(&id, &input));
                            events.push(DriverEvent::Message(Box::new(message)));
                            events.push(DriverEvent::Request(Box::new(RuntimeRequest {
                                request_id: id,
                                title: "等待你的回答".into(),
                                ..super::response::describe(&input, true, false)
                            })));
                        } else {
                            events.push(DriverEvent::Message(Box::new(message)));
                        }
                    }
                    "reasoning" => {
                        self.thinking.clear();
                        self.push_draft(events);
                    }
                    _ => {
                        let call_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let output = item
                            .get("aggregatedOutput")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("output").and_then(Value::as_str))
                            .unwrap_or("");
                        let is_error = item
                            .get("status")
                            .and_then(Value::as_str)
                            .map(|status| {
                                matches!(status, "failed" | "declined" | "cancelled" | "canceled")
                            })
                            .unwrap_or(false)
                            || item["exitCode"].as_i64().is_some_and(|code| code != 0)
                            || item.get("error").is_some_and(|error| !error.is_null());
                        if call_id.is_empty()
                            || self.calls.get(&call_id) == Some(&true)
                            || (output.is_empty()
                                && !is_error
                                && !self.calls.contains_key(&call_id))
                        {
                            return;
                        }
                        self.calls.insert(call_id.clone(), true);
                        events.push(DriverEvent::Message(Box::new(crate::frames::Message {
                            id: format!("{call_id}-result"),
                            role: Role::Tool,
                            parts: vec![Part::ToolResult(ToolResultPart {
                                call_id,
                                output: output.to_owned(),
                                is_error,
                                truncated: false,
                            })],
                            model: self.model.clone(),
                            ..Default::default()
                        })));
                    }
                }
            }
            _ => {}
        }
    }

    /// 处理服务端发起的请求（审批、提问），翻译成运行时请求事件。
    fn handle_server_request(&mut self, value: &Value, events: &mut Vec<DriverEvent>) {
        let Some(method) = value.get("method").and_then(Value::as_str) else {
            return;
        };
        let rpc_id = value.get("id").cloned().unwrap_or(Value::Null);
        let request_id = self.next_request_id(&rpc_id);
        let params = value.get("params").unwrap_or(&Value::Null);
        let title = match method {
            "item/commandExecution/requestApproval" => "是否执行该命令？",
            "item/fileChange/requestApproval" => "是否写入文件？",
            "item/permissions/requestApproval" => "是否授予权限？",
            "item/tool/requestUserInput" => "需要你的回答",
            _ => "需要你的确认",
        };
        if method == "item/tool/requestUserInput" {
            events.push(DriverEvent::Message(Box::new(crate::frames::Message {
                id: request_id.clone(),
                role: Role::Assistant,
                parts: vec![inline_questions::call(&request_id, params)],
                model: self.model.clone(),
                ..Default::default()
            })));
        }
        self.server_requests.insert(
            request_id.clone(),
            ServerRequest {
                rpc_id,
                method: method.to_owned(),
                request_id: request_id.clone(),
            },
        );
        events.push(DriverEvent::Request(Box::new(RuntimeRequest {
            request_id,
            title: title.to_owned(),
            detail: params.to_string(),
            resolved: false,
            ..super::response::describe(params, method == "item/tool/requestUserInput", false)
        })));
        self.status = title.to_owned();
        self.push_draft(events);
    }
}

/// Codex app-server 会话编排：用 JSON-RPC 请求把握手与轮次串起来。
///
/// 与基线的 `startCodexRPC` 对应：`initialize` → `initialized` →
/// `thread/start`（新会话）或 `thread/resume`（恢复）。恢复失败时**不新建会话**，
/// 直接关闭并返回错误。
pub struct CodexSession {
    catalog_attempt: std::sync::Mutex<Option<std::time::Instant>>,
    agent: std::sync::Arc<crate::runtime::AgentSession>,
    timeout: std::time::Duration,
}

impl CodexSession {
    /// 启动并完成握手。
    ///
    /// # Errors
    /// 握手请求失败、恢复的会话不存在（响应缺 thread id）、或进程提前退出时返回错误。
    pub fn start(
        spec: crate::runtime::LaunchSpec,
        child: Box<dyn crate::runtime::ChildProcess>,
        stdout: Box<dyn std::io::BufRead + Send>,
        mode: RuntimeMode,
        timeout: std::time::Duration,
    ) -> Result<std::sync::Arc<Self>, crate::runtime::RuntimeError> {
        let resume = spec.resume_conversation.clone();
        let cwd = spec.cwd.clone();
        let driver = CodexDriver::new(mode);
        let agent = crate::runtime::AgentSession::start(spec, Box::new(driver), child, stdout);

        let initialize_id = agent.next_request_id();
        if let Err(err) = agent.rpc_request(
            &CodexDriver::initialize_line(initialize_id),
            initialize_id,
            timeout,
        ) {
            agent.close("codex initialize failed");
            return Err(err);
        }
        let _ = agent.write_raw(&CodexDriver::initialized_line());

        let thread_id = agent.next_request_id();
        let line = if resume.is_empty() {
            CodexDriver::thread_start_line(thread_id, &cwd)
        } else {
            CodexDriver::thread_resume_line(thread_id, &resume)
        };
        let response = match agent.rpc_request(&line, thread_id, timeout) {
            Ok(response) => response,
            Err(err) => {
                agent.close("codex thread request failed");
                return Err(err);
            }
        };
        if response.get("error").is_some() {
            agent.close("codex thread request rejected");
            return Err(crate::runtime::RuntimeError::Unsupported(format!(
                "codex thread: {}",
                response["error"]
            )));
        }
        let applied = agent.with_driver(|driver| {
            let driver = driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>());
            match driver {
                Some(driver) => driver.apply_thread_response(&response),
                None => None,
            }
        });
        let Some(bound) =
            applied.filter(|id| !id.trim().is_empty() && (resume.is_empty() || *id == resume))
        else {
            agent.close("codex thread response missing id");
            return Err(crate::runtime::RuntimeError::Unsupported(
                "codex thread response missing thread id".to_owned(),
            ));
        };
        agent.session().set_conversation_id(&bound, 0);
        if let Some(model) = response["result"]["model"].as_str() {
            agent.session().update_activity(false, model, 0);
        }
        if let Some(level) = response["result"]["reasoningEffort"].as_str() {
            agent
                .session()
                .configure("", level, RuntimeMode::Unspecified, 0);
        }
        Ok(std::sync::Arc::new(Self {
            agent,
            timeout,
            catalog_attempt: std::sync::Mutex::new(None),
        }))
    }

    /// 受管的会话状态机。
    pub fn agent(&self) -> std::sync::Arc<crate::runtime::AgentSession> {
        std::sync::Arc::clone(&self.agent)
    }

    /// 当前 thread id。
    pub fn thread_id(&self) -> String {
        self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>())
                .map(|driver| driver.thread_id().to_owned())
                .unwrap_or_default()
        })
    }

    /// 发送一轮用户输入（`turn/start`）。
    ///
    /// # Errors
    /// 会话已关闭、请求失败或超时时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.submit(text, || self.send_now(text))
    }

    fn send_now(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.stop_batch();
        let id = self.agent.next_request_id();
        let line = self
            .agent
            .with_driver(|driver| {
                driver
                    .as_any_mut()?
                    .downcast_mut::<CodexDriver>()
                    .map(|d| d.submit_line(id, text))
            })
            .ok_or_else(|| {
                crate::runtime::RuntimeError::Unsupported("codex driver unavailable".into())
            })?;
        let response = self
            .agent
            .rpc_request(&line, id, self.timeout)
            .inspect_err(|_| {
                self.agent.with_driver(|driver| {
                    if let Some(d) = driver
                        .as_any_mut()
                        .and_then(|d| d.downcast_mut::<CodexDriver>())
                    {
                        d.discard_prompt(id);
                    }
                });
            })?;
        if !response["error"].is_null() || response.get("result").is_none() {
            self.agent.with_driver(|driver| {
                if let Some(d) = driver
                    .as_any_mut()
                    .and_then(|d| d.downcast_mut::<CodexDriver>())
                {
                    d.discard_prompt(id);
                }
            });
            return Err(crate::runtime::RuntimeError::Unsupported(format!(
                "codex turn/start: {}",
                response["error"]
            )));
        }
        Ok(())
    }

    /// 中断当前轮次。
    ///
    /// # Errors
    /// 没有进行中的轮次或写入失败时返回错误。
    pub fn interrupt(&self) -> Result<(), crate::runtime::RuntimeError> {
        let id = self.agent.next_request_id();
        let line = self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>())
                .and_then(|driver| driver.interrupt_line(id))
        });
        let Some(line) = line else {
            return Err(crate::runtime::RuntimeError::Unsupported(
                "interrupt: 没有进行中的轮次".to_owned(),
            ));
        };
        self.agent.rpc_request(&line, id, self.timeout)?;
        Ok(())
    }

    /// 回复服务端请求（审批/提问）。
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
}

/// 把 `item/started` 的条目归一到工具名与参数 JSON。
fn normalize_started_tool(item: &Value) -> (String, String) {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    let input = |value: Value| value.to_string();
    match item_type {
        "commandExecution" => (
            "shell".to_owned(),
            input(json!({
                "command": item.get("command").cloned().unwrap_or(Value::Null),
                "cwd": item.get("cwd").cloned().unwrap_or(Value::Null),
            })),
        ),
        "fileChange" => (
            "apply_patch".to_owned(),
            input(item.get("changes").cloned().unwrap_or(Value::Null)),
        ),
        "mcpToolCall" => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
            let name = if server.is_empty() {
                tool.to_owned()
            } else {
                format!("{server}/{tool}")
            };
            (
                name,
                input(item.get("arguments").cloned().unwrap_or(Value::Null)),
            )
        }
        "webSearch" => (
            "web_search".to_owned(),
            input(json!({"query": item.get("query").cloned().unwrap_or(Value::Null)})),
        ),
        "plan" => ("plan".to_owned(), "{}".to_owned()),
        other => (other.to_owned(), "{}".to_owned()),
    }
}

impl Driver for CodexDriver {
    fn encode_response(
        &self,
        pending: &RuntimeRequest,
        reply: &crate::frames::RespondRuntimeRequestResponse,
    ) -> Option<String> {
        use crate::frames::RespondRuntimeRequestResponse as Reply;

        let req = self.server_requests.get(&pending.request_id)?;
        let decision = match reply {
            Reply::Approval(a) if a.feedback.is_empty() => a.decision.as_str(),
            Reply::Cancel(_) => "cancel",
            Reply::Answers(_) => "",
            _ => return None,
        };
        let result = match req.method.as_str() {
            "item/tool/requestUserInput" => super::response::codex_answers(reply),
            "item/permissions/requestApproval" => {
                let params: Value = serde_json::from_str(&pending.detail).ok()?;
                let permissions = if decision == "accept" {
                    params.get("permissions")?.clone()
                } else {
                    json!({})
                };
                json!({"permissions":permissions,"scope":"turn"})
            }
            "item/fileChange/requestApproval" | "item/commandExecution/requestApproval" => {
                json!({"decision":decision})
            }
            _ => return None,
        };
        Some(json!({"jsonrpc":"2.0","id":req.rpc_id,"result":result}).to_string())
    }
    fn finish_response(&mut self, id: &str) {
        self.forget_request(id);
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn on_response(&mut self, value: &Value, now_ms: i64) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        if self
            .pending_prompt
            .as_ref()
            .is_some_and(|pending| Some(pending.id) == value["id"].as_u64())
            && value.get("result").is_some()
            && value["error"].is_null()
        {
            if let Some(turn) = value["result"]["turn"]["id"].as_str() {
                self.turn_id = turn.to_owned();
            }
            self.confirm_prompt(now_ms, &mut events);
        }
        events
    }

    fn response_id(&self, value: &Value) -> Option<String> {
        if value.get("method").is_some() {
            return None;
        }
        if value.get("result").is_none() && value.get("error").is_none() {
            return None;
        }
        value
            .get("id")
            .and_then(Value::as_u64)
            .map(|id| id.to_string())
    }

    fn handshake(&mut self) -> Option<String> {
        // 真正的握手需要等响应，由调用方用 rpc_request 完成；这里不发任何帧。
        None
    }

    fn take_deferred(&mut self) -> bool {
        std::mem::take(&mut self.pacer.deferred)
    }

    fn draft_snapshot(&mut self) -> Option<crate::frames::StreamingDraft> {
        Some(self.current_draft())
    }

    fn on_json(&mut self, value: Value, now_ms: i64) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        if let Some(method) = value.get("method").and_then(Value::as_str) {
            // 服务端请求（带 id）与通知（无 id）要分开处理。
            if value.get("id").is_some() {
                self.handle_server_request(&value, &mut events);
                return events;
            }
            let params = value.get("params").unwrap_or(&Value::Null);
            if self.compacting
                && params["threadId"]
                    .as_str()
                    .is_some_and(|id| id != self.thread_id)
            {
                return events;
            }
            match method {
                "thread/tokenUsage/updated" => {
                    if let Some(thread) = params["threadId"].as_str()
                        && !self.thread_id.is_empty()
                        && thread != self.thread_id
                    {
                        return events;
                    }
                    let usage = &params["tokenUsage"];
                    let last = &usage["last"];
                    if let Some(used) = last["totalTokens"].as_u64().or_else(|| {
                        last["inputTokens"].as_u64().map(|input| {
                            input.saturating_add(last["outputTokens"].as_u64().unwrap_or_default())
                        })
                    }) {
                        let window = usage["modelContextWindow"].as_u64().unwrap_or_default();
                        events.push(DriverEvent::Context(Box::new(
                            crate::frames::ContextUsage {
                                input_tokens: last["inputTokens"].as_u64().unwrap_or_default(),
                                output_tokens: last["outputTokens"].as_u64().unwrap_or_default(),
                                cache_read_tokens: last["cachedInputTokens"]
                                    .as_u64()
                                    .unwrap_or_default(),
                                ..super::usage::context(used, window)
                            },
                        )));
                    }
                }
                "turn/started" => {
                    if params["threadId"]
                        .as_str()
                        .is_some_and(|id| !self.thread_id.is_empty() && id != self.thread_id)
                    {
                        return events;
                    }
                    if self
                        .pending_prompt
                        .as_ref()
                        .is_some_and(|pending| !pending.steering)
                    {
                        self.confirm_prompt(now_ms, &mut events);
                    }
                    if self.compacting && !self.turn_id.is_empty() {
                        return events;
                    }
                    if let Some(turn_id) = params
                        .get("turn")
                        .and_then(|turn| turn.get("id"))
                        .and_then(Value::as_str)
                        && !turn_id.is_empty()
                    {
                        self.turn_id = turn_id.to_owned();
                    }
                    if self.compacting {
                        return events;
                    }
                    self.thinking.clear();
                    self.text.clear();
                    self.status = "思考中…".to_owned();
                    events.push(DriverEvent::Config(Box::new(
                        crate::frames::SessionConfig {
                            is_running: true,
                            ..Default::default()
                        },
                    )));
                    self.push_draft(&mut events);
                }
                "turn/completed" | "turn/failed" => {
                    if self.compacting {
                        if self.turn_id.is_empty()
                            || params["turn"]["id"].as_str() != Some(self.turn_id.as_str())
                        {
                            return events;
                        }
                        self.turn_id.clear();
                        self.compacting = false;
                        return vec![DriverEvent::CompactFinished(
                            method == "turn/completed" && params["turn"]["status"] == "completed",
                        )];
                    }
                    let failed = method == "turn/failed";
                    self.calls.clear();
                    self.turn_id.clear();
                    self.status.clear();
                    events.push(DriverEvent::Draft(Box::new(StreamingDraft {
                        active: false,
                        ..self.current_draft()
                    })));
                    if failed {
                        let reason = params
                            .get("error")
                            .map(|error| error.to_string())
                            .unwrap_or_else(|| "轮次失败".to_owned());
                        events.push(DriverEvent::Error(reason));
                    } else {
                        events.push(DriverEvent::Config(Box::new(
                            crate::frames::SessionConfig {
                                is_running: false,
                                ..Default::default()
                            },
                        )));
                    }
                }
                "item/agentMessage/delta" => {
                    if let Some(delta) = params.get("delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        let first = self.text.is_empty() || self.status != "正在生成回复…";
                        self.text.push_str(delta);
                        if !self.pacer.ready(false, first, now_ms) {
                            return Vec::new();
                        }
                        "正在生成回复…".clone_into(&mut self.status);
                        self.push_draft(&mut events);
                    }
                }
                "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                    if let Some(delta) = params.get("delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        let first = self.thinking.is_empty() || self.status != "思考中…";
                        self.thinking.push_str(delta);
                        if !self.pacer.ready(true, first, now_ms) {
                            return Vec::new();
                        }
                        "思考中…".clone_into(&mut self.status);
                        self.push_draft(&mut events);
                    }
                }
                "item/reasoning/summaryPartAdded" => {
                    if !self.thinking.is_empty() {
                        self.thinking.push_str("\n\n");
                    }
                }
                "item/started" | "item/completed" => {
                    if params["item"]["type"] == "userMessage"
                        && params["threadId"]
                            .as_str()
                            .is_none_or(|id| id == self.thread_id)
                        && self.pending_prompt.as_ref().is_some_and(|pending| {
                            params["item"]["content"][0]["text"]
                                .as_str()
                                .is_some_and(|value| {
                                    pending.texts.first().is_some_and(|text| text == value)
                                })
                        })
                    {
                        self.confirm_prompt(now_ms, &mut events);
                    }
                    self.handle_item(method, params, &mut events);
                }
                "serverRequest/resolved" => {
                    let rpc_id = params.get("requestId").cloned().unwrap_or(Value::Null);
                    let resolved = self
                        .server_requests
                        .iter()
                        .find(|(_, request)| request.rpc_id == rpc_id)
                        .map(|(id, _)| id.clone());
                    if let Some(request_id) = resolved {
                        self.server_requests.remove(&request_id);
                        events.push(DriverEvent::Request(Box::new(RuntimeRequest {
                            request_id,
                            resolved: true,
                            ..Default::default()
                        })));
                    }
                }
                "account/rateLimits/updated" => {
                    self.rate_limits = Some(params.clone());
                    if let Some(quota) = super::usage::codex_quota(&params["rateLimits"], now_ms) {
                        events.push(DriverEvent::Quota(Box::new(quota)));
                    }
                }
                "thread/model/updated" => {
                    if let Some(model) = params.get("model").and_then(Value::as_str) {
                        self.model = model.to_owned();
                    }
                }
                _ => {}
            }
            return events;
        }
        events
    }

    fn encode_prompt(&mut self, _text: &str) -> Option<String> {
        // turn/start 是请求：必须由 CodexSession 分配 id 并用 rpc_request 等待响应。
        None
    }

    fn encode_interrupt(&mut self) -> Option<String> {
        self.interrupt_line(0)
    }
}

/// 在已有 app-server 进程内读取当前线程所属账户。不使用主动令牌刷新。
/// 只允许后台限频任务调用，不能放到处理 stdout 的线程中。
pub fn read_account_quota(
    agent: &super::AgentSession,
    now: i64,
) -> Option<crate::frames::QuotaInfo> {
    use std::time::{Duration, Instant};
    let started = Instant::now();
    let read = |method: &str, params: Value| -> Option<Value> {
        let timeout = Duration::from_secs(5).checked_sub(started.elapsed())?;
        let id = agent.next_request_id();
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
        agent.rpc_request(&line, id, timeout).ok()
    };
    let session = agent.session();
    let limits = read(
        "account/rateLimits/read",
        json!({
            "threadId": session.conversation_id(), "excludeResetCreditDetails": true
        }),
    )?;
    let mut quota =
        super::usage::codex_quota(&limits["result"]["rateLimits"], now).unwrap_or_else(|| {
            crate::frames::QuotaInfo {
                updated_unix_ms: now,
                ..Default::default()
            }
        });
    if quota.plan.is_empty()
        && let Some(account) = read("account/read", json!({"refreshToken":false}))
        && let Some(plan) = account["result"]["account"]["planType"].as_str()
    {
        quota.plan = plan.trim().to_owned();
    }
    if quota.windows.is_empty() && quota.summary.is_empty() {
        if quota.plan.is_empty() {
            return None;
        }
        if let Some(current) = session.config().quota
            && current.plan == quota.plan
        {
            return None;
        }
    }
    Some(quota)
}

#[cfg(test)]
mod accepted_prompts {
    use super::*;
    #[test]
    fn acknowledgements_and_echo_commit_once_in_reader_order() {
        for first_ack in [false, true] {
            let mut d = CodexDriver::default();
            d.set_thread_id("thread");
            d.submit_line(11, "same");
            let ack = json!({"id":11,"result":{"turn":{"id":"t"}}});
            let mut events = d.on_response(&json!({"id":12,"result":{}}), 1);
            if first_ack {
                events.extend(d.on_response(&ack, 2));
            }
            events.extend(d.on_json(
                json!({"method":"turn/started","params":{"threadId":"thread","turn":{"id":"t"}}}),
                3,
            ));
            events.extend(d.on_json(json!({"method":"item/started","params":{"item":{"type":"userMessage","content":[{"text":"same"}]}}}),4));
            events.extend(d.on_response(&ack, 5));
            assert!(matches!(events.first(),Some(DriverEvent::Message(m)) if m.role==Role::User));
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, DriverEvent::Message(_)))
                    .count(),
                1
            );
            assert!(d.submit_line(13, "same").contains("turn/steer"));
            assert_eq!(
                d.on_response(&json!({"id":13,"result":{"turnId":"t"}}), 6)
                    .len(),
                1
            );
            d.submit_line(14, "reject");
            assert!(d.on_response(&json!({"id":14,"error":{}}), 7).is_empty());
            assert!(d.discard_prompt(14));
        }
    }
}
