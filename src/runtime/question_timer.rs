//! One bounded timer queue for provider-limited prompts. No message bodies are retained.
use super::{AgentSession, response};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

struct Wake {
    at: Instant,
    agent: Weak<AgentSession>,
    id: String,
    deadline: i64,
    ui: bool,
}

impl Wake {
    fn expire(self) {
        let Some(agent) = self.agent.upgrade() else {
            return;
        };
        if self.ui {
            agent.expire_ui(&self.id, self.deadline);
            return;
        }
        let _guard = super::lock(&agent.responding);
        if agent
            .inner
            .pending_request(&self.id)
            .as_ref()
            .and_then(response::deadline)
            == Some(self.deadline)
        {
            agent.with_driver(|driver| driver.finish_response(&self.id));
            agent.inner.resolve_request(&self.id, self.deadline);
        }
    }
}

fn run(rx: mpsc::Receiver<Wake>) {
    let mut pending: Vec<Wake> = Vec::new();
    loop {
        pending.retain(|w| w.agent.strong_count() > 0);
        let Some((index, next)) = pending.iter().enumerate().min_by_key(|(_, w)| w.at) else {
            let Ok(wake) = rx.recv() else { break };
            pending.push(wake);
            continue;
        };
        let wait = next.at.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            pending.swap_remove(index).expire();
        } else if let Ok(wake) = rx.recv_timeout(wait) {
            if pending.len() >= 256 {
                pending.retain(|w| {
                    w.agent.upgrade().is_some_and(|a| {
                        if w.ui {
                            return a.has_ui(&w.id);
                        }
                        a.inner
                            .pending_request(&w.id)
                            .as_ref()
                            .and_then(response::deadline)
                            == Some(w.deadline)
                    })
                });
            }
            if pending.len() < 256 {
                pending.push(wake);
            } else if wake.ui {
                wake.expire();
            }
        }
    }
}

pub(super) fn schedule(agent: &Arc<AgentSession>, id: String, deadline: i64, now: i64) {
    let _ = enqueue(agent, id, deadline, now, false);
}
pub(super) fn schedule_ui(agent: &Arc<AgentSession>, id: String, deadline: i64, now: i64) -> bool {
    enqueue(agent, id, deadline, now, true)
}
fn enqueue(agent: &Arc<AgentSession>, id: String, deadline: i64, now: i64, ui: bool) -> bool {
    static TX: OnceLock<mpsc::SyncSender<Wake>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(64);
        std::thread::spawn(move || run(rx));
        tx
    });
    let Some(at) = Instant::now().checked_add(Duration::from_millis(deadline.abs_diff(now))) else {
        return false;
    };
    // On saturation the submission guard still rejects expired answers.
    tx.try_send(Wake {
        ui,
        at,
        agent: Arc::downgrade(agent),
        id,
        deadline,
    })
    .is_ok()
}
