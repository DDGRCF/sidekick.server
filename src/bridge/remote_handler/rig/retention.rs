//! 记忆提议与手机确认。候选跟随会话卡片存活，不参与上下文压缩或下一轮检索。
use super::{Bank, Room, model};
use crate::local_rpc::LocalError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const MAX_PROPOSALS: usize = 3;

pub(super) const CONTRACT: &str = r#"Optionally return up to 3 facts alongside the final reply, each as {"text":"...","fact_type":"world"} in a facts array. On plan, quote a durable preference verbatim from the latest user message. On reflect, use fact_type "experience" only for verified lessons from completed work. To consolidate confirmed sources, use {"text":"...","fact_type":"observation","source_fact_ids":["...","..."]} with 2 or more distinct non-null memory_source_ids. These IDs correspond in order to remembered. Never count an observation as a source. Exclude secrets, raw output, one-off tasks, transferred work and speculation. These are proposals for the user, not writes. Omit facts on tool calls."#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    text: String,
    fact_type: String,
    #[serde(default)]
    source_fact_ids: Vec<String>,
}

pub(super) enum Origin {
    World,
    Experience,
    Observation(Vec<String>),
}

#[derive(Default)]
pub(super) struct Pending(BTreeMap<String, Origin>);

impl Pending {
    #[cfg(test)]
    pub(super) fn add_experience(&mut self, text: String) {
        self.0.insert(text, Origin::Experience);
    }
    pub(super) fn retain_visible(&mut self, lines: &[crate::frames::RigLine]) {
        self.0.retain(|text, _| {
            lines
                .iter()
                .any(|l| l.role == "memory_candidate" && &l.text == text)
        });
    }
}

// 同一决策请求可能反复调用读工具。只有当前 epoch 和输入都相同时才能复用模型视图。
pub(super) struct View {
    query: String,
    texts: Vec<String>,
    ids: Vec<Option<String>>,
}
impl View {
    pub(super) fn new(bank: &Bank, query: String) -> Self {
        let facts = bank.recall(&query);
        let ids = facts
            .iter()
            .map(|text| bank.memory().source_id(text))
            .collect();
        Self {
            query,
            texts: facts.into_iter().map(str::to_owned).collect(),
            ids,
        }
    }
    pub(super) fn attach(&self, input: &mut Value) {
        input["remembered"] = json!(self.texts);
        input["memory_source_ids"] = json!(self.ids);
    }
    pub(super) fn matches(&self, query: &str) -> bool {
        self.query == query
    }

    pub(super) fn proposals(
        &self,
        answer: &model::Answer,
        after_work: bool,
    ) -> Vec<(String, Origin)> {
        // 兼容早期单条 memory。扩展字段解析失败只放弃对应候选，不影响主要回复。
        let mut out = Vec::new();
        if !answer.memory.trim().is_empty() {
            out.push((
                answer.memory.trim().into(),
                if after_work {
                    Origin::Experience
                } else {
                    Origin::World
                },
            ));
        }
        for raw in answer.facts.iter().take(MAX_PROPOSALS) {
            let Ok(p) = serde_json::from_value::<Proposal>(raw.clone()) else {
                continue;
            };
            let text = p.text.trim();
            let ids = p.source_fact_ids;
            let origin = match p.fact_type.as_str() {
                "world" if !after_work && ids.is_empty() && self.query.contains(text) => {
                    Origin::World
                }
                "experience" if after_work && ids.is_empty() => Origin::Experience,
                "observation"
                    if (2..=8).contains(&ids.len())
                        && ids.iter().enumerate().all(|(i, id)| {
                            !ids[..i].contains(id)
                                && self.ids.iter().flatten().any(|found| found == id)
                        }) =>
                {
                    Origin::Observation(ids)
                }
                _ => continue,
            };
            out.push((text.to_owned(), origin));
        }
        out
    }
}

impl Room {
    fn has_completed_work(&self) -> bool {
        let mut completed = false;
        for call in self
            .state
            .calls
            .iter()
            .filter(|c| c.turn_id == self.data.turn_id)
        {
            match call.status.as_str() {
                "done" | "finished" => completed = true,
                // 移交后不能把无法监控的结果混入本轮的经验。
                "independent" => return false,
                _ => {}
            }
        }
        completed
    }
    pub(super) fn propose(&mut self, proposals: Vec<(String, Origin)>) {
        let mut remaining = MAX_PROPOSALS.saturating_sub(
            self.data
                .lines
                .iter()
                .filter(|l| l.turn_id == self.data.turn_id && l.role == "memory_candidate")
                .count(),
        );
        for (text, kind) in proposals {
            if remaining == 0 {
                break;
            }
            if text.is_empty()
                || text.len() > 768
                || self.bank.facts().contains(&text)
                || self.pending.0.contains_key(&text)
            {
                continue;
            }
            if matches!(kind, Origin::Experience) && !self.has_completed_work() {
                continue;
            }
            self.pending.0.insert(text.clone(), kind);
            self.line("memory_candidate", text);
            remaining -= 1;
        }
    }

    pub(super) fn edit_memory(&mut self, action: &str, text: &str) -> Result<(), LocalError> {
        let text = text.trim();
        let mut next = self.bank.clone();
        let origin = self.pending.0.get(text);
        if let ("remember", Some(Origin::Observation(ids))) = (action, origin) {
            next.observe(text, ids)?;
        } else {
            next.edit(action, text, matches!(origin, Some(Origin::Experience)))?;
        }
        // 写盘成功后才替换快照，失败保留确认卡和之前的索引。
        next.save(&self.file)?;
        self.bank = next;
        self.pending.0.remove(text);
        if action == "forget" {
            self.pending.0.retain(|_, origin| match origin {
                Origin::Observation(ids) => {
                    ids.iter().all(|id| self.bank.memory().contains_source(id))
                }
                _ => true,
            });
        }
        self.data
            .lines
            .retain(|l| l.role != "memory_candidate" || self.pending.0.contains_key(&l.text));
        Ok(())
    }
}
