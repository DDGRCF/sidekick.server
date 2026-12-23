//! Codex 工具调用和交互事件转换。
use super::*;
impl CodexDriver {
    /// 处理 `item/*` 通知：工具调用、正文增量与完成。
    pub(super) fn handle_item(
        &mut self,
        method: &str,
        params: &Value,
        events: &mut Vec<DriverEvent>,
    ) {
        let item = params.get("item").unwrap_or(&Value::Null);
        // 手动压缩已由会话系统事件展示，只有匹配的回合终态能结束它。
        // 自动压缩没有这条分隔线，保留原生进度。
        if self.compacting && item["type"] == "contextCompaction" {
            return;
        }
        if item["type"] == "subAgentActivity" {
            // These are snapshots of a child, not a new main-thread tool execution.
            if method == "item/completed" {
                let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                    return;
                };
                events.push(DriverEvent::Message(Box::new(crate::frames::Message {
                    id: id.to_owned(),
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall(ToolCallPart {
                        call_id: id.to_owned(),
                        name: "subagent_activity".into(),
                        input_json: item.to_string(),
                        status: ToolCallStatus::Completed,
                    })],
                    ..Default::default()
                })));
            }
            return;
        }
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
                self.status = match item["tool"].as_str() {
                    Some("wait") => "等待子任务…",
                    Some("spawnAgent") => "正在分派子任务…",
                    _ => "运行工具…",
                }
                .to_owned();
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
                        if !self.recovered_item.is_empty() && item["id"] == self.recovered_item {
                            return;
                        }
                        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                        let question = inline_questions::async_questions(item);
                        if text.trim().is_empty() && question.is_none() {
                            return;
                        }
                        self.text = String::new();
                        self.text_item.clear();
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
                                ..crate::runtime::response::describe(&input, true, false)
                            })));
                        } else if item["phase"] == "commentary" {
                            events.push(DriverEvent::Commentary(Box::new(message)));
                        } else {
                            events.push(DriverEvent::Message(Box::new(message)));
                        }
                    }
                    "reasoning" => {
                        self.thinking = String::new();
                        self.push_draft(events);
                    }
                    _ => {
                        let call_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let snapshot;
                        let output = if item_type == "collabAgentToolCall" {
                            let mut states = serde_json::Map::new();
                            if let Some(agents) = item["agentsStates"].as_object() {
                                for (id, state) in agents {
                                    states.insert(id.clone(), state["status"].clone());
                                }
                            }
                            snapshot=json!({"states":states,"receiverThreadIds":item["receiverThreadIds"]}).to_string();
                            &snapshot
                        } else {
                            item.get("aggregatedOutput")
                                .and_then(Value::as_str)
                                .or_else(|| item.get("output").and_then(Value::as_str))
                                .unwrap_or("")
                        };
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
    pub(super) fn handle_server_request(
        &mut self,
        value: &Value,
        now_ms: i64,
        events: &mut Vec<DriverEvent>,
    ) {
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
            detail: if method == "item/tool/requestUserInput" {
                crate::runtime::response::timed_detail(params, &params["autoResolutionMs"], now_ms)
            } else {
                params.to_string()
            },
            resolved: false,
            ..crate::runtime::response::describe(
                params,
                method == "item/tool/requestUserInput",
                false,
            )
        })));
        self.status = title.to_owned();
        self.push_draft(events);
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
        "collabAgentToolCall" => (
            "subagent_call".into(),
            input(json!({
                "tool":item["tool"],"prompt":item["prompt"],"receiverThreadIds":item["receiverThreadIds"]
            })),
        ),
        "plan" => ("plan".to_owned(), "{}".to_owned()),
        other => (other.to_owned(), "{}".to_owned()),
    }
}
