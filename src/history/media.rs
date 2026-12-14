//! 内联图片附件转媒体部件（对照基线 `buildDataMediaPart`）。
//!
//! transcript 里的图片一般是 base64 data URI。这里只接受 `image/*` 的 base64
//! 数据、限制解码后大小，并用解码内容的 SHA-256 前 12 字节做媒体 id。

use sha2::{Digest, Sha256};

use crate::frames::{MediaKind, MediaPart, Part};

/// 允许内联解码的最大字节数（与基线一致，6 MiB）。
pub const MAX_INLINE_DECODED_BYTES: usize = 6 * 1024 * 1024;

/// 把 `data:image/...;base64,...` 或裸 base64 转成媒体部件；不合法返回 `None`。
///
/// `mime_hint` 为空时从 data URI 头解析；`filename` 为空时按 mime 生成。
pub fn build_data_media_part(raw_or_uri: &str, mime_hint: &str, filename: &str) -> Option<Part> {
    if raw_or_uri.is_empty() {
        return None;
    }
    let mut mime = mime_hint.to_owned();
    let mut payload = raw_or_uri;
    if let Some(rest) = raw_or_uri.strip_prefix("data:") {
        let comma = rest.find(',')?;
        if comma <= 5 {
            return None;
        }
        let header = &rest[..comma];
        if !header.contains(";base64") {
            return None;
        }
        if let Some(semi) = header.find(';')
            && semi > 0
        {
            mime = header[..semi].to_owned();
        }
        payload = &rest[comma + 1..];
    }
    if !mime.starts_with("image/") {
        return None;
    }
    let decoded = decode_base64(payload.trim())?;
    if decoded.is_empty() || decoded.len() > MAX_INLINE_DECODED_BYTES {
        return None;
    }
    let digest = Sha256::digest(&decoded);
    let media_id: String = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let filename = if filename.is_empty() {
        let mut ext = mime.trim_start_matches("image/").to_owned();
        if ext == "jpeg" {
            ext = "jpg".to_owned();
        }
        format!("image.{ext}")
    } else {
        filename.to_owned()
    };
    Some(Part::Media(MediaPart {
        media_id,
        kind: MediaKind::Image,
        mime_type: mime,
        filename,
        size_bytes: decoded.len() as u64,
        sha256_plain: digest.to_vec(),
        thumbnail: decoded,
        ..Default::default()
    }))
}

/// 标准 base64（含填充）解码；出现非法字符或长度非法时返回 `None`。
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut values = [0u8; 4];
        let mut padding = 0usize;
        for (index, byte) in chunk.iter().enumerate() {
            values[index] = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => {
                    padding += 1;
                    0
                }
                _ => return None,
            };
            if padding > 0 && *byte != b'=' {
                return None;
            }
        }
        if padding > 2 {
            return None;
        }
        let triple = (u32::from(values[0]) << 18)
            | (u32::from(values[1]) << 12)
            | (u32::from(values[2]) << 6)
            | u32::from(values[3]);
        out.push((triple >> 16) as u8);
        if padding < 2 {
            out.push((triple >> 8) as u8);
        }
        if padding < 1 {
            out.push(triple as u8);
        }
    }
    Some(out)
}
