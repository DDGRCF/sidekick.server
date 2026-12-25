//! 工作区内的派工凭证。先提交再发送，未决记录不重放。只存身份、依赖与结论。
use super::{LocalBackend, LocalError, RigCall, Room, Worker, failed, lock, stale};
use crate::frames::SessionActivity;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub(super) enum Verdict {
    Submitted,
    Accepted,
    Rework,
    Blocked,
    Released,
    Stale,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Attempt {
    pub(super) id: String,
    turn: String,
    parent: Option<String>,
    pub(super) retry_of: Option<String>,
    session: String,
    conversation: String,
    prior: u64,
    pub(super) verdict: Verdict,
    proof: Option<String>,
}
impl Attempt {
    fn matches(&self, c: &RigCall) -> bool {
        self.session == c.session_id && self.conversation == c.conversation_id
    }
    fn key(turn: &str, request: &str) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(format!("{turn}/{request}").as_bytes()))
    }
    fn progress(&self, backend: &dyn LocalBackend) -> Option<crate::session::AgentProgress> {
        backend
            .rpc_session(&self.session)?
            .agent_progress(&self.conversation)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Ledger(Vec<Attempt>);
impl Ledger {
    pub(super) fn load(file: &Path) -> Result<Self, LocalError> {
        use rustix::fs::{Mode, OFlags, open};
        let fd = match open(
            file.with_extension("dispatch.json"),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(Self::default()),
            Err(_) => return Err(failed()),
        };
        let f = std::fs::File::from(fd);
        if !f.metadata().map_err(|_| failed())?.is_file() {
            return Err(failed());
        }
        let mut bytes = Vec::new();
        f.take(1048577)
            .read_to_end(&mut bytes)
            .map_err(|_| failed())?;
        if bytes.len() > 1048576 {
            return Err(failed());
        }
        let ledger: Self = serde_json::from_slice(&bytes).map_err(|_| failed())?;
        if ledger.0.len() > 32 * 24
            || ledger
                .0
                .iter()
                .rev()
                .skip(1)
                .any(|a| a.verdict == Verdict::Submitted)
        {
            return Err(failed());
        }
        Ok(ledger)
    }
    pub(super) fn seen(&self, turn: &str) -> bool {
        self.0.iter().any(|a| a.turn == turn)
    }
    pub(super) fn permits(&self, turn: &str, request: &str, retry: Option<&RigCall>) -> bool {
        let key = Attempt::key(turn, request);
        if request.is_empty() || self.0.iter().any(|a| a.id == key) {
            return false;
        }
        match self.0.last() {
            Some(a) if a.verdict == Verdict::Submitted => false,
            Some(a) if a.turn == turn => {
                a.verdict == Verdict::Accepted
                    || (a.verdict == Verdict::Rework && retry.is_some_and(|c| a.matches(c)))
            }
            _ => true,
        }
    }
    pub(super) fn last(&self) -> Option<&Attempt> {
        self.0.last()
    }
}
impl Room {
    pub(super) fn check_proofs(&mut self, cwd: &str) -> bool {
        if self.state.proofs.iter().all(|p| p.current(cwd)) {
            return true;
        }
        self.state.dispatch = super::dispatch::Dispatch::Blocked;
        let mut ledger = self.ledger.clone();
        for a in ledger
            .0
            .iter_mut()
            .rev()
            .take_while(|a| a.turn == self.data.turn_id)
        {
            if a.verdict == Verdict::Accepted {
                a.verdict = Verdict::Stale;
            }
        }
        if self.commit_ledger(ledger).is_err() {
            self.data.notice = "task_save_failed".into();
        }
        self.line("tool_error", "delivery_changed".into());
        false
    }

    fn commit_ledger(&mut self, ledger: Ledger) -> Result<(), LocalError> {
        let bytes = serde_json::to_vec(&ledger).map_err(|_| failed())?;
        if bytes.len() > 1048576 {
            return Err(failed());
        }
        crate::atomic::replace(&self.file.with_extension("dispatch.json"), &bytes)
            .map_err(|_| failed())?;
        self.ledger = ledger;
        Ok(())
    }
    pub(super) fn reserve(
        &mut self,
        slot: usize,
        request: &str,
        prior: u64,
    ) -> Result<String, LocalError> {
        let c = self.state.calls.get(slot).ok_or_else(stale)?;
        let turn = &self.data.turn_id;
        if !self.ledger.permits(turn, request, Some(c)) {
            return Err(stale());
        }
        let mut ledger = self.ledger.clone();
        let id = Attempt::key(turn, request);
        let mut entry = Attempt {
            id: id.clone(),
            turn: turn.clone(),
            parent: None,
            retry_of: None,
            session: c.session_id.clone(),
            conversation: c.conversation_id.clone(),
            prior,
            verdict: Verdict::Submitted,
            proof: None,
        };
        if let Some(prev) = ledger.last().filter(|v| v.turn == *turn) {
            if prev.verdict == Verdict::Rework {
                entry.retry_of = Some(prev.id.clone());
                entry.parent = prev.parent.clone();
            } else {
                entry.parent = Some(prev.id.clone());
            }
        }
        ledger.0.push(entry);
        if ledger.0.len() > 32 * 24 {
            let first = ledger.0[0].turn.clone();
            if first == *turn {
                return Err(failed());
            }
            ledger.0.retain(|a| a.turn != first);
        }
        self.commit_ledger(ledger)?;
        Ok(id)
    }
    pub(super) fn settle(
        &mut self,
        id: &str,
        result: Verdict,
        proof: Option<String>,
    ) -> Result<(), LocalError> {
        let mut ledger = self.ledger.clone();
        let a = ledger
            .0
            .last_mut()
            .filter(|a| a.id == id && a.verdict == Verdict::Submitted)
            .ok_or_else(stale)?;
        a.verdict = result;
        a.proof = proof;
        self.commit_ledger(ledger)
    }
}

impl Worker {
    // 等待超时不等于成员已停止。只有晚到的新答复或用户明确解除才能开放下一轮。
    pub(super) fn reconcile(&self) -> bool {
        let (attempt, epoch, manual) = {
            let r = lock(&self.room);
            let Some(a) = r.ledger.last().filter(|a| a.verdict == Verdict::Submitted) else {
                return true;
            };
            (a.clone(), r.state.epoch, !r.isolated())
        };
        let progress = attempt.progress(self.backend.as_ref());
        if progress
            .as_ref()
            .is_some_and(|p| p.activity != SessionActivity::Idle)
        {
            return false;
        }
        let confirmed =
            progress.is_some_and(|p| p.reply_seq > attempt.prior && p.reply_seq == p.latest);
        if !confirmed {
            let question =
                "上次委派的执行结果未知。请先确认原成员已停止，再允许本轮继续。不会重发旧指令。";
            if !manual || self.approve(epoch, question.into()).is_err() {
                return false;
            }
            if attempt
                .progress(self.backend.as_ref())
                .is_some_and(|p| p.activity != SessionActivity::Idle)
            {
                return false;
            }
        }
        let mut r = lock(&self.room);
        !r.state.stopped
            && r.state.epoch == epoch
            && r.settle(&attempt.id, Verdict::Released, None).is_ok()
    }
}
