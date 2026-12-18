//! 同一提供方内的原生会话关系。禁止将路径、消息编号或标题当作会话编号。
use crate::frames::{HistoryEntry, HistoryRelation};
use serde_json::Value;
/// 仅在原生记录缺少来源时补充 Sidekick 的显式分叉记录。输入按修改时间倒序。
pub(super) fn apply_forks(entries: &mut [HistoryEntry], records: Vec<crate::state::Record>) {
    let mut forks = std::collections::HashMap::new();
    for record in records {
        if let (Some(conv), Some(parent)) = (record.conversation, record.forked_from)
            && conv.provider == record.tool
            && parent.provider == conv.provider
            && !conv.id.is_empty()
        {
            forks.entry((record.tool, conv.id)).or_insert(parent.id);
        }
    }
    if forks.is_empty() {
        return;
    }
    for entry in entries {
        if entry.relation == HistoryRelation::Unspecified
            && let Some(conv) = &entry.conversation
            && conv.resumable
            && conv.provider == entry.tool
            && let Some(parent) = forks.get(&(entry.tool.clone(), conv.id.clone()))
        {
            Origin::fork(parent).attach(entry);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Origin {
    parent: String,
    kind: HistoryRelation,
}

impl Origin {
    pub(super) fn codex(payload: &Value) -> Self {
        let spawn = payload.pointer("/source/subagent/thread_spawn");
        if let Some(spawn) = spawn {
            return Self::child(spawn["parent_thread_id"].as_str().unwrap_or_default());
        }
        Self::fork(payload["forked_from_id"].as_str().unwrap_or_default())
    }
    pub(super) fn child(parent: &str) -> Self {
        Self {
            parent: parent.trim().into(),
            kind: HistoryRelation::Subagent,
        }
    }
    pub(super) fn fork(parent: &str) -> Self {
        Self {
            parent: parent.trim().into(),
            kind: HistoryRelation::Fork,
        }
    }
    pub(super) fn resumable(&self) -> bool {
        self.kind != HistoryRelation::Subagent
    }
    pub(super) fn attach(self, entry: &mut HistoryEntry) {
        let Some(conv) = entry.conversation.as_mut() else {
            return;
        };
        conv.resumable &= self.resumable();
        if !self.parent.is_empty()
            && self.parent != conv.id
            && self.parent.len() <= 256
            && !self.parent.contains(['/', '\\'])
            && !self.parent.chars().any(char::is_control)
        {
            entry.parent_id = self.parent;
            entry.relation = self.kind;
        }
    }
}

/// 分页前把来源提到首次出现的后代之前，避免最近的子任务与较早的主会话被隔页拆散。
/// 每条记录只访问一次，按原有时间顺序确定整组的位置。缺少来源或环路不丢行。
pub(super) fn sources_first(entries: &mut [HistoryEntry]) {
    if !entries.iter().any(|e| !e.parent_id.is_empty()) {
        return;
    }
    let by_id: std::collections::HashMap<_, _> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some(((e.tool.as_str(), e.conversation.as_ref()?.id.as_str()), i)))
        .collect();
    let mut seen = vec![false; entries.len()];
    let mut order = Vec::with_capacity(entries.len());
    for index in 0..entries.len() {
        let first = order.len();
        let mut pos = index;
        while !seen[pos] {
            seen[pos] = true;
            order.push(pos);
            let e = &entries[pos];
            if e.parent_id.is_empty() {
                break;
            }
            let Some(parent) = by_id.get(&(e.tool.as_str(), e.parent_id.as_str())) else {
                break;
            };
            pos = *parent;
        }
        order[first..].reverse();
    }
    drop(by_id);
    let sorted: Vec<_> = order
        .into_iter()
        .map(|i| std::mem::take(&mut entries[i]))
        .collect();
    for (entry, sorted) in entries.iter_mut().zip(sorted) {
        *entry = sorted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_fork_stays_with_its_provider() {
        let mut rows = ["pi", "codex"].map(|tool| HistoryEntry {
            tool: tool.into(),
            conversation: Some(Box::new(crate::frames::Conversation {
                id: "child".into(),
                provider: tool.into(),
                resumable: true,
            })),
            ..Default::default()
        });
        apply_forks(
            &mut rows,
            vec![crate::state::Record {
                tool: "pi".into(),
                conversation: Some(crate::state::Conversation {
                    provider: "pi".into(),
                    id: "child".into(),
                    ..Default::default()
                }),
                forked_from: Some(crate::state::ForkInfo {
                    provider: "pi".into(),
                    id: "source".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        );
        assert_eq!(rows[0].parent_id, "source");
        assert_eq!(rows[1].parent_id, "");
    }
    #[test]
    fn paged_sources_are_scoped_and_cycles_terminate() {
        let mut rows = [
            ("child", "root"),
            ("other", ""),
            ("root", ""),
            ("a", "b"),
            ("b", "a"),
        ]
        .map(|(id, parent)| HistoryEntry {
            conversation: Some(Box::new(crate::frames::Conversation {
                id: id.into(),
                ..Default::default()
            })),
            parent_id: parent.into(),
            ..Default::default()
        });
        sources_first(&mut rows);
        assert_eq!(
            rows.iter()
                .filter_map(|e| e.conversation.as_ref().map(|c| c.id.as_str()))
                .collect::<Vec<_>>(),
            ["root", "child", "other", "b", "a"]
        );
    }
}
