//! 已配对设备的附件库存与按需分块读取。上传和目录浏览的权限检查独立执行。
mod attachments;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::frames::{GetMediaResponse, MediaKind};

/// 单次按需流式下发的媒体上限（48 MiB）。
pub const MAX_STREAM_MEDIA_BYTES: u64 = 48 * 1024 * 1024;
/// 单次上传附件上限（16 MiB）。
pub const MAX_UPLOAD_MEDIA_BYTES: u64 = 16 * 1024 * 1024;
/// Tier A 上内联缓存/下发的媒体总上限（6 MiB）。
pub const MAX_INLINE_MEDIA_BYTES: u64 = 6 * 1024 * 1024;
/// `GetMedia` 默认分块大小（256 KiB）。
pub const DEFAULT_MEDIA_CHUNK_BYTES: u64 = 256 * 1024;
/// 单块上限（1 MiB）。
pub const MAX_MEDIA_CHUNK_BYTES: u64 = 1024 * 1024;
/// 内联缩略图上限（24 KiB）。
pub const MAX_THUMBNAIL_BYTES: usize = 24 * 1024;
/// 缩略图最大边长（像素）。
pub const THUMBNAIL_MAX_DIM: u32 = 320;
/// 内存条目数量上限。
pub const MAX_CACHED_MEDIA: usize = 256;
/// 内存负载总量上限（64 MiB）。
pub const MAX_CACHED_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
/// 缩略图解码像素上限（防解压炸弹）。
pub const MAX_THUMBNAIL_DECODE_PIXELS: u64 = 36_000_000;

/// 媒体库存条目。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaEntry {
    /// 媒体类型。
    pub kind: MediaKind,
    /// 内存负载（文件型条目为空）。
    pub data: Vec<u8>,
    /// 磁盘路径（文件型条目）。
    pub file_path: String,
    /// 原始大小。
    pub size_bytes: u64,
    /// MIME 类型。
    pub mime_type: String,
    /// 文件名。
    pub filename: String,
    /// SHA-256。
    pub sha256: Vec<u8>,
    /// 宽度（图片）。
    pub width: u32,
    /// 高度（图片）。
    pub height: u32,
    /// 缩略图字节。
    pub thumb: Vec<u8>,
}

/// 文件哈希缓存键。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CachedFileHash {
    size: u64,
    mod_nanos: i128,
    sha256: Vec<u8>,
}

/// 工作区媒体库存。
#[derive(Debug, Default)]
pub struct MediaStore {
    items: Mutex<HashMap<String, MediaEntry>>,
    order: Mutex<Vec<String>>,
    stat_hashes: Mutex<HashMap<String, CachedFileHash>>,
    staging: crate::bridge::media_upload::UploadStaging,
    home: String,
}

impl MediaStore {
    /// 使用工作站主目录展开附件路径。
    pub fn new(home: &str) -> Self {
        Self {
            items: Mutex::new(HashMap::new()),
            order: Mutex::new(Vec::new()),
            stat_hashes: Mutex::new(HashMap::new()),
            staging: crate::bridge::media_upload::UploadStaging::new(),
            home: home.to_owned(),
        }
    }

    /// 上传暂存区。
    pub fn upload_staging(&self) -> &crate::bridge::media_upload::UploadStaging {
        &self.staging
    }

    /// 构造时注入的 home 目录（`~` 展开用）。
    pub fn home(&self) -> &str {
        &self.home
    }

    /// 目录条目数（诊断/测试用）。
    pub fn item_count(&self) -> usize {
        lock(&self.items).len()
    }

    /// 当前缓存字节数（诊断/测试用）。
    pub fn cached_bytes(&self) -> u64 {
        lock(&self.items)
            .values()
            .map(|entry| (entry.data.len() + entry.thumb.len()) as u64)
            .sum()
    }

    /// 按偏移分块读取媒体。
    ///
    /// 返回 `None` 表示媒体不存在（调用方映射成 404）。
    ///
    /// # Errors
    /// `offset` 超出大小、磁盘文件不可读时返回错误描述。
    pub fn get_chunk(
        &self,
        media_id: &str,
        offset: u64,
        limit: u32,
    ) -> Result<Option<GetMediaResponse>, String> {
        if media_id.is_empty() {
            return Err("media_id required".to_owned());
        }
        let chunk_len = if limit == 0 {
            DEFAULT_MEDIA_CHUNK_BYTES
        } else {
            u64::from(limit).min(MAX_MEDIA_CHUNK_BYTES)
        };
        // 内存型只复制请求的窗口。文件型在锁内只取元数据，打开、哈希和读取均在锁外。
        let (total, mime_type, mut sha256, file_path) = {
            let items = lock(&self.items);
            let Some(entry) = items.get(media_id) else {
                return Ok(None);
            };
            let total = if entry.size_bytes == 0 {
                entry.data.len() as u64
            } else {
                entry.size_bytes
            };
            if offset > total {
                return Err("offset exceeds media size".to_owned());
            }
            if !entry.data.is_empty() {
                let end = offset.saturating_add(chunk_len).min(total);
                let start = usize::try_from(offset).map_err(|_| "invalid media offset")?;
                let stop = usize::try_from(end).map_err(|_| "invalid media end")?;
                let data = entry.data.get(start..stop).ok_or("附件长度已变化")?;
                return Ok(Some(GetMediaResponse {
                    media_id: media_id.to_owned(),
                    mime_type: entry.mime_type.clone(),
                    data: data.to_vec(),
                    total_size: total,
                    next_offset: end,
                    eof: end >= total,
                    sha256_plain: entry.sha256.clone(),
                }));
            }
            (
                total,
                entry.mime_type.clone(),
                entry.sha256.clone(),
                entry.file_path.clone(),
            )
        };
        let mut end = offset.saturating_add(chunk_len).min(total);
        let mut chunk = vec![0u8; (end - offset) as usize];
        if !file_path.is_empty() && !chunk.is_empty() {
            let mut file = super::workspace_browse::open_regular(Path::new(&file_path))
                .map_err(|_| "media file unavailable".to_owned())?;
            if media_id.starts_with("file-") {
                let metadata = file
                    .metadata()
                    .map_err(|_| "media metadata unavailable".to_owned())?;
                if attachments::file_id(&file_path, &metadata) != media_id {
                    return Err("文件已变化，请刷新会话".to_owned());
                }
            }
            // 只有手机真正请求首块时才计算内容摘要，历史分页和消息推送不读取正文。
            if offset == 0 && sha256.is_empty() {
                let mut limited = file.by_ref().take(total);
                sha256 = hash_reader(&mut limited)?;
                if limited.limit() != 0 {
                    return Err("附件长度已变化".to_owned());
                }
                if let Some(saved) = lock(&self.items).get_mut(media_id)
                    && saved.file_path == file_path
                    && saved.size_bytes == total
                {
                    saved.sha256.clone_from(&sha256);
                }
            }
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| format!("seek media chunk: {error}"))?;
            let mut filled = 0;
            while filled < chunk.len() {
                match file.read(&mut chunk[filled..]) {
                    Ok(0) => break,
                    Ok(read) => filled += read,
                    Err(error) => return Err(format!("read media chunk: {error}")),
                }
            }
            chunk.truncate(filled);
            end = offset + filled as u64;
        }
        Ok(Some(GetMediaResponse {
            media_id: media_id.to_owned(),
            mime_type,
            data: chunk,
            total_size: total,
            next_offset: end,
            eof: end >= total,
            sha256_plain: sha256,
        }))
    }

    /// 登记内存负载（按 SHA-256 前 12 字节作 id，重复登记返回既有条目）。
    ///
    /// 同时探测图片尺寸并生成内联缩略图；解码失败时尺寸为 0、缩略图为空。
    pub fn register_bytes(&self, raw: &[u8], mime_type: &str, filename: &str) -> MediaEntry {
        let sum = Sha256::digest(raw);
        let id = entry_sha_id(&sum);
        if let Some(existing) = lock(&self.items).get(&id) {
            return existing.clone();
        }
        let resolved_mime = if mime_type.is_empty() {
            detect_image_mime(filename, raw)
        } else {
            mime_type.to_owned()
        };
        let dimensions = probe_image_dimensions(raw).unwrap_or_default();
        let thumb = make_thumbnail(raw, &resolved_mime).unwrap_or_default();
        let entry = MediaEntry {
            kind: kind_from_media(MediaKind::Unspecified, &resolved_mime, filename),
            data: raw.to_vec(),
            file_path: String::new(),
            size_bytes: raw.len() as u64,
            mime_type: resolved_mime,
            filename: filename.to_owned(),
            sha256: sum.to_vec(),
            width: dimensions.width,
            height: dimensions.height,
            thumb,
        };
        self.put_item(&id, entry.clone());
        entry
    }

    /// 写入条目并按 LRU 淘汰。
    pub fn put_item(&self, id: &str, entry: MediaEntry) {
        let mut items = lock(&self.items);
        let mut order = lock(&self.order);
        if items.contains_key(id) {
            order.retain(|existing| existing != id);
        }
        items.insert(id.to_owned(), entry);
        order.push(id.to_owned());

        let mut cached_bytes: u64 = items
            .values()
            .map(|item| (item.data.len() + item.thumb.len()) as u64)
            .sum();
        while order.len() > MAX_CACHED_MEDIA
            || (cached_bytes > MAX_CACHED_MEDIA_BYTES && order.len() > 1)
        {
            let evict = order.remove(0);
            if let Some(removed) = items.remove(&evict) {
                cached_bytes =
                    cached_bytes.saturating_sub((removed.data.len() + removed.thumb.len()) as u64);
            }
        }
    }

    /// 带 stat 缓存的文件 SHA-256。
    ///
    /// # Errors
    /// 文件不可读时返回错误描述。
    pub fn hash_file_sha256_cached(
        &self,
        resolved: &Path,
        size_bytes: u64,
        mod_nanos: i128,
    ) -> Result<Vec<u8>, String> {
        if let Some(cached) = lock(&self.stat_hashes).get(&resolved.to_string_lossy().into_owned())
            && cached.size == size_bytes
            && cached.mod_nanos == mod_nanos
            && !cached.sha256.is_empty()
        {
            return Ok(cached.sha256.clone());
        }
        let sum = hash_file_sha256(resolved)?;
        let mut hashes = lock(&self.stat_hashes);
        if hashes.len() >= MAX_CACHED_MEDIA * 4 {
            hashes.clear();
        }
        hashes.insert(
            resolved.to_string_lossy().into_owned(),
            CachedFileHash {
                size: size_bytes,
                mod_nanos,
                sha256: sum.clone(),
            },
        );
        Ok(sum)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 只读上限为 `max_bytes + 1` 的文件内容（调用方判断是否超限）。
///
/// # Errors
/// 文件不可读时返回错误描述。
pub fn read_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut buffer = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut buffer)
        .map_err(|error| error.to_string())?;
    Ok(buffer)
}

/// 条目 id：SHA-256 前 12 字节的十六进制。
pub fn entry_sha_id(sum: &[u8]) -> String {
    let take = sum.len().min(12);
    sum[..take]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 文件 SHA-256。
///
/// # Errors
/// 文件不可读时返回错误描述。
pub fn hash_file_sha256(path: &Path) -> Result<Vec<u8>, String> {
    hash_reader(std::fs::File::open(path).map_err(|error| error.to_string())?)
}

fn hash_reader(mut file: impl Read) -> Result<Vec<u8>, String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_vec())
}

/// 可直接成卡的扩展名白名单（`.apk`/`.pdf` 刻意不在内）。
pub fn is_attachable_media_ext(extension: &str) -> bool {
    matches!(
        extension,
        ".html"
            | ".htm"
            | ".xhtml"
            | ".svg"
            | ".md"
            | ".markdown"
            | ".bmp"
            | ".heif"
            | ".heic"
            | ".avif"
            | ".png"
            | ".jpg"
            | ".jpeg"
            | ".webp"
            | ".gif"
            | ".mp4"
            | ".mov"
            | ".webm"
            | ".mkv"
            | ".mp3"
            | ".m4a"
            | ".wav"
            | ".ogg"
            | ".opus"
            | ".aac"
            | ".flac"
    )
}

/// `target` 是否是 `root` 的子路径（含相等）。
pub fn is_subpath(root: &Path, target: &Path) -> bool {
    let root = normalize(root);
    let target = normalize(target);
    target == root || target.starts_with(&root)
}

/// 词法规整路径（不触碰磁盘）。
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 一处文件引用；`deliver` 表示 `![name](file:///…)` 这种显式投递。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaCandidate {
    /// 原始路径文本。
    pub path: String,
    /// 是否显式投递。
    pub deliver: bool,
}

fn md_image_re() -> Option<&'static Regex> {
    static RE: std::sync::LazyLock<Option<Regex>> =
        std::sync::LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\(([^) \t\n]+)\)").ok());
    RE.as_ref()
}

fn md_file_link_re() -> Option<&'static Regex> {
    static RE: std::sync::LazyLock<Option<Regex>> =
        std::sync::LazyLock::new(|| Regex::new(r"\[[^\]]*\]\([^)\n]*\)").ok());
    RE.as_ref()
}

fn path_media_re() -> Option<&'static Regex> {
    static RE: std::sync::LazyLock<Option<Regex>> = std::sync::LazyLock::new(|| {
        Regex::new(
            r#"(?:^|[ \t\n"'(：])((?:file:///|/|~/|\.{1,2}/|[a-zA-Z0-9_.-]+/)[^ \t\n"'()<>，。；：、！？]+)"#,
        )
        .ok()
    });
    RE.as_ref()
}

/// 提取助手正文中的显式投递和独立文件路径。普通链接、代码、外部 URL 不触发读取。
pub fn extract_image_candidates(text: &str) -> Vec<MediaCandidate> {
    if !text.contains("![") && (!text.contains('.') || !text.contains('/')) {
        return Vec::new();
    }
    let mut prose = String::with_capacity(text.len());
    let mut fence = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        fence = ["```", "~~~"]
            .into_iter()
            .find(|marker| trimmed.starts_with(marker));
        if fence.is_some() || line.starts_with("    ") {
            continue;
        }
        for part in line.split('`').step_by(2) {
            prose.push_str(part);
            prose.push(' ');
        }
        prose.push('\n');
    }
    let mut out = Vec::new();
    if let Some(regex) = md_image_re() {
        for cap in regex.captures_iter(&prose).take(12) {
            let path = &cap[1];
            if (!path.contains("://") || path.starts_with("file:///")) && !path.starts_with("data:")
            {
                out.push(MediaCandidate {
                    path: path.to_owned(),
                    deliver: true,
                });
            }
        }
    }
    if let (Some(links), Some(regex)) = (md_file_link_re(), path_media_re()) {
        let stripped = links.replace_all(&prose, " ");
        for cap in regex.captures_iter(&stripped) {
            let path = cap[1].trim_end_matches(['.', ',', ';', ':', '!', '?', '）', '】']);
            if path.starts_with("//")
                || !is_attachable_media_ext(&attachments::extension(Path::new(path)))
            {
                continue;
            }
            out.push(MediaCandidate {
                path: path.to_owned(),
                deliver: false,
            });
            if out.len() >= 12 {
                break;
            }
        }
    }
    out
}

/// 按文件名与魔数识别图片 MIME。
pub fn detect_image_mime(filename: &str, raw: &[u8]) -> String {
    let extension = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{}", value.to_lowercase()))
        .unwrap_or_default();
    match extension.as_str() {
        ".png" => return "image/png".to_owned(),
        ".jpg" | ".jpeg" => return "image/jpeg".to_owned(),
        ".webp" => return "image/webp".to_owned(),
        ".gif" => return "image/gif".to_owned(),
        _ => {}
    }
    if raw.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']) {
        return "image/png".to_owned();
    }
    if raw.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".to_owned();
    }
    if raw.len() >= 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        return "image/webp".to_owned();
    }
    "application/octet-stream".to_owned()
}

/// 按扩展名给出 MIME。
pub fn mime_type_for_ext(extension: &str) -> String {
    match extension {
        ".html" | ".htm" => "text/html",
        ".xhtml" => "application/xhtml+xml",
        ".svg" => "image/svg+xml",
        ".md" | ".markdown" => "text/markdown",
        ".bmp" => "image/bmp",
        ".heic" => "image/heic",
        ".heif" => "image/heif",
        ".avif" => "image/avif",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        ".gif" => "image/gif",
        ".mp4" => "video/mp4",
        ".mov" => "video/quicktime",
        ".webm" => "video/webm",
        ".mkv" => "video/x-matroska",
        ".mp3" => "audio/mpeg",
        ".m4a" => "audio/mp4",
        ".wav" => "audio/wav",
        ".ogg" => "audio/ogg",
        ".opus" => "audio/opus",
        ".aac" => "audio/aac",
        ".flac" => "audio/flac",
        ".pdf" => "application/pdf",
        ".apk" => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
    .to_owned()
}

/// 由 MIME/类型推断媒体类型（与基线 `kindFromMedia` 一致）。
pub fn kind_from_media(kind: MediaKind, mime_type: &str, filename: &str) -> MediaKind {
    if kind != MediaKind::Unspecified {
        return kind;
    }
    let mime = mime_type.to_lowercase();
    if mime.starts_with("image/") {
        return MediaKind::Image;
    }
    if mime.starts_with("video/") {
        return MediaKind::Video;
    }
    if mime.starts_with("audio/") {
        return MediaKind::Audio;
    }
    let extension = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{}", value.to_lowercase()))
        .unwrap_or_default();
    match mime_type_for_ext(&extension)
        .split('/')
        .next()
        .unwrap_or("")
    {
        "image" => MediaKind::Image,
        "video" => MediaKind::Video,
        "audio" => MediaKind::Audio,
        _ => MediaKind::Unspecified,
    }
}

/// 缩略图上限适配（保持长宽比）。
pub fn fit_bounds(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    if width <= max_dim && height <= max_dim {
        return (width, height);
    }
    if width >= height {
        let new_height = (height * max_dim / width).max(1);
        return (max_dim, new_height);
    }
    let new_width = (width * max_dim / height).max(1);
    (new_width, max_dim)
}

/// 共享只读句柄（便于在多线程场景传递）。
pub type SharedMediaStore = Arc<MediaStore>;

// ---------------------------------------------------------------------------
// 缩略图与尺寸探测
// ---------------------------------------------------------------------------

/// 图片尺寸。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageDimensions {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
}

/// 读取图片尺寸；不可解码返回 `None`。
pub fn probe_image_dimensions(raw: &[u8]) -> Option<ImageDimensions> {
    let reader = image::ImageReader::new(std::io::Cursor::new(raw))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(ImageDimensions { width, height })
}

/// 生成内联缩略图（对照基线 `makeThumbnail`）。
///
/// 规则：尺寸探测失败或像素数超过 3600 万（解压炸弹）时放弃；已足够小（≤24 KiB
/// 且 ≤320px）原样返回；否则最近邻缩放到 320 以内，PNG 优先按 PNG 编码，
/// 失败或超限再按 JPEG q78；仍超限则返回 `None`。
pub fn make_thumbnail(raw: &[u8], mime_type: &str) -> Option<Vec<u8>> {
    if let Some(dimensions) = probe_image_dimensions(raw)
        && u64::from(dimensions.width) * u64::from(dimensions.height) > MAX_THUMBNAIL_DECODE_PIXELS
    {
        return None;
    }
    let decoded = match image::load_from_memory(raw) {
        Ok(decoded) => decoded,
        // 标准库解不出的格式（如某些 WebP）在已经足够小时原样返回。
        Err(_) => {
            return if raw.len() <= MAX_THUMBNAIL_BYTES {
                Some(raw.to_vec())
            } else {
                None
            };
        }
    };
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return None;
    }
    if raw.len() <= MAX_THUMBNAIL_BYTES && width <= THUMBNAIL_MAX_DIM && height <= THUMBNAIL_MAX_DIM
    {
        return Some(raw.to_vec());
    }

    let (target_width, target_height) = fit_bounds(width, height, THUMBNAIL_MAX_DIM);
    let scaled = decoded.resize_exact(
        target_width,
        target_height,
        image::imageops::FilterType::Nearest,
    );

    if mime_type == "image/png"
        && let Some(png) = encode_png(&scaled)
        && png.len() <= MAX_THUMBNAIL_BYTES
    {
        return Some(png);
    }
    if let Some(jpeg) = encode_jpeg(&scaled, 78)
        && jpeg.len() <= MAX_THUMBNAIL_BYTES
    {
        return Some(jpeg);
    }
    None
}

fn encode_png(image: &image::DynamicImage) -> Option<Vec<u8>> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut buffer, image::ImageFormat::Png)
        .ok()
        .map(|()| buffer.into_inner())
}

fn encode_jpeg(image: &image::DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut buffer = Vec::new();
    let rgb = image.to_rgb8();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, quality);
    encoder
        .encode_image(&image::DynamicImage::ImageRgb8(rgb))
        .ok()?;
    Some(buffer)
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn media_cache_moves_payload_and_bounds_reads() -> Result<(), String> {
        let store = MediaStore::default();
        let data = vec![42; 1024 * 1024];
        let ptr = data.as_ptr();
        store.put_item(
            "memory",
            MediaEntry {
                data,
                ..Default::default()
            },
        );
        assert_eq!(
            lock(&store.items)["memory"].data.as_ptr(),
            ptr,
            "入库应复用所有权"
        );
        let chunk = store.get_chunk("memory", 42, 8)?.ok_or("missing chunk")?;
        assert_eq!(chunk.data, [42; 8]);
        assert_eq!(chunk.next_offset, 50);
        store.put_item(
            "short",
            MediaEntry {
                data: vec![1],
                size_bytes: 2,
                ..Default::default()
            },
        );
        assert!(store.get_chunk("short", 0, 2).is_err());
        Ok(())
    }
}
