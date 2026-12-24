//! Pi 1.10.0 agent-loop.ts 的批次调度。先校验，独立读取并行，其余整批串行，结果按模型顺序提交。
//! 审批和任务记录仍由唯一的工作线程持有，读取线程不接触 Room 或会话目录。
use super::{
    Room, Worker, agent_state, lock, runtime,
    tools::{Catalog, Query},
};
use crate::bridge::rig_provider::Receipt;
use rig_core::message::ToolCall;
use serde_json::{Value, json};

pub(super) const MAX_CALLS: usize = 20;

pub(super) struct Call {
    pub(super) call: ToolCall,
    pub(super) query: Result<Query, &'static str>,
}

impl Call {
    fn parallel_safe(&self) -> bool {
        matches!(
            self.query,
            Err(_)
                | Ok(Query::Read { .. }
                    | Query::ListDir { .. }
                    | Query::Find { .. }
                    | Query::Grep { .. }
                    | Query::ListSkills {}
                    | Query::ReadSkill { .. })
        )
    }

    fn charge(&mut self, left: &mut usize) {
        let cost = match &self.query {
            Ok(Query::Parallel { calls }) => calls.len().max(1),
            _ => 1,
        };
        if cost > *left {
            self.query = Err("Tool budget exceeded. This call was not executed.")
        }
        *left = left.saturating_sub(cost);
    }

    fn receipt(mut self, room: &mut Room, result: Result<Value, &'static str>) -> Option<Receipt> {
        let name = self.call.function.name.as_str();
        let ok = result
            .as_ref()
            .is_ok_and(|v| agent_state::successful(name, v));
        if self.query.is_ok() {
            room.operation(name, Some(ok)).ok()?;
        }
        room.state.outcome.record(name, ok);
        room.line(if ok { "tool" } else { "tool_error" }, name.to_owned());
        // 拒绝的提案与有副作用的参数均不进入模型历史。
        if self.query.is_err()
            || matches!(name, "edit" | "write" | "shell" | "send_agent" | "mcp_call")
        {
            self.call.function.arguments.clear();
            self.call.function.invalid_arguments = None;
        }
        Some(Receipt {
            call: self.call,
            result: result.unwrap_or_else(|error| json!({"error":error})),
            error: !ok,
        })
    }
}

pub(super) struct Turn<'a> {
    pub(super) epoch: u64,
    pub(super) guidance: u8,
    pub(super) policy: &'a str,
}

impl Worker {
    pub(super) fn run_batch(
        &self,
        catalog: &mut Catalog,
        turn: Turn<'_>,
        mut batch: Vec<Call>,
        reads: &mut usize,
    ) -> Option<Vec<Receipt>> {
        batch.first()?;
        for call in &mut batch {
            call.charge(reads);
        }
        let parallel = batch.len() > 1 && batch.iter().all(Call::parallel_safe);
        let mut rows = Vec::with_capacity(batch.len());
        let width = if parallel {
            runtime::READ_CONCURRENCY
        } else {
            1
        };
        let count = batch.len();
        let mut pending = batch.into_iter();
        while pending.len() > 0 {
            let group: Vec<_> = pending.by_ref().take(width).collect();
            let (policy, steered) = {
                let mut r = lock(&self.room);
                if r.state.epoch != turn.epoch || r.state.stopped {
                    break;
                }
                let steered = r.state.guidance != turn.guidance;
                if !steered {
                    if parallel {
                        r.data.active_tool = "parallel".into();
                    } else if group[0].query.is_ok() {
                        r.operation(group[0].call.function.name.as_str(), None)
                            .ok()?;
                        r.data.active_tool = group[0].call.function.name.as_str().to_owned();
                    }
                }
                // 同一批中前一项被拒绝后，后续项也要重新套用只读权限。
                (if r.state.denied { "read" } else { turn.policy }, steered)
            };
            let mut results = if steered {
                vec![Err("Skipped after new user guidance."); group.len()].into_iter()
            } else if parallel {
                let queries: Vec<_> = group.iter().filter_map(|c| c.query.as_ref().ok()).collect();
                runtime::local_reads(&self.cwd, &queries).into_iter()
            } else {
                let result = match &group[0].query {
                    Ok(q) => self.step(catalog, turn.epoch, q, policy),
                    Err(e) => Err(*e),
                };
                vec![result].into_iter()
            };
            let mut r = lock(&self.room);
            r.reset_gate();
            r.data.active_tool.clear();
            if r.data.phase == "approval" {
                r.data.phase = "thinking".into();
            }
            if r.state.epoch != turn.epoch || r.state.stopped {
                break;
            }
            for call in group {
                let result = match &call.query {
                    Err(e) if !steered => Err(*e),
                    _ => results.next()?,
                };
                rows.push(call.receipt(&mut r, result)?);
            }
        }
        // epoch 改变时外层决策会丢弃本次观察，不能将部分批次发给模型。
        if rows.len() != count {
            return Some(Vec::new());
        }
        Some(rows)
    }
}
