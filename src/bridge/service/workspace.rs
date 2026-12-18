//! 工作区浏览、文件访问和编辑器接入。
use super::{
    BridgeService, LocalError, lock, map_browse_error, map_manage_error, resolve_session_cwd,
};

pub(super) fn read_file(
    service: &BridgeService,
    request: &crate::frames::ReadFileRequest,
) -> Result<crate::frames::ReadFileResponse, LocalError> {
    let home = crate::home_from_env();
    let path = crate::config::expand_home(request.rel_path.trim(), &home)
        .map_err(|_| LocalError::invalid("invalid file path"))?;
    let root = if std::path::Path::new(&path).is_absolute() {
        std::path::PathBuf::new()
    } else {
        service
            .resolve_workspace(&request.cwd, &home)
            .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?
    };
    crate::bridge::workspace_browse::read_file(&root, &path, request.offset, request.limit)
        .map_err(map_browse_error)
}

pub(super) fn upload_media(
    service: &BridgeService,
    peer_id: &str,
    request: &crate::frames::UploadMediaRequest,
) -> Result<crate::frames::UploadMediaResponse, LocalError> {
    let cwd = resolve_session_cwd(&service.agents, &service.state_dir, &request.session_id)
        .ok_or_else(|| LocalError::not_found("session not found"))?;
    let home = crate::home_from_env();
    let workspace = service
        .resolve_workspace(&cwd, &home)
        .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
    service
        .media
        .receive_upload_chunk(
            peer_id,
            &workspace.to_string_lossy(),
            request,
            BridgeService::now_ms(),
        )
        .map_err(|error| LocalError::new(error.code(), error.to_string()))
}

pub(super) fn list_files(
    service: &BridgeService,
    request: &crate::frames::ListFilesRequest,
) -> Result<crate::frames::ListFilesResponse, LocalError> {
    let home = crate::home_from_env();
    let root = service
        .resolve_workspace(&request.cwd, &home)
        .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
    let (entries, truncated) = crate::bridge::workspace_index::scan_workspace_files(&root, 4000)
        .map_err(LocalError::internal)?;
    let limit = if request.limit == 0 {
        200
    } else {
        request.limit.min(1000) as usize
    };
    let files =
        crate::bridge::workspace_index::filter_and_rank_files(&entries, &request.query, limit);
    Ok(crate::frames::ListFilesResponse {
        root_cwd: root.to_string_lossy().into_owned(),
        files,
        truncated,
    })
}

pub(super) fn get_workspace_context(
    service: &BridgeService,
    request: &crate::frames::GetWorkspaceContextRequest,
) -> Result<crate::frames::WorkspaceContext, LocalError> {
    use std::collections::BTreeMap;
    let home = crate::home_from_env();
    // App 的会话列表可能晚于订阅。优先取实际会话的目录，仍按原工作区规则校验。
    let session_dir = resolve_session_cwd(&service.agents, &service.state_dir, &request.session_id);
    let requested = session_dir
        .as_deref()
        .filter(|cwd| !cwd.is_empty())
        .unwrap_or(&request.cwd);
    let root = service
        .resolve_workspace(requested, &home)
        .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
    let cwd = root.to_string_lossy().into_owned();
    let status = run_git(&cwd, &["status", "--porcelain=v1", "-z", "--branch"]).unwrap_or_default();
    let (branch, mut files) = crate::bridge::workspace_context::parse_git_porcelain_z(&status);
    let mut numstat: BTreeMap<String, (i32, i32)> = BTreeMap::new();
    if let Some(output) = run_git(&cwd, &["diff", "--numstat", "-z"]) {
        crate::bridge::workspace_context::parse_git_numstat(&output, &mut numstat);
    }
    if let Some(output) = run_git(&cwd, &["diff", "--cached", "--numstat", "-z"]) {
        crate::bridge::workspace_context::parse_git_numstat(&output, &mut numstat);
    }
    let (unstaged, staged) = if request.include_diff {
        (
            run_git(&cwd, &["diff"]).unwrap_or_default(),
            run_git(&cwd, &["diff", "--cached"]).unwrap_or_default(),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let diff = crate::bridge::workspace_context::merge_git_workspace(
        &mut files,
        &numstat,
        &cwd,
        request.include_diff,
        &unstaged,
        &staged,
    );
    let nvim_server =
        crate::bridge::workspace_context::matching_nvim_servers(&service.state_dir, &cwd)
            .into_iter()
            .next()
            .unwrap_or_default();
    Ok(crate::frames::WorkspaceContext {
        cwd,
        git_branch: branch,
        changed_files: files,
        git_diff: diff,
        nvim_connected: !nvim_server.is_empty(),
        nvim_server,
        ..Default::default()
    })
}

pub(super) fn browse_host_dirs(
    service: &BridgeService,
    request: &crate::frames::BrowseHostDirsRequest,
) -> Result<crate::frames::BrowseHostDirsResponse, LocalError> {
    let home = crate::home_from_env();
    let (roots, home_resolved) = crate::bridge::workspace_manage::allowed_host_browse_roots(
        &service.config.workspaces,
        &home,
    )
    .map_err(map_manage_error)?;
    let current = crate::bridge::workspace_manage::resolve_allowed_host_dir(
        &roots,
        &home_resolved,
        &request.path,
    )
    .map_err(map_manage_error)?;
    let parent = std::path::Path::new(&current)
        .parent()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&current) {
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !request.include_hidden && name.starts_with('.') {
                continue;
            }
            let path = entry.path().to_string_lossy().into_owned();
            let is_workspace = roots.iter().any(|root| root == &path);
            let is_git_repo = entry.path().join(".git").exists();
            dirs.push(crate::frames::HostDirEntry {
                name,
                path,
                is_workspace,
                is_git_repo,
            });
        }
    }
    dirs.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(crate::frames::BrowseHostDirsResponse {
        current_path: current,
        parent_path: parent,
        home_path: home_resolved,
        dirs,
        workspace_paths: roots,
    })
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
    let servers = crate::bridge::workspace_context::matching_nvim_servers(&service.state_dir, &cwd);
    let Some(server) = servers.first().cloned() else {
        // 没有运行中的 nvim 不是错误：客户端据此提示用户先打开编辑器。
        return Ok(crate::frames::OpenInNvimResponse {
            opened: false,
            nvim_server: String::new(),
            resume_command: String::new(),
            message: "没有运行中的 nvim 实例".to_owned(),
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

pub(super) fn add_workspace(
    service: &BridgeService,
    request: &crate::frames::AddWorkspaceRequest,
) -> Result<crate::frames::AddWorkspaceResponse, LocalError> {
    let home = crate::home_from_env();
    let workspaces = service.workspaces_snapshot();
    let (roots, home_resolved) =
        crate::bridge::workspace_manage::allowed_host_browse_roots(&workspaces, &home)
            .map_err(map_manage_error)?;
    let folder = request.folder_name.trim();
    let (target, created) = if !folder.is_empty() {
        if folder.contains('/') || folder == "." || folder == ".." {
            return Err(LocalError::invalid("invalid folder name"));
        }
        let parent_raw = request.parent_path.trim();
        if parent_raw.is_empty() {
            return Err(LocalError::invalid(
                "parent_path is required when creating a folder",
            ));
        }
        let parent = crate::bridge::workspace_manage::resolve_allowed_host_dir(
            &roots,
            &home_resolved,
            parent_raw,
        )
        .map_err(map_manage_error)?;
        let candidate = std::path::Path::new(&parent).join(folder);
        match std::fs::create_dir(&candidate) {
            Ok(()) => (candidate, true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (candidate, false),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(LocalError::forbidden("permission denied creating folder"));
            }
            Err(_) => return Err(LocalError::internal("create folder")),
        }
    } else {
        let raw = request.path.trim();
        if raw.is_empty() {
            return Err(LocalError::invalid("path or folder_name is required"));
        }
        let resolved =
            crate::bridge::workspace_manage::resolve_allowed_host_dir(&roots, &home_resolved, raw)
                .map_err(map_manage_error)?;
        (std::path::PathBuf::from(resolved), false)
    };
    let resolved =
        std::fs::canonicalize(&target).map_err(|_| LocalError::internal("resolve workspace"))?;
    let path = resolved.to_string_lossy().into_owned();
    let mut added = false;
    if request.register_workspace {
        let mut current = lock(&service.workspaces);
        if !current.iter().any(|workspace| workspace == &path) {
            current.push(path.clone());
            let config_path = lock(&service.config_path).clone();
            if let Some(config_path) = config_path
                && let Err(error) = crate::config::save_bridge_workspaces(&config_path, &current)
            {
                current.pop();
                return Err(LocalError::internal(format!(
                    "persist workspace config: {error}"
                )));
            }
            added = true;
        }
    }
    let list = service.workspaces_snapshot();
    Ok(crate::frames::AddWorkspaceResponse {
        path,
        workspaces: crate::bridge::service_logic::proto_workspaces(&list),
        added,
        created_dir: created,
    })
}

fn run_git(cwd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}
