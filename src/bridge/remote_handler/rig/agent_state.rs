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
    pub(super) outcome: Outcome,
    pub(super) proofs: Vec<super::verifier::Proof>,
    pub(super) dispatch: super::dispatch::Dispatch,
    pub(super) transfers: Transfers,
    pub(super) calls: Vec<RigCall>,
    pub(super) epoch: u64,
    pub(super) stopped: bool,
    pub(super) decision: Option<bool>,
    pub(super) denied: bool,
    pub(super) guidance: u8,
    pub(super) draft: Option<(u64, u8, String)>,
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

// 跟进可能指向上一轮的会话。它的状态不会出现在本轮新派工列表里，需在这里核对。
pub(super) fn successful(name: &str, value: &serde_json::Value) -> bool {
    if value["success"] == false || value["isError"] == true || value.get("error").is_some() {
        return false;
    }
    match name {
        "send_agent" => value["status"] == "done",
        "edit" | "write" => value["written"].is_u64(),
        "shell" | "git_status" | "git_diff" => value["success"] == true,
        "parallel" => value.as_array().is_some_and(|rows| {
            !rows.is_empty() && rows.iter().all(|row| row.get("error").is_none())
        }),
        _ => true,
    }
}

// 模型的最终回复只表示本轮结束。只有 Bridge 的执行记录或成员回执可以提升任务状态。
#[derive(Default)]
pub(super) struct Outcome {
    read: Option<bool>,
    effect: bool,
    failed: bool,
}
impl Outcome {
    pub(super) fn record(&mut self, name: &str, ok: bool) {
        if super::registry::effect(name) {
            self.effect |= ok;
            self.failed |= !ok;
        } else {
            self.read = Some(ok);
        }
    }
    pub(super) fn status<'a>(&self, calls: impl Iterator<Item = &'a RigCall>) -> &'static str {
        let mut delegated = false;
        for call in calls {
            match call.status.as_str() {
                "done" => delegated = true,
                "independent" => continue,
                _ => return "failed",
            }
        }
        if self.failed || self.read == Some(false) {
            "failed"
        } else if self.effect || delegated {
            "done"
        } else if self.read == Some(true) {
            "checked"
        } else {
            "answered"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn follow_up_requires_a_fresh_agent_reply() {
        use serde_json::json;
        for status in ["failed", "closed", "finished", "timeout"] {
            assert!(!successful("send_agent", &json!({"status":status})));
        }
        assert!(successful("send_agent", &json!({"status":"done"})));
        assert!(!successful("write", &json!({})));
        assert!(successful("write", &json!({"written":0})));
        assert!(!successful("shell", &json!({"success":false})));
        assert!(!successful("parallel", &json!([{},{"error":"failed"}])));
    }

    #[test]
    fn only_execution_receipts_mark_tasks_done() {
        let mut outcome = Outcome::default();
        assert_eq!(outcome.status([].into_iter()), "answered");
        outcome.record("read", true);
        assert_eq!(outcome.status([].into_iter()), "checked");
        outcome.record("edit", false);
        outcome.record("read", true);
        assert_eq!(outcome.status([].into_iter()), "failed");
        let mut success = Outcome::default();
        success.record("write", true);
        assert_eq!(success.status([].into_iter()), "done");
        let failed = RigCall {
            status: "timeout".into(),
            ..Default::default()
        };
        assert_eq!(success.status([&failed].into_iter()), "failed");
    }
}
