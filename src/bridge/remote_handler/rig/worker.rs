//! 单个工作区的后台执行循环。调度模型与工具，持有本轮预算并管理原生会话。
use super::{
    Worker, active, batch, context, lock, mcp, model, native, retention, short, skills, stale,
    tools,
};
use crate::{
    frames::{RigCall, SessionActivity},
    local_rpc::LocalError,
};
use serde_json::json;
use std::time::{Duration, Instant};

struct Decision {
    answer: model::Answer,
    proposals: Vec<(String, retention::Origin)>,
    epoch: u64,
    guidance: u8,
}

impl Worker {
    fn fail(&self) {
        let mut r = lock(&self.room);
        r.data.notice = if r.state.stopped {
            "stopped"
        } else {
            "inference_failed"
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
    // 每次决策单独分配工具编号和上下文。移交使 epoch 失效，整段在途观察随之作废。
    fn decide(
        &self,
        solo: bool,
        remaining: usize,
        reads: &mut usize,
        skill_context: Option<(&str, &serde_json::Value)>,
    ) -> Option<Decision> {
        let mut deadline = Instant::now() + Duration::from_secs(90);
        let operation = if remaining == 3 { "plan" } else { "reflect" };
        for _ in 0..10 {
            let (epoch, mut catalog) = {
                let room = lock(&self.room);
                if room.state.stopped {
                    return None;
                }
                (room.state.epoch, tools::Catalog::new(&room))
            };
            let mut results = context::Observations::default();
            let mut cached: Option<retention::View> = None;
            loop {
                let (mut input, guidance, (bank, query), policy) = {
                    let room = lock(&self.room);
                    if room.state.epoch != epoch {
                        break;
                    }
                    (
                        room.input(operation, solo, ""),
                        room.state.guidance,
                        room.recall_snapshot(),
                        if room.state.denied {
                            "read".to_owned()
                        } else {
                            room.data.tool_policy.clone()
                        },
                    )
                };
                // 用户明确拒绝后，本轮只允许查询。模型无法换工具或新派工绕开拒绝。
                let available = if solo || policy == "read" {
                    0
                } else {
                    remaining
                };
                if cached.as_ref().is_some_and(|view| !view.matches(&query)) {
                    cached = None;
                }
                let view = cached.get_or_insert_with(|| retention::View::new(&bank, query));
                view.attach(&mut input);
                {
                    let r = lock(&self.room);
                    if r.state.epoch != epoch {
                        break;
                    }
                    if r.state.guidance != guidance {
                        continue;
                    }
                }
                if !solo {
                    if let Some((key, value)) = skill_context {
                        input[key] = value.clone();
                    }
                    input["tool_policy"] = json!(policy);
                    if policy != "read" {
                        mcp::offer(&mut input);
                    } else {
                        input["tools"] = json!([]);
                    }
                    input["reads_left"] = json!(*reads);
                    input["tasks_left"] = json!(available);
                }
                let mut prompt = native::prepare(input)?;
                if !self.prepare_context(epoch, guidance, &mut prompt, &mut results) {
                    continue;
                }
                let answer = native::infer(
                    prompt,
                    deadline.checked_duration_since(Instant::now())?,
                    || {
                        let r = lock(&self.room);
                        r.state.epoch != epoch || r.state.guidance != guidance
                    },
                    |text| {
                        let mut r = lock(&self.room);
                        if (r.state.epoch, r.state.guidance) == (epoch, guidance)
                            && !r.state.stopped
                        {
                            r.state.draft =
                                (!text.is_empty()).then(|| (epoch, guidance, text.to_owned()));
                        }
                    },
                );
                {
                    let mut r = lock(&self.room);
                    r.state.draft = None;
                    if r.state.epoch != epoch {
                        break;
                    }
                    if r.state.guidance != guidance {
                        continue;
                    }
                }
                let answer = answer?;
                if answer.batch.is_empty() {
                    if answer.reply.trim().is_empty() || answer.tasks.len() > available {
                        return None;
                    }
                    let proposals = view.proposals(&answer, operation == "reflect");
                    return Some(Decision {
                        answer,
                        epoch,
                        guidance,
                        proposals,
                    });
                };
                if solo || *reads == 0 {
                    return None;
                }
                let started = Instant::now();
                let turn = batch::Turn {
                    epoch,
                    guidance,
                    policy: &policy,
                };
                let row = self.run_batch(&mut catalog, turn, answer.batch, reads)?;
                deadline += started.elapsed();
                results.record(row);
            }
        }
        None
    }

    pub(super) fn run(self, solo: bool, selected: Option<serde_json::Value>) {
        let mut remaining = 3;
        let mut reads = batch::MAX_CALLS;
        // 仅本轮规划和汇总可用。正文不进入对话、推荐、记忆或重连快照。
        let available = if !solo && selected.is_none() {
            let catalog = skills::Catalog::discover(&self.cwd);
            (!catalog.entries.is_empty()).then(|| catalog.view(true))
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
            let Some(Decision {
                answer,
                epoch,
                guidance,
                proposals,
            }) = self.decide(solo, remaining, &mut reads, skill_context)
            else {
                return self.fail();
            };
            {
                let mut r = lock(&self.room);
                if (r.state.epoch != epoch || r.state.guidance != guidance) && !r.state.stopped {
                    continue;
                }
                if r.state.stopped
                    || answer.tasks.iter().any(|t| !r.data.tools.contains(&t.tool))
                    || (!answer.tasks.is_empty() && Instant::now() >= deadline)
                {
                    drop(r);
                    return self.fail();
                }
                r.line("assistant", answer.reply);
                r.propose(proposals);
                r.state.epoch += 1;
                if answer.tasks.is_empty() {
                    let status = r
                        .state
                        .outcome
                        .status(r.state.calls.iter().filter(|c| c.turn_id == r.data.turn_id));
                    r.finish(status);
                    return;
                }
                let steps = answer
                    .tasks
                    .iter()
                    .map(|t| format!("{} · {}", t.tool, short(&t.instruction)))
                    .collect();
                if r.checkpoint(steps).is_err() {
                    drop(r);
                    return self.fail();
                }
                r.data.phase = "working".into();
            }
            remaining -= answer.tasks.len();
            self.execute(answer.tasks, deadline);
        }
    }

    fn execute(&self, tasks: Vec<model::Task>, deadline: Instant) {
        for task in tasks {
            if lock(&self.room).state.stopped {
                return;
            }
            let mut c = RigCall {
                tool: task.tool,
                instruction: task.instruction,
                status: "failed".into(),
                ..Default::default()
            };
            if self.launch(&mut c).is_ok() {
                c.status = "starting".into();
            }
            let mut r = lock(&self.room);
            c.turn_id = r.data.turn_id.clone();
            r.state.record(c);
        }
        loop {
            {
                let mut r = lock(&self.room);
                if r.state.stopped {
                    return;
                }
                let turn = r.data.turn_id.clone();
                for call in r
                    .state
                    .calls
                    .iter_mut()
                    .filter(|c| c.turn_id == turn && active(c))
                {
                    self.observe(call);
                    if Instant::now() >= deadline && active(call) {
                        call.status = "timeout".into();
                    }
                }
                if !r.state.calls.iter().any(active) {
                    r.data.phase = "summarizing".into();
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(550));
        }
    }
    fn launch(&self, c: &mut RigCall) -> Result<(), LocalError> {
        let instance = crate::bridge::service::random_instance_hex();
        let session = self
            .backend
            .start_session(&c.tool, &self.cwd, "", &instance)?;
        c.session_id = session.id;
        c.conversation_id = session.conversation.map(|v| v.id).unwrap_or_default();
        if c.conversation_id.is_empty() {
            let _ = self.backend.stop_session(&c.session_id);
            return Err(stale());
        }
        self.backend
            .send_prompt_to(&c.session_id, &c.conversation_id, &c.instruction)
    }
    pub(super) fn observe(&self, c: &mut RigCall) {
        let Some(s) = self
            .backend
            .rpc_session(&c.session_id)
            .filter(|s| s.is_live() && s.conversation_id() == c.conversation_id)
        else {
            c.status = "closed".into();
            return;
        };
        let p = s.proto_session();
        c.status = match p.activity {
            SessionActivity::WaitingInput => "question",
            SessionActivity::WaitingApproval => "approval",
            SessionActivity::Working => "working",
            SessionActivity::Error => "failed",
            SessionActivity::Idle if !p.last_reply_preview.is_empty() => "done",
            SessionActivity::Idle if c.status == "working" => "finished",
            _ => "starting",
        }
        .into();
        c.preview = if c.status == "done" {
            short(&p.last_reply_preview)
        } else {
            String::new()
        };
    }
}
