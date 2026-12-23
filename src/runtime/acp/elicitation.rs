//! ACP 表单。答案只回复发起提问的 RPC，不进入 prompt 队列。
use super::{AcpDriver, AcpSpec};
use crate::frames::{
    RespondRuntimeRequestResponse as Reply, RuntimeQuestion, RuntimeRequest, RuntimeRequestKind,
    RuntimeRequestOption,
};
use crate::runtime::DriverEvent;
use serde_json::{Value, json};

fn options(schema: &Value) -> Option<Vec<RuntimeRequestOption>> {
    let choices = schema
        .get("oneOf")
        .or_else(|| schema.get("anyOf"))
        .or_else(|| schema.get("enum"));
    let Some(choices) = choices else {
        return Some(Vec::new());
    };
    let values = choices.as_array()?;
    if !(1..=128).contains(&values.len()) {
        return None;
    }
    let mut result = Vec::new();
    for (index, item) in values.iter().enumerate() {
        let id = item.as_str().or_else(|| item["const"].as_str())?;
        if id.trim().is_empty() || result.iter().any(|o: &RuntimeRequestOption| o.id == id) {
            return None;
        }
        let label = item["title"]
            .as_str()
            .or_else(|| schema["enumNames"][index].as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(id);
        result.push(RuntimeRequestOption {
            id: id.into(),
            label: label.into(),
            description: item["description"].as_str().unwrap_or_default().into(),
            ..Default::default()
        });
    }
    Some(result)
}

fn questions(params: &Value, agy: bool) -> Option<Vec<RuntimeQuestion>> {
    if params.get("mode").is_some_and(|mode| mode != "form") {
        return None;
    }
    let schema = &params["requestedSchema"];
    if schema["type"] != "object" {
        return None;
    }
    let fields = schema["properties"].as_object()?;
    if !(1..=64).contains(&fields.len()) {
        return None;
    }
    let mut result = Vec::new();
    for (id, field) in fields {
        if id.trim().is_empty() {
            return None;
        }
        if agy
            && let Some(base) = id.strip_suffix("_other")
            && fields.contains_key(base)
        {
            if field["type"] != "string" {
                return None;
            }
            continue;
        }
        let multi_select = field["type"] == "array";
        let items = if multi_select { &field["items"] } else { field };
        if items.get("type").is_some_and(|kind| kind != "string") {
            return None;
        }
        let options = options(items)?;
        if options.is_empty() && (multi_select || items["type"] != "string") {
            return None;
        }
        let question = [
            field["title"].as_str(),
            field["description"].as_str(),
            params["message"].as_str(),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .unwrap_or(id);
        result.push(RuntimeQuestion {
            id: id.clone(),
            question: question.to_owned(),
            allow_custom_answer: options.is_empty()
                || agy && fields.contains_key(&format!("{id}_other")),
            multi_select,
            options,
            ..Default::default()
        });
    }
    if result.is_empty() {
        return None;
    }
    // serde_json 默认按键名字典序迭代，q10 应排在 q9 后面。
    result.sort_by_key(|q| {
        q.id.strip_prefix('q')
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    Some(result)
}

impl AcpDriver {
    pub(super) fn handle_form(&mut self, value: &Value, events: &mut Vec<DriverEvent>) {
        let id = &value["id"];
        if !(id.is_string() || id.is_number()) {
            return;
        }
        let params = &value["params"];
        if self.forms.values().any(|pending| pending == id) {
            return;
        }
        let Some(questions) = questions(params, self.spec == AcpSpec::ANTIGRAVITY)
            .filter(|_| !self.loading_history && !self.between_prompts && self.forms.len() < 16)
        else {
            events.push(DriverEvent::DeclineElicitation(id.clone()));
            return;
        };
        self.accept_input(events);
        self.form_seq += 1;
        let request_id = format!("acp-form-{}", self.form_seq);
        self.forms.insert(request_id.clone(), id.clone());
        events.push(DriverEvent::Request(Box::new(RuntimeRequest {
            request_id,
            kind: RuntimeRequestKind::UserInput,
            tool_name: "ask_question".into(),
            title: params["message"].as_str().unwrap_or_default().into(),
            questions,
            dismissible: true,
            ..Default::default()
        })));
    }

    pub(super) fn form_response(&self, request: &RuntimeRequest, reply: &Reply) -> Option<String> {
        let id = self.forms.get(&request.request_id)?;
        let result = match reply {
            Reply::Cancel(_) => json!({"action":"cancel"}),
            Reply::Approval(_) => return None,
            Reply::Answers(answers) => {
                // respond_once 已校验题目、选项、数量和自定义输入权限。
                let mut content = serde_json::Map::new();
                for a in &answers.items {
                    let q = request.questions.iter().find(|q| q.id == a.question_id)?;
                    if !a.selected_values.is_empty() {
                        let value = if q.multi_select {
                            json!(a.selected_values)
                        } else {
                            json!(a.selected_values.first()?)
                        };
                        content.insert(q.id.clone(), value);
                    }
                    if !a.custom_text.trim().is_empty() {
                        let key = if q.options.is_empty() {
                            q.id.clone()
                        } else {
                            format!("{}_other", q.id)
                        };
                        content.insert(key, json!(a.custom_text));
                    }
                }
                json!({"action":"accept","content":content})
            }
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string())
    }
}
