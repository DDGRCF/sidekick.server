//! 插话共享原轮的工具、草稿和审批。agy 每个 prompt 都会回复，首个回执不一定是轮末。

use super::{AcpDriver, AcpSpec, DriverEvent, Role, Value};
use crate::runtime::{RuntimeError, text_message};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Steering {
    method: Option<&'static str>,
    pending: HashSet<String>,
    primary_done: bool,
}

impl AcpDriver {
    pub(super) fn negotiate_steering(&mut self, init: &Value) -> bool {
        let advertised = init["_meta"]["steering"]["supported"].as_bool();
        let version = init["agentInfo"]["version"].as_str().unwrap_or_default();
        let mut parts = version.trim_start_matches('v').split('.');
        let agy = self.spec == AcpSpec::ANTIGRAVITY
            && parts.next() == Some("1")
            && parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|minor| minor >= 5);
        self.steering.method = match advertised {
            Some(true) => Some("_session/steering"),
            None if agy => Some("session/prompt"),
            _ => None,
        };
        self.steering.method.is_some()
    }

    pub(super) fn steer_line(
        &mut self,
        id: String,
        text: &str,
    ) -> Result<Option<(String, Vec<DriverEvent>)>, RuntimeError> {
        let Some(method) = self.steering.method else {
            return Ok(None);
        };
        if self.between_prompts
            || self.followups.cancelling
            || self.steering.pending.len() >= 16
            || !self.forms.is_empty()
            || !self.permissions.is_empty()
        {
            return Err(RuntimeError::QueueUnavailable);
        }
        let line = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,
            "params":{"sessionId":self.session_id,"prompt":[{"type":"text","text":text}]}})
        .to_string();
        let mut events = Vec::new();
        self.accept_input(&mut events);
        self.commit_segment(&mut events);
        events.push(DriverEvent::Message(Box::new(text_message(
            &format!("acp-user-{id}"),
            Role::User,
            text,
            "",
            0,
        ))));
        self.steering.pending.insert(id);
        Ok(Some((line, events)))
    }

    pub(super) fn owns_prompt(&self, id: &str) -> bool {
        self.active_prompt
            .as_ref()
            .is_some_and(|turn| turn.id == id && !self.steering.primary_done)
            || self.steering.pending.contains(id)
    }

    // 只由原始 prompt 或最后一个重叠的 agy prompt 收尾。扩展回执永远不推进队列。
    pub(super) fn finishes_turn(&mut self, reply: &Value, events: &mut Vec<DriverEvent>) -> bool {
        let id = match &reply["id"] {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => return false,
        };
        if !self.owns_prompt(&id) {
            return false;
        }
        let extra = self.steering.pending.remove(&id);
        let extension = self.steering.method == Some("_session/steering");
        if extra {
            if reply.get("error").is_some()
                || (extension && reply["result"]["outcome"] != "injected")
            {
                events.push(DriverEvent::Message(Box::new(text_message(
                    "",
                    Role::System,
                    "Agent 未确认插话，请核对后重试",
                    "",
                    0,
                ))));
            }
            if extension {
                return false;
            }
        } else {
            self.steering.primary_done = true;
        }
        if !extension && (!self.steering.pending.is_empty() || !self.steering.primary_done) {
            self.observe_usage(&reply["result"]["usage"], events);
            return false;
        }
        true
    }
}

impl Steering {
    pub(super) fn begin(&mut self) {
        self.primary_done = false;
    }
}
