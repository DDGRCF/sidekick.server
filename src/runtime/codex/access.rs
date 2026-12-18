//! Codex 请求回执只确认接收，实际权限来自同一线程的设置通知。
use super::{CodexDriver, CodexSession, RuntimeMode, Value, json};
use crate::runtime::RuntimeError;
use std::sync::{Weak, mpsc};
use std::time::Duration;

const MODES: &[RuntimeMode] = &[
    RuntimeMode::ApprovalRequired,
    RuntimeMode::Auto,
    RuntimeMode::FullAccess,
];

fn policy(mode: RuntimeMode) -> Option<(&'static str, &'static str)> {
    match mode {
        RuntimeMode::ApprovalRequired => Some(("on-request", "readOnly")),
        RuntimeMode::Auto => Some(("on-request", "workspaceWrite")),
        RuntimeMode::FullAccess => Some(("never", "dangerFullAccess")),
        _ => None,
    }
}

fn actual(settings: &Value) -> RuntimeMode {
    let sandbox = settings
        .get("sandboxPolicy")
        .unwrap_or(&settings["sandbox"]);
    MODES
        .iter()
        .copied()
        .find(|mode| {
            policy(*mode).is_some_and(|(approval, kind)| {
                settings["approvalPolicy"] == approval && sandbox["type"] == kind
            })
        })
        .unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Access {
    owner: Weak<crate::session::SingleSession>,
    waiter: Option<mpsc::SyncSender<()>>,
}

impl Access {
    pub(super) fn bind(
        &mut self,
        session: &std::sync::Arc<crate::session::SingleSession>,
        settings: &Value,
    ) {
        self.owner = std::sync::Arc::downgrade(session);
        if settings.get("approvalPolicy").is_some() && settings.get("sandbox").is_some() {
            session.publish_access(actual(settings), MODES);
        }
    }

    pub(super) fn updated(&self, settings: &Value) {
        if let Some(session) = self.owner.upgrade() {
            session.publish_access(actual(settings), MODES);
            if let Some(tx) = &self.waiter {
                let _ = tx.try_send(());
            }
        }
    }
}

impl CodexSession {
    pub(crate) fn change_access(&self, mode: RuntimeMode) -> Result<(), RuntimeError> {
        let (approval, kind) =
            policy(mode).ok_or_else(|| RuntimeError::Unsupported("权限模式".into()))?;
        let (tx, rx) = mpsc::sync_channel(1);
        let thread = self
            .agent
            .with_driver(|driver| {
                let d = driver.as_any_mut()?.downcast_mut::<CodexDriver>()?;
                if d.compacting
                    || d.pending_prompt.is_some()
                    || !d.turn_id.is_empty()
                    || d.thread_id.is_empty()
                {
                    return None;
                }
                d.access.waiter = Some(tx);
                Some(d.thread_id.clone())
            })
            .ok_or(RuntimeError::QueueUnavailable)?;
        let id = self.agent.next_request_id();
        let line = json!({"id":id,"method":"thread/settings/update","params":{
            "threadId":thread,"approvalPolicy":approval,"sandboxPolicy":{"type":kind}
        }});
        let reply = self
            .agent
            .rpc_request(&line.to_string(), id, Duration::from_secs(5));
        let rejected = reply.as_ref().is_ok_and(|v| !v["error"].is_null());
        let confirmed = !rejected
            && reply.as_ref().is_ok_and(|v| v["result"].is_object())
            && rx.recv_timeout(Duration::from_secs(1)).is_ok();
        self.agent.with_driver(|driver| {
            if let Some(d) = driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<CodexDriver>())
                && d.access.waiter.take().is_some()
                && !confirmed
                && !rejected
                && rx.try_recv().is_err()
            {
                self.agent
                    .session()
                    .publish_access(RuntimeMode::Unspecified, MODES);
            }
        });
        reply?;
        if !confirmed || self.agent.session().config().runtime_mode != mode {
            return Err(RuntimeError::Unsupported("Codex 未确认权限".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval_alone_does_not_imply_unrestricted_access() {
        assert_eq!(
            actual(&json!({"approvalPolicy":"never","sandbox":{"type":"workspaceWrite"}})),
            RuntimeMode::Unspecified
        );
        for mode in MODES {
            let Some((approval, kind)) = policy(*mode) else {
                unreachable!()
            };
            assert_eq!(
                actual(&json!({"approvalPolicy":approval,"sandboxPolicy":{"type":kind}})),
                *mode
            );
        }
    }
}
