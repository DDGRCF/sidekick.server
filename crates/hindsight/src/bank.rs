//! 已确认事实的内存快照与兼容的序列化格式。
use super::{Recall, index::Index};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_FACTS: usize = 64;
const MAX_BYTES: usize = 768;

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Stamp {
    pub(super) at: u64,
    pub(super) experience: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) source_fact_ids: Vec<String>,
}

/// 校验失败不会改动已保存的事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    /// 正文为空或超过字节上限。
    InvalidLength,
    /// 事实数量超过单库容量。
    Full,
    /// 查询或时间范围无效。
    InvalidQuery,
    /// 归纳引用缺失、重复或指向其他归纳。
    InvalidSources,
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLength => "invalid memory length",
            Self::Full => "memory bank is full",
            Self::InvalidSources => "invalid observation sources",
            Self::InvalidQuery => "invalid memory query",
        })
    }
}
impl std::error::Error for MemoryError {}

#[derive(Deserialize)]
struct Snapshot {
    facts: Vec<String>,
    #[serde(default)]
    stamps: Vec<Stamp>,
}

/// 单个授权范围内的记忆库。快照克隆共享只读索引，序列化仅包含原文、时间、类型和归纳来源编号。
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(try_from = "Snapshot")]
pub struct MemoryBank {
    facts: Vec<String>,
    stamps: Vec<Stamp>,
    #[serde(skip)]
    index: Arc<Index>,
}

impl TryFrom<Snapshot> for MemoryBank {
    type Error = MemoryError;
    fn try_from(mut snapshot: Snapshot) -> Result<Self, Self::Error> {
        if snapshot.facts.len() > MAX_FACTS {
            return Err(MemoryError::Full);
        }
        if snapshot
            .facts
            .iter()
            .any(|s| s.is_empty() || s.len() > MAX_BYTES)
        {
            return Err(MemoryError::InvalidLength);
        }
        snapshot
            .stamps
            .resize_with(snapshot.facts.len(), Stamp::default);
        let raw: std::collections::BTreeSet<_> = snapshot
            .facts
            .iter()
            .zip(&snapshot.stamps)
            .filter(|(_, s)| s.source_fact_ids.is_empty())
            .map(|(text, _)| super::io::fact_id(text))
            .collect();
        for (text, stamp) in snapshot.facts.iter().zip(&snapshot.stamps) {
            if !stamp.source_fact_ids.is_empty()
                && (stamp.experience
                    || raw.contains(&super::io::fact_id(text))
                    || !valid_sources(&stamp.source_fact_ids, |id| raw.contains(id)))
            {
                return Err(MemoryError::InvalidSources);
            }
        }
        Ok(Self {
            index: Arc::new(Index::build(&snapshot.facts)),
            facts: snapshot.facts,
            stamps: snapshot.stamps,
        })
    }
}
fn valid_sources(ids: &[String], present: impl Fn(&str) -> bool) -> bool {
    (2..=8).contains(&ids.len())
        && ids
            .iter()
            .enumerate()
            .all(|(i, id)| !ids[..i].contains(id) && present(id))
}
impl MemoryBank {
    /// 返回已确认事实或经验的稳定编号。归纳不能作为下一次归纳的原始证据。
    pub fn source_id(&self, text: &str) -> Option<String> {
        self.facts
            .iter()
            .zip(&self.stamps)
            .find(|(t, _)| t.as_str() == text)
            .filter(|(_, s)| s.source_fact_ids.is_empty())
            .map(|_| super::io::fact_id(text))
    }
    /// 检查原始事实编号在此快照中是否仍有效。
    pub fn contains_source(&self, id: &str) -> bool {
        self.facts
            .iter()
            .zip(&self.stamps)
            .any(|(t, s)| s.source_fact_ids.is_empty() && super::io::fact_id(t) == id)
    }
    // 本地只保存经用户确认的原文。归纳展开不触碰会话或工具正文，也不重新跑向量检索。
    pub(super) fn originals_by_id(&self, ids: &[String], window: super::Window) -> Vec<Value> {
        let mut rows = Vec::new();
        for (text, s) in self.facts.iter().zip(&self.stamps) {
            if !s.source_fact_ids.is_empty() {
                continue;
            }
            let id = super::io::fact_id(text);
            if !ids.contains(&id) {
                continue;
            }
            let event = super::temporal::date(text);
            let confirmed = (s.at != 0).then_some(s.at);
            if window.includes(event.or(confirmed)) {
                rows.push(
                    serde_json::json!({"id":id,"type":if s.experience{"experience"}else{"world"},
                    "text":text,"event_day_utc":event,"confirmed_at":confirmed}),
                );
            }
        }
        rows
    }

    /// 确认模型从本库 2 到 8 条原始证据归纳的新结论。删除来源也会删除结论。
    ///
    /// # Errors
    /// 拒绝重复原文、未知或重复来源、嵌套归纳，以及超出正文和容量限制的输入。
    pub fn observe(&mut self, text: &str, ids: &[String]) -> Result<(), MemoryError> {
        if self.facts.iter().any(|v| v == text.trim())
            || !valid_sources(ids, |id| self.contains_source(id))
        {
            return Err(MemoryError::InvalidSources);
        }
        self.confirm(text, false, ids.to_owned())
    }

    /// 按确认先后返回所有事实的原文。
    pub fn facts(&self) -> &[String] {
        &self.facts
    }

    /// 按当前 UTC 秒确认事实，experience 为真表示经验。重复原文更新类型与时间。
    ///
    /// # Errors
    /// 去掉首尾空白后不足 1 或超过 768 字节，第 65 条新记录或试图把归纳改成原始证据会被拒绝。
    pub fn remember(&mut self, text: &str, experience: bool) -> Result<(), MemoryError> {
        if self
            .facts
            .iter()
            .zip(&self.stamps)
            .any(|(t, s)| t == text.trim() && !s.source_fact_ids.is_empty())
        {
            return Err(MemoryError::InvalidSources);
        }
        self.confirm(text, experience, Vec::new())
    }
    fn confirm(
        &mut self,
        text: &str,
        experience: bool,
        source_fact_ids: Vec<String>,
    ) -> Result<(), MemoryError> {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.edit(
            text,
            Some(Stamp {
                at,
                experience,
                source_fact_ids,
            }),
        )
    }

    /// 按完整正文移除记忆及对应索引。记录不存在时无副作用。
    ///
    /// # Errors
    /// 去掉首尾空白后不足 1 或超过 768 字节时返回错误。
    pub fn forget(&mut self, text: &str) -> Result<(), MemoryError> {
        self.edit(text, None)
    }

    fn edit(&mut self, text: &str, stamp: Option<Stamp>) -> Result<(), MemoryError> {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_BYTES {
            return Err(MemoryError::InvalidLength);
        }
        let position = self.facts.iter().position(|v| v == text);
        if position.is_none() {
            if stamp.is_none() {
                return Ok(());
            }
            if self.facts.len() >= MAX_FACTS {
                return Err(MemoryError::Full);
            }
        }
        let previous = self.facts.clone();
        if let Some(i) = position {
            self.facts.remove(i);
            self.stamps.remove(i);
        }
        if let Some(stamp) = stamp {
            self.facts.push(text.into());
            self.stamps.push(stamp);
        } else {
            let id = super::io::fact_id(text);
            for i in (0..self.stamps.len()).rev() {
                if self.stamps[i].source_fact_ids.contains(&id) {
                    self.stamps.remove(i);
                    self.facts.remove(i);
                }
            }
        }
        self.index = Arc::new(self.index.rebuild(&previous, &self.facts));
        Ok(())
    }

    /// 在本机检索，按相关性返回最多八条带编号、日期和来源的 JSON 证据。首次检索读取模型。
    ///
    /// # Errors
    /// 无范围的空查询、超过 512 字节的查询或无效时间范围会被拒绝。
    pub fn recall(&self, request: &Recall) -> Result<Vec<Value>, MemoryError> {
        let search = request.search().ok_or(MemoryError::InvalidQuery)?;
        Ok(self
            .index
            .evidence(&self.facts, &self.stamps, &request.query, search))
    }
    /// 返回适合自动加入提示词的原文，仅保留词法、实体路径或明确日期命中的结果。
    pub fn prompt(&self, query: &str) -> Vec<&str> {
        self.index.prompt(&self.facts, &self.stamps, query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_and_limits() -> Result<(), Box<dyn std::error::Error>> {
        let mut bank: MemoryBank = serde_json::from_str(r#"{"facts":["old"]}"#)?;
        assert_eq!(bank.facts(), ["old"]);
        assert_eq!(bank.remember("", false), Err(MemoryError::InvalidLength));
        for i in 1..MAX_FACTS {
            bank.remember(&format!("item {i}"), false)?;
        }
        assert_eq!(bank.remember("overflow", true), Err(MemoryError::Full));
        bank.remember("old", true)?;
        let saved = serde_json::to_value(&bank)?;
        assert_eq!(saved["stamps"][63]["experience"], true);
        assert!(saved.get("index").is_none());
        let mut copy: MemoryBank = serde_json::from_value(saved)?;
        copy.forget("old")?;
        assert_eq!(copy.facts().len(), 63);
        assert_eq!(bank.facts().len(), 64);
        assert!(matches!(
            copy.recall(&Recall::new("")),
            Err(MemoryError::InvalidQuery)
        ));
        Ok(())
    }
}

#[cfg(test)]
mod observations {
    use super::*;
    #[test]
    fn observation_requires_live_sources_and_forgets_with_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut bank = MemoryBank::default();
        bank.remember("Orion uses Atlas", false)?;
        bank.remember("Atlas has CI", true)?;
        let ids: Vec<_> = bank.facts().iter().map(|t| crate::io::fact_id(t)).collect();
        let text = "Orion depends on CI through Atlas";
        assert!(
            bank.observe(text, &[ids[0].clone(), "fake".into()])
                .is_err()
        );
        assert!(
            bank.observe(text, &[ids[0].clone(), ids[0].clone()])
                .is_err()
        );
        bank.observe(text, &ids)?;
        let mut bank: MemoryBank = serde_json::from_value(serde_json::to_value(&bank)?)?;
        let request: Recall = serde_json::from_str(r#"{"query":"Orion","types":["observation"]}"#)?;
        let results = bank.recall(&request)?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["source_fact_ids"], serde_json::json!(ids));
        assert_eq!(results[0]["type"], "observation");
        bank.forget("Atlas has CI")?;
        assert_eq!(bank.facts(), ["Orion uses Atlas"]);
        assert!(bank.recall(&request)?.is_empty());
        Ok(())
    }
}
