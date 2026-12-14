//! L2 分块与重组（对照基线 `chunk.go`）。
//!
//! 头布局：6 字节 msg_id（大端） | 1 字节 flags | 2 字节 chunk_len（大端）。

use std::collections::BTreeMap;
use std::sync::Mutex;

/// 分块头长度。
pub const CHUNK_HEADER_LEN: usize = 9;
/// 单个 Noise 传输消息的明文载荷上限。
pub const MAX_CHUNK_PAYLOAD: usize = 60_000;
/// 单帧重组上限（8 MiB）。
pub const MAX_FRAME_SIZE: usize = 8 * 1024 * 1024;
/// 最后一块标记。
pub const FLAG_LAST: u8 = 0x01;
/// 同时保留的半成品消息上限。
pub const MAX_PENDING_MESSAGES: usize = 64;

/// 分块错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChunkError {
    /// 帧超过 8 MiB。
    FrameTooLarge,
    /// 分块头或长度非法。
    Malformed,
}

impl std::fmt::Display for ChunkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FrameTooLarge => f.write_str("frame exceeds 8 MiB limit"),
            Self::Malformed => f.write_str("malformed l2 chunk"),
        }
    }
}

impl std::error::Error for ChunkError {}

/// 把一帧拆成一个或多个 L2 分块（每块 ≤ 头 + 60 KiB）。
///
/// # Errors
/// 帧超过 8 MiB 时返回 `FrameTooLarge`。
pub fn chunk(msg_id: u64, data: &[u8]) -> Result<Vec<Vec<u8>>, ChunkError> {
    if data.len() > MAX_FRAME_SIZE {
        return Err(ChunkError::FrameTooLarge);
    }
    if data.is_empty() {
        let mut packet = vec![0u8; CHUNK_HEADER_LEN];
        encode_header(&mut packet, msg_id, FLAG_LAST, 0);
        return Ok(vec![packet]);
    }
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let mut end = offset + MAX_CHUNK_PAYLOAD;
        let last = end >= data.len();
        if last {
            end = data.len();
        }
        let segment = &data[offset..end];
        let mut packet = vec![0u8; CHUNK_HEADER_LEN + segment.len()];
        encode_header(
            &mut packet,
            msg_id,
            if last { FLAG_LAST } else { 0 },
            segment.len(),
        );
        packet[CHUNK_HEADER_LEN..].copy_from_slice(segment);
        out.push(packet);
        offset = end;
    }
    Ok(out)
}

fn encode_header(dst: &mut [u8], msg_id: u64, flags: u8, chunk_len: usize) {
    dst[0] = (msg_id >> 40) as u8;
    dst[1] = (msg_id >> 32) as u8;
    dst[2] = (msg_id >> 24) as u8;
    dst[3] = (msg_id >> 16) as u8;
    dst[4] = (msg_id >> 8) as u8;
    dst[5] = msg_id as u8;
    dst[6] = flags;
    let length = u16::try_from(chunk_len).unwrap_or(u16::MAX);
    dst[7] = (length >> 8) as u8;
    dst[8] = length as u8;
}

/// 解析分块头，返回 (msg_id, flags, chunk_len)。
///
/// # Errors
/// 长度不足或长度字段与实际不符时返回 `Malformed`。
pub fn decode_header(src: &[u8]) -> Result<(u64, u8, usize), ChunkError> {
    if src.len() < CHUNK_HEADER_LEN {
        return Err(ChunkError::Malformed);
    }
    let msg_id = (u64::from(src[0]) << 40)
        | (u64::from(src[1]) << 32)
        | (u64::from(src[2]) << 24)
        | (u64::from(src[3]) << 16)
        | (u64::from(src[4]) << 8)
        | u64::from(src[5]);
    let flags = src[6];
    let chunk_len = usize::from(u16::from_be_bytes([src[7], src[8]]));
    if chunk_len > MAX_CHUNK_PAYLOAD || CHUNK_HEADER_LEN + chunk_len != src.len() {
        return Err(ChunkError::Malformed);
    }
    Ok((msg_id, flags, chunk_len))
}

/// 把 L2 分块重组回 L3 帧。
#[derive(Debug, Default)]
pub struct Reassembler {
    pending: Mutex<BTreeMap<u64, Vec<u8>>>,
}

impl Reassembler {
    /// 新建空重组器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 消费一个已解密分块；最后一块到达时返回完整帧。
    ///
    /// # Errors
    /// 分块头非法或累计超过 8 MiB 时返回错误（并丢弃该消息状态）。
    pub fn feed(&self, chunk: &[u8]) -> Result<Option<Vec<u8>>, ChunkError> {
        let (msg_id, flags, _) = decode_header(chunk)?;
        let payload = &chunk[CHUNK_HEADER_LEN..];
        let mut pending = lock(&self.pending);
        if !pending.contains_key(&msg_id) {
            if pending.len() >= MAX_PENDING_MESSAGES
                && let Some(oldest) = pending.keys().next().copied()
            {
                pending.remove(&oldest);
            }
            pending.insert(msg_id, Vec::new());
        }
        let buffer = pending.get_mut(&msg_id).ok_or(ChunkError::Malformed)?;
        if buffer.len() + payload.len() > MAX_FRAME_SIZE {
            pending.remove(&msg_id);
            return Err(ChunkError::FrameTooLarge);
        }
        buffer.extend_from_slice(payload);
        if flags & FLAG_LAST != 0 {
            let full = pending.remove(&msg_id).unwrap_or_default();
            return Ok(Some(full));
        }
        Ok(None)
    }

    /// 当前半成品消息数（测试/诊断用）。
    pub fn pending(&self) -> usize {
        lock(&self.pending).len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
