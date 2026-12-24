//! 本机工作区记忆库。只留用户确认的事实与旧版移交标识，正文和工具输出不入库。
use crate::local_rpc::LocalError;
use docklet_hindsight::{MemoryBank, MemoryError, Recall};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Bank {
    #[serde(flatten)]
    memory: MemoryBank,
    #[serde(default)]
    transfers: Vec<String>,
    #[serde(skip)]
    offline: bool,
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
    pub(super) fn memory(&self) -> &MemoryBank {
        &self.memory
    }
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
        let bank: Self = serde_json::from_slice(&data).map_err(|_| unavailable())?;
        if bank.transfers.len() > 64 {
            return Err(unavailable());
        }
        Ok(bank)
    }
    pub(super) fn offline() -> Self {
        Self {
            offline: true,
            ..Self::default()
        }
    }
    pub(super) fn query(&self, request: &Recall) -> Result<Vec<serde_json::Value>, MemoryError> {
        self.memory.recall(request)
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
        self.memory.facts()
    }
    pub(super) fn observe(&mut self, text: &str, ids: &[String]) -> Result<(), LocalError> {
        self.memory.observe(text, ids).map_err(invalid)
    }
    pub(super) fn edit(
        &mut self,
        action: &str,
        text: &str,
        experience: bool,
    ) -> Result<(), LocalError> {
        match action {
            "remember" => self.memory.remember(text, experience),
            "forget" => self.memory.forget(text),
            _ => return Err(LocalError::invalid("invalid memory action")),
        }
        .map_err(invalid)
    }
    pub(super) fn recall(&self, query: &str) -> Vec<&str> {
        self.memory.prompt(query)
    }
}
fn invalid(error: MemoryError) -> LocalError {
    LocalError::invalid(match error {
        MemoryError::Full => "Rig memory is full",
        MemoryError::InvalidLength => "invalid memory length",
        MemoryError::InvalidQuery => "invalid memory query",
        MemoryError::InvalidSources => "invalid observation sources",
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bridge_snapshot_keeps_legacy_keys() -> Result<(), Box<dyn std::error::Error>> {
        let legacy = serde_json::json!({"facts":["entry"],"stamps":[{"at":123,"experience":true}],"transfers":["call"]});
        let bank: Bank = serde_json::from_value(legacy.clone())?;
        assert_eq!(serde_json::to_value(&bank)?, legacy);
        assert!(serde_json::from_str::<Bank>(r#"{"transfers":[]}"#).is_err());
        assert!(serde_json::from_str::<Bank>(r#"{"facts":[""]}"#).is_err());
        Ok(())
    }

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
