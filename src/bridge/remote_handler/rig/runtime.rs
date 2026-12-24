//! 每轮权限和一次性审批。模型只可提出请求，批准绑定当前轮次和具体提案。
use super::{
    Room, Worker, lock,
    tools::{Catalog, Query},
    workspace,
};
use crate::frames::RigRequest;
use crate::local_rpc::LocalError;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, &'static str>;
const CANCELLED: &str = "cancelled";
const DENIED: &str = "denied; do not retry or bypass this operation";

impl Room {
    pub(super) fn reset_gate(&mut self) {
        if !self.data.approval_id.is_empty() {
            self.attention("resolved");
        }
        self.data.approval_id.clear();
        self.data.approval_preview.clear();
        self.state.decision = None;
    }
    pub(super) fn control(&mut self, req: &RigRequest) -> std::result::Result<(), LocalError> {
        if self.data.phase == "idle" || self.state.stopped || req.turn_id != self.data.turn_id {
            return Err(super::stale());
        }
        match req.action.as_str() {
            "stop" => {
                self.checkpoint(vec![])?;
                self.state.stopped = true;
                self.state.epoch += 1;
                self.reset_gate();
                self.data.phase = "stopping".into();
            }
            "steer" => {
                if req.text.trim().is_empty()
                    || req.text.len() > 4096
                    || self.state.guidance >= 6
                    || !self.data.approval_id.is_empty()
                {
                    return Err(super::failed());
                }
                self.checkpoint(vec![])?;
                self.line("user", req.text.clone());
                self.state.guidance += 1;
            }
            "approve" | "reject"
                if !req.approval_id.is_empty() && self.data.approval_id == req.approval_id =>
            {
                self.reset_gate();
                self.state.denied = req.action == "reject";
                self.state.decision = Some(!self.state.denied);
                self.data.phase = "thinking".into();
            }
            _ => return Err(super::stale()),
        }
        Ok(())
    }
}
fn local(worker: &Worker, q: &Query) -> Result<Value> {
    let root = &worker.cwd;
    match q {
        Query::ListDir { path } => workspace::browse(root, path, None, false),
        Query::Find { path, query } => workspace::browse(root, path, Some(query), false),
        Query::Grep { path, query } => workspace::browse(root, path, Some(query), true),
        Query::Read { path, offset } => workspace::read(root, path, *offset),
        Query::ListSkills {} => Ok(workspace::skills::Catalog::discover(
            root,
            worker.backend.rig_skill_home(),
        )
        .view(false)),
        Query::ReadSkill { skill, offset } => {
            workspace::skills::page(root, worker.backend.rig_skill_home(), skill, *offset)
        }
        _ => Err("expected a local read tool"),
    }
}

// 原有 parallel 工具和 Pi 批次共用本地读取入口，单组最多三个工作线程。
pub(super) const READ_CONCURRENCY: usize = 3;
pub(super) fn local_reads(worker: &Worker, calls: &[&Query]) -> Vec<Result<Value>> {
    std::thread::scope(|scope| {
        let jobs: Vec<_> = calls
            .iter()
            .map(|q| {
                std::thread::Builder::new()
                    .name("rig-query".into())
                    .spawn_scoped(scope, move || local(worker, q))
            })
            .collect();
        jobs.into_iter()
            .map(|job| {
                job.map_err(|_| "worker busy")?
                    .join()
                    .map_err(|_| "read failed")?
            })
            .collect()
    })
}

fn parallel(worker: &Worker, calls: &[Query]) -> Result<Value> {
    if !(1..=READ_CONCURRENCY).contains(&calls.len()) {
        return Err("expected 1-3 calls");
    }
    let refs: Vec<_> = calls.iter().collect();
    Ok(Value::Array(
        local_reads(worker, &refs)
            .into_iter()
            .map(|v| v.unwrap_or_else(|e| json!({"error":e})))
            .collect(),
    ))
}

impl Worker {
    pub(super) fn approve(&self, epoch: u64, preview: String) -> Result<()> {
        let until = Instant::now() + Duration::from_secs(180);
        {
            let mut r = lock(&self.room);
            if r.state.epoch != epoch || r.state.stopped {
                return Err(CANCELLED);
            }
            r.data.approval_id = crate::bridge::service::random_instance_hex();
            r.data.approval_preview = preview;
            r.data.phase = "approval".into();
            r.attention("approval");
        }
        loop {
            {
                let mut r = lock(&self.room);
                if r.state.epoch != epoch || r.state.stopped {
                    return Err(CANCELLED);
                }
                if Instant::now() >= until {
                    return Err("approval expired");
                }
                if let Some(granted) = r.state.decision.take() {
                    return if granted { Ok(()) } else { Err(DENIED) };
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    fn follow_up(
        &self,
        epoch: u64,
        catalog: &mut Catalog,
        index: usize,
        text: &str,
    ) -> Result<Value> {
        let c = catalog
            .target(self, epoch, index)
            .ok_or("agent unavailable")?;
        if text.trim().is_empty() || text.len() > 4096 {
            return Err("invalid prompt");
        }
        self.approve(epoch, format!("{} · {}\n\n{text}", c.tool, c.session_id))?;
        let mut r = lock(&self.room);
        if r.state.epoch != epoch || r.state.stopped {
            return Err(CANCELLED);
        }
        let call = r
            .state
            .calls
            .iter_mut()
            .find(|v| **v == c)
            .ok_or(CANCELLED)?;
        let handle = self.backend.rpc_session(&c.session_id).ok_or(CANCELLED)?;
        if !handle.is_live()
            || handle.conversation_id() != c.conversation_id
            || handle.proto_session().activity != crate::frames::SessionActivity::Idle
        {
            return Err("agent busy");
        }
        let (_, _, prior) = self
            .backend
            .get_messages_page(&c.tool, &c.conversation_id, 0, 0, 1)
            .map_err(|_| "cannot verify agent history")?;
        self.backend
            .send_prompt_to(&c.session_id, &c.conversation_id, text)
            .map_err(|_| "send failed")?;
        call.status = "starting".into();
        call.preview.clear();
        call.instruction = text.into();
        drop(r);
        let until = Instant::now() + Duration::from_secs(300);
        loop {
            std::thread::sleep(Duration::from_millis(550));
            let mut r = lock(&self.room);
            let valid = r.state.epoch == epoch && !r.state.stopped;
            let call = r
                .state
                .calls
                .iter_mut()
                .find(|v| {
                    v.session_id == c.session_id
                        && v.conversation_id == c.conversation_id
                        && super::active(v)
                })
                .ok_or(CANCELLED)?;
            if !valid || Instant::now() >= until {
                call.status = "timeout".into();
                return Err("no longer waiting for agent");
            }
            let previous = call.status.clone();
            self.observe(call);
            if call.status == "done" {
                // 空闲状态可能早于新一轮的工作事件，不能把上一次预览当作本次答复。
                let fresh = self
                    .backend
                    .get_messages_page(&c.tool, &c.conversation_id, 0, 0, 8)
                    .ok()
                    .and_then(|(page, _, _)| {
                        page.into_iter().rev().find(|m| {
                            m.seq > prior
                                && m.conversation_id == c.conversation_id
                                && m.role == crate::frames::Role::Assistant
                        })
                    });
                if let Some(message) = fresh {
                    call.preview = super::tools::text(&message, 0, 512)["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                } else {
                    call.preview.clear();
                    call.status = if previous == "starting" {
                        "starting"
                    } else {
                        "finished"
                    }
                    .into();
                }
            }
            if !super::active(call) {
                catalog.refresh(index, call);
                return Ok(json!({"status":call.status,"reply":call.preview}));
            }
        }
    }

    pub(super) fn step(
        &self,
        catalog: &mut Catalog,
        epoch: u64,
        q: &Query,
        policy: &str,
    ) -> Result<Value> {
        if !q.tool().access().allowed(policy) {
            return Err(DENIED);
        }
        let root = &self.cwd;
        match q {
            Query::ReflectMemory {
                query,
                since,
                until,
                include_facts,
            } => self.reflect_memory(
                query,
                epoch,
                super::hindsight::Window {
                    since: *since,
                    until: *until,
                },
                *include_facts,
            ),
            Query::Parallel { calls } => parallel(self, calls),
            Query::Write { path, content }
            | Query::Edit {
                path, new: content, ..
            } => {
                let old = if let Query::Edit { old, .. } = q {
                    Some(old.as_str())
                } else {
                    None
                };
                let change = workspace::Change::prepare(root, path, old, content)?;
                if policy != "edit" {
                    self.approve(epoch, change.preview.clone())?;
                }
                let r = lock(&self.room);
                if r.state.epoch != epoch || r.state.stopped {
                    return Err(CANCELLED);
                }
                change.apply(root)
            }
            Query::McpList { server } | Query::McpCall { server, .. } => self.mcp(epoch, server, q),
            Query::SendAgent { agent, text } => self.follow_up(epoch, catalog, *agent, text),
            Query::Shell { .. } | Query::GitStatus {} | Query::GitDiff { .. } => {
                self.command(epoch, q)
            }
            Query::Read { .. }
            | Query::Grep { .. }
            | Query::Find { .. }
            | Query::ListDir { .. }
            | Query::ListSkills {}
            | Query::ReadSkill { .. } => local(self, q),
            Query::ListAgents {}
            | Query::ReadConversation { .. }
            | Query::ReadMessage { .. }
            | Query::ReadArtifact { .. }
            | Query::ListArtifacts { .. }
            | Query::RecallMemory(_) => catalog
                .query(self, epoch, q)
                .ok_or("unavailable or outside delegated scope"),
        }
    }
}
