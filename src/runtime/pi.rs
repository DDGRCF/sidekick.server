//! Pi/OMP RPC 驱动（对照 `internal/runtime/pi_rpc.go` 的事件翻译部分）。
//!
//! 行协议：`pi --mode rpc --extension <ts>`（或 `omp --mode rpc`）的 stdout
//! 是 JSON 事件流；用户提示写成 `{"type":"prompt","message":...,"streamingBehavior":"steer"}`，
//! 中断写 `{"type":"abort"}`，UI 答复写 `{"type":"extension_ui_response",...}`。
//!
//! 模型与思考级别由 Pi RPC 发现和确认。手动压缩走原生 compact 请求。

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
    pacer: super::driver::DraftPacer,
    model: String,
    context_window: u64,
    reported_model: String,
    batch_echo: Vec<String>,
}

impl PiDriver {
    /// 新建空驱动。
    pub fn new() -> Self {
        Self::default()
    }

    fn draft(&mut self, active: bool) -> Box<StreamingDraft> {
        let thinking = self.thinking.trim().to_owned();
        let rendered = crate::pi_text::render(&self.text, active);
        if !active {
            self.thinking = String::new();
            if rendered.is_some() {
                self.text = String::new();
            }
        }
        Box::new(StreamingDraft {
            active,
            text: rendered.unwrap_or_else(|| {
                if active {
                    self.text.clone()
                } else {
                    std::mem::take(&mut self.text)
                }
            }),
            thinking,
            status: self.status.clone(),
            model: self.model.clone(),
            ..Default::default()
        })
    }

    fn on_update(&mut self, line: &Value, now_ms: i64) -> Vec<DriverEvent> {
        let event = line
            .get("assistantMessageEvent")
            .or_else(|| line.get("message"))
            .unwrap_or(line);
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
        match kind {
            "thinking_start" => {
                if self.status.is_empty() {
                    self.status = "思考中…".to_owned();
                }
            }
            "thinking_delta" => {
                let first = self.thinking.is_empty() || self.status != "思考中…";
                self.thinking.push_str(delta);
                if !self.pacer.ready(true, first, now_ms) {
                    return Vec::new();
                }
                "思考中…".clone_into(&mut self.status);
            }
            "text_start" => {
                self.status = "正在生成回复…".to_owned();
            }
            "text_delta" => {
                let first = self.text.is_empty() || self.status != "正在生成回复…";
                self.text.push_str(delta);
                if !self.pacer.ready(false, first, now_ms) {
                    return Vec::new();
                }
                "正在生成回复…".clone_into(&mut self.status);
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

    pub(super) fn expect_batch(&mut self, inputs: &[String]) {
        self.batch_echo = inputs.to_vec();
    }

    fn observe_model(&mut self, message: &Value) -> Option<DriverEvent> {
        if message["role"] != "assistant" {
            return None;
        }
        let id = message["model"].as_str().filter(|id| !id.is_empty())?;
        self.model = id.to_owned();
        let provider = message["provider"].as_str().unwrap_or_default();
        if provider.is_empty()
            && self
                .reported_model
                .split_once('/')
                .is_some_and(|(_, name)| name == id)
        {
            return None;
        }
        let model = model_slug(provider, id);
        if model == self.reported_model {
            return None;
        }
        if !self.reported_model.is_empty() {
            self.context_window = 0;
        }
        self.reported_model = model;
        Some(DriverEvent::model(&self.reported_model))
    }

    fn on_end(&mut self, line: &Value) -> Vec<DriverEvent> {
        let Some(message) = line.get("message") else {
            return Vec::new();
        };
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let parts = parse_parts(message.get("content"));
                // 合批只改变一次 RPC。按原始输入回显，保证逐条消除 App 的乐观气泡。
                let batch = std::mem::take(&mut self.batch_echo);
                if !batch.is_empty()
                    && matches!(parts.as_slice(),[Part::Text(part)] if part.text==batch.join("\n\n"))
                {
                    return batch
                        .into_iter()
                        .map(|text| {
                            DriverEvent::Message(Box::new(Message {
                                role: Role::User,
                                parts: vec![Part::Text(TextPart { text })],
                                ..Default::default()
                            }))
                        })
                        .collect();
                }
                if parts.is_empty() {
                    return Vec::new();
                }
                return vec![DriverEvent::Message(Box::new(Message {
                    role: Role::User,
                    id: message["id"].as_str().unwrap_or_default().to_owned(),
                    parts,
                    ..Default::default()
                }))];
            }
            Some("assistant") => {}
            _ => return Vec::new(),
        }
        let error = message["errorMessage"].as_str().unwrap_or_default().trim();
        let reason = message["stopReason"].as_str().unwrap_or_default();
        let aborted = reason == "aborted" || error.eq_ignore_ascii_case("aborted");
        let failed = aborted || reason == "error" || !error.is_empty();
        let mut parts = parse_parts(message.get("content"));
        if failed && parts.is_empty() && !self.text.trim().is_empty() {
            parts.push(Part::Text(TextPart {
                text: std::mem::take(&mut self.text),
            }));
        }
        crate::pi_text::normalize(&mut parts);
        let mut events = vec![DriverEvent::Draft(self.draft(false))];
        if !parts.is_empty() {
            events.push(DriverEvent::Message(Box::new(Message {
                id: message["id"].as_str().unwrap_or_default().to_owned(),
                role: Role::Assistant,
                parts,
                model: self.model.clone(),
                ..Default::default()
            })));
        }
        // Pi 仍可自动重试，整轮忙闲由 agent_end 决定。Error 会终止读循环。
        if failed {
            events.push(Self::turn_notice(aborted, error));
        }
        events
    }

    fn turn_notice(aborted: bool, error: &str) -> DriverEvent {
        let notice = crate::frames::SystemEventPart {
            kind: if aborted {
                "turn_aborted"
            } else {
                "turn_error"
            }
            .into(),
            title: if aborted {
                "本轮已中止"
            } else {
                "本次请求失败"
            }
            .into(),
            detail: if aborted {
                String::new()
            } else {
                error.chars().take(512).collect()
            },
            is_error: !aborted,
        };
        DriverEvent::Message(Box::new(Message {
            role: Role::System,
            parts: vec![Part::SystemEvent(notice)],
            ..Default::default()
        }))
    }

    fn on_ui(&mut self, line: &Value, now_ms: i64) -> Vec<DriverEvent> {
        let Some(request_id) = line
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Vec::new();
        };
        let method = line["method"].as_str().unwrap_or_default();
        if !matches!(method, "select" | "input" | "editor" | "confirm") {
            return Vec::new();
        }
        let tool = line["toolName"].as_str().unwrap_or_default();
        let title = line["title"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("等待你的确认");
        let message = line["message"].as_str().unwrap_or_default();
        let detail = if line["timeout"].as_i64().is_some_and(|ms| ms > 0) {
            super::response::timed_detail(&json!({"message":message}), &line["timeout"], now_ms)
        } else {
            message.to_owned()
        };
        if method == "confirm" {
            return vec![DriverEvent::Request(Box::new(RuntimeRequest {
                request_id: request_id.into(),
                kind: RuntimeRequestKind::Approval,
                title: title.into(),
                detail,
                tool_name: tool.into(),
                approval_options: [("accept", "允许"), ("reject", "拒绝")]
                    .into_iter()
                    .map(|(id, label)| RuntimeRequestOption {
                        id: id.into(),
                        label: label.into(),
                        ..Default::default()
                    })
                    .collect(),
                dismissible: true,
                ..Default::default()
            }))];
        }
        let options: Vec<_> = line["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| json!({"label":s}))
            .collect();
        let input = json!({"questions":[{"id":request_id,"question":title,"isOther":method!="select","options":options}]});
        let mut events = Vec::new();
        // editor 可能是整份文档；原工具已有问题卡片时也不重复落一份。
        let inline =
            method != "editor" && !crate::history::tool_status::is_question_tool_name(tool);
        if inline {
            events.push(DriverEvent::Message(Box::new(Message {
                id: request_id.into(),
                role: Role::Assistant,
                parts: vec![crate::inline_questions::call(request_id, &input)],
                model: self.model.clone(),
                ..Default::default()
            })));
        }
        events.push(DriverEvent::Request(Box::new(RuntimeRequest {
            request_id: request_id.into(),
            title: title.into(),
            detail,
            tool_name: if inline {
                "request_user_input".into()
            } else {
                tool.into()
            },
            ..super::response::describe(&input, true, false)
        })));
        events
    }
}

impl Driver for PiDriver {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn response_id(&self, value: &Value) -> Option<String> {
        if value.get("type").and_then(Value::as_str) != Some("response") {
            return None;
        }
        match value.get("id")? {
            Value::String(id) if !id.is_empty() => Some(id.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        }
    }

    fn take_deferred(&mut self) -> Option<u64> {
        std::mem::take(&mut self.pacer.deferred)
    }

    fn draft_snapshot(&mut self) -> Option<crate::frames::StreamingDraft> {
        Some(*self.draft(true))
    }

    fn on_json(&mut self, value: Value, now_ms: i64) -> Vec<DriverEvent> {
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
            "tool_execution_end"
                if super::tasks::is_task(value["toolName"].as_str().unwrap_or_default()) =>
            {
                let Some(call) = value["toolCallId"].as_str().filter(|id| !id.is_empty()) else {
                    return Vec::new();
                };
                let failed = value["isError"] == true;
                let mut fields = super::tasks::fields(&value["result"]);
                fields.insert("sidekickExecutionEnded".into(), Value::Bool(true));
                let output = Value::Object(fields).to_string();
                vec![DriverEvent::Message(Box::new(Message {
                    id: format!("{call}-res"),
                    role: Role::Tool,
                    parts: vec![Part::ToolResult(ToolResultPart {
                        call_id: call.into(),
                        output,
                        is_error: failed,
                        truncated: false,
                    })],
                    ..Default::default()
                }))]
            }
            "message_start" => self.observe_model(&value["message"]).into_iter().collect(),
            "message_update" => self.on_update(&value, now_ms),
            "message_end" => {
                let message = &value["message"];
                let mut events: Vec<_> = self.observe_model(message).into_iter().collect();
                events.extend(self.on_end(&value));
                let usage = &message["usage"];
                if message["role"] == "assistant"
                    && message.get("errorMessage").is_none()
                    && let Some(total) = usage["totalTokens"].as_u64().filter(|n| *n > 0)
                {
                    events.push(DriverEvent::Context(Box::new(
                        crate::frames::ContextUsage {
                            input_tokens: usage["input"].as_u64().unwrap_or_default(),
                            output_tokens: usage["output"].as_u64().unwrap_or_default(),
                            cache_read_tokens: usage["cacheRead"].as_u64().unwrap_or_default(),
                            cache_write_tokens: usage["cacheWrite"].as_u64().unwrap_or_default(),
                            ..super::usage::context(total, self.context_window)
                        },
                    )));
                }
                events
            }
            "agent_end" if value["willRetry"] == true => {
                // Pi 的一次采样结束，下一次仍归同一轮所有。
                self.status = "正在等待模型重连…".into();
                vec![
                    DriverEvent::Running(true),
                    DriverEvent::Draft(self.draft(true)),
                ]
            }
            "auto_retry_start" => {
                self.status = format!(
                    "模型重连中（{}/{}）",
                    value["attempt"].as_u64().unwrap_or_default(),
                    value["maxAttempts"].as_u64().unwrap_or_default()
                );
                vec![
                    DriverEvent::Running(true),
                    DriverEvent::Draft(self.draft(true)),
                ]
            }
            "auto_retry_end" if value["success"] == false => {
                self.status.clear();
                vec![
                    DriverEvent::Draft(self.draft(false)),
                    DriverEvent::Running(false),
                ]
            }
            "agent_end" => {
                self.batch_echo.clear();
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
            "extension_ui_request" => self.on_ui(&value, now_ms),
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
                vec![Self::turn_notice(false, error)]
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
                let value = super::response::values(answers.items.first()?).join(", ");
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

// 只读当前上下文。stats.tokens 是会话累计计费量，不能用作窗口占用。
fn read_context(
    agent: &crate::runtime::AgentSession,
    state: &Value,
    timeout: std::time::Duration,
) -> Option<Box<crate::frames::ContextUsage>> {
    let stats = if state["messageCount"].as_u64() == Some(0)
        && state
            .pointer("/model/contextWindow")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > 0)
    {
        None
    } else {
        call_rpc(
            agent,
            "get_session_stats",
            timeout.min(std::time::Duration::from_millis(750)),
        )
    };
    let usage = stats
        .as_ref()
        .map(|s| &s["contextUsage"])
        .unwrap_or(&Value::Null);
    let window = usage["contextWindow"]
        .as_u64()
        .filter(|w| *w > 0)
        .or_else(|| {
            state
                .pointer("/model/contextWindow")
                .and_then(Value::as_u64)
        })
        .unwrap_or_default();
    agent.with_driver(|d| {
        if let Some(pi) = d
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<PiDriver>())
        {
            pi.context_window = window;
            if let Some(id) = state["model"]["id"].as_str() {
                pi.reported_model =
                    model_slug(state["model"]["provider"].as_str().unwrap_or_default(), id);
            }
        }
    });
    pi_context(
        usage["tokens"].as_u64(),
        window,
        state["messageCount"].as_u64(),
    )
}

fn pi_context(
    used: Option<u64>,
    window: u64,
    messages: Option<u64>,
) -> Option<Box<crate::frames::ContextUsage>> {
    if used.is_none() && window == 0 {
        return None;
    }
    let mut usage = super::usage::context(used.unwrap_or_default(), window);
    if used.is_none() && messages != Some(0) {
        usage.percent = -1;
    }
    Some(Box::new(usage))
}

#[test]
fn pi_window_without_stats_is_not_an_empty_session() {
    assert_eq!(
        pi_context(None, 8192, Some(2)).map(|u| (u.max_tokens, u.percent)),
        Some((8192, -1))
    );
    assert_eq!(pi_context(None, 8192, Some(0)).map(|u| u.percent), Some(0));
    assert!(pi_context(None, 0, None).is_none());
}

// 先确认会话标识。可选目录不能挡住首条输入，后台只合并目录字段。
fn refresh_discovery(
    agent: &std::sync::Arc<crate::runtime::AgentSession>,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    let mut current_model = String::new();
    let mut current_thinking = String::new();
    let mut conversation = String::new();

    let mut context = None;
    if let Some(data) = call_rpc(agent, "get_state", remaining()) {
        context = read_context(agent, &data, remaining());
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
    config.context_usage = context;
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
    if remaining().is_zero() || agent.is_closed() {
        return !conversation.is_empty();
    }
    let agent = std::sync::Arc::clone(agent);
    // 每个受管会话至多一个短期任务。会话关闭唤醒所有 RPC 等待者。
    let _ = std::thread::Builder::new()
        .name("pi-catalog".into())
        .spawn(move || load_catalog(&agent, deadline));
    !conversation.is_empty()
}

fn read_levels(agent: &crate::runtime::AgentSession, timeout: std::time::Duration) -> Vec<String> {
    call_rpc(
        agent,
        "get_available_thinking_levels",
        timeout.min(std::time::Duration::from_secs(2)),
    )
    .and_then(|d| {
        d["levels"].as_array().map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
    })
    .unwrap_or_default()
}

fn load_catalog(agent: &crate::runtime::AgentSession, deadline: std::time::Instant) {
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    let levels = read_levels(agent, remaining());
    let mut models: Vec<crate::frames::ModelOption> = Vec::new();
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
                id: model_slug(provider, id),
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
    agent.session().update_catalog(models, levels);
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
                    status: if super::tasks::is_task(block["name"].as_str().unwrap_or_default()) {
                        ToolCallStatus::Running
                    } else {
                        ToolCallStatus::Completed
                    },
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
    pub(crate) identity_confirmed: bool,
    configuring: std::sync::Mutex<()>,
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
        let identity_confirmed = refresh_discovery(&agent, timeout);
        std::sync::Arc::new(Self {
            identity_confirmed,
            agent,
            configuring: std::sync::Mutex::new(()),
        })
    }

    /// 受管的会话状态机。
    pub fn agent(&self) -> std::sync::Arc<crate::runtime::AgentSession> {
        std::sync::Arc::clone(&self.agent)
    }

    /// 按发现目录切换模型和思考级别。超时后不自动重复写入。
    pub(crate) fn configure(
        &self,
        model: &str,
        thinking: &str,
    ) -> Result<crate::frames::SessionConfig, crate::runtime::RuntimeError> {
        use crate::runtime::RuntimeError;
        use std::time::{Duration, Instant};
        let rejected = || RuntimeError::Unsupported("Pi configuration rejected".into());
        let _guard = self.configuring.try_lock().map_err(|_| rejected())?;
        let session = self.agent.session();
        let cfg = session.config();
        let deadline = Instant::now() + Duration::from_secs(5);
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let send = |mut request: Value| {
            let id = self.agent.next_request_id();
            request["id"] = json!(id);
            let timeout = remaining();
            if timeout.is_zero() {
                return Err(RuntimeError::TimedOut("Pi configuration".into()));
            }
            let reply = self.agent.rpc_request(&request.to_string(), id, timeout)?;
            if reply["success"] != true {
                return Err(rejected());
            }
            Ok(())
        };
        if !thinking.is_empty() && !cfg.available_thinking_levels.iter().any(|l| l == thinking) {
            return Err(rejected());
        }
        if !model.is_empty() {
            let entry = cfg
                .available_models
                .iter()
                .find(|m| m.id == model)
                .ok_or_else(rejected)?;
            let id = model
                .strip_prefix(&entry.provider)
                .and_then(|s| s.strip_prefix('/'))
                .ok_or_else(rejected)?;
            send(json!({"type":"set_model","provider":entry.provider,"modelId":id}))?;
        }
        let level_result = if thinking.is_empty() {
            Ok(())
        } else {
            send(json!({"type":"set_thinking_level","level":thinking}))
        };
        let state = call_rpc(&self.agent, "get_state", remaining()).ok_or_else(rejected)?;
        let actual = model_slug(
            state["model"]["provider"].as_str().ok_or_else(rejected)?,
            state["model"]["id"].as_str().ok_or_else(rejected)?,
        );
        let switched = cfg.model != actual;
        let context = switched.then(|| read_context(&self.agent, &state, remaining()));
        let levels = if switched {
            read_levels(&self.agent, remaining())
        } else {
            Vec::new()
        };
        session.apply_options(crate::frames::SessionConfig {
            model: actual,
            thinking_level: state["thinkingLevel"].as_str().unwrap_or_default().into(),
            available_thinking_levels: levels,
            context_usage: context.flatten(),
            ..Default::default()
        });
        let config = session.config();
        level_result?;
        if (!model.is_empty() && config.model != model)
            || (!thinking.is_empty() && config.thinking_level != thinking)
        {
            return Err(rejected());
        }
        Ok(config)
    }

    /// 发送提示（写一行 `prompt`）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.submit(text, || self.agent.send_prompt(text))
    }

    /// 提交原生 followUp，等待所有工具和插话处理完。
    ///
    /// # Errors
    /// 会话已关闭、正在停止或管道写入失败。
    pub fn queue_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.submit(text, || {
            self.agent.write_raw(
                &json!({
                    "type":"prompt", "message":text, "streamingBehavior":"followUp"
                })
                .to_string(),
            )
        })
    }

    /// 中断当前轮次（写 `abort`）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn interrupt(&self) -> Result<(), crate::runtime::RuntimeError> {
        self.agent.stop_batch();
        self.agent.interrupt()
    }

    /// 关闭会话与子进程。
    pub fn close(&self, reason: &str) {
        self.agent.close(reason);
    }
}

#[test]
fn pi_retry_gap_is_owned_until_final_end_or_cancellation() {
    let mut driver = PiDriver::new();
    for value in [
        json!({"type":"agent_end","willRetry":true}),
        json!({"type":"auto_retry_start","attempt":1,"maxAttempts":3}),
        json!({"type":"auto_retry_end","success":true}),
    ] {
        assert!(
            !driver
                .on_json(value, 1)
                .iter()
                .any(|ev| matches!(ev, DriverEvent::Running(false)))
        );
    }
    for value in [
        json!({"type":"agent_end","willRetry":false}),
        json!({"type":"auto_retry_end","success":false}),
    ] {
        assert!(
            driver
                .on_json(value, 2)
                .iter()
                .any(|ev| matches!(ev, DriverEvent::Running(false)))
        );
    }
}
