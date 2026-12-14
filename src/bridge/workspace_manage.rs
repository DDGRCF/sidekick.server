//! 工作区管理：主机目录浏览与新增工作区（对照基线 `workspace_manage.go`）。
//!
//! 界面上「添加工作区」先在主机上浏览目录，再选定/新建并登记。安全边界与基线
//! 一致：可浏览根只有「主机 home」+「已登记的工作区」，所有路径先解析软链接
//! 再复核包含关系，新建目录名不允许出现分隔符或 NUL。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::bridge::media::is_subpath;
use crate::bridge::workspace_browse::MAX_DIR_ENTRIES;
use crate::config::expand_home;
use crate::frames::{AddWorkspaceRequest, BrowseHostDirsResponse, ErrorCode, HostDirEntry};

/// 工作区管理错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManageError {
    /// 协议错误码。
    pub code: ErrorCode,
    /// 用户可见描述。
    pub message: String,
}

impl ManageError {
    fn new(code: ErrorCode, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
        }
    }
}

impl std::fmt::Display for ManageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ManageError {}

/// `~`/`~/x` 展开（优先用已解析的 home，其次走配置展开）。
pub fn expand_path_with_home(path: &str, home_resolved: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !home_resolved.is_empty() {
        if trimmed == "~" {
            return home_resolved.to_owned();
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            return Path::new(home_resolved)
                .join(rest)
                .to_string_lossy()
                .to_string();
        }
    }
    expand_home(trimmed, home_resolved).unwrap_or_else(|_| trimmed.to_owned())
}

/// 可浏览根：主机 home + 已登记工作区（都已解析软链接、去重、只留目录）。
///
/// 返回 (根列表, 解析后的 home)。
///
/// # Errors
/// 一个可用根都没有时返回 NOT_FOUND。
pub fn allowed_host_browse_roots(
    workspaces: &[String],
    home: &str,
) -> Result<(Vec<String>, String), ManageError> {
    let mut roots: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add_root = |candidate: &str| -> String {
        if candidate.trim().is_empty() {
            return String::new();
        }
        let Ok(resolved) = std::fs::canonicalize(candidate) else {
            return String::new();
        };
        let resolved = crate::bridge::media::normalize(&resolved);
        match std::fs::metadata(&resolved) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => return String::new(),
        }
        let text = resolved.to_string_lossy().to_string();
        if !seen.contains(&text) {
            seen.push(text.clone());
            roots.push(text.clone());
        }
        text
    };

    let home_resolved = if home.trim().is_empty() {
        String::new()
    } else {
        add_root(home)
    };
    for workspace in workspaces {
        let expanded = expand_path_with_home(workspace, &home_resolved);
        add_root(&expanded);
    }
    if roots.is_empty() {
        return Err(ManageError::new(
            ErrorCode::NotFound,
            "no browsable workspace root available",
        ));
    }
    Ok((roots, home_resolved))
}

/// 解析并校验一个可浏览目录。
///
/// # Errors
/// 空路径落到 home/首个根；相对路径、越界、缺失、非目录分别返回对应错误。
pub fn resolve_allowed_host_dir(
    roots: &[String],
    home_resolved: &str,
    raw_path: &str,
) -> Result<String, ManageError> {
    let mut trimmed = raw_path.trim().to_owned();
    if trimmed.contains('\0') {
        return Err(ManageError::new(ErrorCode::InvalidArgument, "invalid path"));
    }
    if trimmed.is_empty() {
        trimmed = if !home_resolved.is_empty() {
            home_resolved.to_owned()
        } else {
            roots.first().cloned().unwrap_or_default()
        };
    } else {
        trimmed = expand_path_with_home(&trimmed, home_resolved);
    }
    if !Path::new(&trimmed).is_absolute() {
        return Err(ManageError::new(
            ErrorCode::InvalidArgument,
            "path must be absolute",
        ));
    }
    let resolved = match std::fs::canonicalize(&trimmed) {
        Ok(resolved) => crate::bridge::media::normalize(&resolved),
        Err(error) => {
            return Err(match error.kind() {
                std::io::ErrorKind::NotFound => {
                    ManageError::new(ErrorCode::NotFound, "directory not found")
                }
                std::io::ErrorKind::PermissionDenied => ManageError::new(
                    ErrorCode::Forbidden,
                    "permission denied resolving directory",
                ),
                _ => ManageError::new(ErrorCode::InvalidArgument, "resolve directory"),
            });
        }
    };
    if !is_inside_any_root(roots, &resolved) {
        return Err(ManageError::new(
            ErrorCode::Forbidden,
            "directory is outside allowed host roots",
        ));
    }
    let metadata = std::fs::metadata(&resolved)
        .map_err(|_| ManageError::new(ErrorCode::NotFound, "directory not found"))?;
    if !metadata.is_dir() {
        return Err(ManageError::new(
            ErrorCode::InvalidArgument,
            "path is not a directory",
        ));
    }
    Ok(resolved.to_string_lossy().to_string())
}

/// 解析子目录条目：软链接必须仍在可浏览根内。
pub fn resolve_child_host_dir(
    roots: &[String],
    entry_path: &Path,
    is_symlink: bool,
) -> Option<String> {
    let resolved = std::fs::canonicalize(entry_path).ok()?;
    let resolved = crate::bridge::media::normalize(&resolved);
    if is_symlink && !is_inside_any_root(roots, &resolved) {
        return None;
    }
    let metadata = std::fs::metadata(&resolved).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    Some(resolved.to_string_lossy().to_string())
}

/// 目标是否落在任一根内。
pub fn is_inside_any_root(roots: &[String], target: &Path) -> bool {
    roots.iter().any(|root| is_subpath(Path::new(root), target))
}

/// 允许返回的父目录（不在根内则为空）。
pub fn allowed_parent_host_dir(roots: &[String], resolved_dir: &str) -> String {
    let dir = Path::new(resolved_dir);
    let Some(parent) = dir.parent() else {
        return String::new();
    };
    if parent == dir {
        return String::new();
    }
    if !is_inside_any_root(roots, parent) {
        return String::new();
    }
    parent.to_string_lossy().to_string()
}

/// 已登记工作区的「原始写法 + 解析后」集合（用于标记 `is_workspace`）。
pub fn resolved_workspace_set(
    workspaces: &[String],
    home_resolved: &str,
) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for workspace in workspaces {
        let expanded = expand_path_with_home(workspace, home_resolved);
        if expanded.is_empty() {
            continue;
        }
        let clean = crate::bridge::media::normalize(Path::new(&expanded));
        out.insert(clean.to_string_lossy().to_string(), true);
        if let Ok(resolved) = std::fs::canonicalize(&clean) {
            out.insert(
                crate::bridge::media::normalize(&resolved)
                    .to_string_lossy()
                    .to_string(),
                true,
            );
        }
    }
    out
}

/// 列出可浏览目录下的子目录。
///
/// # Errors
/// 根不可用、路径非法或读取失败时返回对应错误。
pub fn browse_host_dirs(
    workspaces: &[String],
    home: &str,
    path: &str,
    include_hidden: bool,
) -> Result<BrowseHostDirsResponse, ManageError> {
    let (roots, home_resolved) = allowed_host_browse_roots(workspaces, home)?;
    let resolved_dir = resolve_allowed_host_dir(&roots, &home_resolved, path)?;

    let raw = std::fs::read_dir(&resolved_dir).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            ManageError::new(ErrorCode::Forbidden, "permission denied reading directory")
        }
        _ => ManageError::new(ErrorCode::Internal, "read directory"),
    })?;

    let workspace_set = resolved_workspace_set(workspaces, &home_resolved);
    let mut dirs: Vec<HostDirEntry> = Vec::new();
    for entry in raw.flatten() {
        if dirs.len() >= MAX_DIR_ENTRIES {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let entry_path = Path::new(&resolved_dir).join(&name);
        let is_symlink = entry
            .file_type()
            .map(|file_type| file_type.is_symlink())
            .unwrap_or(false);
        let Some(entry_resolved) = resolve_child_host_dir(&roots, &entry_path, is_symlink) else {
            continue;
        };
        let is_git_repo = Path::new(&entry_resolved).join(".git").exists();
        let raw_clean = crate::bridge::media::normalize(&entry_path)
            .to_string_lossy()
            .to_string();
        dirs.push(HostDirEntry {
            name,
            is_workspace: workspace_set.contains_key(&entry_resolved)
                || workspace_set.contains_key(&raw_clean),
            is_git_repo,
            path: entry_resolved,
        });
    }
    dirs.sort_by(|left, right| {
        let left_low = left.name.to_lowercase();
        let right_low = right.name.to_lowercase();
        if left_low != right_low {
            return left_low.cmp(&right_low);
        }
        left.name.cmp(&right.name)
    });

    Ok(BrowseHostDirsResponse {
        current_path: resolved_dir.clone(),
        parent_path: allowed_parent_host_dir(&roots, &resolved_dir),
        home_path: home_resolved,
        dirs,
        workspace_paths: workspaces.to_vec(),
    })
}

/// 新建目录名的校验。
///
/// # Errors
/// 空/`.`/`..`、含分隔符或 NUL 时返回 INVALID_ARGUMENT。
pub fn validate_new_folder_name(name: &str) -> Result<(), ManageError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(ManageError::new(
            ErrorCode::InvalidArgument,
            "invalid folder name",
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(ManageError::new(
            ErrorCode::InvalidArgument,
            "folder name cannot contain path separators",
        ));
    }
    Ok(())
}

/// 新增工作区的纯结果（登记/落盘由调用方完成）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddWorkspacePlan {
    /// 解析后的目标目录。
    pub path: String,
    /// 本次是否真的创建了目录。
    pub created_dir: bool,
    /// 该目录是否已在白名单里（调用方据此决定是否写入）。
    pub already_registered: bool,
}

/// 规划一次「新增工作区」：校验目录名、按需建目录、解析并复核包含关系。
///
/// # Errors
/// 参数缺失、名称非法、目录已存在、权限不足、创建后逃逸根目录等。
pub fn plan_add_workspace(
    workspaces: &[String],
    home: &str,
    request: &AddWorkspaceRequest,
) -> Result<AddWorkspacePlan, ManageError> {
    let (roots, home_resolved) = allowed_host_browse_roots(workspaces, home)?;
    let folder_name = request.folder_name.trim();
    let register = request.register_workspace;

    let (target_resolved, created_dir) = if !folder_name.is_empty() {
        validate_new_folder_name(folder_name)?;
        let parent_raw = request.parent_path.trim();
        if parent_raw.is_empty() {
            return Err(ManageError::new(
                ErrorCode::InvalidArgument,
                "parent_path is required when creating a folder",
            ));
        }
        let parent_resolved = resolve_allowed_host_dir(&roots, &home_resolved, parent_raw)?;
        let candidate = Path::new(&parent_resolved).join(folder_name);
        if let Err(error) = std::fs::create_dir(&candidate) {
            return Err(match error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    ManageError::new(ErrorCode::InvalidArgument, "folder already exists")
                }
                std::io::ErrorKind::PermissionDenied => {
                    ManageError::new(ErrorCode::Forbidden, "permission denied creating folder")
                }
                _ => ManageError::new(ErrorCode::Internal, "create folder"),
            });
        }
        let resolved = std::fs::canonicalize(&candidate)
            .map_err(|_| ManageError::new(ErrorCode::Internal, "resolve created folder"))?;
        let resolved = crate::bridge::media::normalize(&resolved);
        if !is_inside_any_root(&roots, &resolved) {
            return Err(ManageError::new(
                ErrorCode::Forbidden,
                "created folder escapes allowed directories",
            ));
        }
        (resolved.to_string_lossy().to_string(), true)
    } else {
        let raw_path = request.path.trim();
        if raw_path.is_empty() {
            return Err(ManageError::new(
                ErrorCode::InvalidArgument,
                "path or folder_name is required",
            ));
        }
        let resolved = resolve_allowed_host_dir(&roots, &home_resolved, raw_path)?;
        (resolved, false)
    };

    let target_clean = crate::bridge::media::normalize(Path::new(&target_resolved));
    let already_registered = workspaces.iter().any(|workspace| {
        let clean = crate::bridge::media::normalize(Path::new(workspace));
        if clean == target_clean {
            return true;
        }
        let expanded = expand_path_with_home(workspace, &home_resolved);
        if expanded.is_empty() {
            return false;
        }
        match std::fs::canonicalize(&expanded) {
            Ok(resolved) => crate::bridge::media::normalize(&resolved) == target_clean,
            Err(_) => false,
        }
    });

    let _ = register;
    Ok(AddWorkspacePlan {
        path: target_resolved,
        created_dir,
        already_registered,
    })
}

/// 已登记工作区列表（供响应体使用）。
pub fn workspace_paths(workspaces: &[String]) -> Vec<String> {
    workspaces.to_vec()
}

/// 便于测试的 home 映射（空 home 时退回环境变量）。
pub fn home_or_default(home: &str) -> String {
    if !home.trim().is_empty() {
        return home.to_owned();
    }
    std::env::var("HOME").unwrap_or_default()
}

/// 把 `(name, path, is_workspace, is_git_repo)` 转成响应条目（测试便捷构造用）。
pub fn host_dir_entry(
    name: &str,
    path: &str,
    is_workspace: bool,
    is_git_repo: bool,
) -> HostDirEntry {
    HostDirEntry {
        name: name.to_owned(),
        path: path.to_owned(),
        is_workspace,
        is_git_repo,
    }
}

/// 内部使用：把请求里的路径字段收集成映射（便于审计日志）。
pub fn request_fields(request: &AddWorkspaceRequest) -> HashMap<String, String> {
    HashMap::from([
        ("parent_path".to_owned(), request.parent_path.clone()),
        ("folder_name".to_owned(), request.folder_name.clone()),
        ("path".to_owned(), request.path.clone()),
        (
            "register_workspace".to_owned(),
            request.register_workspace.to_string(),
        ),
    ])
}

/// 内部使用：把 `PathBuf` 列表转成字符串列表。
pub fn paths_to_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect()
}
