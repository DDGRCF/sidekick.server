//! 单个工作区的后台执行循环。调度模型与工具，持有本轮预算并管理原生会话。
use super::{
    Worker, active, batch, context, lock, mcp, model, native, retention, short, skills, tools,
};
use crate::bridge::rig_provider::{Failure, Prompt};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

struct Decision {
    answer: model::Answer,
    proposals: Vec<(String, retention::Origin)>,
    epoch: u64,
    guidance: u8,
}

const MAX_DELEGATES: usize = 3;

// 仅在会话归属未变化时复用。追加指令保留已经执行的工具回执。
struct Scope {
    epoch: u64,
    catalog: tools::Catalog,
    observations: context::Observations,
    recall: Option<retention::View>,
}

impl Scope {
    fn new(room: &super::Room) -> Self {
        Self {
            epoch: room.state.epoch,
            catalog: tools::Catalog::new(room),
            observations: Default::default(),
            recall: None,
        }
    }

    fn attach_memory(&mut self, input: &mut Value, bank: &super::Bank, query: String) {
        if self
            .recall
            .as_ref()
            .is_none_or(|view| !view.matches(&query))
        {
            self.recall = Some(retention::View::new(bank, query));
        }
        if let Some(view) = &self.recall {
            view.attach(input);
        }
    }
}

struct Step {
    epoch: u64,
    guidance: u8,
    policy: String,
    available: usize,
    rework: bool,
}

impl Step {
    fn snapshot(room: &super::Room, solo: bool, remaining: usize) -> Self {
        let rework = matches!(
            room.state.dispatch,
            super::dispatch::Dispatch::Rework { .. }
        ) && !room.state.denied;
        let policy = if room.state.denied || (!room.state.dispatch.ready() && !rework) {
            "read".to_owned()
        } else {
            room.data.tool_policy.clone()
        };
        let available = if solo || policy == "read" || rework {
            0
        } else {
            remaining
        };
        Self {
            epoch: room.state.epoch,
            guidance: room.state.guidance,
            policy,
            available,
            rework,
        }
    }
    fn current(&self, room: &super::Room) -> bool {
        !room.state.stopped
            && room.state.epoch == self.epoch
            && room.state.guidance == self.guidance
    }
    fn offer(&self, input: &mut Value, reads: usize, skill: Option<(&str, &Value)>) {
        if let Some((key, value)) = skill {
            input[key] = value.clone();
        }
        if self.rework {
            input["rework"] = json!(
                "Delivery not accepted. Use list_agents and send_agent only to follow up the same member, or report the blocker."
            );
        }
        input["tool_policy"] = json!(self.policy);
        if self.policy == "read" {
            input["tools"] = json!([]);
        } else {
            mcp::offer(input);
        }
        input["reads_left"] = json!(reads);
        input["tasks_left"] = json!(self.available);
    }

    fn infer(
        &self,
        worker: &Worker,
        prompt: Prompt,
        deadline: Instant,
    ) -> Result<model::Answer, Failure> {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or(Failure::Timeout)?;
        let response = native::infer(
            &worker.model_id,
            prompt,
            timeout,
            || !self.current(&lock(&worker.room)),
            |text| {
                let mut room = lock(&worker.room);
                if self.current(&room) {
                    room.state.draft =
                        (!text.is_empty()).then(|| (self.epoch, self.guidance, text.to_owned()));
                }
            },
        );
        lock(&worker.room).state.draft = None;
        response
    }
}

impl Worker {
    fn fail(&self, reason: Failure) {
        let mut r = lock(&self.room);
        r.data.notice = if r.state.stopped {
            "stopped"
        } else {
            reason.notice()
        }
        .into();
        r.reset_gate();
        r.data.active_tool.clear();
        for c in r.state.calls.iter_mut().filter(|c| active(c)) {
            c.status = "timeout".into();
        }
        let status = if r.state.stopped { "stopped" } else { "failed" };
        r.finish(status);
        r.state.epoch += 1;
    }
    // 切换归属时只更新 Scope，不重置当前决策的截止时间、工具预算或派工预算。
    fn decide(
        &self,
        solo: bool,
        remaining: usize,
        reads: &mut usize,
        skill: Option<(&str, &Value)>,
    ) -> Result<Decision, Failure> {
        let mut deadline = Instant::now() + Duration::from_secs(90);
        let operation = if remaining == MAX_DELEGATES {
            "plan"
        } else {
            "reflect"
        };
        let mut scope = Scope::new(&lock(&self.room));
        let mut replacements = 0;
        loop {
            let (step, mut input, (bank, query)) = {
                let room = lock(&self.room);
                if room.state.stopped {
                    return Err(Failure::Cancelled);
                }
                if room.state.epoch != scope.epoch {
                    replacements += 1;
                    if replacements >= 10 {
                        return Err(Failure::Invalid);
                    }
                    scope = Scope::new(&room);
                }
                (
                    Step::snapshot(&room, solo, remaining),
                    room.input(operation, solo, ""),
                    room.recall_snapshot(),
                )
            };
            scope.attach_memory(&mut input, &bank, query);
            if !step.current(&lock(&self.room)) {
                continue;
            }
            if !solo {
                step.offer(&mut input, *reads, skill);
            }
            let mut prompt = native::prepare(input).ok_or(Failure::Invalid)?;
            if !self.prepare_context(
                step.epoch,
                step.guidance,
                &mut prompt,
                &mut scope.observations,
            ) {
                continue;
            }
            let response = step.infer(self, prompt, deadline);
            if !step.current(&lock(&self.room)) {
                continue;
            }
            let answer = response?;
            if answer.batch.is_empty() {
                if answer.reply.trim().is_empty() || (answer.task.is_some() && step.available == 0)
                {
                    return Err(Failure::Invalid);
                }
                let view = scope.recall.as_ref().ok_or(Failure::Invalid)?;
                return Ok(Decision {
                    proposals: view.proposals(&answer, operation == "reflect"),
                    answer,
                    epoch: step.epoch,
                    guidance: step.guidance,
                });
            }
            if solo || *reads == 0 {
                return Err(Failure::Invalid);
            }
            let turn = batch::Turn {
                epoch: step.epoch,
                guidance: step.guidance,
                policy: &step.policy,
            };
            let started = Instant::now();
            let rows = self
                .run_batch(&mut scope.catalog, turn, answer.batch, reads)
                .ok_or(Failure::Invalid)?;
            deadline += started.elapsed();
            scope.observations.record(rows);
        }
    }

    pub(super) fn run(self, solo: bool, selected: Option<serde_json::Value>) {
        if !solo && lock(&self.room).data.tool_policy != "read" && !self.reconcile() {
            let mut r = lock(&self.room);
            r.reset_gate();
            r.state.dispatch = super::dispatch::Dispatch::Blocked;
            r.state.denied = true;
            r.data.phase = "thinking".into();
            r.line("tool_error", "previous delegation unresolved".into());
        }
        let mut remaining = MAX_DELEGATES;
        let mut reads = batch::MAX_CALLS;
        // 仅本轮规划和汇总可用。正文不进入对话、推荐、记忆或重连快照。
        let available = if !solo && selected.is_none() {
            let catalog = skills::Catalog::discover(&self.cwd, self.backend.rig_skill_home());
            (!catalog.is_empty()).then(|| catalog.view(true))
        } else {
            None
        };
        let skill_context = if let Some(page) = &selected {
            reads -= 1;
            Some(("selected_skill", page))
        } else {
            available.as_ref().map(|index| ("available_skills", index))
        };
        let deadline = Instant::now() + Duration::from_secs(3600);
        loop {
            let Decision {
                answer,
                epoch,
                guidance,
                proposals,
            } = match self.decide(solo, remaining, &mut reads, skill_context) {
                Ok(decision) => decision,
                Err(reason) => return self.fail(reason),
            };
            {
                let mut r = lock(&self.room);
                if (r.state.epoch != epoch || r.state.guidance != guidance) && !r.state.stopped {
                    continue;
                }
                if r.state.stopped
                    || answer.task.iter().any(|t| !r.data.tools.contains(&t.tool))
                    || (answer.task.is_some() && Instant::now() >= deadline)
                {
                    drop(r);
                    return self.fail(Failure::Invalid);
                }
                r.line("assistant", answer.reply);
                r.propose(proposals);
                r.state.epoch += 1;
                let Some(task) = answer.task else {
                    let status = r
                        .state
                        .outcome
                        .status(r.state.calls.iter().filter(|c| c.turn_id == r.data.turn_id));
                    let verified = r.check_proofs(&self.cwd);
                    let status = if !verified
                        || matches!(r.state.dispatch, super::dispatch::Dispatch::Rework { .. })
                        || (!r.state.dispatch.ready() && status == "done")
                    {
                        "failed"
                    } else {
                        status
                    };
                    r.finish(status);
                    return;
                };
                let steps = vec![format!("{} · {}", task.tool, short(&task.instruction))];
                if r.checkpoint(steps).is_err() {
                    drop(r);
                    return self.fail(Failure::Invalid);
                }
                r.data.phase = "working".into();
                remaining -= 1;
                let current = r.state.epoch;
                drop(r);
                let ticket = self.delegate(task, current, guidance);
                if let Some(ticket) = ticket {
                    self.wait_for_agent(ticket, deadline);
                }
                lock(&self.room).data.phase = "summarizing".into();
            }
        }
    }
}
