//! 本机工作区记忆库。只留用户确认的事实与旧版移交标识，正文和工具输出不入库。
use super::hindsight::{self, Stamp};
use crate::local_rpc::LocalError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Bank {
    facts: Vec<String>,
    #[serde(default)]
    transfers: Vec<String>,
    #[serde(default)]
    stamps: Vec<Stamp>,
    #[serde(skip)]
    offline: bool,
    #[serde(skip)]
    index: std::sync::Arc<hindsight::Index>,
}

pub(super) fn path(root: &Path, cwd: &str) -> PathBuf {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    root.join(format!(
        "{}.json",
        URL_SAFE_NO_PAD.encode(Sha256::digest(cwd.as_bytes()))
    ))
}

fn unavailable() -> LocalError {
    LocalError::internal("Rig memory unavailable")
}

impl Bank {
    pub(super) fn load(file: &Path) -> Result<Self, LocalError> {
        let mut data = Vec::new();
        match std::fs::File::open(file) {
            Ok(f) => {
                f.take(256 * 1024)
                    .read_to_end(&mut data)
                    .map_err(|_| unavailable())?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(unavailable()),
        }
        let mut bank: Self = serde_json::from_slice(&data).map_err(|_| unavailable())?;
        if bank.facts.len() > 64
            || bank.facts.iter().any(|s| s.is_empty() || s.len() > 768)
            || bank.transfers.len() > 64
        {
            return Err(unavailable());
        }
        bank.stamps.resize_with(bank.facts.len(), Stamp::default);
        bank.rebuild();
        Ok(bank)
    }
    fn rebuild(&mut self) {
        self.index = std::sync::Arc::new(hindsight::Index::build(&self.facts));
    }
    pub(super) fn offline() -> Self {
        Self {
            offline: true,
            ..Self::default()
        }
    }
    pub(super) fn evidence(
        &self,
        query: &str,
        search: hindsight::Search,
    ) -> Vec<serde_json::Value> {
        self.index
            .evidence(&self.facts, &self.stamps, query, search)
    }
    pub(super) fn save(&self, file: &Path) -> Result<(), LocalError> {
        if self.offline {
            return Err(unavailable());
        }
        let data = serde_json::to_vec(self).map_err(|_| unavailable())?;
        if data.len() > 256 * 1024 {
            return Err(unavailable());
        }
        crate::atomic::replace(file, &data).map_err(|_| unavailable())
    }
    pub(super) fn transfers(&self) -> &[String] {
        &self.transfers
    }
    pub(super) fn facts(&self) -> &[String] {
        &self.facts
    }
    pub(super) fn edit(
        &mut self,
        action: &str,
        text: &str,
        experience: bool,
    ) -> Result<(), LocalError> {
        let text = text.trim();
        if text.is_empty() || text.len() > 768 {
            return Err(LocalError::invalid("invalid memory length"));
        }
        let previous = self.facts.clone();
        if let Some(i) = self.facts.iter().position(|f| f == text) {
            self.facts.remove(i);
            self.stamps.remove(i);
        }
        if action == "remember" {
            if self.facts.len() >= 64 {
                return Err(LocalError::invalid("Rig memory is full"));
            }
            self.facts.push(text.into());
            self.stamps.push(Stamp::confirmed(experience));
        }
        self.index = std::sync::Arc::new(self.index.rebuild(&previous, &self.facts));
        Ok(())
    }
    pub(super) fn recall(&self, query: &str) -> Vec<&str> {
        self.index.prompt(&self.facts, &self.stamps, query)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recall_is_scoped_and_deletable() -> Result<(), Box<dyn std::error::Error>> {
        let mut bank = Bank::default();
        bank.edit("remember", "安卓用中文", false)?;
        bank.edit("remember", "iOS", false)?;
        assert_eq!(bank.recall("安卓开发")[0], "安卓用中文");
        assert!(
            bank.recall("火星天气").is_empty(),
            "unrelated facts must not enter the prompt"
        );
        assert_ne!(path(Path::new("/tmp"), "a"), path(Path::new("/tmp"), "b"));
        bank.edit("forget", "安卓用中文", false)?;
        assert_eq!(bank.facts(), ["iOS"]);
        Ok(())
    }
}

#[cfg(test)]
mod recall_tests {
    use super::*;
    #[test]
    fn multi_hop_retrieval_respects_forgetting() -> Result<(), Box<dyn std::error::Error>> {
        let mut bank = Bank::default();
        for fact in [
            "Orion uses Atlas",
            "Atlas depends on Cedar",
            "Cedar is maintained by Lin",
            "Mercury uses Apollo",
        ] {
            bank.edit("remember", fact, false)?;
        }
        let results = bank.recall("Orion");
        assert!(
            results.contains(&"Cedar is maintained by Lin"),
            "missing second hop"
        );
        assert!(!results.contains(&"Mercury uses Apollo"));
        bank.edit("forget", "Atlas depends on Cedar", false)?;
        assert_eq!(bank.recall("Orion"), ["Orion uses Atlas"]);
        Ok(())
    }
}
