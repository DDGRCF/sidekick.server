//! 受管任务和控制状态。只由 Bridge 更新，不从模型、摘要或长期记忆反序列化。
use super::{RigCall, active};
use crate::local_rpc::LocalError;
use std::{collections::VecDeque, io::Read, path::Path};

// 独立文件只记录已转出的标识，永远不从磁盘恢复活动任务或批准。
#[derive(Default)]
pub(super) struct Transfers(pub(super) Vec<String>);
impl Transfers {
    pub(super) fn load(file: &Path, legacy: &[String]) -> Result<Self, LocalError> {
        let mut bytes = Vec::new();
        match std::fs::File::open(file.with_extension("transfers.json")) {
            Ok(f) => {
                f.take(256 * 1024)
                    .read_to_end(&mut bytes)
                    .map_err(|_| super::failed())?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self(legacy.to_vec())),
            Err(_) => return Err(super::failed()),
        }
        let entries: Vec<String> = serde_json::from_slice(&bytes).map_err(|_| super::failed())?;
        if entries.len() > 64 {
            return Err(super::failed());
        }
        Ok(Self(entries))
    }
    pub(super) fn save(&mut self, file: &Path, note: String) -> Result<(), LocalError> {
        let mut entries = self.0.clone();
        entries.push(note);
        if entries.len() > 64 {
            entries.remove(0);
        }
        let bytes = serde_json::to_vec(&entries).map_err(|_| super::failed())?;
        if bytes.len() > 256 * 1024 {
            return Err(super::failed());
        }
        crate::atomic::replace(&file.with_extension("transfers.json"), &bytes)
            .map_err(|_| super::failed())?;
        self.0 = entries;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct AgentState {
    pub(super) transfers: Transfers,
    pub(super) calls: Vec<RigCall>,
    pub(super) epoch: u64,
    pub(super) stopped: bool,
    pub(super) decision: Option<bool>,
    pub(super) guidance: u8,
    pub(super) seen: VecDeque<String>,
}
impl AgentState {
    pub(super) fn record(&mut self, call: RigCall) {
        // 单轮最多三个新任务。历史文本淘汰不影响归属，仅在任务数到顶时回收非活跃任务。
        if self.calls.len() >= 24
            && let Some(i) = self.calls.iter().position(|c| !active(c))
        {
            self.calls.remove(i);
        }
        self.calls.push(call);
    }
}
