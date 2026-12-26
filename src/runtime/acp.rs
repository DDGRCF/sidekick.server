//! ACP（Agent Client Protocol）驱动，供 opencode / antigravity / devin / grok 共用
//! （对照基线 `internal/runtime/acp_rpc.go`）。
//!
//! ACP 是双向 JSON-RPC over stdio：
//! - 客户端发 `initialize` →（grok 再 `authenticate`）→ `session/new` 或
//!   `session/load`；每轮 `session/prompt`；取消是 `session/cancel` 通知；
//! - 服务端推 `session/update`（`agent_message_chunk`、`agent_thought_chunk`、
//!   `tool_call`、`tool_call_update`、`usage_update` 等）；
//! - 权限询问是**服务端发起的** `session/request_permission`，客户端要用原 id
//!   回 `{outcome:{outcome:"selected", optionId}}`。
//!
//! 不同工具的命令行与个别通知前缀不同，由 [`AcpSpec`] 参数化；协议翻译只写一份。

pub(crate) mod agy_catalog;
mod catalog;
pub(super) mod context;
mod elicitation;
mod followups;
mod options;
mod steering;

use serde_json::{Value, json};

use crate::frames::{
    Message, Part, Role, RuntimeRequest, RuntimeRequestKind, RuntimeRequestOption, StreamingDraft,
    ToolCallPart, ToolCallStatus, ToolResultPart,
};
use crate::runtime::DriverEvent;
use crate::runtime::driver::Driver;

/// 不同 ACP 工具的命令行与协议差异。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpSpec {
    /// 工具名（`opencode`/`antigravity`/`devin`/`grok`）。
    pub tool: &'static str,
    /// 可执行文件名。
    pub binary: &'static str,
    /// 固定参数。
    pub args: &'static [&'static str],
    /// 是否需要 `authenticate`（grok 用 cached_token）。
    pub authenticate: bool,
    /// 是否在 `initialize` 后发 `initialized` 通知（antigravity 需要）。
    pub send_initialized: bool,
}

impl AcpSpec {
    /// opencode（`opencode acp`）。
    pub const OPENCODE: Self = Self {
        tool: "opencode",
        binary: "opencode",
        args: &["acp"],
        authenticate: false,
        send_initialized: false,
    };

    /// antigravity（`agy acp`，需要 `initialized` 通知才返回完整模型列表）。
    pub const ANTIGRAVITY: Self = Self {
        tool: "antigravity",
        binary: "agy",
        args: &["acp"],
        authenticate: false,
        send_initialized: true,
    };

    /// devin（`devin acp`）。
    pub const DEVIN: Self = Self {
        tool: "devin",
        binary: "devin",
        args: &["acp"],
        authenticate: false,
        send_initialized: false,
    };

    /// grok（`grok agent stdio`，需要 authenticate）。
    pub const GROK: Self = Self {
        tool: "grok",
        binary: "grok",
        args: &["agent", "stdio"],
        authenticate: true,
        send_initialized: false,
    };

    /// 按工具名取规格。
    pub fn for_tool(tool: &str) -> Option<Self> {
        match tool {
            "opencode" => Some(Self::OPENCODE),
            "antigravity" | "agy" => Some(Self::ANTIGRAVITY),
            "devin" => Some(Self::DEVIN),
            "grok" => Some(Self::GROK),
            _ => None,
        }
    }
}

/// 待回复的权限请求。
#[derive(Clone, Debug, PartialEq)]
pub struct PendingPermission {
    /// JSON-RPC 请求 id（回响应时原样带回）。
    pub rpc_id: Value,
    /// 决策 id → 对方的 optionId。
    pub options: Vec<(String, String)>,
}

/// ACP 驱动的翻译状态。
pub struct AcpDriver {
    spec: AcpSpec,
    loading_history: bool,
    // ACP 的分片只标识会话，不标识轮次。已握手但尚未发送下一轮时，
    // 迟到的分片和工具通知不得重新激活主会话。
    between_prompts: bool,
    followups: followups::Followups,
    steering: steering::Steering,
    active_prompt: Option<ActivePrompt>,
    session_id: String,
    model: String,
    windows: std::collections::HashMap<String, u64>,
    // 历史回填和已被执行器拒绝的模型都不能作为本次会话的选择确认。
    model_needs_confirmation: bool,
    native_catalog: bool,
    model_option: String,
    thinking_option: String,
    usage_seen: bool,
    reported_window: bool,
    recovery: context::Recovery,
    thinking: String,
    text: String,
    status: String,
    pacer: super::driver::DraftPacer,
    /// 当前轮已发出的工具调用 ID。
    tool_messages: std::collections::HashSet<String>,
    task_calls: std::collections::HashSet<String>,
    /// 运行时请求 id → 待回复权限。
    permissions: std::collections::HashMap<String, PendingPermission>,
    forms: std::collections::HashMap<String, Value>,
    form_seq: u64,
    /// 上下文用量（used, size）。
    usage: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
struct ActivePrompt {
    id: String,
    input: Option<String>,
    segment: u64,
}

fn invalid_model_key(text: &str) -> bool {
    text.trim()
        .trim_start_matches(['⚠', '\u{fe0f}', ' '])
        .strip_prefix("failed to construct executor: unknown model key ")
        .is_some_and(|detail| detail.ends_with(": model not found"))
}

impl AcpDriver {
    fn commit_segment(&mut self, events: &mut Vec<DriverEvent>) {
        let Some(turn) = self.active_prompt.as_mut() else {
            return;
        };
        if self.text.is_empty() && self.thinking.is_empty() {
            return;
        }
        turn.segment += 1;
        let mut parts = Vec::new();
        if !self.thinking.is_empty() {
            parts.push(Part::Thinking(crate::frames::ThinkingPart {
                text: std::mem::take(&mut self.thinking),
            }));
        }
        if !self.text.is_empty() {
            parts.push(Part::Text(crate::frames::TextPart {
                text: std::mem::take(&mut self.text),
            }));
        }
        events.push(DriverEvent::Message(Box::new(Message {
            id: format!("acp-{}-{}", turn.id, turn.segment),
            role: Role::Assistant,
            model: self.model.clone(),
            parts,
            ..Default::default()
        })));
    }

    fn accept_input(&mut self, events: &mut Vec<DriverEvent>) {
        if let Some(turn) = self.active_prompt.as_mut()
            && let Some(text) = turn.input.take()
        {
            events.push(DriverEvent::Message(Box::new(super::text_message(
                &format!("acp-user-{}", turn.id),
                Role::User,
                &text,
                "",
                0,
            ))));
            events.push(DriverEvent::Running(true));
        }
    }

    /// 按工具创建驱动。
    pub fn new(spec: AcpSpec) -> Self {
        Self {
            spec,
            loading_history: false,
            between_prompts: false,
            active_prompt: None,
            followups: Default::default(),
            steering: Default::default(),
            session_id: String::new(),
            model: String::new(),
            windows: Default::default(),
            model_needs_confirmation: false,
            native_catalog: false,
            model_option: String::new(),
            thinking_option: String::new(),
            usage_seen: false,
            reported_window: false,
            recovery: Default::default(),
            thinking: String::new(),
            text: String::new(),
            status: String::new(),
            pacer: Default::default(),
            tool_messages: std::collections::HashSet::new(),
            task_calls: std::collections::HashSet::new(),
            permissions: std::collections::HashMap::new(),
            forms: Default::default(),
            form_seq: 0,
            usage: None,
        }
    }

    /// 工具名。
    pub fn tool(&self) -> &'static str {
        self.spec.tool
    }

    /// 会话 id（`session/new` 或 `session/load` 响应给出）。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 记录会话 id（编排层写入）。
    pub fn set_session_id(&mut self, session_id: &str) {
        self.session_id = session_id.to_owned();
    }

    /// 当前模型。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 上下文用量（used, size）。
    pub fn usage(&self) -> Option<(u64, u64)> {
        self.usage
    }

    /// 待回复的权限请求。
    pub fn pending_permissions(&self) -> Vec<(String, PendingPermission)> {
        self.permissions
            .iter()
            .map(|(id, pending)| (id.clone(), pending.clone()))
            .collect()
    }

    /// 组装 `initialize` 请求。
    pub fn initialize_line(id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                    "elicitation": {"form": {}},
                },
                "clientInfo": {"name": "sidekick", "version": "0.1.0"},
            },
        })
        .to_string()
    }

    /// 组装 `authenticate` 请求（grok 用 cached_token）。
    pub fn authenticate_line(id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "authenticate",
            "params": {"methodId": "cached_token"},
        })
        .to_string()
    }

    /// 组装 `initialized` 通知（不带 id）。
    pub fn initialized_line() -> String {
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}).to_string()
    }

    /// 组装 `session/new` 请求。
    pub fn session_new_line(id: &str, cwd: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/new",
            "params": {"cwd": cwd, "mcpServers": []},
        })
        .to_string()
    }

    /// 组装 `session/load` 请求（恢复会话）。
    pub fn session_load_line(id: &str, session_id: &str, cwd: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/load",
            "params": {"sessionId": session_id, "cwd": cwd, "mcpServers": []},
        })
        .to_string()
    }

    /// 从 `session/new|load` 的响应里取会话 id 与模型。
    pub fn apply_session_response(&mut self, value: &Value) -> Option<String> {
        let result = value.get("result")?;
        self.options(result);
        self.bind_result(result)
    }

    fn bind_result(&mut self, result: &Value) -> Option<String> {
        let id = result["sessionId"]
            .as_str()
            .or_else(|| result["session_id"].as_str())
            .unwrap_or(&self.session_id)
            .to_owned();
        self.session_id.clone_from(&id);
        (!id.is_empty()).then_some(id)
    }

    /// 组装 `session/prompt` 请求。
    pub fn prompt_line(&mut self, id: &str, text: &str) -> String {
        self.between_prompts = false;
        self.usage_seen = false;
        self.recovery.invalidate();
        self.thinking.clear();
        self.text.clear();
        self.status.clear();
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": self.session_id,
                "prompt": [{"type": "text", "text": text}],
            },
        })
        .to_string()
    }

    /// 组装 `session/cancel` 通知。
    pub fn cancel_line(&self) -> String {
        json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": self.session_id},
        })
        .to_string()
    }

    /// 组装权限回复：把决策 id 映射回对方的 optionId。
    pub fn permission_response_line(&self, request_id: &str, decision: &str) -> Option<String> {
        let pending = self.permissions.get(request_id)?;
        if decision == "cancel" {
            return Some(json!({"jsonrpc":"2.0","id":pending.rpc_id,"result":{"outcome":{"outcome":"cancelled"}}}).to_string());
        }
        let (_, option_id) = pending.options.iter().find(|(key, _)| key == decision)?;
        Some(
            json!({
                "jsonrpc": "2.0",
                "id": pending.rpc_id,
                "result": {"outcome": {"outcome": "selected", "optionId": option_id}},
            })
            .to_string(),
        )
    }

    /// 从待回复表移除。
    pub fn forget_permission(&mut self, request_id: &str) {
        self.permissions.remove(request_id);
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

    /// `session/update` 通知。
    fn handle_session_update(
        &mut self,
        params: &Value,
        events: &mut Vec<DriverEvent>,
        now_ms: i64,
    ) {
        let update = params.get("update").unwrap_or(params);
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        // agy 的展示标题含 Run 前缀。统一工具名后手机可把原始问题放进问答记录。
        let title = update["title"].as_str().map(|title| {
            if self.spec == AcpSpec::ANTIGRAVITY
                && title.trim().eq_ignore_ascii_case("run ask_question")
            {
                "ask_question"
            } else {
                title
            }
        });
        // session/load 会回放已从 Provider 装入的正文与工具，不能再次提交。
        if self.loading_history
            && !matches!(
                kind,
                "usage_update" | "config_option_update" | "available_commands_update"
            )
        {
            return;
        }
        match kind {
            "agent_thought_chunk" | "agent_message_chunk" if self.between_prompts => {}
            "agent_thought_chunk" => {
                let text = extract_text(update.get("content")).unwrap_or_default();
                if !text.is_empty() {
                    let first = self.thinking.is_empty() || self.status != "思考中…";
                    self.thinking.push_str(&text);
                    if !self.pacer.ready(true, first, now_ms) {
                        return;
                    }
                    "思考中…".clone_into(&mut self.status);
                    self.push_draft(events);
                }
            }
            "agent_message_chunk" => {
                let text = extract_text(update.get("content")).unwrap_or_default();
                if !text.is_empty() {
                    let first = self.text.is_empty() || self.status != "正在生成回复…";
                    self.text.push_str(&text);
                    if !self.pacer.ready(false, first, now_ms) {
                        return;
                    }
                    "正在生成回复…".clone_into(&mut self.status);
                    self.push_draft(events);
                }
            }
            "tool_call" => {
                let call_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if call_id.is_empty() {
                    return;
                }
                self.commit_segment(events);
                let finished = matches!(update["status"].as_str(), Some("completed" | "failed"));
                let task_name = super::tasks::acp_name(update);
                let name = if let Some(task) = task_name {
                    if !finished && self.task_calls.len() < 1024 {
                        self.task_calls.insert(call_id.to_owned());
                    }
                    task
                } else {
                    title
                        .filter(|s| !s.is_empty())
                        .or_else(|| update["kind"].as_str())
                        .unwrap_or("tool")
                };
                let input = update
                    .get("rawInput")
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                self.tool_messages.insert(call_id.to_owned());
                events.push(DriverEvent::Message(Box::new(Message {
                    id: format!("{call_id}-call"),
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall(ToolCallPart {
                        call_id: call_id.to_owned(),
                        name: name.to_owned(),
                        input_json: input,
                        status: match update["status"].as_str() {
                            Some("completed") => ToolCallStatus::Completed,
                            Some("failed") => ToolCallStatus::Failed,
                            _ => ToolCallStatus::Running,
                        },
                    })],
                    model: self.model.clone(),
                    ..Default::default()
                })));
                if finished {
                    self.task_result(
                        events,
                        update,
                        call_id,
                        task_name.is_some(),
                        update["status"] == "failed",
                    );
                    return;
                }
                if self.between_prompts {
                    return;
                }
                self.status = format!("正在执行 {name}…");
                self.push_draft(events);
            }
            "tool_call_update" => {
                let call_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if call_id.is_empty() {
                    return;
                }
                let status_text = update.get("status").and_then(Value::as_str).unwrap_or("");
                let status = match status_text {
                    "failed" => ToolCallStatus::Failed,
                    "completed" => ToolCallStatus::Completed,
                    "pending" | "in_progress" => ToolCallStatus::Running,
                    _ => ToolCallStatus::Unspecified,
                };
                let known = self.task_calls.contains(call_id);
                let task = super::tasks::acp_name(update);
                let name = if known {
                    ""
                } else {
                    task.or(title).unwrap_or_default()
                };
                if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
                    self.task_calls.remove(call_id);
                } else if task.is_some() && self.task_calls.len() < 1024 {
                    self.task_calls.insert(call_id.to_owned());
                }
                if self.tool_messages.contains(call_id) || !name.is_empty() {
                    self.tool_messages.insert(call_id.to_owned());
                    events.push(DriverEvent::Message(Box::new(Message {
                        id: format!("{call_id}-call"),
                        role: Role::Assistant,
                        parts: vec![Part::ToolCall(ToolCallPart {
                            call_id: call_id.to_owned(),
                            name: name.to_owned(),
                            input_json: update
                                .get("rawInput")
                                .filter(|v| !v.is_null())
                                .map(Value::to_string)
                                .unwrap_or_default(),
                            status,
                        })],
                        model: self.model.clone(),
                        ..Default::default()
                    })));
                }
                self.task_result(
                    events,
                    update,
                    call_id,
                    known || task.is_some(),
                    status == ToolCallStatus::Failed,
                );
            }
            "config_option_update" => {
                let parsed = self.options(update);
                let options = parsed.config;
                let switched = options.context_usage.is_some();
                events.push(DriverEvent::Options(Box::new(options)));
                if !switched && !parsed.placeholder {
                    events.extend(self.bind_usage(update));
                }
            }
            "usage_update" => self.observe_usage(update, events),
            "available_commands_update" => {
                if let Some(array) = update.get("availableCommands") {
                    let specs = crate::runtime::commands::CommandSpec::parse_list(array);
                    events.push(DriverEvent::Commands(
                        crate::runtime::commands::to_slash_commands(&specs),
                    ));
                }
            }
            _ => {}
        }
    }

    fn task_result(
        &self,
        events: &mut Vec<DriverEvent>,
        update: &Value,
        call_id: &str,
        is_task: bool,
        failed: bool,
    ) {
        let mut output = extract_text(update.get("rawOutput"))
            .or_else(|| extract_text(update.get("content")))
            .unwrap_or_default();
        if is_task {
            let mut fields = super::tasks::fields(&update["rawOutput"]);
            if !fields.is_empty() {
                if !output.is_empty() {
                    fields.insert("text".into(), Value::String(output));
                }
                output = Value::Object(fields).to_string();
            }
        }
        if !output.is_empty() {
            events.push(DriverEvent::Message(Box::new(Message {
                id: format!("{call_id}-res"),
                role: Role::Tool,
                parts: vec![Part::ToolResult(ToolResultPart {
                    call_id: call_id.to_owned(),
                    output,
                    is_error: failed,
                    truncated: false,
                })],
                model: self.model.clone(),
                ..Default::default()
            })));
        }
    }

    /// 服务端发起的权限请求。
    fn handle_permission_request(&mut self, value: &Value, events: &mut Vec<DriverEvent>) {
        let rpc_id = value.get("id").cloned().unwrap_or(Value::Null);
        let params = value.get("params").unwrap_or(&Value::Null);
        let title = params
            .get("toolCall")
            .and_then(|call| call.get("title"))
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "需要你的确认".to_owned());
        let mut options: Vec<(String, String)> = Vec::new();
        let mut ui_options: Vec<RuntimeRequestOption> = Vec::new();
        if let Some(items) = params.get("options").and_then(Value::as_array) {
            for option in items {
                let option_id = option
                    .get("optionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if option_id.is_empty() {
                    continue;
                }
                let decision = match option.get("kind").and_then(Value::as_str).unwrap_or("") {
                    "allow_always" => "acceptAlways",
                    "allow_session" => "acceptForSession",
                    "allow_once" => "accept",
                    "reject_once" => "decline",
                    _ => continue,
                };
                if options.iter().any(|(key, _)| key == decision) {
                    continue;
                }
                let label = option
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(decision)
                    .to_owned();
                options.push((decision.to_owned(), option_id));
                ui_options.push(RuntimeRequestOption {
                    id: decision.to_owned(),
                    label,
                    ..Default::default()
                });
            }
        }
        let request_id = match rpc_id.as_str() {
            Some(id) => format!("acp-{id}"),
            None => format!("acp-{rpc_id}"),
        };
        self.permissions
            .insert(request_id.clone(), PendingPermission { rpc_id, options });
        events.push(DriverEvent::Request(Box::new(RuntimeRequest {
            request_id,
            kind: RuntimeRequestKind::Approval,
            title: title.clone(),
            approval_options: ui_options,
            ..Default::default()
        })));
        self.status = title;
        self.push_draft(events);
    }
}

/// 把 `content`（字符串、`{text}` 或 `[{text}|{content:{text}}]`）展平成文本。
fn extract_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| extract_text(map.get("content"))),
        Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| extract_text(item.get("content")))
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        }
        _ => None,
    }
}

/// ACP 会话编排：initialize →（grok authenticate）→（antigravity initialized）
/// → `session/load`（恢复）或 `session/new`。
pub struct AcpSession {
    configuring: std::sync::Mutex<()>,
    agent: std::sync::Arc<crate::runtime::AgentSession>,
    timeout: std::time::Duration,
}

impl AcpSession {
    /// 启动并完成握手。
    ///
    /// # Errors
    /// 握手请求失败、恢复的会话不存在或进程提前退出时返回错误。
    pub fn start(
        spec: crate::runtime::LaunchSpec,
        acp: AcpSpec,
        child: Box<dyn crate::runtime::ChildProcess>,
        stdout: Box<dyn std::io::BufRead + Send>,
        timeout: std::time::Duration,
    ) -> Result<std::sync::Arc<Self>, crate::runtime::RuntimeError> {
        let history = if acp == AcpSpec::ANTIGRAVITY && !spec.resume_conversation.is_empty() {
            spec.initial_messages
                .iter()
                .rev()
                .find(|m| {
                    m.role == Role::Assistant
                        && !m.model.trim().is_empty()
                        && !m.model.starts_with("MODEL_PLACEHOLDER_")
                })
                .map(|m| super::usage::split_antigravity_model_and_thinking(&m.model))
        } else {
            None
        };
        let resume = spec.resume_conversation.clone();
        let cwd = spec.cwd.clone();
        let mut driver = AcpDriver::new(acp);
        driver.loading_history = !resume.is_empty();
        driver.set_session_id(&resume);
        let agent = crate::runtime::AgentSession::start(spec, Box::new(driver), child, stdout);
        let handshake = crate::runtime::handshake::Handshake::new(&agent, acp.tool, timeout);
        let initialize_id = agent.next_request_id();
        let init = handshake.request(
            "初始化",
            &AcpDriver::initialize_line(&initialize_id.to_string()),
            initialize_id,
        )?;
        if acp.authenticate {
            let id = agent.next_request_id();
            handshake.request(
                "登录验证",
                &AcpDriver::authenticate_line(&id.to_string()),
                id,
            )?;
        }
        if acp.send_initialized {
            handshake.notify(&AcpDriver::initialized_line())?;
        }

        let id = agent.next_request_id();
        let line = if resume.is_empty() {
            AcpDriver::session_new_line(&id.to_string(), &cwd)
        } else {
            AcpDriver::session_load_line(&id.to_string(), &resume, &cwd)
        };
        let response = handshake.request(
            if resume.is_empty() {
                "新建会话"
            } else {
                "恢复会话"
            },
            &line,
            id,
        )?;
        let bound = agent.with_driver(|driver| {
            let driver = driver.as_any_mut()?.downcast_mut::<AcpDriver>()?;
            driver.loading_history = false;
            driver.between_prompts = true;
            let result = response.get("result")?;
            let id = driver.bind_result(result)?;
            let parsed = driver.options(result);
            let mut options = parsed.config;
            options.supports_steer = driver.negotiate_steering(&init["result"]);
            if let Some((model, level)) = history {
                let current = agent.session().config();
                if driver.model.is_empty() && current.model.is_empty() && !model.is_empty() {
                    driver.model_needs_confirmation = true;
                    driver.model.clone_from(&model);
                    options.model.clone_from(&model);
                }
                if driver.model == model
                    && current.thinking_level.is_empty()
                    && options.thinking_level.is_empty()
                    && (options.available_thinking_levels.is_empty()
                        || options.available_thinking_levels.contains(&level))
                    && (current.available_thinking_levels.is_empty()
                        || current.available_thinking_levels.contains(&level))
                {
                    options.thinking_level = level;
                }
            }
            agent.session().apply_options(options);
            if !parsed.placeholder {
                agent.apply(driver.bind_usage(result), 0);
            }
            Some(id)
        });
        let bound = handshake.bind(bound, &resume)?;
        agent.session().set_conversation_id(&bound, 0);
        let config = agent.session().config();
        if config
            .context_usage
            .as_ref()
            .is_none_or(|u| u.max_tokens == 0)
        {
            let window = match acp {
                AcpSpec::OPENCODE => catalog::window(&config.model).unwrap_or_default(),
                AcpSpec::ANTIGRAVITY => {
                    super::usage::infer_antigravity_context_window(&config.model)
                }
                _ => 0,
            };
            if window > 0 || (resume.is_empty() && config.context_usage.is_none()) {
                agent.session().seed_window(&config.model, window);
            }
        }
        Ok(std::sync::Arc::new(Self {
            agent,
            timeout,
            configuring: std::sync::Mutex::new(()),
        }))
    }

    /// 受管的会话状态机。
    pub fn agent(&self) -> std::sync::Arc<crate::runtime::AgentSession> {
        std::sync::Arc::clone(&self.agent)
    }

    /// 会话 id。
    pub fn session_id(&self) -> String {
        self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<AcpDriver>())
                .map(|driver| driver.session_id().to_owned())
                .unwrap_or_default()
        })
    }

    /// 发送一轮输入（`session/prompt`，等待响应表示本轮结束）。
    ///
    /// # Errors
    /// 会话已关闭、请求失败、超时或被 Agent 拒绝时返回错误。
    pub fn send_prompt(&self, text: &str) -> Result<(), crate::runtime::RuntimeError> {
        let id = self.agent.next_request_id();
        let line = self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<AcpDriver>())
                .map(|driver| driver.prompt_line(&id.to_string(), text))
        });
        let Some(line) = line else {
            return Err(crate::runtime::RuntimeError::Unsupported(
                "acp 驱动缺失".to_owned(),
            ));
        };
        let response = self.agent.rpc_request(&line, id, self.timeout);
        self.agent.apply(self.turn_finished_events(), 0);
        let response = response?;
        if let Some(error) = response.get("error") {
            return Err(crate::runtime::RuntimeError::Unsupported(format!(
                "session/prompt: {error}"
            )));
        }
        Ok(())
    }

    /// 取消当前轮次（`session/cancel` 通知）。
    ///
    /// # Errors
    /// 会话已关闭或写入失败时返回错误。
    pub fn interrupt(&self) -> Result<(), crate::runtime::RuntimeError> {
        self.cancel_active_turn()
    }

    /// 回复权限请求。
    ///
    /// # Errors
    /// 请求不存在、决策无法映射或写入失败时返回错误。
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

    fn turn_finished_events(&self) -> Vec<DriverEvent> {
        self.agent.with_driver(|driver| {
            driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<AcpDriver>())
                .map(|driver| {
                    driver.between_prompts = true;
                    vec![
                        DriverEvent::Draft(Box::new(StreamingDraft {
                            active: false,
                            text: driver.text.clone(),
                            thinking: driver.thinking.trim().to_owned(),
                            status: String::new(),
                            model: driver.model.clone(),
                            ..Default::default()
                        })),
                        DriverEvent::Config(Box::new(crate::frames::SessionConfig {
                            is_running: false,
                            model: driver.model.clone(),
                            ..Default::default()
                        })),
                    ]
                })
                .unwrap_or_default()
        })
    }
}

impl Driver for AcpDriver {
    fn encode_response(
        &self,
        pending: &RuntimeRequest,
        reply: &crate::frames::RespondRuntimeRequestResponse,
    ) -> Option<String> {
        use crate::frames::RespondRuntimeRequestResponse as Reply;

        if pending.kind == RuntimeRequestKind::UserInput {
            return self.form_response(pending, reply);
        }
        match reply {
            Reply::Approval(a) if a.feedback.is_empty() => {
                self.permission_response_line(&pending.request_id, &a.decision)
            }
            Reply::Cancel(_) => self.permission_response_line(&pending.request_id, "cancel"),
            _ => None,
        }
    }
    fn finish_response(&mut self, id: &str) {
        self.forms.remove(id);
        self.forget_permission(id);
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn response_id(&self, value: &Value) -> Option<String> {
        if value.get("method").is_some() {
            return None;
        }
        if value.get("result").is_none() && value.get("error").is_none() {
            return None;
        }
        let key = value.get("id").and_then(|id| match id {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })?;
        (!self.owns_prompt(&key)).then_some(key)
    }

    fn take_deferred(&mut self) -> Option<u64> {
        std::mem::take(&mut self.pacer.deferred)
    }

    fn draft_snapshot(&mut self) -> Option<crate::frames::StreamingDraft> {
        (!self.between_prompts).then(|| self.current_draft())
    }

    fn on_json(&mut self, value: Value, now_ms: i64) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        let Some(method) = value.get("method").and_then(Value::as_str) else {
            if (value.get("result").is_some() || value.get("error").is_some())
                && self.finishes_turn(&value, &mut events)
            {
                self.accept_input(&mut events);
                // agy 可能把失效的模型键作为正常分片返回。允许用户显式重选，
                // 不自动更换模型或重发输入。
                if self.spec == AcpSpec::ANTIGRAVITY
                    && (invalid_model_key(&self.text)
                        || value["error"]["message"]
                            .as_str()
                            .is_some_and(invalid_model_key))
                {
                    self.model_needs_confirmation = true;
                }
                self.commit_segment(&mut events);
                for request_id in self
                    .forms
                    .drain()
                    .map(|(id, _)| id)
                    .chain(self.permissions.drain().map(|(id, _)| id))
                {
                    events.push(DriverEvent::Request(Box::new(RuntimeRequest {
                        request_id,
                        resolved: true,
                        ..Default::default()
                    })));
                }
                if value.get("error").is_some() && !self.followups.cancelling {
                    events.push(DriverEvent::Message(Box::new(super::text_message(
                        "",
                        Role::System,
                        "Agent 未能完成本轮请求",
                        "",
                        0,
                    ))));
                }
                self.observe_usage(&value["result"]["usage"], &mut events);
                if !self.followups.cancelling
                    && value.get("error").is_none()
                    && value["result"]["stopReason"] != "cancelled"
                    && !self.usage_seen
                    && matches!(
                        self.spec,
                        AcpSpec::ANTIGRAVITY | AcpSpec::OPENCODE | AcpSpec::DEVIN
                    )
                {
                    self.recovery.invalidate();
                    self.recovery.pending = true;
                }
                self.between_prompts = true;
                self.status.clear();
                events.push(DriverEvent::Draft(Box::new(StreamingDraft {
                    active: false,
                    ..Default::default()
                })));
                events.push(DriverEvent::AcpTurnEnded(
                    value.get("error").is_none() && value["result"]["stopReason"] != "cancelled",
                ));
            }
            return events;
        };
        if matches!(
            method,
            "session/update" | "session/request_permission" | "elicitation/create"
        ) && let Some(sid) = value["params"]["sessionId"].as_str()
            && !self.session_id.is_empty()
            && sid != self.session_id
        {
            return events;
        }
        // 元数据不是输入确认，加载历史时也允许接收标题。
        if method == "session/update"
            && value["params"]["update"]["sessionUpdate"] == "session_info_update"
        {
            if let Some(title) = value["params"]["update"]["title"].as_str() {
                events.push(DriverEvent::NativeTitle(title.into()));
            }
            return events;
        }
        if self.followups.cancelling
            && matches!(
                method,
                "session/update" | "session/request_permission" | "elicitation/create"
            )
        {
            if let Some(id) = value.get("id") {
                if method == "elicitation/create" {
                    events.push(DriverEvent::DeclineElicitation(id.clone()));
                } else if method == "session/request_permission" {
                    events.push(DriverEvent::CancelPermission(id.clone()));
                }
            }
            return events;
        }
        if method == "elicitation/create" {
            self.handle_form(&value, &mut events);
            return events;
        }
        if matches!(method, "session/update" | "session/request_permission")
            && !matches!(
                value["params"]["update"]["sessionUpdate"].as_str(),
                Some("config_option_update" | "available_commands_update" | "usage_update")
            )
        {
            self.accept_input(&mut events);
        }
        if value.get("id").is_some() {
            if method == "session/request_permission" {
                self.handle_permission_request(&value, &mut events);
            }
            return events;
        }
        match method {
            "session/update" => {
                let params = value.get("params").unwrap_or(&Value::Null);
                self.handle_session_update(params, &mut events, now_ms);
            }
            "_x.ai/models/update" if self.spec == AcpSpec::GROK => {
                let params = &value["params"];
                if params["sessionId"]
                    .as_str()
                    .is_none_or(|sid| self.session_id.is_empty() || sid == self.session_id)
                {
                    let cfg = self.options(&json!({"models":params})).config;
                    events.push(DriverEvent::Options(Box::new(cfg)));
                }
            }
            _ => {}
        }
        events
    }

    fn encode_prompt(&mut self, _text: &str) -> Option<String> {
        // session/prompt 是请求：由 AcpSession 分配 id 并等待响应。
        None
    }

    fn encode_interrupt(&mut self) -> Option<String> {
        Some(self.cancel_line())
    }
}
