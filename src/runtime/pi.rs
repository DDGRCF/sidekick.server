//! Pi/OMP RPC 驱动（对照 `internal/runtime/pi_rpc.go` 的事件翻译部分）。
//!
//! 行协议：`pi --mode rpc --extension <ts>`（或 `omp --mode rpc`）的 stdout
//! 是 JSON 事件流；用户提示写成 `{"type":"prompt","message":...,"streamingBehavior":"steer"}`，
//! 中断写 `{"type":"abort"}`，UI 答复写 `{"type":"extension_ui_response",...}`。
//!
//! 与基线的差异：RPC 发现（models/state/stats）尚未接入，模型与思考级别以
//! 配置值为准；`/compact` 与旁白命令走普通提示文本。

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::frames::{
    Message, Part, RespondRuntimeRequestResponse, Role, RuntimeRequest, RuntimeRequestKind,
    RuntimeRequestOption, StreamingDraft, TextPart, ThinkingPart, ToolCallPart, ToolCallStatus,
    ToolResultPart,
};
use crate::runtime::DriverEvent;
use crate::runtime::driver::Driver;

/// Pi/OMP RPC 行协议驱动。
#[derive(Debug, Default)]
pub struct PiDriver {
    text: String,
    thinking: String,
    status: String,
    model: String,
    /// UI 请求 id → (method, tool, multi-select)。
    ui: HashMap<String, (String, String, bool)>,
}

impl PiDriver {
    /// 新建空驱动。
    pub fn new() -> Self {
        Self::default()
    }

    fn draft(&self, active: bool) -> Box<StreamingDraft> {
        Box::new(StreamingDraft {
            active,
            text: self.text.clone(),
            thinking: self.thinking.trim().to_owned(),
            status: self.status.clone(),
            model: self.model.clone(),
            ..Default::default()
        })
    }

    fn on_update(&mut self, line: &Value) -> Vec<DriverEvent> {
        let event = line.get("message").unwrap_or(line);
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
        match kind {
            "thinking_start" => {
                if self.status.is_empty() {
                    self.status = "思考中…".to_owned();
                }
            }
            "thinking_delta" => {
                self.thinking.push_str(delta);
                self.status = "思考中…".to_owned();
            }
            "text_start" => {
                self.status = "正在生成回复…".to_owned();
            }
            "text_delta" => {
                self.text.push_str(delta);
                self.status = "正在生成回复…".to_owned();
            }
            "toolcall_start" => {
                if let Some(name) = event.get("toolName").and_then(Value::as_str) {
                    self.status = format!("准备调用 {name}…");
                }
            }
            "toolcall_end" => {
                if let Some(name) = event.pointer("/toolCall/name").and_then(Value::as_str) {
                    self.status = format!("准备调用 {name}…");
                }
            }
            _ => return Vec::new(),
        }
        vec![DriverEvent::Draft(self.draft(true))]
    }

    fn on_end(&mut self, line: &Value) -> Vec<DriverEvent> {
        let Some(message) = line.get("message") else {
            return Vec::new();
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return Vec::new();
        }
        if let Some(model) = message
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
        {
            self.model = model.to_owned();
        }
        if let Some(error) = message
            .get("errorMessage")
            .and_then(Value::as_str)
            .filter(|error| !error.trim().is_empty())
        {
            return vec![
                DriverEvent::Draft(self.draft(false)),
                DriverEvent::Error(format!("[Pi 错误] {}", error.trim())),
            ];
        }
        let parts = parse_parts(message.get("content"));
        if parts.is_empty() {
            return vec![DriverEvent::Draft(self.draft(false))];
        }
        let id = message.get("id").and_then(Value::as_str).unwrap_or("");
        vec![
            DriverEvent::Draft(self.draft(false)),
            DriverEvent::Message(Box::new(Message {
                id: id.to_owned(),
                role: Role::Assistant,
                parts,
                model: self.model.clone(),
                ..Default::default()
            })),
        ]
    }

    fn on_ui(&mut self, line: &Value) -> Vec<DriverEvent> {
        let Some(request_id) = line
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Vec::new();
        };
        let method = line
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let tool = line
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let multi = line
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.ui
            .insert(request_id.to_owned(), (method.clone(), tool.clone(), multi));
        // confirm 视为审批，其余视为用户输入；选项按 order 给出 accept/reject。
        let (kind, title, options) = if method == "confirm" {
            (
                RuntimeRequestKind::Approval,
                if tool.is_empty() {
                    "等待审批".to_owned()
                } else {
                    format!("申请执行 {tool}")
                },
                vec![
                    RuntimeRequestOption {
                        id: "accept".to_owned(),
                        label: "允许".to_owned(),
                        ..Default::default()
                    },
                    RuntimeRequestOption {
                        id: "reject".to_owned(),
                        label: "拒绝".to_owned(),
                        ..Default::default()
                    },
                ],
            )
        } else {
            (
                RuntimeRequestKind::UserInput,
                line.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("等待你的选择")
                    .to_owned(),
                line.get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                Some(RuntimeRequestOption {
                                    id: item.get("id")?.as_str()?.to_owned(),
                                    label: item
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned(),
                                    ..Default::default()
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            )
        };
        vec![DriverEvent::Request(Box::new(RuntimeRequest {
            request_id: request_id.to_owned(),
            kind,
            title,
            approval_options: options,
            tool_name: tool,
            ..Default::default()
        }))]
    }
}

impl Driver for PiDriver {
    fn response_key(&mut self, line: &str) -> Option<String> {
        let value: Value = serde_json::from_str(line).ok()?;
        if value.get("type").and_then(Value::as_str) != Some("response") {
            return None;
        }
        match value.get("id")? {
            Value::String(id) if !id.is_empty() => Some(id.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        }
    }

    fn on_line(&mut self, line: &str) -> Vec<DriverEvent> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "agent_start" => {
                self.text.clear();
                self.thinking.clear();
                self.status = "思考中…".to_owned();
                vec![
                    DriverEvent::Running(true),
                    DriverEvent::Draft(self.draft(true)),
                ]
            }
            "message_start" => {
                if let Some(model) = value
                    .pointer("/message/model")
                    .and_then(Value::as_str)
                    .filter(|model| !model.is_empty())
                {
                    self.model = model.to_owned();
                }
                Vec::new()
            }
            "message_update" => self.on_update(&value),
            "message_end" => self.on_end(&value),
            "agent_end" => {
                self.status.clear();
                vec![
                    DriverEvent::Draft(self.draft(false)),
                    DriverEvent::Running(false),
                ]
            }
            "available_commands_update" => {
                let specs = value
                    .get("commands")
                    .map(crate::runtime::commands::CommandSpec::parse_list)
                    .unwrap_or_default();
                vec![DriverEvent::Commands(
                    crate::runtime::commands::to_slash_commands(&specs),
                )]
            }
            "extension_ui_request" => self.on_ui(&value),
            "response" => {
                let success = value
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let has_id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty());
                if success || has_id {
                    return Vec::new();
                }
                let error = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                vec![DriverEvent::Error(format!("[Pi 错误] {error}"))]
            }
            _ => Vec::new(),
        }
    }

    fn encode_prompt(&mut self, text: &str) -> Option<String> {
        Some(
            json!({
                "type": "prompt",
                "message": text,
                "streamingBehavior": "steer",
            })
            .to_string(),
        )
    }

    fn encode_interrupt(&mut self) -> Option<String> {
        Some(json!({ "type": "abort" }).to_string())
    }

    fn encode_response(
        &self,
        pending: &RuntimeRequest,
        reply: &RespondRuntimeRequestResponse,
    ) -> Option<String> {
        use RespondRuntimeRequestResponse as Reply;
        let multi = self
            .ui
            .get(&pending.request_id)
            .is_some_and(|(_, _, multi)| *multi);
        match reply {
            Reply::Approval(approval) => {
                let decision = approval.decision.to_lowercase();
                let confirmed = matches!(
                    decision.as_str(),
                    "accept" | "acceptforsession" | "allow" | "yes"
                );
                Some(
                    json!({
                        "type": "extension_ui_response",
                        "id": pending.request_id,
                        "confirmed": confirmed,
                    })
                    .to_string(),
                )
            }
            Reply::Cancel(_) => Some(
                json!({
                    "type": "extension_ui_response",
                    "id": pending.request_id,
                    "cancelled": true,
                })
                .to_string(),
            ),
            Reply::Answers(answers) => {
                let mut value = String::new();
                if let Some(answer) = answers.items.first() {
                    if !answer.selected_values.is_empty() {
                        value = answer.selected_values.join(", ");
                    }
                    if !answer.custom_text.trim().is_empty() {
                        if value.is_empty() {
                            value = format!("; {}", answer.custom_text.trim());
                        } else {
                            value = format!("{value}; {}", answer.custom_text.trim());
                        }
                    }
                }
                let _ = multi;
                Some(
                    json!({
                        "type": "extension_ui_response",
                        "id": pending.request_id,
                        "value": value,
                    })
                    .to_string(),
                )
            }
        }
    }

    fn finish_response(&mut self, id: &str) {
        self.ui.remove(id);
    }
}

/// 发起一次 RPC 请求并返回 `data`（失败/拒绝返回 None）。
fn call_rpc(
    agent: &crate::runtime::AgentSession,
    command: &str,
    timeout: std::time::Duration,
) -> Option<Value> {
    if timeout.is_zero() {
        return None;
    }
    let id = agent.next_request_id();
    let line = json!({ "type": command, "id": id }).to_string();
    let response = agent.rpc_request(&line, id, timeout).ok()?;
    if response.get("success").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    Some(response.get("data").cloned().unwrap_or(Value::Null))
}

/// 模型 slug：`provider/id`（provider 为空时只留 id）。
fn model_slug(provider: &str, id: &str) -> String {
    if provider.trim().is_empty() {
        id.to_owned()
    } else {
        format!("{}/{}", provider.trim(), id)
    }
}

/// 查询思考级别、可用模型与当前状态，并写回会话配置。
fn refresh_discovery(session: &PiSession, timeout: std::time::Duration) {
    let agent = &session.agent;
    let deadline = std::time::Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    let mut levels: Vec<String> = Vec::new();
    let mut models: Vec<crate::frames::ModelOption> = Vec::new();
    let mut current_model = String::new();
    let mut current_thinking = String::new();
    let mut conversation = String::new();

    if let Some(data) = call_rpc(agent, "get_available_thinking_levels", remaining())
        && let Some(items) = data.get("levels").and_then(Value::as_array)
    {
        levels = items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    if let Some(items) = call_rpc(agent, "get_available_models", remaining())
        .as_ref()
        .and_then(|data| data.get("models"))
        .and_then(Value::as_array)
    {
        for item in items {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let provider = item.get("provider").and_then(Value::as_str).unwrap_or("");
            let thinking_levels = item
                .pointer("/thinking/efforts")
                .and_then(Value::as_array)
                .map(|efforts| {
                    efforts
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            models.push(crate::frames::ModelOption {
                id: id.to_owned(),
                provider: provider.to_owned(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_owned(),
                reasoning: item
                    .get("reasoning")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                thinking_levels,
                current: false,
            });
        }
    }
    if let Some(data) = call_rpc(agent, "get_state", remaining()) {
        conversation = data
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        current_thinking = data
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if let Some(model) = data.get("model") {
            let id = model.get("id").and_then(Value::as_str).unwrap_or("");
            let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
            current_model = model_slug(provider, id);
        }
    }

    if !conversation.is_empty() {
        agent.session().set_conversation_id(&conversation, 0);
    }
    let mut config = agent.session().config();
    if !models.is_empty() {
        if config.model.is_empty()
            && let Some(first) = models.first()
        {
            config.model = model_slug(&first.provider, &first.id);
        }
        config.available_models = models;
    }
    if !levels.is_empty() {
        config.available_thinking_levels = levels;
    }
    if !current_model.is_empty() {
        config.model = current_model;
    }
    if !current_thinking.is_empty() {
        config.thinking_level = current_thinking;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as i64)
        .unwrap_or(0);
    agent.session().update_config(config, now_ms);
}

/// 解析 Pi 消息的 content blocks（字符串或 `[{type,text,thinking,id,name,arguments}]`）。
fn parse_parts(content: Option<&Value>) -> Vec<Part> {
    let Some(content) = content else {
        return Vec::new();
    };
    if let Some(text) = content.as_str() {
        return if text.trim().is_empty() {
            Vec::new()
        } else {
            vec![Part::Text(TextPart {
                text: text.to_owned(),
            })]
        };
    }
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "thinking" => {
                let text = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    parts.push(Part::Thinking(ThinkingPart {
                        text: text.to_owned(),
                    }));
                }
            }
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    parts.push(Part::Text(TextPart {
                        text: text.to_owned(),
                    }));
                }
            }
            "toolCall" => {
                let arguments = block
                    .get("arguments")
                    .map(|value| match value {
                        Value::String(text) => text.trim().to_owned(),
                        other => other.to_string(),
                    })
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "{}".to_owned());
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
                    input_json: arguments,
                    status: ToolCallStatus::Completed,
                }));
            }
            "toolResult" => {
                let call_id = block
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let output = block
                    .get("content")
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                let is_error = block
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                parts.push(Part::ToolResult(ToolResultPart {
                    call_id,
                    output,
                    is_error,
                    truncated: false,
                }));
            }
            _ => {}
        }
    }
    parts
}

/// Pi/OMP 会话编排（进程与读线程由 [`crate::runtime::AgentSession`] 持有）。
pub struct PiSession {
    agent: std::sync::Arc<crate::runtime::AgentSession>,
}

impl PiSession {
    /// 启动会话（命令行与子进程由调用方准备）。
    pub fn start(
        spec: crate::runtime::LaunchSpec,
        child: Box<dyn crate::runtime::ChildProcess>,
        stdout: Box<dyn std::io::BufRead + Send>,
        timeout: std::time::Duration,
    ) -> std::sync::Arc<Self> {
        let agent =
            crate::runtime::AgentSession::start(spec, Box::new(PiDriver::new()), child, stdout);
        let session = std::sync::Arc::new(Self { agent });
        refresh_discovery(&session, timeout);
        session
    }

    /// 受管的会话状态机。
    pub fn agent(&self) -> std::sync::Arc<crate::runtime::AgentSession> {
        std::sync::Arc::clone(&self.agent)
    }

    /// 发送提示（写一行 `prompt`）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.send_prompt(text)
    }

    /// 中断当前轮次（写 `abort`）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn interrupt(&self) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.interrupt()
    }

    /// 关闭会话与子进程。
    pub fn close(&self, reason: &str) {
        self.agent.close(reason);
    }
}
