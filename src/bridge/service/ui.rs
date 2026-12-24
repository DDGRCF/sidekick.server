//! 本地界面按显式目标、启动绑定或独立临时会话路由。不会通过目录猜测会话。
use super::{
    AgentSession, Arc, BridgeService, LocalError, ManagedAgent, lock, random_instance_hex,
};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct UiLaunch {
    pub env: Vec<(String, String)>,
    pub binding: Option<String>,
}
fn random() -> Result<String, LocalError> {
    crate::auth::tokens::random_code(32, "0123456789abcdef")
        .map_err(|_| LocalError::internal("cannot allocate UI session"))
}

impl BridgeService {
    /// 指定受管子进程使用的本地控制 socket 的绝对路径，不修改用户配置。
    pub fn with_ui_socket(mut self, path: PathBuf) -> Self {
        self.ui_socket = Some(path);
        self
    }

    pub(super) fn ui_launch(&self, sid: &str) -> Result<UiLaunch, LocalError> {
        let Some(socket) = self.ui_socket.as_deref().and_then(|s| s.to_str()) else {
            return Ok(UiLaunch::default());
        };
        let binding = format!("@docklet-ui:{}", random()?);
        Ok(UiLaunch {
            env: vec![
                ("DOCKLET_UI_SESSION".into(), sid.into()),
                ("DOCKLET_UI_BINDING".into(), binding.clone()),
                ("DOCKLET_UI_SOCKET".into(), socket.into()),
            ],
            binding: Some(binding),
        })
    }

    pub(super) fn route_ui(
        &self,
        id: &str,
        conv: &str,
        input: &Value,
    ) -> Result<Value, LocalError> {
        let now = Self::now_ms();
        if !id.is_empty() || !conv.is_empty() {
            if id.trim().is_empty() || conv.trim().is_empty() {
                return Err(LocalError::invalid("id and conv required"));
            }
            let agent = self
                .live_agent(id)
                .ok_or_else(|| LocalError::not_found("session ended"))?;
            if matches!(agent, ManagedAgent::Ui(_)) {
                return Err(LocalError::invalid("standalone UI requires its ticket"));
            }
            let runtime = agent.agent();
            let current = runtime.session().conversation_id();
            if current.is_empty()
                || (runtime.ui_binding.get().is_none_or(|b| b != conv) && current != conv)
            {
                return Err(LocalError::not_found("conversation changed"));
            }
            return runtime.ui(&current, input, now);
        }
        if input["op"] == "open" {
            let conv = random()?;
            let instance = random_instance_hex();
            let sid = crate::sid::generate_sid("docklet-ui", "/", "", "/", Some(&instance))
                .map_err(|_| LocalError::internal("invalid UI id"))?;
            let _guard = self.reserve_start(&sid, "docklet-ui", "", true)?;
            let runtime = AgentSession::ui_only(&sid, &conv, &instance, now);
            let mut state = runtime.ui(&conv, input, now)?;
            let mut agents = lock(&self.agents);
            if agents
                .values()
                .filter(|a| matches!(a, ManagedAgent::Ui(_)))
                .count()
                >= 4
            {
                return Err(LocalError::unavailable("standalone UI limit"));
            }
            agents.insert(sid.clone(), ManagedAgent::Ui(runtime));
            state["sessionId"] = sid.into();
            return Ok(state);
        }
        let ticket = input["ticket"]
            .as_str()
            .ok_or_else(|| LocalError::invalid("ticket required"))?;
        let runtime = lock(&self.agents)
            .values()
            .find_map(|a| match a {
                ManagedAgent::Ui(runtime) if runtime.owns_ui(ticket) => Some(Arc::clone(runtime)),
                _ => None,
            })
            .ok_or_else(|| LocalError::not_found("unknown UI ticket"))?;
        let state = runtime.ui(&runtime.session().conversation_id(), input, now)?;
        if state["state"] == "closed" {
            runtime.close("surface closed");
        }
        Ok(state)
    }
}
