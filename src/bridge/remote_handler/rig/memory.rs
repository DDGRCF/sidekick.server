//! 本机工作区记忆库。只留用户确认的事实与独立移交标识，正文和工具输出不入库。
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
    transfers: Vec<String>,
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
        serde_json::from_slice(&data).map_err(|_| unavailable())
    }
    pub(super) fn save(&self, file: &Path) -> Result<(), LocalError> {
        let data = serde_json::to_vec(self).map_err(|_| unavailable())?;
        if data.len() > 256 * 1024 {
            return Err(unavailable());
        }
        crate::atomic::replace(file, &data).map_err(|_| unavailable())
    }
    pub(super) fn transfer(&mut self, key: String) {
        self.transfers.push(key);
        if self.transfers.len() > 64 {
            self.transfers.remove(0);
        }
    }
    pub(super) fn transfers(&self) -> &[String] {
        &self.transfers
    }
    pub(super) fn facts(&self) -> &[String] {
        &self.facts
    }
    pub(super) fn edit(&mut self, action: &str, text: &str) -> Result<(), LocalError> {
        let text = text.trim();
        if text.is_empty() || text.len() > 768 {
            return Err(LocalError::invalid("invalid memory length"));
        }
        self.facts.retain(|f| f != text);
        if action == "remember" {
            if self.facts.len() >= 64 {
                return Err(LocalError::invalid("Rig memory is full"));
            }
            self.facts.push(text.into());
        }
        Ok(())
    }
    // 中英文二元组重叠排序，同分优先最近确认的事实。
    pub(super) fn recall(&self, query: &str) -> Vec<&str> {
        let chars: Vec<char> = query.to_lowercase().chars().take(256).collect();
        let pairs: Vec<String> = chars.windows(2).map(|w| w.iter().collect()).collect();
        let mut ranked: Vec<_> = self.facts.iter().rev().map(String::as_str).collect();
        ranked.sort_by_cached_key(|f| {
            let fact = f.to_lowercase();
            std::cmp::Reverse(pairs.iter().filter(|w| fact.contains(w.as_str())).count())
        });
        ranked.truncate(8);
        ranked
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recall_is_scoped_and_deletable() -> Result<(), Box<dyn std::error::Error>> {
        let mut bank = Bank::default();
        bank.edit("remember", "安卓用中文")?;
        bank.edit("remember", "iOS")?;
        assert_eq!(bank.recall("安卓开发")[0], "安卓用中文");
        assert_ne!(path(Path::new("/tmp"), "a"), path(Path::new("/tmp"), "b"));
        bank.edit("forget", "安卓用中文")?;
        assert_eq!(bank.facts(), ["iOS"]);
        Ok(())
    }
}
