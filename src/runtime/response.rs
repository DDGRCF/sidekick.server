//! 运行时问题建模与单次答复。每个 Agent 单独串行化答复，写管道时不持驱动锁。
use super::{AgentSession, RuntimeError, lock};
use crate::frames::{
    RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeQuestion, RuntimeRequest,
    RuntimeRequestKind as Kind, RuntimeRequestOption as OptionItem,
};
use crate::inline_questions;
use serde_json::{Value, json};
use std::collections::HashSet;

// Keep the original deadline on subscription replay, even after a disconnect.
pub(super) fn timed_detail(input: &Value, timeout: &Value, now_ms: i64) -> String {
    let mut detail = input.clone();
    if let Some(fields) = detail.as_object_mut() {
        fields.remove("sidekickDeadlineMs");
        if let Some(end) = timeout
            .as_i64()
            .filter(|ms| *ms > 0)
            .and_then(|ms| now_ms.checked_add(ms))
        {
            fields.insert("sidekickDeadlineMs".into(), end.into());
        }
    }
    detail.to_string()
}

pub(super) fn deadline(request: &RuntimeRequest) -> Option<i64> {
    if !request.detail.contains("sidekickDeadlineMs") {
        return None;
    }
    serde_json::from_str::<Value>(&request.detail).ok()?["sidekickDeadlineMs"].as_i64()
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}

pub(super) fn describe(input: &Value, question: bool, claude: bool) -> RuntimeRequest {
    let mut req = RuntimeRequest {
        kind: Kind::Approval,
        dismissible: true,
        ..Default::default()
    };
    if !question {
        req.approval_options = [("accept", "允许"), ("decline", "拒绝")]
            .into_iter()
            .filter(|(id, _)| {
                input["availableDecisions"]
                    .as_array()
                    .is_none_or(|choices| choices.iter().any(|c| c.as_str() == Some(*id)))
            })
            .map(|(id, label)| OptionItem {
                id: id.into(),
                label: label.into(),
                ..Default::default()
            })
            .collect();
        return req;
    }
    req.kind = Kind::UserInput;
    for q in input["questions"].as_array().into_iter().flatten() {
        let question = text(q, "question");
        let id = if claude {
            question.clone()
        } else {
            text(q, "id")
        };
        let options: Vec<_> = q["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| {
                let label = text(o, "label");
                (!label.is_empty()).then(|| OptionItem {
                    id: label.clone(),
                    label,
                    description: text(o, "description"),
                    preview: text(o, "preview"),
                })
            })
            .collect();
        req.questions.push(RuntimeQuestion {
            id,
            header: text(q, "header"),
            question,
            multi_select: q["multiSelect"] == true,
            allow_custom_answer: claude || options.is_empty() || q["isOther"] == true,
            options,
        });
    }
    req
}

pub(super) fn values(answer: &RuntimeAnswer) -> Vec<String> {
    let mut values = answer.selected_values.clone();
    if !answer.custom_text.trim().is_empty() {
        values.push(answer.custom_text.trim().to_owned());
    }
    values
}

pub(super) fn codex_answers(reply: &Reply) -> Value {
    let mut answers = serde_json::Map::new();
    if let Reply::Answers(a) = reply {
        for item in &a.items {
            answers.insert(item.question_id.clone(), json!({"answers":values(item)}));
        }
    }
    json!({"answers":answers})
}

pub(super) fn valid(req: &RuntimeRequest, reply: &Reply) -> bool {
    match reply {
        Reply::Cancel(_) => true,
        Reply::Approval(a) => {
            req.kind == Kind::Approval
                && !a.decision.is_empty()
                && req.approval_options.iter().any(|o| o.id == a.decision)
        }
        Reply::Answers(answers) => {
            let mut seen = HashSet::new();
            req.kind == Kind::UserInput
                && !answers.items.is_empty()
                && answers.items.len() == req.questions.len()
                && answers.items.iter().all(|a| {
                    let Some(q) = req.questions.iter().find(|q| q.id == a.question_id) else {
                        return false;
                    };
                    let custom = !a.custom_text.trim().is_empty();
                    let count = a.selected_values.len() + usize::from(custom);
                    !q.id.is_empty()
                        && seen.insert(&q.id)
                        && count > 0
                        && (q.multi_select || count == 1)
                        && (!custom || q.allow_custom_answer)
                        && a.selected_values.iter().collect::<HashSet<_>>().len()
                            == a.selected_values.len()
                        && a.selected_values
                            .iter()
                            .all(|v| q.options.iter().any(|opt| opt.id == *v))
                })
        }
    }
}

pub(crate) enum ResponseError {
    Missing,
    Invalid,
    Unsupported,
    Write(RuntimeError),
}

impl AgentSession {
    pub(super) fn respond_decision(&self, id: &str, decision: &str) -> Result<(), RuntimeError> {
        let reply = if decision == "cancel" {
            Reply::Cancel(Default::default())
        } else {
            Reply::Approval(crate::frames::RuntimeApproval {
                decision: decision.into(),
                feedback: String::new(),
            })
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        self.respond_once(id, &reply, now).map_err(|err| match err {
            ResponseError::Write(err) => err,
            ResponseError::Missing => RuntimeError::Unsupported(format!("unknown request {id}")),
            ResponseError::Invalid | ResponseError::Unsupported => {
                RuntimeError::Unsupported("invalid runtime decision".into())
            }
        })
    }

    pub(crate) fn respond_once(
        &self,
        id: &str,
        reply: &Reply,
        now_ms: i64,
    ) -> Result<(), ResponseError> {
        if id.starts_with(super::a2ui::PREFIX) {
            return self.respond_ui(id, reply, now_ms);
        }
        let _guard = lock(&self.responding);
        let pending = self
            .inner
            .pending_request(id)
            .ok_or(ResponseError::Missing)?;
        if deadline(&pending).is_some_and(|end| now_ms >= end) {
            self.with_driver(|d| d.finish_response(id));
            self.inner.resolve_request(id, now_ms);
            return Err(ResponseError::Missing);
        }
        if !valid(&pending, reply) {
            return Err(ResponseError::Invalid);
        }
        let codex_question = pending.kind == Kind::UserInput
            && self.with_driver(|d| {
                d.as_any_mut()
                    .is_some_and(|any| any.is::<super::codex::CodexDriver>())
            });
        if codex_question && id.starts_with(inline_questions::ASYNC) {
            if let Reply::Answers(_) = reply {
                let text =
                    inline_questions::async_input(&pending, &codex_answers(reply)["answers"]);
                self.send_codex_answer(&text)?;
            }
        } else {
            let line = self
                .with_driver(|d| d.encode_response(&pending, reply))
                .ok_or(ResponseError::Unsupported)?;
            self.write_raw(&line).map_err(ResponseError::Write)?;
        }
        if codex_question
            || (pending.kind == Kind::UserInput && pending.tool_name == "request_user_input")
        {
            let output = if matches!(reply, Reply::Cancel(_)) {
                "已取消".into()
            } else {
                codex_answers(reply).to_string()
            };
            self.inner.apply_runtime_message(
                crate::frames::Message {
                    id: format!("{id}-result"),
                    role: crate::frames::Role::Tool,
                    parts: vec![inline_questions::result(id, output)],
                    ..Default::default()
                },
                now_ms,
            );
        }
        self.with_driver(|d| d.finish_response(id));
        self.inner.resolve_request(id, now_ms);
        Ok(())
    }

    // 输入与压缩共用同一闸门。读线程不取此锁，等待确认前已释放驱动锁。
    fn send_codex_answer(&self, text: &str) -> Result<(), ResponseError> {
        let _input = lock(&self.input_gate);
        if lock(&self.compact_batch).is_some() {
            return Err(ResponseError::Unsupported);
        }
        let id = self.next_request_id();
        let line = self
            .with_driver(|d| {
                d.as_any_mut()?
                    .downcast_mut::<super::codex::CodexDriver>()?
                    .answer_line(id, text)
            })
            .ok_or(ResponseError::Unsupported)?;
        let ack = self
            .rpc_request(&line, id, std::time::Duration::from_secs(10))
            .map_err(ResponseError::Write)?;
        if ack.get("error").is_some() || ack.get("result").is_none() {
            return Err(ResponseError::Write(RuntimeError::Unsupported(
                "Codex 未接受回答，请重试".into(),
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{Part, Role, RuntimeAnswers};
    use crate::runtime::{ChildProcess, LaunchSpec, codex::CodexDriver};
    use std::io::Write;
    use std::sync::mpsc;

    struct Pipe(std::io::PipeWriter, mpsc::Sender<Value>);
    impl ChildProcess for Pipe {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            let v: Value = serde_json::from_str(line).map_err(|_| RuntimeError::Closed)?;
            if v.get("method").is_some() {
                writeln!(self.0, "{}", json!({"id":v["id"],"result":{}}))
                    .map_err(|_| RuntimeError::Closed)?;
            }
            self.1.send(v).map_err(|_| RuntimeError::Closed)
        }
        fn kill(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }
    }
    #[test]
    fn agy_form_is_answered_once_without_a_new_prompt() -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime::acp::{AcpDriver, AcpSpec};
        let (read, write) = std::io::pipe()?;
        let (tx, rx) = mpsc::channel();
        let mut driver = AcpDriver::new(AcpSpec::ANTIGRAVITY);
        driver.set_session_id("test");
        let agent = AgentSession::start(
            LaunchSpec {
                sid: "agy test 12345678".into(),
                tool: "antigravity".into(),
                cwd: "/tmp".into(),
                instance_id: "12345678".into(),
                resume_conversation: "test".into(),
                initial_messages: vec![],
                now_ms: 1,
            },
            Box::new(driver),
            Box::new(Pipe(write, tx)),
            Box::new(std::io::BufReader::new(read)),
        );
        let form = json!({"method":"elicitation/create","id":"ask-1","params":{
            "sessionId":"test","mode":"form","message":"Select a client",
            "requestedSchema":{"type":"object","properties":{"q1":{"type":"string","enum":["A","B"]}}}
        }});
        agent.apply(agent.with_driver(|d| d.on_json(form, 2)), 2);
        let pending = agent.session().pending_requests();
        let [request] = pending.as_slice() else {
            return Err("expected one pending question".into());
        };
        let answer = |value: &str| {
            Reply::Answers(RuntimeAnswers {
                items: vec![RuntimeAnswer {
                    question_id: "q1".into(),
                    selected_values: vec![value.into()],
                    ..Default::default()
                }],
            })
        };
        let id = &request.request_id;
        assert!(matches!(
            agent.respond_once(id, &answer("bad"), 3),
            Err(ResponseError::Invalid)
        ));
        assert!(agent.respond_once(id, &answer("A"), 4).is_ok());
        assert!(agent.session().pending_requests().is_empty());
        assert!(matches!(
            agent.respond_once(id, &answer("B"), 5),
            Err(ResponseError::Missing)
        ));
        assert_eq!(
            rx.try_recv()?,
            json!({"jsonrpc":"2.0","id":"ask-1","result":{"action":"accept","content":{"q1":"A"}}})
        );
        assert!(rx.try_recv().is_err());
        agent.close("test finished");
        Ok(())
    }

    #[test]
    fn codex_answers_keep_the_question_anchor() -> Result<(), Box<dyn std::error::Error>> {
        let (read, write) = std::io::pipe()?;
        let (tx, rx) = mpsc::channel();
        let mut driver = CodexDriver::default();
        driver.set_thread_id("thread");
        let agent = AgentSession::start(
            LaunchSpec {
                sid: "codex test 12345678".into(),
                tool: "codex".into(),
                cwd: "/tmp".into(),
                instance_id: "12345678".into(),
                resume_conversation: "thread".into(),
                initial_messages: vec![],
                now_ms: 1,
            },
            Box::new(driver),
            Box::new(Pipe(write, tx)),
            Box::new(std::io::BufReader::new(read)),
        );
        let emit = |value| agent.apply(agent.with_driver(|d| d.on_json(value, 2)), 2);
        let reply = Reply::Answers(RuntimeAnswers {
            items: vec![RuntimeAnswer {
                question_id: "q1".into(),
                selected_values: vec!["A".into()],
                ..Default::default()
            }],
        });
        let async_item = json!({"type":"agentMessage","id":"item","text":"intro","questions":[{"title":"Choose","options":["A","B"]}]});
        emit(json!({"method":"item/completed","params":{"item":async_item}}));
        assert!(agent.respond_once("codex-async-item", &reply, 3).is_ok());
        assert!(matches!(
            agent.respond_once("codex-async-item", &reply, 3),
            Err(ResponseError::Missing)
        ));
        let start = rx.try_recv()?;
        assert_eq!(start["method"], "turn/start");
        let mut history = crate::history::codex::CodexState::default();
        let mut original = async_item;
        original["type"] = json!("message");
        original["role"] = json!("assistant");
        original["content"] = json!("intro");
        for payload in [
            original,
            json!({"type":"message","role":"user","content":start["params"]["input"]}),
        ] {
            history.consume(&json!({"type":"response_item","payload":payload}).to_string())?;
        }
        assert_eq!(history.parsed.msgs[1].role, Role::Tool);
        emit(json!({"method":"turn/started","params":{"turn":{"id":"active"}}}));
        emit(
            json!({"method":"item/completed","params":{"item":{"type":"agentMessage","id":"another","questions":[{"title":"Choose","options":["A"]}]}}}),
        );
        assert!(agent.respond_once("codex-async-another", &reply, 4).is_ok());
        let steer = rx.try_recv()?;
        assert_eq!(steer["method"], "turn/steer");
        assert_eq!(steer["params"]["expectedTurnId"], "active");
        emit(
            json!({"method":"item/tool/requestUserInput","id":12,"params":{"questions":[{"id":"q1","question":"Choose","options":[{"label":"A"}]}]}}),
        );
        assert!(agent.respond_once("codex-12", &reply, 5).is_ok());
        let response = rx.try_recv()?;
        assert_eq!(response["id"], 12);
        assert_eq!(response["result"]["answers"]["q1"]["answers"], json!(["A"]));
        let messages = agent.session().messages(0, 20);
        assert_eq!(messages.len(), 6);
        for pair in messages.as_chunks::<2>().0 {
            assert_eq!((pair[0].role, pair[1].role), (Role::Assistant, Role::Tool));
            assert!(
                matches!((pair[0].parts.last(),pair[1].parts.first()),(Some(Part::ToolCall(c)),Some(Part::ToolResult(r))) if c.call_id==r.call_id)
            );
        }
        agent.close("done");
        Ok(())
    }
}
