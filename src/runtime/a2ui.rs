//! 本地工具定义的 A2UI 界面。每个 Agent 仅一个槽，持有槽锁时只访问会话状态。
//! 票据只返回本地调用者，手机仅见公开界面编号。每次替换使用新的答复编号。
mod layout;
use super::{
    AgentSession, lock, question_timer,
    response::{self, ResponseError},
};
use crate::frames::{RespondRuntimeRequestResponse as Reply, RuntimeRequest, RuntimeRequestKind};
use crate::local_rpc::LocalError as Error;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};

const ACTION: &str = "_action";
const RESULT_GRACE_MS: i64 = 30_000;
const CATALOG: &str = "https://a2ui.org/specification/v0_9/catalogs/basic/catalog.json";
pub(super) const PREFIX: &str = "docklet-ui-";
type Result<T> = std::result::Result<T, Error>;

pub(super) struct Surface {
    conv: String,
    ticket: String,
    id: String,
    revision: u32,
    deadline: i64,
    events: HashMap<String, String>,
    result: Option<Value>,
    read: bool,
}

fn token() -> Result<String> {
    crate::auth::tokens::random_code(32, "0123456789abcdef")
        .map_err(|_| Error::internal("cannot allocate UI identity"))
}
fn stale() -> Error {
    Error::not_found("unknown, expired or superseded surface")
}
impl Surface {
    fn request(&self) -> String {
        format!("{PREFIX}{}-{}", self.id, self.revision)
    }
    fn state(&self) -> Value {
        json!({"surfaceId":self.id,"revision":self.revision,"ticket":self.ticket,"deadlineMs":self.deadline,
            "state":if self.result.is_none(){"pending"}else if self.result.as_ref().is_some_and(Value::is_null){"cancelled"}else{"answered"},
            "event":self.result})
    }
    fn message(&self, components: &Value, layout: layout::Layout) -> RuntimeRequest {
        let detail = json!({"sidekickDeadlineMs":self.deadline,"isBlocking":false,"a2ui":[
          {"version":"v0.9.1","createSurface":{"surfaceId":self.id,"catalogId":CATALOG}},
          {"version":"v0.9.1","updateComponents":{"surfaceId":self.id,"components":components}}
        ]});
        RuntimeRequest {
            request_id: self.request(),
            kind: RuntimeRequestKind::UserInput,
            title: layout.title,
            tool_name: "docklet.a2ui".into(),
            detail: detail.to_string(),
            questions: layout.questions,
            dismissible: true,
            ..Default::default()
        }
    }
}

struct UiOnly;
impl super::driver::Driver for UiOnly {
    fn encode_prompt(&mut self, _: &str) -> Option<String> {
        None
    }
}

impl AgentSession {
    // 无进程、无磁盘历史、无可授权工作目录，只有待答事件和一次性回执。
    pub(crate) fn ui_only(sid: &str, conv: &str, instance: &str, now: i64) -> Arc<Self> {
        let session = crate::session::SingleSession::new(
            crate::session::SessionSpec {
                sid: sid.into(),
                tool: "docklet-ui".into(),
                instance_id: instance.into(),
                conversation_id: conv.into(),
                ..Default::default()
            },
            now,
        );
        Self::allocate(Arc::new(session), Box::new(UiOnly), None)
    }

    pub(crate) fn owns_ui(&self, ticket: &str) -> bool {
        lock(&self.surface)
            .as_ref()
            .is_some_and(|s| s.ticket == ticket)
    }
    fn ui_message(&self, s: &Surface, components: &Value, layout: layout::Layout, now: i64) {
        if self.inner.tool() == "docklet-ui" {
            self.inner
                .set_native_title(&format!("Docklet · {}", layout.title));
        }
        self.inner.open_request(s.message(components, layout), now);
    }

    pub(crate) fn ui(self: &Arc<Self>, conv: &str, input: &Value, now: i64) -> Result<Value> {
        if input.to_string().len() > 32768 {
            return Err(Error::invalid("UI exceeds 32 KiB"));
        }
        let mut slot = lock(&self.surface);
        if self.is_closed() || conv.is_empty() || self.inner.conversation_id() != conv {
            return Err(stale());
        }
        if let Some(old) = slot.as_ref().filter(|s| {
            (if s.result.is_some() {
                s.deadline.saturating_add(RESULT_GRACE_MS)
            } else {
                s.deadline
            }) <= now
                || s.conv != conv
        }) {
            if old.result.is_none() {
                self.inner.resolve_request(&old.request(), now);
            }
            *slot = None;
            if self.inner.tool() == "docklet-ui" {
                self.close_with_reason("surface expired", now);
                return Err(stale());
            }
        }
        let op = input["op"].as_str().unwrap_or_default();
        let components = &input["components"];
        if op == "open" {
            layout::keys(input, &["op", "components", "timeoutMs"])?;
            if slot.as_ref().is_some_and(|s| !s.read) {
                return Err(Error::unavailable("surface busy or unread result"));
            }
            let timeout = match input.get("timeoutMs") {
                None => 300_000,
                Some(ms) => ms
                    .as_i64()
                    .filter(|ms| (1000..=900_000).contains(ms))
                    .ok_or_else(|| Error::invalid("invalid UI timeout"))?,
            };
            let mut layout = layout::parse(components)?;
            let surface = Surface {
                conv: conv.into(),
                ticket: token()?,
                id: token()?,
                revision: 1,
                deadline: now.saturating_add(timeout),
                events: std::mem::take(&mut layout.events),
                result: None,
                read: false,
            };
            if !question_timer::schedule_ui(self, surface.id.clone(), surface.deadline, now) {
                return Err(Error::unavailable("UI timer busy"));
            }
            let state = surface.state();
            self.ui_message(&surface, components, layout, now);
            *slot = Some(surface);
            return Ok(state);
        }
        let s = slot
            .as_mut()
            .filter(|s| input["ticket"] == s.ticket && input["revision"] == s.revision)
            .ok_or_else(stale)?;
        if op == "update" && s.result.is_none() {
            layout::keys(input, &["op", "ticket", "revision", "components"])?;
            let mut layout = layout::parse(components)?;
            let previous = s.request();
            s.revision = s.revision.checked_add(1).ok_or_else(stale)?;
            s.events = std::mem::take(&mut layout.events);
            self.inner.resolve_request(&previous, now);
            self.ui_message(s, components, layout, now);
            return Ok(s.state());
        }
        layout::keys(input, &["op", "ticket", "revision"])?;
        match op {
            "poll" => {
                s.read = s.result.is_some();
                Ok(s.state())
            }
            "close" => {
                if s.result.is_none() {
                    self.inner.resolve_request(&s.request(), now);
                }
                *slot = None;
                Ok(json!({"state":"closed"}))
            }
            _ => Err(Error::invalid("invalid UI operation or already answered")),
        }
    }

    pub(super) fn respond_ui(
        &self,
        id: &str,
        reply: &Reply,
        now: i64,
    ) -> std::result::Result<(), ResponseError> {
        let mut slot = lock(&self.surface);
        let s = slot
            .as_mut()
            .filter(|s| {
                s.request() == id
                    && s.result.is_none()
                    && now < s.deadline
                    && !self.is_closed()
                    && self.inner.conversation_id() == s.conv
            })
            .ok_or(ResponseError::Missing)?;
        let req = self
            .inner
            .pending_request(id)
            .ok_or(ResponseError::Missing)?;
        if !response::valid(&req, reply) {
            return Err(ResponseError::Invalid);
        }
        s.result = Some(match reply {
            Reply::Cancel(_) => Value::Null,
            Reply::Answers(answers) => {
                let button = answers
                    .items
                    .iter()
                    .find(|a| a.question_id == ACTION)
                    .and_then(|a| a.selected_values.first())
                    .ok_or(ResponseError::Invalid)?;
                let name = s.events.get(button).ok_or(ResponseError::Invalid)?;
                let mut context = serde_json::Map::new();
                for a in answers.items.iter().filter(|a| a.question_id != ACTION) {
                    if a.custom_text.len() > 4096 {
                        return Err(ResponseError::Invalid);
                    }
                    context.insert(
                        a.question_id.clone(),
                        if a.selected_values.is_empty() {
                            json!(a.custom_text)
                        } else {
                            json!(a.selected_values)
                        },
                    );
                }
                json!({"version":"v0.9.1","action":{"surfaceId":s.id,"sourceComponentId":button,"name":name,
                    "timestamp":crate::logging::format_rfc3339_utc(now),"context":context}})
            }
            _ => return Err(ResponseError::Invalid),
        });
        self.inner.resolve_request(id, now);
        Ok(())
    }

    pub(super) fn has_ui(&self, key: &str) -> bool {
        lock(&self.surface).as_ref().is_some_and(|s| s.id == key)
    }
    pub(super) fn expire_ui(self: &Arc<Self>, key: &str, now: i64) {
        let mut slot = lock(&self.surface);
        if let Some(s) = slot.as_ref().filter(|s| s.id == key) {
            // A reply submitted just before expiry must survive the next local poll.
            if s.result.is_some()
                && now == s.deadline
                && question_timer::schedule_ui(
                    self,
                    key.into(),
                    now.saturating_add(RESULT_GRACE_MS),
                    now,
                )
            {
                return;
            }
            if s.result.is_none() {
                self.inner.resolve_request(&s.request(), now);
            }
            *slot = None;
            if self.inner.tool() == "docklet-ui" {
                self.close_with_reason("surface expired", now);
            }
        }
    }
    pub(crate) fn cancel_ui(&self, now: i64) {
        let mut slot = lock(&self.surface);
        if let Some(s) = slot.as_mut().filter(|s| s.result.is_none()) {
            s.result = Some(Value::Null);
            self.inner.resolve_request(&s.request(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{RuntimeAnswer, RuntimeAnswers};
    use crate::runtime::{ChildProcess, LaunchSpec, RuntimeError, codex::CodexDriver};

    struct Pipe(std::io::PipeWriter);
    impl ChildProcess for Pipe {
        fn write_line(&mut self, _: &str) -> std::result::Result<(), RuntimeError> {
            let _keep_alive = &self.0;
            Ok(())
        }
        fn kill(&mut self) -> std::result::Result<(), RuntimeError> {
            Ok(())
        }
    }
    type Test = std::result::Result<(), Box<dyn std::error::Error>>;
    const EXAMPLE: &str = include_str!("../../tests/data/a2ui.json");

    #[test]
    fn rejects_unsafe_or_ambiguous_layouts() -> Test {
        let example: Value = serde_json::from_str(EXAMPLE)?;
        let original = &example["components"];
        for (i, k, v) in [
            (0, "children", json!(["root"])),
            (1, "component", json!("WebView")),
            (2, "id", json!("scope")),
            (3, "value", json!({"path":"/branch"})),
            (5, "label", json!({"call":"read"})),
            (7, "action", json!({"functionCall":{"call":"exec"}})),
            (9, "child", json!("runLabel")),
        ] {
            let mut nodes = original.clone();
            nodes[i][k] = v;
            assert!(
                layout::parse(&nodes).is_err(),
                "node {i} must reject invalid {k}"
            );
        }
        Ok(())
    }

    #[test]
    fn action_is_bound_to_ticket_revision_and_conversation() -> Test {
        let (read, write) = std::io::pipe()?;
        let agent = AgentSession::start(
            LaunchSpec {
                sid: "test".into(),
                tool: "codex".into(),
                cwd: "/tmp".into(),
                instance_id: "test".into(),
                resume_conversation: "c".into(),
                initial_messages: vec![],
                now_ms: 1,
            },
            Box::new(CodexDriver::default()),
            Box::new(Pipe(write)),
            Box::new(std::io::BufReader::new(read)),
        );
        let open: Value = serde_json::from_str(EXAMPLE)?;
        assert!(agent.ui("wrong", &open, 1).is_err());
        let state = agent.ui("c", &open, 2)?;
        assert!(agent.ui("c", &open, 3).is_err());
        let old = agent
            .inner
            .pending_requests()
            .pop()
            .ok_or("missing UI request")?;
        assert!(
            !old.detail
                .contains(state["ticket"].as_str().ok_or("missing ticket")?)
        );
        let mut update = json!({"op":"update","ticket":state["ticket"],"revision":1,"components":open["components"]});
        update["components"][1]["text"] = json!("第二版");
        agent.ui("c", &update, 4)?;
        assert!(agent.ui("c", &update, 5).is_err());
        let next = agent
            .inner
            .pending_requests()
            .pop()
            .ok_or("missing revision")?;
        assert_eq!(next.title, "第二版");
        let reply = |button: &str| {
            Reply::Answers(RuntimeAnswers {
                items: vec![
                    RuntimeAnswer {
                        question_id: "scope".into(),
                        selected_values: vec!["files".into()],
                        ..Default::default()
                    },
                    RuntimeAnswer {
                        question_id: "branch".into(),
                        custom_text: "main".into(),
                        ..Default::default()
                    },
                    RuntimeAnswer {
                        question_id: ACTION.into(),
                        selected_values: vec![button.into()],
                        ..Default::default()
                    },
                ],
            })
        };
        assert!(
            agent
                .respond_once(&old.request_id, &reply("save"), 6)
                .is_err()
        );
        assert!(
            agent
                .respond_once(&next.request_id, &reply("fake"), 7)
                .is_err()
        );
        assert!(
            agent
                .respond_once(&next.request_id, &reply("save"), 8)
                .is_ok()
        );
        assert!(
            agent
                .respond_once(&next.request_id, &reply("run"), 9)
                .is_err()
        );
        assert!(agent.inner.pending_requests().is_empty());
        assert!(agent.ui("c", &open, 10).is_err());
        let poll = json!({"op":"poll","ticket":state["ticket"],"revision":2});
        assert!(
            agent
                .ui("c", &json!({"op":"poll","ticket":"bad","revision":2}), 11)
                .is_err()
        );
        let event = agent.ui("c", &poll, 12)?;
        assert_eq!(event["event"]["action"]["name"], "draft");
        assert_eq!(
            event["event"]["action"]["context"],
            json!({"scope":["files"],"branch":"main"})
        );
        assert_eq!(event, agent.ui("c", &poll, 13)?);
        let fresh = agent.ui("c", &open, 14)?;
        assert!(agent.ui("c", &poll, 15).is_err());
        let pending = agent
            .inner
            .pending_requests()
            .pop()
            .ok_or("missing new request")?;
        let end = fresh["deadlineMs"].as_i64().ok_or("missing deadline")?;
        assert!(
            agent
                .respond_once(&pending.request_id, &reply("run"), end)
                .is_err()
        );
        agent.expire_ui(fresh["surfaceId"].as_str().ok_or("missing id")?, end);
        assert!(agent.inner.pending_requests().is_empty());
        agent.close("test");
        Ok(())
    }
}
