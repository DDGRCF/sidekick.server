//! 每轮由唯一 Worker 持有派工权。新委派与跟进共用发送、等待、验收流程。
//! 仅本次派发之后的答复能释放派工权。异常和所有权转移只允许本轮只读收尾。
use super::ledger::Verdict;
use super::{Room, Worker, active, lock, model, stale};
use crate::{
    frames::{RigCall, SessionActivity},
    local_rpc::LocalError,
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) enum Dispatch {
    #[default]
    Ready,
    Starting,
    Waiting,
    Rework {
        index: usize,
        artifact: String,
        original: String,
    },
    Blocked,
}
impl Dispatch {
    pub(super) fn ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

// 等待期间只有持有 Ticket 的 Worker 能追加或回收调用，手机只能更改状态。
pub(super) struct Ticket {
    index: usize,
    prior: u64,
    settled_runs: u64,
    id: String,
    artifact: String,
    original: String,
}

impl Worker {
    pub(super) fn delegate(&self, task: model::Task, epoch: u64, guidance: u8) -> Option<Ticket> {
        {
            let mut r = lock(&self.room);
            if !r.state.dispatch.ready()
                || !r.ledger.permits(&r.data.turn_id, &task.request, None)
                || r.state.stopped
                || r.state.denied
                || r.state.epoch != epoch
                || r.state.guidance != guidance
            {
                return None;
            }
            if !r.check_proofs(&self.cwd) {
                return None;
            }
            r.state.dispatch = Dispatch::Starting;
        }
        let mut c = RigCall {
            tool: task.tool,
            instruction: task.instruction,
            status: "failed".into(),
            ..Default::default()
        };
        let instance = crate::bridge::service::random_instance_hex();
        // 创建进程期间允许手机停止和改派，提交指令前重新核对。
        let session = self
            .backend
            .start_session(&c.tool, &self.cwd, "", &instance);
        if let Ok(s) = session {
            c.session_id = s.id;
            c.conversation_id = s.conversation.map(|v| v.id).unwrap_or_default();
        }
        let mut r = lock(&self.room);
        r.state.dispatch = Dispatch::Ready;
        if r.state.stopped || r.state.epoch != epoch || r.state.guidance != guidance {
            drop(r);
            if !c.session_id.is_empty() {
                let _ = self.backend.stop_session(&c.session_id);
            }
            return None;
        }
        if c.conversation_id.is_empty() && !c.session_id.is_empty() {
            let _ = self.backend.stop_session(&c.session_id);
        }
        c.turn_id = r.data.turn_id.clone();
        r.state.record(c);
        let index = r.state.calls.len() - 1;
        self.dispatch(&mut r, index, &task.request, task.artifact)
            .ok()
    }

    pub(super) fn dispatch(
        &self,
        r: &mut Room,
        index: usize,
        request: &str,
        artifact: String,
    ) -> Result<Ticket, LocalError> {
        let (artifact, original) = match &r.state.dispatch {
            Dispatch::Ready => (
                artifact,
                r.state
                    .calls
                    .get(index)
                    .ok_or_else(stale)?
                    .instruction
                    .clone(),
            ),
            Dispatch::Rework {
                index: owner,
                artifact,
                original,
            } if *owner == index => (artifact.clone(), original.clone()),
            _ => return Err(stale()),
        };
        if r.state.stopped || r.state.denied || !r.check_proofs(&self.cwd) {
            return Err(stale());
        }
        r.state.dispatch = Dispatch::Blocked;
        let c = r.state.calls.get_mut(index).ok_or_else(stale)?;
        c.status = "failed".into();
        c.preview.clear();
        if c.conversation_id.is_empty() {
            return Err(stale());
        }
        let before = self
            .backend
            .rpc_session(&c.session_id)
            .and_then(|s| s.agent_progress(&c.conversation_id))
            .ok_or_else(stale)?;
        if before.activity != SessionActivity::Idle {
            return Err(stale());
        }
        let prior = before.latest;
        let id = r.reserve(index, request, prior)?;
        let c = &mut r.state.calls[index];
        self.backend
            .send_prompt_to(&c.session_id, &c.conversation_id, &c.instruction)?;
        c.status = "starting".into();
        r.state.dispatch = Dispatch::Waiting;
        Ok(Ticket {
            index,
            prior,
            settled_runs: before.settled_runs,
            id,
            artifact,
            original,
        })
    }

    pub(super) fn wait_for_agent(&self, ticket: Ticket, deadline: Instant) -> Option<RigCall> {
        loop {
            {
                let mut r = lock(&self.room);
                let stopped = r.state.stopped;
                let call = r.state.calls.get_mut(ticket.index)?;
                if active(call) {
                    if stopped {
                        call.status = "stopped".into();
                    } else if Instant::now() >= deadline {
                        call.status = "timeout".into();
                    } else {
                        self.observe(call, ticket.prior, ticket.settled_runs);
                    }
                }
                if !active(call) {
                    let mut result = call.clone();
                    if result.status != "done" {
                        r.state.dispatch = Dispatch::Blocked;
                        if result.status == "independent" {
                            let _ = r.settle(&ticket.id, Verdict::Released, None);
                        } else if matches!(result.status.as_str(), "failed" | "finished") {
                            let _ = r.settle(&ticket.id, Verdict::Blocked, None);
                        }
                        return Some(result);
                    }
                    call.status = "working".into();
                    call.preview.clear();
                    let version = (r.state.epoch, r.state.guidance);
                    drop(r);
                    result.instruction.clone_from(&ticket.original);
                    let (mut verdict, proof) =
                        self.review(&result, ticket.prior, &ticket.artifact, deadline);
                    let mut r = lock(&self.room);
                    let current = r.state.calls.get(ticket.index)?;
                    if !active(current)
                        || r.state.stopped
                        || version != (r.state.epoch, r.state.guidance)
                    {
                        verdict = Verdict::Blocked;
                    }
                    if r.settle(&ticket.id, verdict, proof.as_ref().map(|p| p.digest()))
                        .is_err()
                    {
                        r.data.notice = "task_save_failed".into();
                        verdict = Verdict::Blocked;
                    }
                    let c = r.state.calls.get_mut(ticket.index)?;
                    if active(c) {
                        c.status = match verdict {
                            Verdict::Accepted => "done",
                            Verdict::Rework => "finished",
                            _ => "failed",
                        }
                        .into();
                        c.preview = result.preview;
                    }
                    let answer = c.clone();
                    if answer.status != "independent" {
                        let step = match verdict {
                            Verdict::Accepted => "✓ verify_delivery",
                            Verdict::Rework => "↺ verify_delivery",
                            _ => "× verify_delivery",
                        };
                        if r.checkpoint(vec![step.into()]).is_err() {
                            r.data.notice = "task_save_failed".into();
                            verdict = Verdict::Blocked;
                        }
                    }
                    r.state.dispatch = match verdict {
                        Verdict::Accepted => {
                            if let Some(proof) = proof {
                                r.state.proofs.push(proof);
                            }
                            Dispatch::Ready
                        }
                        Verdict::Rework => Dispatch::Rework {
                            index: ticket.index,
                            artifact: ticket.artifact,
                            original: ticket.original,
                        },
                        _ => Dispatch::Blocked,
                    };
                    return Some(answer);
                }
            }
            std::thread::sleep(Duration::from_millis(550));
        }
    }

    pub(super) fn observe(&self, c: &mut RigCall, prior: u64, settled_runs: u64) {
        let Some(progress) = self
            .backend
            .rpc_session(&c.session_id)
            .and_then(|s| s.agent_progress(&c.conversation_id))
        else {
            c.status = "closed".into();
            return;
        };
        c.status = match progress.activity {
            SessionActivity::WaitingInput => "question",
            SessionActivity::WaitingApproval => "approval",
            SessionActivity::Working => "working",
            SessionActivity::Error => "failed",
            SessionActivity::Idle if progress.latest > prior && progress.turn_error => "failed",
            SessionActivity::Idle
                if progress.reply_seq > prior && progress.reply_seq == progress.latest =>
            {
                c.preview = progress.preview;
                "done"
            }
            SessionActivity::Idle
                if c.status != "starting" || progress.settled_runs != settled_runs =>
            {
                "finished"
            }
            _ => "starting",
        }
        .into();
    }
}
