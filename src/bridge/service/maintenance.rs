//! 维护已配对工作站上的原生 Agent。请求不能选择可执行文件、包名或下载地址。
use super::{BridgeService, LocalError, lock};
use crate::frames::{AgentAction, AgentMaintenanceRequest, AgentMaintenanceResponse};
use crate::net::outbound::{CurlTransport, HttpRequest, HttpTransport};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

static INSTALL: Mutex<()> = Mutex::new(());
const REGISTRY: &str = "https://registry.npmjs.org";

fn package(tool: &str) -> Option<&'static str> {
    match tool {
        "codex" => Some("@openai/codex"),
        "pi" => Some("@earendil-works/pi-coding-agent"),
        "opencode" => Some("opencode-ai"),
        "gemini" => Some("@google/gemini-cli"),
        "claude" => Some("@anthropic-ai/claude-code"),
        _ => None,
    }
}

// 只安装官方稳定版。客户端目标仅用作检查条件。
fn version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.');
    let mut result = [0; 3];
    for part in &mut result {
        let digits = parts.next()?;
        if !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *part = digits.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

struct Installation {
    prefix: PathBuf,
    name: &'static str,
    current: String,
}

fn locate(tool: &str, path: &std::ffi::OsStr) -> Option<Installation> {
    let name = package(tool)?;
    let bin = std::env::split_paths(path)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(tool))
        .find(|p| p.is_file())?;
    let prefix = bin.parent()?.parent()?.to_owned();
    let root = prefix.join("lib/node_modules").join(name);
    if !bin
        .canonicalize()
        .ok()?
        .starts_with(root.canonicalize().ok()?)
        || !prefix.join("bin/npm").is_file()
    {
        return None;
    }
    let manifest = root.join("package.json");
    if manifest.metadata().ok()?.len() > 1024 * 1024 {
        return None;
    }
    let info: serde_json::Value = serde_json::from_slice(&std::fs::read(manifest).ok()?).ok()?;
    if info["name"].as_str()? != name {
        return None;
    }
    let current = info["version"].as_str()?.to_owned();
    version(&current)?;
    Some(Installation {
        prefix,
        name,
        current,
    })
}

fn latest(http: &dyn HttpTransport, name: &str) -> Result<String, LocalError> {
    let unavailable = || LocalError::unavailable("暂时无法获取 Agent 最新版本");
    let response = http
        .request(&HttpRequest {
            url: format!("{REGISTRY}/{}/latest", name.replace('/', "%2f")),
            method: "GET".to_owned(),
            timeout_secs: 8,
            max_body_bytes: 1024 * 1024,
            ..Default::default()
        })
        .map_err(|_| unavailable())?;
    if response.status != 200 {
        return Err(unavailable());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&response.body).map_err(|_| unavailable())?;
    if value["name"] != name {
        return Err(unavailable());
    }
    value["version"]
        .as_str()
        .filter(|s| version(s).is_some())
        .map(str::to_owned)
        .ok_or_else(unavailable)
}

fn install(found: &Installation, target: &str) -> Result<(), LocalError> {
    let npm = found.prefix.join("bin/npm");
    let status = Command::new("timeout")
        .args(["-k", "3s", "75s"])
        .arg(npm)
        .args([
            "install",
            "--global",
            "--no-fund",
            "--no-audit",
            "--fetch-retries=1",
            "--registry",
            REGISTRY,
            "--prefix",
        ])
        .arg(&found.prefix)
        .arg(format!("{}@{target}", found.name))
        .current_dir(Path::new("/"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !status.is_ok_and(|s| s.success()) {
        return Err(LocalError::unavailable(
            "Agent 安装未完成，请重新检查版本和安装权限",
        ));
    }
    Ok(())
}

impl BridgeService {
    pub(super) fn maintain(
        &self,
        req: &AgentMaintenanceRequest,
    ) -> Result<AgentMaintenanceResponse, LocalError> {
        let runtime = lock(&self.agents)
            .get(&req.session_id)
            .cloned()
            .ok_or_else(|| LocalError::not_found("会话未连接"))?;
        let agent = runtime.agent();
        let current = agent.session();
        let tool = current.tool();
        if agent.is_closed()
            || req.conversation_id.is_empty()
            || current.conversation_id() != req.conversation_id
        {
            return Err(LocalError::invalid("会话已变更，请重新打开"));
        }
        let idle = || {
            if current.config().is_running || !current.pending_requests().is_empty() {
                return Err(LocalError::unavailable("当前任务尚未完成，请结束后重试"));
            }
            Ok(())
        };
        match req.action {
            AgentAction::Restart => {
                let _guard = agent
                    .idle_access_guard()
                    .map_err(|_| LocalError::unavailable("当前操作尚未完成，请稍后重试"))?;
                let cwd = current.cwd();
                let home = crate::home_from_env();
                let path = self
                    .resolve_workspace(&cwd, &home)
                    .map_err(|_| LocalError::forbidden("工作区不可用"))?;
                // 先确定原会话可恢复，失败时旧进程仍然可用。
                let seed = self.resume_messages(&tool, &req.conversation_id, &path, &home)?;
                idle()?;
                let key = super::ResumeKey {
                    tool: tool.clone(),
                    conversation: req.conversation_id.clone(),
                };
                let _guard = {
                    let mut agents = lock(&self.agents);
                    let mut starting = lock(&self.starting);
                    if !agents
                        .get(&req.session_id)
                        .is_some_and(|a| std::sync::Arc::ptr_eq(&a.agent(), &agent))
                        || starting.contains_key(&req.session_id)
                    {
                        return Err(LocalError::unavailable("会话正在切换"));
                    }
                    starting.insert(req.session_id.clone(), Some(key));
                    agents.remove(&req.session_id);
                    super::StartGuard {
                        starting: &self.starting,
                        sid: req.session_id.clone(),
                    }
                };
                let mode = current.config().runtime_mode;
                let launch = crate::runtime::LaunchSpec {
                    sid: req.session_id.clone(),
                    tool,
                    cwd,
                    instance_id: current.proto_session().instance_id,
                    resume_conversation: req.conversation_id.clone(),
                    initial_messages: seed.messages,
                    now_ms: Self::now_ms(),
                };
                runtime.close("restarting");
                let session = self.launch_reserved(launch, mode, seed.usage, seed.rollout, None)?;
                Ok(AgentMaintenanceResponse {
                    session: Some(Box::new(session)),
                    ..Default::default()
                })
            }
            AgentAction::Check | AgentAction::Install => {
                let installing = req.action == AgentAction::Install;
                let _guard = if installing {
                    idle()?;
                    Some(
                        INSTALL
                            .try_lock()
                            .map_err(|_| LocalError::unavailable("工作站正在更新 Agent"))?,
                    )
                } else {
                    None
                };
                let path = std::env::var_os("PATH").unwrap_or_default();
                let find = || {
                    locate(&tool, &path)
                        .ok_or_else(|| LocalError::unsupported("当前不是受支持的 npm 全局安装"))
                };
                let mut found = find()?;
                let target = latest(&CurlTransport::default(), found.name)?;
                if installing {
                    if target != req.target_version || version(&target) <= version(&found.current) {
                        return Err(LocalError::invalid("版本已变化，请重新检查"));
                    }
                    idle()?;
                    if agent.is_closed() {
                        return Err(LocalError::unavailable("会话已关闭"));
                    }
                    install(&found, &target)?;
                    found = find()?;
                    if found.current != target {
                        return Err(LocalError::unavailable("更新后版本校验失败"));
                    }
                }
                Ok(AgentMaintenanceResponse {
                    update_available: version(&target) > version(&found.current),
                    installed_version: found.current,
                    latest_version: target,
                    ..Default::default()
                })
            }
            _ => Err(LocalError::invalid("缺少维护操作")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_only_and_fixed_packages() {
        assert!(version("1.10.0") > version("1.9.99"));
        for s in ["1.0.0-dev", "latest", "1.0", "1.0.0;echo", "1.0.0.3", ""] {
            assert!(version(s).is_none());
        }
        assert!(package("other").is_none());
        assert_eq!(package("codex"), Some("@openai/codex"));
        assert_eq!(package("pi"), Some("@earendil-works/pi-coding-agent"));
    }
}
