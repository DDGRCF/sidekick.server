//! 协调器的决策类型。只有已注册的结束工具可以提交派工或记忆提案。
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Answer {
    #[serde(skip)]
    pub(super) batch: Vec<super::batch::Call>,
    pub(super) reply: String,
    pub(super) facts: Vec<serde_json::Value>,
    pub(super) tasks: Vec<Task>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    pub(super) tool: String,
    pub(super) instruction: String,
}

pub(super) fn decision(value: serde_json::Value) -> Option<Answer> {
    let answer: Answer = serde_json::from_value(value).ok()?;
    (!answer.reply.trim().is_empty()
        && answer.reply.len() <= 8192
        && answer.tasks.len() <= 3
        && answer.facts.len() <= 3
        && (answer.tasks.is_empty() != answer.facts.is_empty())
        && answer
            .tasks
            .iter()
            .all(|t| !t.instruction.trim().is_empty() && t.instruction.len() <= 4096))
    .then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_mixed_or_unscoped_decisions() {
        let task = json!({"tool":"pi","instruction":"check"});
        assert!(decision(json!({"reply":"ok","tasks":[task]})).is_some());
        for invalid in [
            json!({"reply":"ok","tasks":[{"tool":"pi","instruction":"check","session_id":"x"}]}),
            json!({"reply":"ok","tasks":[{"tool":"pi","instruction":" "}]}),
            json!({"reply":"ok","tasks":[task],"facts":[{}]}),
            json!({"reply":"ok","tool_call":{"name":"read","path":"a"}}),
            json!({"reply":"ok","memory":"old"}),
        ] {
            assert!(decision(invalid).is_none());
        }
    }
}
