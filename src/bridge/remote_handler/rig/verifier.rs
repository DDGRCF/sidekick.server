//! 独立验收只接收当前步骤的证据，不给评审模型任何工具或调用权限。
use super::{RigCall, Worker, ledger::Verdict, lock, native, workspace};
use crate::frames::{Part, SessionActivity};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::time::Instant;

pub(super) struct Proof {
    path: String,
    digest: String,
}
impl Proof {
    fn new(path: &str, content: &str) -> Self {
        Self {
            path: path.into(),
            digest: URL_SAFE_NO_PAD.encode(Sha256::digest(content.as_bytes())),
        }
    }
    pub(super) fn current(&self, cwd: &str) -> bool {
        workspace::read_text(cwd, &self.path)
            .is_ok_and(|v| Self::new(&self.path, &v).digest == self.digest)
    }
    pub(super) fn digest(&self) -> String {
        self.digest.clone()
    }
}
impl Worker {
    pub(super) fn review(
        &self,
        c: &RigCall,
        prior: u64,
        artifact: &str,
        deadline: Instant,
    ) -> (Verdict, Option<Proof>) {
        let blocked = (Verdict::Blocked, None);
        let Some(handle) = self.backend.rpc_session(&c.session_id) else {
            return blocked;
        };
        let Some(progress) = handle.agent_progress(&c.conversation_id) else {
            return blocked;
        };
        if progress.activity != SessionActivity::Idle
            || progress.reply_seq <= prior
            || progress.reply_seq != progress.latest
        {
            return blocked;
        }
        let (epoch, guidance) = {
            let r = lock(&self.room);
            (r.state.epoch, r.state.guidance)
        };
        // 工具输出留在原会话，检查失败、截断及缺失的结果不能充当通过凭证。
        let mut successes = 0;
        let mut reply = String::new();
        if progress.latest - prior > 256 {
            return blocked;
        }
        for seq in prior + 1..=progress.latest {
            let Some(m) = handle
                .message_by_seq(seq)
                .filter(|m| m.conversation_id == c.conversation_id)
            else {
                return blocked;
            };
            for part in m.parts {
                match part {
                    Part::ToolCall(t) if t.status == crate::frames::ToolCallStatus::Failed => {
                        return (Verdict::Rework, None);
                    }
                    Part::ToolResult(t) if t.is_error || t.truncated => {
                        return (Verdict::Rework, None);
                    }
                    Part::ToolResult(_) => successes += 1,
                    Part::Text(t) if seq == progress.latest => reply.push_str(&t.text),
                    _ => {}
                }
            }
        }
        if reply.trim().is_empty() || reply.len() > 16384 {
            return blocked;
        }
        let (content, proof) = if artifact.is_empty() {
            (String::new(), None)
        } else {
            let Ok(content) = workspace::read_text(&self.cwd, artifact) else {
                return (Verdict::Rework, None);
            };
            if content.trim().is_empty() {
                return (Verdict::Rework, None);
            }
            let proof = Proof::new(artifact, &content);
            (content, Some(proof))
        };
        let cancelled = || {
            let r = lock(&self.room);
            r.state.epoch != epoch || r.state.guidance != guidance || r.state.stopped
        };
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            return blocked;
        };
        let input = serde_json::json!({"operation":"verify_delivery","instruction":c.instruction,
            "reply":reply,"successful_tool_results":successes,"artifact":artifact,
            "excerpt":&content[..content.floor_char_boundary(8192)],"truncated":content.len()>8192});
        let result = native::verify_delivery(&self.model_id, input, timeout, cancelled);
        if cancelled()
            || !handle.agent_progress(&c.conversation_id).is_some_and(|p| {
                p.activity == SessionActivity::Idle
                    && p.latest == progress.latest
                    && p.reply_seq == p.latest
            })
            || proof.as_ref().is_some_and(|p| !p.current(&self.cwd))
        {
            return blocked;
        }
        match result {
            Some(Verdict::Accepted) => (Verdict::Accepted, proof),
            Some(Verdict::Rework) => (Verdict::Rework, None),
            _ => blocked,
        }
    }
}
