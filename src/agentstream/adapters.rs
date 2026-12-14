//! 五个 Agent 适配器的纯状态机（对照基线 `pi_adapter.go` 与 `codex_adapter.go`，
//! `claude_adapter.go`/`antigravity_adapter.go`/`devin_adapter.go` 共用结构化路径）。
//!
//! 这里不碰文件与通道：调用方喂进解析后的记录或已提交消息，拿到统一 [`Event`]。

use std::collections::BTreeMap;

use serde_json::Value;

use crate::agentstream::translator::{Event, infer_draft_details};
use crate::frames::{Message, StreamingDraft};
use crate::history::watch::WatchEvent;

/// 结构化解析器的事件批量翻译（claude/antigravity/devin 通用）。
///
/// `default_model` 用于消息未带模型时的草稿回填。
pub fn translate_watch_events(events: &[WatchEvent], default_model: &str) -> Vec<Event> {
    let mut out: Vec<Event> = Vec::new();
    let mut model = default_model.to_owned();
    for event in events {
        match event {
            WatchEvent::Error(detail) => out.push(Event {
                error: Some(detail.clone()),
                ..Default::default()
            }),
            WatchEvent::Reset => out.push(Event {
                reset: true,
                ..Default::default()
            }),
            WatchEvent::Message(message) => {
                if !message.model.is_empty() {
                    model = message.model.clone();
                }
                out.push(Event {
                    message: Some((**message).clone()),
                    ..Default::default()
                });
                if let Some(draft) = infer_draft_details(message, &model) {
                    out.push(Event {
                        draft: Some(draft),
                        ..Default::default()
                    });
                }
            }
        }
    }
    out
}

/// Pi sideband 一条事件记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PiSidebandEvent {
    /// 事件类型（`text_delta`、`tool_execution_start` 等）。
    pub kind: String,
    /// 角色（`assistant`）。
    pub role: String,
    /// 模型。
    pub model: String,
    /// 内容块下标。
    pub content_index: i32,
    /// 增量文本。
    pub delta: String,
    /// 完整内容。
    pub content: String,
    /// 工具名。
    pub tool_name: String,
}

/// 解析一行 sideband JSON；类型为空视为无效。
pub fn parse_pi_sideband_line(line: &str) -> Option<PiSidebandEvent> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let text = |key: &str| -> String {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let kind = text("type");
    if kind.is_empty() {
        return None;
    }
    Some(PiSidebandEvent {
        kind,
        role: text("role"),
        model: text("model"),
        content_index: value
            .get("contentIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        delta: text("delta"),
        content: text("content"),
        tool_name: text("toolName"),
    })
}

/// 计算 Pi sideband 事件文件路径。
pub fn resolve_pi_events_path(
    control_path: &str,
    state_dir: &str,
    conversation_id: &str,
) -> String {
    if !control_path.is_empty() {
        if control_path.ends_with(".events.jsonl") {
            return control_path.to_owned();
        }
        if let Some(stem) = control_path.strip_suffix(".json") {
            return format!("{stem}.events.jsonl");
        }
        return format!("{control_path}.events.jsonl");
    }
    if !state_dir.is_empty() && !conversation_id.is_empty() {
        return format!("{state_dir}/pi/{conversation_id}.events.jsonl");
    }
    String::new()
}

/// 一次草稿快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PiDraftSnapshot {
    /// 是否活跃。
    pub active: bool,
    /// 正文。
    pub text: String,
    /// 思考内容。
    pub thinking: String,
    /// 状态。
    pub status: String,
    /// 模型。
    pub model: String,
}

/// 把内容块按下标拼接（空块跳过，块间空行）。
pub fn join_ordered_blocks(blocks: &BTreeMap<i32, String>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for block in blocks.values() {
        let trimmed = block.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }
    parts.join("\n\n")
}

/// 只保留思考内容的尾部 `max_runes` 个字符，前面加省略号。
pub fn trim_thinking_tail(text: &str, max_runes: usize) -> String {
    let runes: Vec<char> = text.chars().collect();
    if runes.len() <= max_runes {
        return text.to_owned();
    }
    format!(
        "…{}",
        runes[runes.len() - max_runes..].iter().collect::<String>()
    )
}

/// Pi 逐 token 累积器。
#[derive(Debug, Default)]
pub struct PiStreamAccumulator {
    text_blocks: BTreeMap<i32, String>,
    thinking_blocks: BTreeMap<i32, String>,
    active: bool,
    status: String,
    model: String,
    last_emitted: PiDraftSnapshot,
    has_emitted: bool,
}

impl PiStreamAccumulator {
    /// 新建累积器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否活跃。
    pub fn active(&self) -> bool {
        self.active
    }

    /// 当前状态文案。
    pub fn status(&self) -> &str {
        &self.status
    }

    fn reset_blocks(&mut self) {
        self.text_blocks.clear();
        self.thinking_blocks.clear();
    }

    /// 当前快照（不活跃时只保留模型）。
    pub fn snapshot(&self) -> PiDraftSnapshot {
        if !self.active {
            return PiDraftSnapshot {
                active: false,
                model: self.model.clone(),
                ..Default::default()
            };
        }
        PiDraftSnapshot {
            active: true,
            text: join_ordered_blocks(&self.text_blocks),
            thinking: trim_thinking_tail(&join_ordered_blocks(&self.thinking_blocks), 1600),
            status: self.status.clone(),
            model: self.model.clone(),
        }
    }

    /// 应用一条事件；返回状态是否变化。
    pub fn apply(&mut self, event: &PiSidebandEvent) -> bool {
        if !event.model.is_empty() {
            self.model = event.model.clone();
        }
        match event.kind.as_str() {
            "agent_start" => {
                self.reset_blocks();
                self.active = true;
                self.status = "思考中…".to_owned();
                true
            }
            "message_start" => {
                if event.role.eq_ignore_ascii_case("assistant") {
                    self.reset_blocks();
                    self.active = true;
                    self.status = "思考中…".to_owned();
                    return true;
                }
                false
            }
            "thinking_start" => {
                self.thinking_blocks.entry(event.content_index).or_default();
                self.active = true;
                if self.status.is_empty() {
                    self.status = "思考中…".to_owned();
                }
                true
            }
            "thinking_delta" => {
                self.active = true;
                self.status = "思考中…".to_owned();
                if event.delta.is_empty() {
                    return false;
                }
                self.thinking_blocks
                    .entry(event.content_index)
                    .or_default()
                    .push_str(&event.delta);
                true
            }
            "thinking_end" => {
                if event.content.is_empty() {
                    return false;
                }
                self.thinking_blocks
                    .insert(event.content_index, event.content.clone());
                true
            }
            "text_start" => {
                self.text_blocks.entry(event.content_index).or_default();
                self.active = true;
                self.status = "正在生成回复…".to_owned();
                true
            }
            "text_delta" => {
                if event.delta.is_empty() {
                    return false;
                }
                self.text_blocks
                    .entry(event.content_index)
                    .or_default()
                    .push_str(&event.delta);
                self.active = true;
                self.status = "正在生成回复…".to_owned();
                true
            }
            "text_end" => {
                if event.content.is_empty() {
                    return false;
                }
                self.text_blocks
                    .insert(event.content_index, event.content.clone());
                self.active = true;
                true
            }
            "toolcall_start" | "tool_execution_start" => {
                self.active = true;
                self.status = if event.tool_name.is_empty() {
                    "正在执行工具…".to_owned()
                } else {
                    format!("正在运行工具 {}…", event.tool_name)
                };
                true
            }
            "tool_execution_end" => {
                if self.active {
                    self.status = "思考中…".to_owned();
                    return true;
                }
                false
            }
            "ui_prompt_start" | "agent_settled" => {
                self.reset_blocks();
                self.status.clear();
                let changed = self.active;
                self.active = false;
                changed
            }
            "message_end" => {
                if event.role.eq_ignore_ascii_case("assistant") {
                    self.reset_blocks();
                }
                false
            }
            _ => false,
        }
    }

    /// 若快照变化则返回（用于抑制重复广播）。
    pub fn take_if_changed(&mut self) -> Option<PiDraftSnapshot> {
        let current = self.snapshot();
        if self.has_emitted && current == self.last_emitted {
            return None;
        }
        self.last_emitted = current.clone();
        self.has_emitted = true;
        Some(current)
    }

    /// 批量应用若干行：返回需要广播的快照（活动→结束的边界强制冲刷）。
    pub fn apply_lines(&mut self, lines: impl IntoIterator<Item = String>) -> Vec<PiDraftSnapshot> {
        let mut out: Vec<PiDraftSnapshot> = Vec::new();
        let mut batch_dirty = false;
        for line in lines {
            let Some(event) = parse_pi_sideband_line(&line) else {
                continue;
            };
            let was_active = self.active;
            if self.apply(&event) {
                batch_dirty = true;
            }
            if was_active
                && !self.active
                && let Some(snapshot) = self.take_if_changed()
            {
                out.push(snapshot);
                batch_dirty = false;
            }
        }
        if batch_dirty && let Some(snapshot) = self.take_if_changed() {
            out.push(snapshot);
        }
        out
    }
}

/// Codex 原生 lifecycle 状态机（`event_msg` 记录）。
#[derive(Debug, Default)]
pub struct CodexLifecycle {
    model: String,
    thinking: String,
    status: String,
}

impl CodexLifecycle {
    /// 新建状态机。
    pub fn new(default_model: &str) -> Self {
        Self {
            model: default_model.to_owned(),
            ..Default::default()
        }
    }

    /// 当前模型。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 应用一行 rollout 记录；返回需要广播的草稿。
    pub fn apply_line(&mut self, line: &str) -> Option<StreamingDraft> {
        let record: Value = serde_json::from_str(line.trim()).ok()?;
        let kind = record.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = record.get("payload");
        match kind {
            "turn_context" => {
                if let Some(model) = payload
                    .and_then(|value| value.get("model"))
                    .and_then(Value::as_str)
                    && !model.is_empty()
                {
                    self.model = model.to_owned();
                }
                None
            }
            "event_msg" => {
                let event_type = payload
                    .and_then(|value| value.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let text = payload
                    .and_then(|value| value.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let event_text = payload
                    .and_then(|value| value.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                match event_type {
                    "task_started" | "user_message" => {
                        self.thinking.clear();
                        self.emit(true, "", "思考中…")
                    }
                    "agent_reasoning" => {
                        let delta = if text.is_empty() { event_text } else { text };
                        if !delta.is_empty() {
                            if !self.thinking.is_empty() {
                                self.thinking.push('\n');
                            }
                            self.thinking.push_str(&delta);
                        }
                        let thinking = self.thinking.clone();
                        self.status = "思考中…".to_owned();
                        Some(StreamingDraft {
                            active: true,
                            text: String::new(),
                            thinking,
                            status: self.status.clone(),
                            model: self.model.clone(),
                            ..Default::default()
                        })
                    }
                    "exec_command_begin" => {
                        let mut draft = self.emit(true, "", "正在运行命令…")?;
                        draft.thinking = self.thinking.clone();
                        Some(draft)
                    }
                    "agent_message" => {
                        let body = if text.is_empty() { event_text } else { text };
                        if body.is_empty() {
                            return None;
                        }
                        let mut draft = self.emit(true, &body, "正在生成回复…")?;
                        draft.thinking = self.thinking.clone();
                        Some(draft)
                    }
                    "task_complete" | "turn_aborted" => {
                        self.thinking.clear();
                        self.emit(false, "", "")
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn emit(&mut self, active: bool, text: &str, status: &str) -> Option<StreamingDraft> {
        if active && status == self.status && text.is_empty() {
            return None;
        }
        self.status = status.to_owned();
        Some(StreamingDraft {
            active,
            text: text.to_owned(),
            thinking: self.thinking.clone(),
            status: status.to_owned(),
            model: self.model.clone(),
            ..Default::default()
        })
    }
}

/// 便捷：把消息直接翻成「消息 + 草稿」两件事。
pub fn events_for_message(message: &Message, default_model: &str) -> Vec<Event> {
    let model = if message.model.is_empty() {
        default_model.to_owned()
    } else {
        message.model.clone()
    };
    let mut out = vec![Event {
        message: Some(message.clone()),
        ..Default::default()
    }];
    if let Some(draft) = infer_draft_details(message, &model) {
        out.push(Event {
            draft: Some(draft),
            ..Default::default()
        });
    }
    out
}
