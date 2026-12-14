//! 工作区浏览：列目录与分块读文件（对照基线 `workspace_browse.go`）。
//!
//! 只读实现，且严格留在白名单工作区内：根目录先 `canonicalize` 一次，
//! 之后每次路径解析都再解析软链接并复核包含关系；指向工作区外的软链接条目
//! 直接跳过，不会泄漏目标元数据。

use std::path::{Path, PathBuf};

use crate::config::expand_home;
use crate::frames::{DirEntry, ListDirResponse, ReadFileResponse};

/// 单次 `ListDir` 返回的条目上限。
pub const MAX_DIR_ENTRIES: usize = 1000;
/// 无 `limit` 时的读文件分块大小。
pub const DEFAULT_READ_FILE_CHUNK: u32 = 256 * 1024;
/// 单块读取上限。
pub const MAX_READ_FILE_CHUNK: u32 = 1024 * 1024;
/// 内联预览可翻页的总上限（超出即标记截断）。
pub const MAX_READ_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// 客户端请求「整包下载」时发送的 `limit` 哨兵值。
pub const DOWNLOAD_FILE_SENTINEL: u32 = 1 << 30;
/// 分页下载上限。
pub const MAX_DOWNLOAD_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// 二进制嗅探的头部字节数。
pub const BINARY_SNIFF_BYTES: usize = 8192;

/// 浏览错误（映射到协议错误码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowseError {
    /// 协议错误码。
    pub code: crate::frames::ErrorCode,
    /// 用户可见描述。
    pub message: String,
}

impl BrowseError {
    fn new(code: crate::frames::ErrorCode, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
        }
    }
}

impl std::fmt::Display for BrowseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BrowseError {}

/// 解析工作区根（软链接解析一次）。
///
/// # Errors
/// 根目录不存在或不可访问时返回内部错误。
pub fn resolve_browse_root(root: &Path) -> Result<PathBuf, BrowseError> {
    std::fs::canonicalize(root)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::Internal, "resolve workspace root"))
}

/// 拼接并解析相对路径，保证结果仍在根内。
///
/// 返回 (解析后绝对路径, 相对根的斜杠路径)。
///
/// # Errors
/// 绝对路径、含 NUL、路径不存在或逃逸根目录时返回对应错误。
pub fn resolve_browse_path(
    root_resolved: &Path,
    rel: &str,
) -> Result<(PathBuf, String), BrowseError> {
    let clean = rel.trim();
    let clean = clean.strip_prefix("./").unwrap_or(clean);
    let clean = if clean == "." { "" } else { clean };
    if clean.is_empty() {
        return Ok((root_resolved.to_path_buf(), String::new()));
    }
    if Path::new(clean).is_absolute() || clean.starts_with('/') || clean.contains('\0') {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::InvalidArgument,
            "rel_path must be relative",
        ));
    }
    let joined = root_resolved.join(clean);
    let resolved = std::fs::canonicalize(&joined)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::NotFound, "path not found"))?;
    if !crate::bridge::media::is_subpath(root_resolved, &resolved) {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::Forbidden,
            "path escapes workspace",
        ));
    }
    let rel_out = resolved
        .strip_prefix(root_resolved)
        .map(|rest| rest.to_string_lossy().replace('\\', "/"))
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::Internal, "relative path"))?;
    Ok((resolved, rel_out))
}

/// 把「任意白名单工作区内的绝对路径」映射成 (解析后路径, 相对该工作区的路径)。
///
/// Agent 散文里的链接通常是绝对路径，手机并不知道它属于哪个工作区，因此这里
/// 对全部白名单工作区做包含判断。
///
/// # Errors
/// 含 NUL、路径不存在或不在任何工作区内时返回对应错误。
pub fn resolve_absolute_browse_path(
    workspaces: &[String],
    abs: &str,
    home: &str,
) -> Result<(PathBuf, String), BrowseError> {
    let clean = abs.trim();
    if clean.contains('\0') {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::InvalidArgument,
            "path contains NUL",
        ));
    }
    let resolved = std::fs::canonicalize(clean)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::NotFound, "path not found"))?;
    for workspace in workspaces {
        let Ok(expanded) = expand_home(workspace, home) else {
            continue;
        };
        let Ok(workspace_resolved) = std::fs::canonicalize(&expanded) else {
            continue;
        };
        if !crate::bridge::media::is_subpath(&workspace_resolved, &resolved) {
            continue;
        }
        if let Ok(rest) = resolved.strip_prefix(&workspace_resolved) {
            let rel = rest.to_string_lossy().replace('\\', "/");
            return Ok((resolved.clone(), rel));
        }
    }
    Err(BrowseError::new(
        crate::frames::ErrorCode::Forbidden,
        "path is outside configured workspaces",
    ))
}

/// 列出一个目录（只读，不读文件内容）。
///
/// # Errors
/// 目录不存在、不是目录或读取失败时返回对应错误。
pub fn list_dir(root: &Path, rel_path: &str) -> Result<ListDirResponse, BrowseError> {
    let root_resolved = resolve_browse_root(root)?;
    let (dir, rel_out) = resolve_browse_path(&root_resolved, rel_path)?;
    let metadata = std::fs::metadata(&dir)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::NotFound, "directory not found"))?;
    if !metadata.is_dir() {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::InvalidArgument,
            "not a directory",
        ));
    }
    let raw = std::fs::read_dir(&dir)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::Internal, "read directory"))?;

    let mut entries: Vec<DirEntry> = Vec::new();
    let mut truncated = false;
    for entry in raw.flatten() {
        if entries.len() >= MAX_DIR_ENTRIES {
            truncated = true;
            break;
        }
        let full = dir.join(entry.file_name());
        // 跟随软链接；指向工作区外的条目直接跳过。
        let Ok(resolved) = std::fs::canonicalize(&full) else {
            continue;
        };
        if !crate::bridge::media::is_subpath(&root_resolved, &resolved) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&full) else {
            continue;
        };
        entries.push(DirEntry {
            name: entry.file_name().to_string_lossy().to_string(),
            is_dir: metadata.is_dir(),
            size_bytes: metadata.len(),
            mod_unix_ms: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0),
        });
    }
    entries.sort_by(|left, right| {
        if left.is_dir != right.is_dir {
            return right.is_dir.cmp(&left.is_dir);
        }
        left.name.to_lowercase().cmp(&right.name.to_lowercase())
    });

    Ok(ListDirResponse {
        root_cwd: root.to_string_lossy().to_string(),
        rel_path: rel_out,
        entries,
        truncated,
    })
}

/// 读取一段工作区文件内容（文本与二进制都下发）。
///
/// `limit >= DOWNLOAD_FILE_SENTINEL` 表示整包下载模式：单块提升到 1 MiB，
/// 总上限从 2 MiB 提升到 512 MiB。
///
/// # Errors
/// 路径非法、文件不存在或不是常规文件、偏移越界时返回对应错误。
pub fn read_file(
    root: &Path,
    rel_path: &str,
    offset: u64,
    limit: u32,
    workspaces: &[String],
    home: &str,
) -> Result<ReadFileResponse, BrowseError> {
    if rel_path.trim().is_empty() {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::InvalidArgument,
            "rel_path required",
        ));
    }
    let root_resolved = resolve_browse_root(root)?;
    let (path, rel_out) = match resolve_browse_path(&root_resolved, rel_path) {
        Ok(resolved) => resolved,
        Err(error) => {
            // 绝对路径可能落在另一个白名单工作区里。
            if Path::new(rel_path.trim()).is_absolute() {
                resolve_absolute_browse_path(workspaces, rel_path, home)?
            } else {
                return Err(error);
            }
        }
    };
    let metadata = std::fs::metadata(&path)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::NotFound, "file not found"))?;
    if !metadata.is_file() {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::InvalidArgument,
            "not a regular file",
        ));
    }
    let total = metadata.len();
    if offset > total {
        return Err(BrowseError::new(
            crate::frames::ErrorCode::InvalidArgument,
            "offset exceeds file size",
        ));
    }
    let download_mode = limit >= DOWNLOAD_FILE_SENTINEL;
    let mut chunk = if limit == 0 {
        DEFAULT_READ_FILE_CHUNK
    } else {
        limit
    };
    if download_mode {
        chunk = MAX_READ_FILE_CHUNK;
    }
    if chunk > MAX_READ_FILE_CHUNK {
        chunk = MAX_READ_FILE_CHUNK;
    }
    let cap_bytes = if download_mode {
        MAX_DOWNLOAD_FILE_BYTES
    } else {
        MAX_READ_FILE_BYTES
    };
    let truncated = total > cap_bytes;

    let is_binary = sniff_binary(&path)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::Internal, "read file head"))?;

    if truncated && offset >= cap_bytes {
        return Ok(ReadFileResponse {
            rel_path: rel_out,
            total_size: total,
            data: Vec::new(),
            next_offset: offset,
            eof: true,
            is_binary,
            truncated: true,
        });
    }

    let mut end = offset.saturating_add(u64::from(chunk));
    if end > total {
        end = total;
    }
    if end > cap_bytes {
        end = cap_bytes;
    }
    let mut buffer = vec![0u8; (end - offset) as usize];
    let file = std::fs::File::open(&path)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::Internal, "open file"))?;
    use std::os::unix::fs::FileExt;
    let read = file
        .read_at(&mut buffer, offset)
        .map_err(|_| BrowseError::new(crate::frames::ErrorCode::Internal, "read file"))?;
    buffer.truncate(read);
    let next = offset + read as u64;
    let eof = next >= total || (truncated && next >= cap_bytes);
    Ok(ReadFileResponse {
        rel_path: rel_out,
        total_size: total,
        data: buffer,
        next_offset: next,
        eof,
        is_binary,
        truncated,
    })
}

/// 文件头部是否含 NUL 字节（基线 `sniffBinary`）。
fn sniff_binary(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    let file = std::fs::File::open(path)?;
    let mut head = vec![0u8; BINARY_SNIFF_BYTES];
    let read = file.read_at(&mut head, 0)?;
    Ok(head[..read].contains(&0))
}
