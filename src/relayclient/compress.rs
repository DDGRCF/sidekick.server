//! L3 帧的线缆编码：protobuf + 透明 gzip。

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use crate::frames::{CodecError, Frame, FrameBody, ProtocolVersion};
use crate::noise::chunk::MAX_FRAME_SIZE;

/// 达到该字节数才尝试压缩。
pub const WIRE_COMPRESS_THRESHOLD: usize = 1024;

/// 线缆编码错误。
#[derive(Debug)]
pub enum WireError {
    /// 解压后超过单帧上限。
    DecompressedTooLarge,
    /// gzip 读写失败。
    Gzip(String),
    /// protobuf 编解码失败。
    Codec(CodecError),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DecompressedTooLarge => f.write_str("decompressed frame exceeds max frame size"),
            Self::Gzip(message) => write!(f, "gzip: {message}"),
            Self::Codec(error) => write!(f, "frame codec: {error}"),
        }
    }
}

impl std::error::Error for WireError {}

/// 已压缩媒体类型无需再压（压缩包/图片/音视频本身已压缩）。
pub fn should_skip_wire_compression(frame: &Frame) -> bool {
    let Some(FrameBody::Media(response)) = &frame.body else {
        return false;
    };
    let mime = response.mime_type.trim().to_ascii_lowercase();
    mime == "application/vnd.android.package-archive"
        || mime == "application/zip"
        || mime == "application/gzip"
        || mime == "application/x-7z-compressed"
        || mime.starts_with("image/")
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
}

/// 序列化帧：本地构造缺省版本补 V3，≥1 KiB 且压缩后更小时用 gzip。
///
/// # Errors
/// protobuf 编码或 gzip 失败时返回错误。
pub fn marshal_frame_wire(frame: &mut Frame) -> Result<Vec<u8>, WireError> {
    if frame.version == ProtocolVersion::Unspecified {
        frame.version = ProtocolVersion::V3;
    }
    frame.validate_v3().map_err(WireError::Codec)?;
    let raw = frame.encode();
    if raw.len() > MAX_FRAME_SIZE {
        return Err(WireError::DecompressedTooLarge);
    }
    if raw.len() < WIRE_COMPRESS_THRESHOLD || should_skip_wire_compression(frame) {
        return Ok(raw);
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&raw)
        .map_err(|error| WireError::Gzip(error.to_string()))?;
    let compressed = encoder
        .finish()
        .map_err(|error| WireError::Gzip(error.to_string()))?;
    if compressed.len() < raw.len() {
        Ok(compressed)
    } else {
        Ok(raw)
    }
}

/// 解码帧：以 gzip magic（`1f 8b`）开头则先解压（上限 8 MiB）。
///
/// # Errors
/// gzip 损坏、解压后超限或 protobuf 解码失败时返回错误。
pub fn unmarshal_frame_wire(raw: &[u8]) -> Result<Frame, WireError> {
    if raw.len() > MAX_FRAME_SIZE {
        return Err(WireError::DecompressedTooLarge);
    }
    let payload: Vec<u8>;
    let bytes: &[u8] = if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut decoder = GzDecoder::new(raw);
        let mut limited = decoder.by_ref().take((MAX_FRAME_SIZE + 1) as u64);
        let mut decompressed = Vec::new();
        limited
            .read_to_end(&mut decompressed)
            .map_err(|error| WireError::Gzip(error.to_string()))?;
        if decompressed.len() > MAX_FRAME_SIZE {
            return Err(WireError::DecompressedTooLarge);
        }
        payload = decompressed;
        &payload
    } else {
        raw
    };
    let frame = Frame::decode(bytes).map_err(WireError::Codec)?;
    frame.validate_v3().map_err(WireError::Codec)?;
    Ok(frame)
}
