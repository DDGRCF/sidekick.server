//! 在出站消息副本上登记本地附件。原始历史、消息序号、草稿和通知保持不变。
use super::{
    MAX_INLINE_MEDIA_BYTES, MAX_STREAM_MEDIA_BYTES, MediaEntry, MediaStore, entry_sha_id,
    extract_image_candidates, is_attachable_media_ext, kind_from_media, mime_type_for_ext,
};
use crate::frames::{MediaKind, MediaPart, Message, Part, Role};
use sha2::{Digest, Sha256};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

// 缓存键表示文件版本，不能把它当作内容哈希下发。
pub(super) fn file_id(path: &str, metadata: &Metadata) -> String {
    let mut key = Sha256::new();
    key.update(path.as_bytes());
    for value in [
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ] {
        key.update(value.to_le_bytes());
    }
    format!("file-{}", entry_sha_id(&key.finalize()))
}

fn local_path(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches(['"', '\'']);
    if raw.starts_with("//") || raw.starts_with("data:") {
        return None;
    }
    let path = raw.strip_prefix("file://").unwrap_or(raw);
    if path.contains("://") || (raw.starts_with("file://") && !path.starts_with('/')) {
        return None;
    }
    let path = path.split(['#', '?']).next()?;
    let mut bytes = path.bytes();
    let mut result = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            result.push((high * 16 + low) as u8);
        } else {
            result.push(byte);
        }
    }
    let decoded = String::from_utf8(result).ok()?;
    (!decoded.is_empty() && !decoded.chars().any(char::is_control)).then_some(decoded)
}

// 手机上传协议只在正文最后一个独立段落追加 @ 引用。旧客户端使用 12 位摘要。
fn upload_candidates(text: &str) -> Vec<super::MediaCandidate> {
    let text = text.trim_end();
    let block = text.rsplit_once("\n\n").map_or(text, |(_, tail)| tail);
    let mut files = Vec::new();
    for line in block.lines() {
        let Some(file) = line.strip_prefix("@.sidekick/attachments/") else {
            return Vec::new();
        };
        let Some((hash, name)) = file.split_once('_') else {
            return Vec::new();
        };
        if !matches!(hash.len(), 12 | 24)
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || name.is_empty()
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            return Vec::new();
        }
        if files.len() < 12 {
            files.push(super::MediaCandidate {
                path: line[1..].into(),
                deliver: true,
            });
        }
    }
    files
}

fn uploaded_file(cwd: &str, relative: &str) -> Option<(PathBuf, Metadata)> {
    if !Path::new(cwd).is_absolute() {
        return None;
    }
    let path = std::fs::canonicalize(cwd).ok()?.join(relative);
    if path.canonicalize().ok()? != path {
        return None;
    }
    let meta = crate::bridge::workspace_browse::open_regular(&path)
        .ok()?
        .metadata()
        .ok()?;
    (1..=MAX_STREAM_MEDIA_BYTES)
        .contains(&meta.len())
        .then_some((path, meta))
}

impl MediaStore {
    /// 解析已配对设备可读的附件。相对路径只按原会话目录解析，避免跨项目同名误投。
    pub fn resolve_workspace_media(
        &self,
        cwd: &str,
        raw: &str,
        deliver: bool,
    ) -> Option<(PathBuf, Metadata)> {
        let expanded = crate::config::expand_home(&local_path(raw)?, self.home()).ok()?;
        if !Path::new(&expanded).is_absolute() && !Path::new(cwd).is_absolute() {
            return None;
        }
        let path = std::fs::canonicalize(Path::new(cwd).join(expanded)).ok()?;
        let ext = extension(&path);
        if !deliver && !is_attachable_media_ext(&ext) {
            return None;
        }
        let file = crate::bridge::workspace_browse::open_regular(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !(1..=MAX_STREAM_MEDIA_BYTES).contains(&meta.len()) {
            return None;
        }
        Some((path, meta))
    }

    /// 扫描助手正文及用户消息末尾的上传引用。每条消息最多检查 12 个候选，生成 6 张卡。
    pub fn attach_files(&self, cwd: &str, message: &mut Message) {
        let uploaded = message.role == Role::User;
        if !uploaded && message.role != Role::Assistant {
            return;
        }
        let mut slots = 6usize.saturating_sub(
            message
                .parts
                .iter()
                .filter(|part| matches!(part, Part::Media(_)))
                .count(),
        );
        if slots == 0 {
            return;
        }
        let mut cards = Vec::new();
        let candidates = message
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(text) if text.text.len() <= 128 * 1024 => Some(text.text.as_str()),
                _ => None,
            })
            .flat_map(if uploaded {
                upload_candidates
            } else {
                extract_image_candidates
            })
            .take(12);
        for candidate in candidates {
            let resolved = if uploaded {
                uploaded_file(cwd, &candidate.path)
            } else {
                self.resolve_workspace_media(cwd, &candidate.path, candidate.deliver)
            };
            let Some((path, meta)) = resolved else {
                continue;
            };
            let Some(filename) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let filename = if uploaded {
                filename.split_once('_').map_or(filename, |(_, name)| name)
            } else {
                filename
            };
            let mime = mime_type_for_ext(&extension(&path));
            let kind = kind_from_media(MediaKind::Unspecified, &mime, filename);
            // Android 会自动请求原图。大图保留点击入口，避免后台拉取整个文件。
            if kind == MediaKind::Image && meta.len() > MAX_INLINE_MEDIA_BYTES {
                continue;
            }
            let Some(full) = path.to_str() else {
                continue;
            };
            let id = file_id(full, &meta);
            if message
                .parts
                .iter()
                .chain(&cards)
                .any(|p| matches!(p, Part::Media(m) if m.path == full || m.media_id == id))
            {
                continue;
            }
            self.put_item(
                &id,
                MediaEntry {
                    kind,
                    file_path: full.into(),
                    size_bytes: meta.len(),
                    mime_type: mime.clone(),
                    filename: filename.into(),
                    ..Default::default()
                },
            );
            cards.push(Part::Media(MediaPart {
                media_id: id,
                kind,
                mime_type: mime,
                filename: filename.into(),
                size_bytes: meta.len(),
                path: full.into(),
                ..Default::default()
            }));
            slots -= 1;
            if slots == 0 {
                break;
            }
        }
        message.parts.extend(cards);
    }
}

pub(super) fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default()
}
