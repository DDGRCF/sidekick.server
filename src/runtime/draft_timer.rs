//! 全进程共享一次性尾段刷新，空闲时不唤醒。每个驱动至多占一个队列位置。

use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use super::{AgentSession, DriverEvent, driver::Driver, lock};

struct Wake {
    at: Instant,
    agent: Weak<AgentSession>,
}

fn queue() -> &'static mpsc::SyncSender<Wake> {
    static QUEUE: OnceLock<mpsc::SyncSender<Wake>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Wake>(64);
        std::thread::spawn(move || {
            for wake in rx {
                std::thread::sleep(wake.at.saturating_duration_since(Instant::now()));
                if let Some(agent) = wake.agent.upgrade() {
                    let mut driver = lock(&agent.driver);
                    agent.draft_timer.flush(&agent, driver.as_mut());
                }
            }
        });
        tx
    })
}

#[derive(Default)]
struct State {
    armed: bool,
    pending_ms: Option<i64>,
}

#[derive(Default)]
pub(super) struct DraftTimer(std::sync::Mutex<State>);

impl DraftTimer {
    // 锁顺序为驱动、定时状态、会话。终态清除待发内容，后到的唤醒不能复活旧草稿。
    pub(super) fn observe(
        &self,
        agent: &Arc<AgentSession>,
        driver: &mut dyn Driver,
        events: &[DriverEvent],
        now_ms: i64,
    ) {
        let deferred = driver.take_deferred();
        if events.iter().any(|event| {
            matches!(
                event,
                DriverEvent::Draft(_)
                    | DriverEvent::Message(_)
                    | DriverEvent::Running(_)
                    | DriverEvent::Closed(_)
                    | DriverEvent::Error(_)
                    | DriverEvent::Reset
            )
        }) {
            lock(&self.0).pending_ms = None;
        } else if deferred {
            let mut state = lock(&self.0);
            state.pending_ms = Some(now_ms);
            if !state.armed {
                state.armed = true;
                drop(state);
                let wake = Wake {
                    at: Instant::now() + Duration::from_millis(40),
                    agent: Arc::downgrade(agent),
                };
                if queue().try_send(wake).is_err() {
                    self.flush(agent, driver);
                }
            }
        }
    }

    fn flush(&self, agent: &AgentSession, driver: &mut dyn Driver) {
        let mut state = lock(&self.0);
        state.armed = false;
        let pending = state.pending_ms.take();
        drop(state);
        if let Some(ms) = pending
            && !agent.is_closed()
            && let Some(draft) = driver.draft_snapshot()
        {
            agent.inner.publish_draft(draft, ms);
        }
    }
}
