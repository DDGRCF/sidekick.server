//! 可选编辑器接入。关闭时既不检查可执行文件，也不探测用户目录。
use super::{BridgeService, LocalError, executable_available};

impl BridgeService {
    pub(super) fn editor_available(&self) -> bool {
        self.config.nvim_enabled && executable_available("nvim")
    }

    pub(super) fn editor_server(&self, cwd: &str) -> Option<String> {
        if !self.editor_available() {
            return None;
        }
        let dir = if self.config.state_dir.is_empty() {
            crate::state::nvim_dir().ok()?
        } else {
            self.state_dir.clone()
        };
        crate::bridge::workspace_context::matching_nvim_servers(&dir, cwd)
            .into_iter()
            .next()
    }
}

pub(super) fn open_in_nvim(
    service: &BridgeService,
    request: &crate::frames::OpenInNvimRequest,
) -> Result<crate::frames::OpenInNvimResponse, LocalError> {
    let home = crate::home_from_env();
    let workspace = service
        .resolve_workspace(&request.cwd, &home)
        .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
    let cwd = workspace.to_string_lossy().into_owned();
    let Some(server) = service.editor_server(&cwd) else {
        // 没有运行中的 nvim 不是错误：客户端据此提示用户先打开编辑器。
        return Ok(crate::frames::OpenInNvimResponse {
            opened: false,
            nvim_server: String::new(),
            resume_command: String::new(),
            message: "此工作区未连接编辑器".to_owned(),
        });
    };
    let resume = crate::bridge::workspace_context::build_resume_command(
        &request.tool,
        &cwd,
        &request.conversation_id,
    );
    let payload = serde_json::json!({
        "cwd": cwd,
        "tool": request.tool,
        "conversation_id": request.conversation_id,
        "resume_command": resume,
        "stop_remote_rpc": request.stop_remote_rpc,
    })
    .to_string();
    let command = crate::bridge::workspace_context::render_open_command(&payload);
    let status = std::process::Command::new("nvim")
        .args(["--server", &server, "--remote-send", &command])
        .status()
        .map_err(|_| LocalError::unavailable("nvim could not be started"))?;
    if !status.success() {
        return Err(LocalError::unavailable("nvim --remote-send failed"));
    }
    Ok(crate::frames::OpenInNvimResponse {
        opened: true,
        nvim_server: server,
        resume_command: resume,
        message: String::new(),
    })
}
