//! 离线唤醒提示（对照基线 `push_watcher.go`）。
//!
//! 手机没有保持 WSS 订阅时，仍需在会话「需要确认/提问」「回合完成」「会话出错」
//! 时收到一次**不含转录内容**的粗粒度提醒。这里只做状态差分，推送由调用方实现。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use crate::frames::{RuntimeRequestKind, SessionActivity};

/// 一次唤醒提示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushEvent {
    /// 提示类型：`approval` / `question` / `turn_completed` / `error`。
    pub kind: String,
    /// 会话 id。
    pub session_id: String,
    /// 工具名。
    pub tool: String,
}

/// 被观察会话的上一次快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WatchedSession {
    running: bool,
    activity: SessionActivity,
    request_ids: BTreeSet<String>,
    tool: String,
}

/// 观察器输入：一次轮询里看到的会话状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionObservation {
    /// 会话 id。
    pub session_id: String,
    /// 工具名。
    pub tool: String,
    /// 会话活动状态。
    pub activity: SessionActivity,
    /// 是否正在跑回合。
    pub running: bool,
    /// 未解决的请求：`(request_id, kind)`。
    pub pending: Vec<(String, RuntimeRequestKind)>,
}

/// 轮询的状态差分器（不含计时器/网络）。
#[derive(Debug, Default)]
pub struct PushWatcher {
    states: Mutex<BTreeMap<String, WatchedSession>>,
}

impl PushWatcher {
    /// 新建观察器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 认领一次轮询的状态，返回需要推送的提示。
    ///
    /// 首次看到某会话只建立基线，不产生提示；会话消失后清理其状态。
    pub fn poll_once(&self, observations: &[SessionObservation]) -> Vec<PushEvent> {
        let mut states = lock(&self.states);
        let mut emits: Vec<PushEvent> = Vec::new();
        let mut alive: BTreeSet<String> = BTreeSet::new();

        for observation in observations {
            let session_id = observation.session_id.clone();
            if session_id.is_empty() {
                continue;
            }
            alive.insert(session_id.clone());
            let tool = if observation.tool.is_empty() {
                states
                    .get(&session_id)
                    .map(|state| state.tool.clone())
                    .unwrap_or_default()
            } else {
                observation.tool.clone()
            };
            let activity = observation.activity;
            let running = observation.running || activity == SessionActivity::Working;

            let mut current_ids: BTreeSet<String> = BTreeSet::new();
            let previous = states.get(&session_id);
            for (request_id, kind) in &observation.pending {
                if request_id.is_empty() {
                    continue;
                }
                current_ids.insert(request_id.clone());
                if let Some(previous) = previous
                    && !previous.request_ids.contains(request_id)
                {
                    let kind = if *kind == RuntimeRequestKind::UserInput {
                        "question"
                    } else {
                        "approval"
                    };
                    emits.push(PushEvent {
                        kind: kind.to_owned(),
                        session_id: session_id.clone(),
                        tool: tool.clone(),
                    });
                }
            }

            if let Some(previous) = previous {
                if previous.running
                    && !running
                    && current_ids.is_empty()
                    && activity != SessionActivity::Error
                {
                    emits.push(PushEvent {
                        kind: "turn_completed".to_owned(),
                        session_id: session_id.clone(),
                        tool: tool.clone(),
                    });
                }
                if previous.activity != SessionActivity::Error && activity == SessionActivity::Error
                {
                    emits.push(PushEvent {
                        kind: "error".to_owned(),
                        session_id: session_id.clone(),
                        tool: tool.clone(),
                    });
                }
            }

            states.insert(
                session_id,
                WatchedSession {
                    running,
                    activity,
                    request_ids: current_ids,
                    tool,
                },
            );
        }

        let gone: Vec<String> = states
            .keys()
            .filter(|session_id| !alive.contains(*session_id))
            .cloned()
            .collect();
        for session_id in gone {
            states.remove(&session_id);
        }
        emits
    }

    /// 当前跟踪的会话数（测试/诊断用）。
    pub fn tracked(&self) -> usize {
        lock(&self.states).len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
