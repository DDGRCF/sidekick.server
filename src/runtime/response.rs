//! 运行时问题建模与单次答复。每个 Agent 单独串行化答复，写管道时不持驱动锁。
use super::{AgentSession, RuntimeError, lock};
use crate::frames::{
    RespondRuntimeRequestResponse as Reply, RuntimeAnswer, RuntimeQuestion, RuntimeRequest,
    RuntimeRequestKind as Kind, RuntimeRequestOption as OptionItem,
};
use serde_json::Value;
use std::collections::HashSet;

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

fn valid(req: &RuntimeRequest, reply: &Reply) -> bool {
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
        let _guard = lock(&self.responding);
        let pending = self
            .inner
            .pending_request(id)
            .ok_or(ResponseError::Missing)?;
        if !valid(&pending, reply) {
            return Err(ResponseError::Invalid);
        }
        let line = self
            .with_driver(|d| d.encode_response(&pending, reply))
            .ok_or(ResponseError::Unsupported)?;
        self.write_raw(&line).map_err(ResponseError::Write)?;
        self.with_driver(|d| d.finish_response(id));
        self.inner.resolve_request(id, now_ms);
        Ok(())
    }
}
