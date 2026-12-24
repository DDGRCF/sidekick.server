//! 每个登记工作区一个有界任务簿。接纳任务和推进计划在同一次原子替换中提交。
//! 不持久化工具返回、审批令牌及原生会话控制权。写操作的执行结果不确定时禁止自动重放。
use super::{
    LocalBackend, LocalError, Manager, RigRequest, RigResponse, Room, failed, lock, memory, stale,
};
use crate::frames::{RigAlert, RigPlan, RigTask};
use jiff::{Timestamp, civil::Weekday};
use std::{
    collections::VecDeque,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
type Result<T> = std::result::Result<T, LocalError>;

pub(crate) fn now() -> i64 {
    Timestamp::now().as_second()
}
fn token() -> Result<String> {
    let mut key = [0u8; 16];
    getrandom::fill(&mut key).map_err(|_| failed())?;
    Ok(format!("{:032x}", u128::from_le_bytes(key)))
}
fn invalid() -> LocalError {
    LocalError::invalid("invalid Rig schedule")
}

fn local(at: i64, zone: &str) -> Result<jiff::Zoned> {
    if zone.is_empty()
        || zone.len() > 96
        || zone.split('/').any(|p| p.is_empty() || p.starts_with('.'))
        || !zone
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/_+-".contains(&c))
    {
        return Err(invalid());
    }
    Timestamp::from_second(at)
        .and_then(|t| t.in_tz(zone))
        .map_err(|_| invalid())
}

fn weekday(day: Weekday) -> bool {
    !matches!(day, Weekday::Saturday | Weekday::Sunday)
}

// 从当前日历日期重新求下一次触发。停机漏掉多个周期只补一次，跨夏令时保留原钟点。
fn next(p: &RigPlan, after: i64) -> Result<i64> {
    let anchor = local(p.anchor, &p.zone)?;
    let mut date = local(after, &p.zone)?.date();
    for _ in 0..8 {
        let eligible = match p.cadence.as_str() {
            "daily" => true,
            "weekdays" => weekday(date.weekday()),
            "weekly" => anchor.weekday() == date.weekday(),
            _ => return Err(invalid()),
        };
        if eligible {
            let at = date
                .to_datetime(anchor.time())
                .to_zoned(anchor.time_zone().clone())
                .map_err(|_| invalid())?
                .timestamp()
                .as_second();
            if at > after {
                return Ok(at);
            }
        }
        date = date.tomorrow().map_err(|_| invalid())?;
    }
    Err(invalid())
}

fn validate(p: &RigPlan, at: i64) -> Result<()> {
    let first = local(p.next_at, &p.zone)?;
    if p.next_at <= at
        || p.next_at > at + 366 * 86400 * 10
        || p.goal.trim().is_empty()
        || p.goal.len() > 8192
        || !matches!(p.policy.as_str(), "read" | "review")
        || !matches!(p.cadence.as_str(), "once" | "daily" | "weekdays" | "weekly")
        || (p.cadence == "weekdays" && !weekday(first.weekday()))
    {
        return Err(invalid());
    }
    Ok(())
}

// 每个工作站最多 64 条状态变化。每个已握手连接独立消费，只保留同一任务的最新提醒。
#[derive(Default)]
pub(crate) struct Feed {
    queue: Mutex<(u64, VecDeque<(u64, RigAlert)>)>,
    pub(crate) wake: tokio::sync::Notify,
}
impl Feed {
    fn publish(&self, key: &str, kind: &str, id: String) {
        let mut q = lock(&self.queue);
        q.1.retain(|(_, a)| a.key != key);
        if !kind.is_empty() {
            q.0 += 1;
            let seq = q.0;
            q.1.push_back((
                seq,
                RigAlert {
                    key: key.into(),
                    kind: kind.into(),
                    event_id: id,
                },
            ));
            if q.1.len() > 64 {
                q.1.pop_front();
            }
            self.wake.notify_one();
        }
    }
    pub(crate) fn next(&self, cursor: &mut u64) -> Option<RigAlert> {
        let q = lock(&self.queue);
        let (seq, alert) = q.1.iter().find(|(seq, _)| seq > cursor)?;
        *cursor = *seq;
        Some(alert.clone())
    }
}

pub(super) struct Book {
    path: PathBuf,
    data: RigResponse,
    feed: Arc<Feed>,
}

impl Book {
    pub(super) fn load(file: &Path, feed: Arc<Feed>) -> Result<Self> {
        let path = file.with_extension("tasks.pb");
        let mut data = match std::fs::File::open(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RigResponse::default(),
            Err(_) => return Err(failed()),
            Ok(f) => {
                let mut raw = Vec::new();
                f.take(1_048_577)
                    .read_to_end(&mut raw)
                    .map_err(|_| failed())?;
                if raw.len() > 1_048_576 {
                    return Err(failed());
                }
                RigResponse::decode(&raw).map_err(|_| failed())?
            }
        };
        if data.plans.len() > 16 || data.tasks.len() > 32 {
            return Err(failed());
        }
        let mut recovered = false;
        for task in &mut data.tasks {
            if task.status == "running" && (task.policy != "read" || task.recovered) {
                task.status = "unknown".into();
                recovered = true;
            }
        }
        let book = Self { path, data, feed };
        if recovered {
            book.save(&book.data)?;
        }
        let recent = now() - 86400;
        for t in book
            .data
            .tasks
            .iter()
            .filter(|t| t.started_at >= recent && t.status != "running")
        {
            book.alert(t);
        }
        Ok(book)
    }
    fn save(&self, d: &RigResponse) -> Result<()> {
        let bytes = d.encode();
        if bytes.len() > 1_048_576 {
            return Err(failed());
        }
        crate::atomic::replace(&self.path, &bytes).map_err(|_| failed())
    }
    fn commit(&mut self, d: RigResponse) -> Result<()> {
        self.save(&d)?;
        self.data = d;
        Ok(())
    }
    pub(super) fn dormant(&self) -> bool {
        self.data.plans.is_empty() && !self.data.tasks.iter().any(|t| t.status == "running")
    }
    pub(super) fn seen(&self, turn: &str) -> bool {
        self.data.tasks.iter().any(|t| t.turn_id == turn)
    }
    pub(super) fn clear(&mut self) -> Result<()> {
        let mut d = self.data.clone();
        d.tasks.clear();
        self.save(&d)?;
        for t in &self.data.tasks {
            self.feed.publish(&t.key, "", String::new());
        }
        self.data = d;
        Ok(())
    }
    pub(super) fn change(&mut self, req: &RigRequest, at: i64, home: &str) -> Result<()> {
        let mut p = req.plan.as_deref().ok_or_else(invalid)?.clone();
        let mut d = self.data.clone();
        if req.action == "schedule" {
            validate(&p, at)?;
            if !p.skill.is_empty() {
                super::skills::page(&req.cwd, home, &p.skill, 0).map_err(|_| invalid())?;
            }
            p.anchor = p.next_at;
        }
        if p.id.is_empty() {
            if req.action != "schedule" || d.plans.len() >= 16 || !p.revision.is_empty() {
                return Err(invalid());
            }
            if d.plans.iter().any(|v| {
                v.anchor == p.anchor
                    && v.goal == p.goal
                    && v.cadence == p.cadence
                    && v.zone == p.zone
                    && v.policy == p.policy
                    && v.skill == p.skill
            }) {
                return Ok(());
            }
            p.id = token()?;
            p.revision = token()?;
            p.paused = false;
            d.plans.push(p);
        } else {
            let i = d
                .plans
                .iter()
                .position(|v| v.id == p.id && v.revision == p.revision)
                .ok_or_else(stale)?;
            let existing = &mut d.plans[i];
            match req.action.as_str() {
                "cancel" => {
                    d.plans.remove(i);
                    return self.commit(d);
                }
                "pause" => existing.paused = true,
                "resume" => {
                    if existing.next_at <= at {
                        existing.next_at = next(existing, at)?;
                    }
                    existing.paused = false;
                }
                "schedule" => {
                    p.paused = existing.paused;
                    *existing = p;
                }
                _ => return Err(invalid()),
            }
            existing.revision = token()?;
        }
        self.commit(d)
    }
    fn alert(&self, t: &RigTask) {
        let kind = match t.status.as_str() {
            "done" | "answered" | "checked" => "turn_completed",
            "stopped" => "resolved",
            _ => "error",
        };
        self.feed.publish(&t.key, kind, t.key.clone());
    }
    // 写盘完成后才向工作线程放行。执行前已经占用对应计划时间，失败也不会重复派工。
    pub(super) fn admit(
        &mut self,
        req: &RigRequest,
        origin: Option<&Origin>,
        at: i64,
    ) -> Result<String> {
        let mut d = self.data.clone();
        let mut plan_id = String::new();
        match origin {
            Some(Origin::Due(plan)) => {
                let i = d
                    .plans
                    .iter()
                    .position(|v| v == plan && !v.paused && v.next_at <= at)
                    .ok_or_else(stale)?;
                plan_id = plan.id.clone();
                if plan.cadence == "once" {
                    d.plans.remove(i);
                } else {
                    d.plans[i].next_at = next(plan, at)?;
                    d.plans[i].revision = token()?;
                }
            }
            Some(Origin::Restore(key)) => {
                let t = d
                    .tasks
                    .last_mut()
                    .filter(|t| {
                        &t.key == key && t.status == "running" && t.policy == "read" && !t.recovered
                    })
                    .ok_or_else(stale)?;
                t.recovered = true;
                self.commit(d)?;
                return Ok(key.clone());
            }
            None => {}
        }
        if d.tasks.last().is_some_and(|t| t.status == "running") {
            return Err(failed());
        }
        let key = token()?;
        d.tasks.push(RigTask {
            key: key.clone(),
            goal: req.text.clone(),
            turn_id: req.turn_id.clone(),
            policy: if req.mode == "solo" {
                "solo".into()
            } else {
                req.tool_policy.clone()
            },
            skill: req.skill.clone(),
            status: "running".into(),
            started_at: at,
            plan_id,
            ..Default::default()
        });
        let evicted = (d.tasks.len() > 32).then(|| d.tasks.remove(0));
        self.commit(d)?;
        if let Some(old) = evicted {
            self.feed.publish(&old.key, "", String::new());
        }
        Ok(key)
    }

    fn due(&self, at: i64) -> Option<(RigRequest, Origin)> {
        if let Some(t) = self
            .data
            .tasks
            .last()
            .filter(|t| t.status == "running" && t.policy == "read" && !t.recovered)
        {
            return Some((
                RigRequest {
                    turn_id: t.turn_id.clone(),
                    text: t.goal.clone(),
                    tool_policy: "read".into(),
                    skill: t.skill.clone(),
                    ..Default::default()
                },
                Origin::Restore(t.key.clone()),
            ));
        }
        let p = self
            .data
            .plans
            .iter()
            .filter(|p| !p.paused && p.next_at <= at)
            .min_by_key(|p| p.next_at)?;
        Some((
            RigRequest {
                turn_id: token().ok()?,
                text: p.goal.clone(),
                tool_policy: p.policy.clone(),
                skill: p.skill.clone(),
                ..Default::default()
            },
            Origin::Due(p.clone()),
        ))
    }
}

pub(super) enum Origin {
    Due(RigPlan),
    Restore(String),
}

impl Room {
    pub(super) fn tasks(&self) -> RigResponse {
        RigResponse {
            phase: self.data.phase.clone(),
            tasks_supported: true,
            plans: self.book.data.plans.clone(),
            tasks: self.book.data.tasks.clone(),
            current_key: self.data.current_key.clone(),
            ..Default::default()
        }
    }
    pub(super) fn attention(&self, kind: &str) {
        if !self.data.current_key.is_empty() {
            self.book
                .feed
                .publish(&self.data.current_key, kind, token().unwrap_or_default());
        }
    }
    pub(super) fn checkpoint(&mut self, steps: Vec<String>) -> Result<()> {
        let mut d = self.book.data.clone();
        if let Some(t) = d.tasks.last_mut().filter(|t| t.status == "running") {
            t.steps.extend(steps);
            t.steps.truncate(24);
            t.recovered = true;
            self.book.commit(d)?;
        }
        Ok(())
    }
    // 只记录有副作用的调用名与已知结果。断电后未确认的一步保留问号，绝不重放其参数。
    pub(super) fn operation(&mut self, name: &str, outcome: Option<bool>) -> Result<()> {
        if !matches!(name, "edit" | "write" | "shell" | "mcp_call" | "send_agent") {
            return Ok(());
        }
        let mut d = self.book.data.clone();
        if let Some(t) = d
            .tasks
            .last_mut()
            .filter(|t| t.status == "running" && t.policy != "read")
        {
            let pending = format!("? {name}");
            match outcome {
                None => t.steps.push(pending),
                Some(ok) => {
                    if let Some(entry) = t.steps.iter_mut().rev().find(|e| **e == pending) {
                        *entry = format!("{} {name}", if ok { "✓" } else { "×" });
                    }
                }
            }
            self.book.commit(d)?;
        }
        Ok(())
    }
    pub(super) fn isolated(&self) -> bool {
        self.data.phase != "idle"
            && self
                .book
                .data
                .tasks
                .last()
                .is_some_and(|t| !t.plan_id.is_empty())
    }
    pub(super) fn finish(&mut self, status: &str) {
        self.data.phase = "idle".into();
        let Some(t) = self
            .book
            .data
            .tasks
            .last_mut()
            .filter(|t| t.status == "running")
        else {
            return;
        };
        t.status = status.into();
        if let Some(line) = self
            .data
            .lines
            .iter()
            .rev()
            .find(|l| l.turn_id == t.turn_id && l.role == "assistant")
        {
            t.summary = line.text.clone();
        }
        let done = t.clone();
        if self.book.save(&self.book.data).is_err() {
            self.data.notice = "task_save_failed".into();
            self.attention("error");
        } else {
            self.book.alert(&done);
        }
    }
}

impl Manager {
    pub(super) fn locate(&self, backend: &dyn LocalBackend, key: &str) -> Result<RigResponse> {
        let allowed = backend.hello_info("rig").workspaces;
        for (cwd, room) in lock(&self.rooms).iter() {
            if allowed.iter().any(|w| &w.cwd == cwd)
                && lock(room).book.data.tasks.iter().any(|t| t.key == key)
            {
                return Ok(RigResponse {
                    task_cwd: cwd.clone(),
                    ..Default::default()
                });
            }
        }
        // 仅在当前仍登记的任务簿中找已卸载的记录，不从通知中接受路径。
        if key.len() == 32
            && let Some(root) = backend.rig_dir()
        {
            for w in allowed {
                let path = memory::path(&root, &w.cwd).with_extension("tasks.pb");
                if let Ok(f) = std::fs::File::open(path) {
                    let mut raw = Vec::new();
                    if f.take(1_048_577).read_to_end(&mut raw).is_ok()
                        && raw.len() <= 1_048_576
                        && let Ok(d) = RigResponse::decode(&raw)
                        && d.tasks.iter().any(|t| t.key == key)
                    {
                        return Ok(RigResponse {
                            task_cwd: w.cwd,
                            ..Default::default()
                        });
                    }
                }
            }
        }
        Err(stale())
    }
    // 唯一调度线程按墙钟检查；网络连接的关闭不影响计划。只对已登记目录恢复。
    pub(crate) fn tick(&self, backend: &Arc<dyn LocalBackend>, at: i64, restore: bool) {
        if restore {
            let Some(root) = backend.rig_dir() else {
                return;
            };
            for w in backend.hello_info("rig").workspaces {
                if memory::path(&root, &w.cwd)
                    .with_extension("tasks.pb")
                    .is_file()
                {
                    let _ = self.room(&w.cwd, &root, backend.as_ref());
                }
            }
        }
        let rooms: Vec<_> = lock(&self.rooms)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (cwd, room) in rooms {
            let due = {
                let r = lock(&room);
                if r.data.phase != "idle" {
                    continue;
                }
                r.book.due(at)
            };
            let Some((mut req, origin)) = due else {
                continue;
            };
            req.cwd = cwd;
            req.action = "send".into();
            req.mode = "auto".into();
            let _ = self.dispatch(backend, req, Some(origin), at);
        }
    }
}
