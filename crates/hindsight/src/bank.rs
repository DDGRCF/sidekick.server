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
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLength => "invalid memory length",
            Self::Full => "memory bank is full",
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

/// 单个授权范围内的记忆库。快照克隆共享只读索引，序列化仅包含原文与时间类型。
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
        Ok(Self {
            index: Arc::new(Index::build(&snapshot.facts)),
            facts: snapshot.facts,
            stamps: snapshot.stamps,
        })
    }
}
impl MemoryBank {
    /// 按确认先后返回所有事实的原文。
    pub fn facts(&self) -> &[String] {
        &self.facts
    }

    /// 按当前 UTC 秒确认事实，experience 为真表示经验。重复原文更新类型与时间。
    ///
    /// # Errors
    /// 去掉首尾空白后不足 1 或超过 768 字节，或第 65 条新记录会被拒绝。
    pub fn remember(&mut self, text: &str, experience: bool) -> Result<(), MemoryError> {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.edit(text, Some(Stamp { at, experience }))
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
