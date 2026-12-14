//! 手机 → bridge 的分块附件上传（对照基线 `media_upload.go`）。
//!
//! 校验顺序刻意与基线一致：帧字段 → 大小/块上限 → 工作区解析（软链接）→
//! 上传会话（偏移、总大小、并发）→ 暂存文件写入 → eof 时的 SHA-256 校验 →
//! 原子改名到 `<cwd>/.sidekick/attachments/<sha12>_<safeName>`。附件目录必须
//! 留在工作区内，并自带 `.gitignore`。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::bridge::media::{
    MAX_MEDIA_CHUNK_BYTES, MAX_UPLOAD_MEDIA_BYTES, MediaEntry, MediaStore, entry_sha_id,
    hash_file_sha256, is_subpath, kind_from_media, mime_type_for_ext,
};
use crate::frames::{MediaKind, UploadMediaResponse};

/// 同一 store 内并发暂存的上传会话上限。
pub const MAX_ACTIVE_UPLOADS: usize = 8;
/// 空闲上传会话的回收时间（毫秒）。
pub const UPLOAD_IDLE_TTL_MS: i64 = 10 * 60 * 1000;

/// 上传失败原因（映射到协议错误码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadError {
    /// 参数不合法。
    InvalidArgument(String),
    /// 工作区不可用或越界。
    Forbidden(String),
    /// 内部错误（写盘、哈希）。
    Internal(String),
}

impl UploadError {
    /// 协议错误码。
    pub fn code(&self) -> crate::frames::ErrorCode {
        match self {
            Self::InvalidArgument(_) => crate::frames::ErrorCode::InvalidArgument,
            Self::Forbidden(_) => crate::frames::ErrorCode::Forbidden,
            Self::Internal(_) => crate::frames::ErrorCode::Internal,
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgument(detail) | Self::Forbidden(detail) | Self::Internal(detail) => {
                f.write_str(detail)
            }
        }
    }
}

impl std::error::Error for UploadError {}

/// 一次暂存中的上传。
#[derive(Debug)]
pub struct UploadSession {
    /// 手机标识。
    pub peer_id: String,
    /// 会话标识。
    pub session_id: String,
    /// 解析后的工作区目录。
    pub cwd: String,
    /// 清洗后的文件名。
    pub filename: String,
    /// MIME 类型。
    pub mime_type: String,
    /// 媒体类型。
    pub kind: MediaKind,
    /// 声明的总大小。
    pub total_size: u64,
    /// 已写入字节数。
    pub written: u64,
    /// 暂存文件路径。
    pub temp_path: PathBuf,
    /// 暂存文件句柄。
    pub file: Option<std::fs::File>,
    /// 最近活动时间（Unix 毫秒）。
    pub updated_ms: i64,
    /// 是否有块正在写入。
    pub in_use: bool,
}

/// 上传暂存区。
#[derive(Debug, Default)]
pub struct UploadStaging {
    sessions: Mutex<HashMap<String, Arc<Mutex<UploadSession>>>>,
}

impl UploadStaging {
    /// 新建空暂存区。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前会话数（诊断/测试用）。
    pub fn len(&self) -> usize {
        lock(&self.sessions).len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 该上传对应的工作区（仅当会话存在且 session 匹配）。
    pub fn upload_workspace(
        &self,
        peer_id: &str,
        upload_id: &str,
        session_id: &str,
    ) -> Option<String> {
        let key = format!("{peer_id}:{upload_id}");
        let session = lock(&self.sessions).get(&key).cloned()?;
        let session = lock(&session);
        if session.session_id != session_id {
            return None;
        }
        if session.cwd.is_empty() {
            return None;
        }
        Some(session.cwd.clone())
    }

    /// 回收空闲会话（关闭句柄并删除暂存文件）。
    pub fn prune_stale(&self, now_ms: i64) {
        let stale: Vec<String> = {
            let sessions = lock(&self.sessions);
            sessions
                .iter()
                .filter(|(_, session)| {
                    let session = lock(session);
                    !session.in_use
                        && now_ms.saturating_sub(session.updated_ms) > UPLOAD_IDLE_TTL_MS
                })
                .map(|(key, _)| key.clone())
                .collect()
        };
        for key in stale {
            self.abort(&key);
        }
    }

    /// 中止一次上传：关闭句柄、删除暂存文件、移除会话。
    pub fn abort(&self, key: &str) {
        let removed = lock(&self.sessions).remove(key);
        if let Some(session) = removed {
            let mut session = lock(&session);
            session.file = None;
            let _ = std::fs::remove_file(&session.temp_path);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl MediaStore {
    /// 该上传对应的工作区目录。
    pub fn upload_workspace(
        &self,
        peer_id: &str,
        upload_id: &str,
        session_id: &str,
    ) -> Option<String> {
        self.upload_staging()
            .upload_workspace(peer_id, upload_id, session_id)
    }

    /// 接收一块上传数据；`eof=true` 时校验并提交文件。
    ///
    /// # Errors
    /// 帧字段非法、工作区越界、偏移/大小不符、哈希不匹配、写盘失败都返回对应错误。
    pub fn receive_upload_chunk(
        &self,
        peer_id: &str,
        cwd: &str,
        request: &crate::frames::UploadMediaRequest,
        now_ms: i64,
    ) -> Result<UploadMediaResponse, UploadError> {
        let upload_id = request.upload_id.trim();
        if upload_id.is_empty() || upload_id.chars().count() > 128 {
            return Err(UploadError::InvalidArgument("invalid upload_id".to_owned()));
        }
        if request.total_size == 0 {
            return Err(UploadError::InvalidArgument(
                "upload total_size must be > 0".to_owned(),
            ));
        }
        if request.total_size > MAX_UPLOAD_MEDIA_BYTES {
            return Err(UploadError::InvalidArgument(
                "attachment exceeds 16 MiB limit".to_owned(),
            ));
        }
        if request.data.len() as u64 > MAX_MEDIA_CHUNK_BYTES {
            return Err(UploadError::InvalidArgument(
                "upload chunk exceeds 512 KiB limit".to_owned(),
            ));
        }
        if request.offset.saturating_add(request.data.len() as u64) > request.total_size {
            return Err(UploadError::InvalidArgument(
                "upload chunk overflows total_size".to_owned(),
            ));
        }

        let resolved_cwd = std::fs::canonicalize(cwd)
            .map_err(|_| UploadError::Forbidden("workspace unavailable".to_owned()))?;
        let resolved_cwd = crate::bridge::media::normalize(&resolved_cwd);

        let key = format!("{peer_id}:{upload_id}");
        let safe_name =
            sanitize_upload_filename(&request.filename, &request.mime_type, request.kind);
        let attach_dir = resolved_cwd.join(".sidekick").join("attachments");

        // 取出或创建会话。
        let session = {
            let staging = self.upload_staging();
            staging.prune_stale(now_ms);
            let mut sessions = lock(&staging.sessions);
            match sessions.get(&key).cloned() {
                Some(existing) => {
                    let mismatch = {
                        let mut guard = lock(&existing);
                        if guard.in_use {
                            return Err(UploadError::InvalidArgument(
                                "concurrent upload chunk for same upload_id".to_owned(),
                            ));
                        }
                        if guard.cwd != resolved_cwd.to_string_lossy() {
                            true
                        } else {
                            guard.in_use = true;
                            false
                        }
                    };
                    if mismatch {
                        staging.abort(&key);
                        return Err(UploadError::Forbidden(
                            "upload workspace mismatch".to_owned(),
                        ));
                    }
                    existing
                }
                None => {
                    if request.offset != 0 {
                        return Err(UploadError::InvalidArgument(
                            "first upload chunk must start at offset 0".to_owned(),
                        ));
                    }
                    if sessions.len() >= MAX_ACTIVE_UPLOADS {
                        return Err(UploadError::Internal(
                            "too many concurrent uploads".to_owned(),
                        ));
                    }
                    ensure_attachments_dir(&resolved_cwd, &attach_dir)?;
                    let temp_path = attach_dir.join(format!(
                        ".upload-{}-{}",
                        std::process::id(),
                        sessions.len() + upload_id.len()
                    ));
                    let handle = std::fs::File::create(&temp_path).map_err(|error| {
                        UploadError::Internal(format!("stage temp file: {error}"))
                    })?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        handle
                            .set_permissions(std::fs::Permissions::from_mode(0o600))
                            .map_err(|error| {
                                UploadError::Internal(format!("chmod stage file: {error}"))
                            })?;
                    }
                    let session = Arc::new(Mutex::new(UploadSession {
                        peer_id: peer_id.to_owned(),
                        session_id: request.session_id.clone(),
                        cwd: resolved_cwd.to_string_lossy().to_string(),
                        filename: safe_name,
                        mime_type: request.mime_type.clone(),
                        kind: request.kind,
                        total_size: request.total_size,
                        written: 0,
                        temp_path,
                        file: Some(handle),
                        updated_ms: now_ms,
                        in_use: true,
                    }));
                    sessions.insert(key.clone(), Arc::clone(&session));
                    session
                }
            }
        };

        let result = write_and_maybe_commit(self, &key, &session, request);
        // 无论成败都释放占用并刷新活动时间。
        {
            let mut guard = lock(&session);
            guard.updated_ms = now_ms;
            guard.in_use = false;
        }
        result
    }
}

fn write_and_maybe_commit(
    store: &MediaStore,
    key: &str,
    session: &Arc<Mutex<UploadSession>>,
    request: &crate::frames::UploadMediaRequest,
) -> Result<UploadMediaResponse, UploadError> {
    // 第一阶段：持锁校验并写入；任何失败都要先释放锁再 abort（abort 会再取锁）。
    let (written, total_size, filename, mime_type) = {
        let mut guard = lock(session);
        if request.offset != guard.written {
            let (written, expected) = (request.offset, guard.written);
            drop(guard);
            store.upload_staging().abort(key);
            return Err(UploadError::InvalidArgument(format!(
                "unexpected upload offset {written} (expected {expected})"
            )));
        }
        if request.total_size != guard.total_size {
            drop(guard);
            store.upload_staging().abort(key);
            return Err(UploadError::InvalidArgument(
                "total_size changed mid-upload".to_owned(),
            ));
        }
        if !request.data.is_empty() {
            let write_result = match guard.file.as_mut() {
                Some(file) => file.write_all(&request.data),
                None => {
                    drop(guard);
                    store.upload_staging().abort(key);
                    return Err(UploadError::Internal("staged file closed".to_owned()));
                }
            };
            if let Err(error) = write_result {
                drop(guard);
                store.upload_staging().abort(key);
                return Err(UploadError::Internal(format!(
                    "write upload chunk: {error}"
                )));
            }
            guard.written += request.data.len() as u64;
        }
        if !request.eof {
            return Ok(UploadMediaResponse {
                upload_id: request.upload_id.trim().to_owned(),
                next_offset: guard.written,
                committed: false,
                rel_path: String::new(),
                sha256_plain: Vec::new(),
            });
        }
        if guard.written != guard.total_size {
            let (written, total) = (guard.written, guard.total_size);
            drop(guard);
            store.upload_staging().abort(key);
            return Err(UploadError::InvalidArgument(format!(
                "incomplete upload: got {written} bytes, want {total}"
            )));
        }
        let snapshot = (
            guard.written,
            guard.total_size,
            guard.filename.clone(),
            guard.mime_type.clone(),
        );
        guard.file = None;
        snapshot
    };

    // 第二阶段：哈希校验、改名、登记（不持会话锁）。
    let temp_path = lock(session).temp_path.clone();
    let sum = match hash_file_sha256(&temp_path) {
        Ok(sum) => sum,
        Err(error) => {
            store.upload_staging().abort(key);
            return Err(UploadError::Internal(format!(
                "hash staged upload: {error}"
            )));
        }
    };
    if request.sha256_plain.len() != sum.len() || request.sha256_plain != sum {
        store.upload_staging().abort(key);
        return Err(UploadError::InvalidArgument(
            "uploaded media sha256 mismatch".to_owned(),
        ));
    }

    let cwd = lock(session).cwd.clone();
    let resolved_cwd = PathBuf::from(&cwd);
    let attach_dir = resolved_cwd.join(".sidekick").join("attachments");
    if let Err(error) = ensure_attachments_dir(&resolved_cwd, &attach_dir) {
        store.upload_staging().abort(key);
        return Err(error);
    }
    let sha12 = entry_sha_id(&sum);
    let final_name = format!("{sha12}_{filename}");
    let final_path = attach_dir.join(&final_name);
    if let Err(error) = std::fs::rename(&temp_path, &final_path) {
        store.upload_staging().abort(key);
        return Err(UploadError::Internal(format!(
            "commit attachment file: {error}"
        )));
    }

    let resolved_mime = if mime_type.is_empty() {
        let extension = final_path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| format!(".{}", value.to_lowercase()))
            .unwrap_or_default();
        mime_type_for_ext(&extension)
    } else {
        mime_type
    };
    let entry = MediaEntry {
        kind: kind_from_media(request.kind, &resolved_mime, &final_name),
        data: Vec::new(),
        file_path: final_path.to_string_lossy().to_string(),
        size_bytes: total_size,
        mime_type: resolved_mime,
        filename,
        sha256: sum.clone(),
        ..Default::default()
    };
    store.put_item(&sha12, entry);
    // 会话从暂存区移除（此时 file 已为 None，不重复删除暂存文件）。
    let _ = lock(&store.upload_staging().sessions).remove(key);

    Ok(UploadMediaResponse {
        upload_id: request.upload_id.trim().to_owned(),
        next_offset: written,
        committed: true,
        rel_path: format!(".sidekick/attachments/{final_name}"),
        sha256_plain: sum,
    })
}

/// 确保附件目录存在、留在工作区内、并带 `.gitignore`。
fn ensure_attachments_dir(resolved_cwd: &Path, attach_dir: &Path) -> Result<(), UploadError> {
    std::fs::create_dir_all(attach_dir)
        .map_err(|error| UploadError::Internal(format!("create attachments dir: {error}")))?;
    let sidekick_dir = resolved_cwd.join(".sidekick");
    let resolved_sidekick = std::fs::canonicalize(&sidekick_dir)
        .map_err(|_| UploadError::Forbidden("resolve .sidekick dir".to_owned()))?;
    let resolved_attach = std::fs::canonicalize(attach_dir)
        .map_err(|_| UploadError::Forbidden("resolve attachments dir".to_owned()))?;
    if !is_subpath(resolved_cwd, &resolved_sidekick) || !is_subpath(resolved_cwd, &resolved_attach)
    {
        return Err(UploadError::Forbidden(
            "attachments dir escapes workspace".to_owned(),
        ));
    }
    let gitignore = resolved_attach.join(".gitignore");
    if !gitignore.exists() {
        let _ = write_gitignore(&gitignore);
    }
    Ok(())
}

fn write_gitignore(path: &Path) -> std::io::Result<()> {
    std::fs::write(path, "*\n!.gitignore\n")
}

/// 清洗上传文件名（去掉控制字符、路径分隔符与危险点）。
pub fn sanitize_upload_filename(raw_name: &str, mime_type: &str, kind: MediaKind) -> String {
    let trimmed = raw_name.trim();
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .replace('\\', "_");
    let mut cleaned = String::new();
    for ch in base.chars() {
        if ch.is_control() || ch == '/' || ch == ':' {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let mut clean = cleaned.trim_matches(['.', ' ']).to_owned();
    if clean.is_empty() || clean == "." || clean == ".." {
        clean = "attachment".to_owned();
    }
    if Path::new(&clean).extension().is_none() {
        let extension = default_ext_for_media(mime_type, kind);
        if !extension.is_empty() {
            clean.push_str(extension);
        }
    }
    if clean.len() > 80 {
        let extension = Path::new(&clean)
            .extension()
            .map(|value| format!(".{}", value.to_string_lossy()))
            .unwrap_or_default();
        let stem_len = 80usize.saturating_sub(extension.len());
        clean = if stem_len < 8 {
            clean
                .char_indices()
                .take_while(|(index, _)| *index < 80)
                .map(|(_, ch)| ch)
                .collect()
        } else {
            let stem: String = clean
                .chars()
                .take_while(|_| true)
                .collect::<String>()
                .trim_end_matches(&extension)
                .to_owned();
            let truncated: String = stem
                .char_indices()
                .take_while(|(index, _)| *index < stem_len)
                .map(|(_, ch)| ch)
                .collect();
            format!("{truncated}{extension}")
        };
    }
    clean
}

/// 按 MIME/类型推断补的扩展名。
pub fn default_ext_for_media(mime_type: &str, kind: MediaKind) -> &'static str {
    let mime = mime_type.to_lowercase();
    if mime.contains("png") {
        return ".png";
    }
    if mime.contains("webp") {
        return ".webp";
    }
    if mime.contains("gif") {
        return ".gif";
    }
    if mime.contains("jpeg") || mime.contains("jpg") {
        return ".jpg";
    }
    if mime.contains("mp4") {
        return ".mp4";
    }
    if mime.contains("quicktime") {
        return ".mov";
    }
    if mime.contains("webm") {
        return ".webm";
    }
    if mime.contains("matroska") {
        return ".mkv";
    }
    if mime.contains("mpeg") {
        return ".mp3";
    }
    if mime.contains("mp4a") || mime.contains("aac") {
        return ".m4a";
    }
    if mime.contains("wav") {
        return ".wav";
    }
    if mime.contains("opus") {
        return ".opus";
    }
    if mime.contains("ogg") {
        return ".ogg";
    }
    if mime.contains("flac") {
        return ".flac";
    }
    if mime.contains("pdf") {
        return ".pdf";
    }
    if mime.contains("json") {
        return ".json";
    }
    if mime.contains("markdown") {
        return ".md";
    }
    if mime.contains("csv") {
        return ".csv";
    }
    if mime.contains("html") {
        return ".html";
    }
    if mime.contains("xml") {
        return ".xml";
    }
    if mime.contains("yaml") {
        return ".yaml";
    }
    if mime.contains("zip") {
        return ".zip";
    }
    if mime.contains("gzip") {
        return ".gz";
    }
    if mime.contains("x-tar") {
        return ".tar";
    }
    if mime.contains("7z") {
        return ".7z";
    }
    if mime.contains("wordprocessingml") {
        return ".docx";
    }
    if mime.contains("msword") {
        return ".doc";
    }
    if mime.contains("spreadsheetml") {
        return ".xlsx";
    }
    if mime.contains("ms-excel") {
        return ".xls";
    }
    if mime.contains("presentationml") {
        return ".pptx";
    }
    if mime.contains("ms-powerpoint") {
        return ".ppt";
    }
    if mime.starts_with("text/") {
        return ".txt";
    }
    match kind {
        MediaKind::Image => ".jpg",
        MediaKind::Video => ".mp4",
        MediaKind::Audio => ".m4a",
        _ => ".bin",
    }
}
