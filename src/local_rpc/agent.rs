//! 本机 Agent 的只读快照、结构化答复与回合中断。
use super::{ControlRequest, ControlResponse, LocalError, SocketServer};
use crate::frames::{
    ListCommandsRequest, ListFilesRequest, RespondRuntimeRequest,
    RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeAnswers, RuntimeApproval,
    RuntimeRequest, RuntimeRequestOption,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    Approval {
        request_id: String,
        decision: String,
        #[serde(default)]
        feedback: String,
    },
    Answers {
        request_id: String,
        items: Vec<Answer>,
    },
    Cancel {
        request_id: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    question_id: String,
    #[serde(default)]
    selected_values: Vec<String>,
    #[serde(default)]
    custom_text: String,
}

fn response(req: &ControlRequest) -> Result<RespondRuntimeRequest, LocalError> {
    let data = req
        .reply
        .as_ref()
        .ok_or_else(|| LocalError::invalid("reply required"))?;
    let (request_id, reply) = match Response::deserialize(data)
        .map_err(|_| LocalError::invalid("invalid structured reply"))?
    {
        Response::Approval {
            request_id,
            decision,
            feedback,
        } => (
            request_id,
            Reply::Approval(RuntimeApproval { decision, feedback }),
        ),
        Response::Answers { request_id, items } => (
            request_id,
            Reply::Answers(RuntimeAnswers {
                items: items
                    .into_iter()
                    .map(|a| RuntimeAnswer {
                        question_id: a.question_id,
                        selected_values: a.selected_values,
                        custom_text: a.custom_text,
                    })
                    .collect(),
            }),
        ),
        Response::Cancel { request_id } => (request_id, Reply::Cancel(Default::default())),
    };
    Ok(RespondRuntimeRequest {
        session_id: req.id.clone(),
        request_id,
        response: Some(reply),
    })
}

fn options(items: &[RuntimeRequestOption]) -> Vec<Value> {
    items
        .iter()
        .map(|o| {
            json!({
                "id":o.id, "label":o.label, "description":o.description, "preview":o.preview
            })
        })
        .collect()
}

fn request_json(r: &RuntimeRequest) -> Value {
    let questions: Vec<_> = r
        .questions
        .iter()
        .map(|q| {
            json!({
                "id":q.id, "header":q.header, "question":q.question, "options":options(&q.options),
                "multi_select":q.multi_select, "allow_custom_answer":q.allow_custom_answer,
            })
        })
        .collect();
    json!({"request_id":r.request_id, "kind":r.kind.value(), "title":r.title,
        "tool_name":r.tool_name, "dismissible":r.dismissible, "detail":r.detail,
        "approval_options":options(&r.approval_options), "questions": questions})
}

fn snapshot(key: &str, value: Value) -> ControlResponse {
    ControlResponse {
        status: Some([(key.to_owned(), value)].into_iter().collect()),
        ..ControlResponse::ok_empty()
    }
}

impl SocketServer {
    pub(super) fn dispatch_agent(
        &self,
        req: &ControlRequest,
    ) -> Result<ControlResponse, LocalError> {
        match req.cmd.as_str() {
            "rpc_ui" => {
                let input = req
                    .ui
                    .as_ref()
                    .ok_or_else(|| LocalError::invalid("ui required"))?;
                return Ok(snapshot("ui", self.backend.ui(&req.id, &req.conv, input)?));
            }
            "media_get" => {
                let data = STANDARD
                    .decode(&req.chunk)
                    .map_err(|_| LocalError::invalid("invalid chunk"))?;
                let frame = crate::frames::GetMediaRequest::decode(&data)
                    .map_err(|_| LocalError::invalid("invalid media request"))?;
                let response = self.backend.get_media(&frame)?;
                return Ok(snapshot("chunk", STANDARD.encode(response.encode()).into()));
            }
            "tools" => {
                let tools: Vec<_> = self.backend.hello_info("docklet").tools.into_iter().map(|t|
                    json!({"name":t.name, "installed":t.installed, "structured_history":t.structured_history})
                ).collect();
                return Ok(snapshot("tools", Value::Array(tools)));
            }
            "workspaces" => {
                let roots: Vec<_> = self
                    .backend
                    .hello_info("docklet")
                    .workspaces
                    .into_iter()
                    .map(|w| json!({"name":w.name, "cwd":w.cwd}))
                    .collect();
                return Ok(snapshot("workspaces", Value::Array(roots)));
            }
            "files" => {
                if req.cwd.trim().is_empty() {
                    return Err(LocalError::invalid("cwd required"));
                }
                let page = self.backend.list_files(&ListFilesRequest {
                    cwd: req.cwd.clone(),
                    query: req.query.clone(),
                    limit: req.limit,
                    ..Default::default()
                })?;
                let entries: Vec<_> = page
                    .files
                    .iter()
                    .map(|f| {
                        json!({
                            "rel_path": f.rel_path, "is_dir":f.is_dir, "size_bytes": f.size_bytes
                        })
                    })
                    .collect();
                return Ok(snapshot(
                    "files",
                    json!({"root_cwd":page.root_cwd,"entries":entries,"truncated":page.truncated}),
                ));
            }
            _ => {}
        }
        if req.id.trim().is_empty() || req.conv.trim().is_empty() {
            return Err(LocalError::invalid("id and conv required"));
        }
        let handle = self
            .backend
            .rpc_session(&req.id)
            .filter(|h| h.is_live() && h.conversation_id() == req.conv)
            .ok_or_else(|| LocalError::not_found("session ended or conversation changed"))?;
        match req.cmd.as_str() {
            "media_upload" => {
                let data = STANDARD
                    .decode(&req.chunk)
                    .map_err(|_| LocalError::invalid("invalid chunk"))?;
                let frame = crate::frames::UploadMediaRequest::decode(&data)
                    .map_err(|_| LocalError::invalid("invalid upload request"))?;
                if frame.session_id != req.id || frame.data.is_empty() {
                    return Err(LocalError::invalid("invalid upload target or empty chunk"));
                }
                let response = self.backend.upload_media("docklet-local", &frame)?;
                return Ok(snapshot("chunk", STANDARD.encode(response.encode()).into()));
            }
            "rpc_interrupt" => self.backend.interrupt_session(&req.id, Some(&req.conv))?,
            "rpc_respond" => {
                if req
                    .reply
                    .as_ref()
                    .is_some_and(|v| v.to_string().len() > self.backend.max_input_bytes())
                {
                    return Err(LocalError::invalid("reply exceeds input limit"));
                }
                let _permit = self.reserve_rpc(&req.id, false)?;
                self.backend
                    .respond_runtime_request(&response(req)?, Some(&req.conv))?;
            }
            "rpc_requests" => {
                let items = handle.pending_requests().iter().map(request_json).collect();
                return Ok(snapshot("requests", Value::Array(items)));
            }
            "rpc_config" => {
                let c = handle.config();
                let models: Vec<_> = c.available_models.iter().map(|m| json!({
                    "id":m.id,"name":m.name,"provider":m.provider,"thinking_levels":m.thinking_levels
                })).collect();
                return Ok(snapshot(
                    "config",
                    json!({
                        "model":c.model, "thinking_level":c.thinking_level, "runtime_mode":c.runtime_mode.value(),
                        "is_running":c.is_running, "supports_interrupt":c.supports_interrupt,
                        "supports_steer":c.supports_steer,"turn_started_unix_ms":c.turn_started_unix_ms,
                        "available_models":models,"available_thinking_levels":c.available_thinking_levels
                    }),
                ));
            }
            "rpc_commands" => {
                let commands = self.backend.list_commands(&ListCommandsRequest {
                    session_id: req.id.clone(),
                    ..Default::default()
                })?;
                let items = commands.iter().map(|c| json!({
                    "name":c.name,"description":c.description,"args_hint":c.args_hint,"source":c.source.value()
                })).collect();
                return Ok(snapshot("commands", Value::Array(items)));
            }
            _ => return Err(LocalError::unsupported("unsupported agent command")),
        }
        Ok(ControlResponse::ok_empty())
    }
}
