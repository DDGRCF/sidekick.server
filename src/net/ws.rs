//! RFC 6455 WebSocket 帧编解码、握手与阻塞流封装。

use std::io::{self, Read, Write};
use std::net::TcpStream;

use base64::Engine;
use sha1::{Digest, Sha1};

/// WebSocket 固定 GUID（RFC 6455）。
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// 帧操作码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opcode {
    /// 续帧。
    Continuation,
    /// 文本帧。
    Text,
    /// 二进制帧。
    Binary,
    /// 关闭。
    Close,
    /// 心跳。
    Ping,
    /// 心跳应答。
    Pong,
}

impl Opcode {
    /// 由 4 位操作码解析。
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    /// 转为 4 位操作码。
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }
}

/// 单帧数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsFrame {
    /// 是否结束帧。
    pub fin: bool,
    /// 操作码。
    pub opcode: Opcode,
    /// 载荷。
    pub payload: Vec<u8>,
}

/// 握手应答里的 `Sec-WebSocket-Accept` 值。
pub fn accept_key(client_key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(client_key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let digest = hasher.finalize();
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// 编码一帧；`mask` 为真时按 `mask_key` 掩码（客户端→服务端必须掩码）。
pub fn encode_frame(frame: &WsFrame, mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.payload.len() + 14);
    let first = (if frame.fin { 0x80 } else { 0 }) | frame.opcode.as_u8();
    out.push(first);
    let mask_bit = if mask.is_some() { 0x80 } else { 0 };
    let length = frame.payload.len();
    if length <= 125 {
        out.push(mask_bit | u8::try_from(length).unwrap_or(125));
    } else if length <= 65_535 {
        out.push(mask_bit | 126);
        out.extend_from_slice(&u16::try_from(length).unwrap_or(0).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(length as u64).to_be_bytes());
    }
    match mask {
        Some(key) => {
            out.extend_from_slice(&key);
            out.extend(
                frame
                    .payload
                    .iter()
                    .enumerate()
                    .map(|(index, byte)| byte ^ key[index % 4]),
            );
        }
        None => out.extend_from_slice(&frame.payload),
    }
    out
}

/// 尝试从缓冲区解出一帧，返回帧与消耗字节数。
///
/// `expect_mask` 为真时要求对端帧带掩码（服务端视角）。
pub fn decode_frame(buffer: &[u8], expect_mask: bool) -> Option<(WsFrame, usize)> {
    if buffer.len() < 2 {
        return None;
    }
    let first = buffer[0];
    let second = buffer[1];
    let fin = first & 0x80 != 0;
    let opcode = Opcode::from_u8(first & 0x0F)?;
    let masked = second & 0x80 != 0;
    if masked != expect_mask {
        return None;
    }
    let length_code = second & 0x7F;
    let mut offset = 2usize;
    let length = match length_code {
        0..=125 => usize::from(length_code),
        126 => {
            if buffer.len() < offset + 2 {
                return None;
            }
            let value = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]);
            offset += 2;
            usize::from(value)
        }
        _ => {
            if buffer.len() < offset + 8 {
                return None;
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&buffer[offset..offset + 8]);
            offset += 8;
            usize::try_from(u64::from_be_bytes(bytes)).ok()?
        }
    };
    let mask_key = if masked {
        if buffer.len() < offset + 4 {
            return None;
        }
        let mut key = [0u8; 4];
        key.copy_from_slice(&buffer[offset..offset + 4]);
        offset += 4;
        Some(key)
    } else {
        None
    };
    if buffer.len() < offset.checked_add(length)? {
        return None;
    }
    let mut payload = buffer[offset..offset + length].to_vec();
    if let Some(key) = mask_key {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= key[index % 4];
        }
    }
    Some((
        WsFrame {
            fin,
            opcode,
            payload,
        },
        offset + length,
    ))
}

const MESSAGE_LIMIT: usize = 128 * 1024;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid websocket frame")
}

/// 阻塞式 WebSocket。分片状态归连接所有，读取超时后继续原消息。
pub struct WsStream {
    stream: TcpStream,
    pending: Vec<u8>,
    client: bool,
    partial: Option<(Opcode, Vec<u8>)>,
}

impl WsStream {
    /// 在已完成 HTTP 升级的 TCP 连接上构造。
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            client: false,
            partial: None,
        }
    }

    pub(crate) fn client(stream: TcpStream, pending: Vec<u8>) -> Self {
        Self {
            stream,
            pending,
            client: true,
            partial: None,
        }
    }

    /// 读取完整消息。客户端使用随机掩码回复心跳。
    ///
    /// # Errors
    /// 帧顺序、大小、UTF-8 非法或连接中断时返回错误。
    pub fn read_message(&mut self) -> io::Result<(Opcode, Vec<u8>)> {
        self.read_with_pong(|ws, bytes| ws.write_message(Opcode::Pong, bytes))
    }

    pub(crate) fn read_with_pong(
        &mut self,
        mut pong: impl FnMut(&mut Self, &[u8]) -> io::Result<()>,
    ) -> io::Result<(Opcode, Vec<u8>)> {
        loop {
            let frame = self.read_frame()?;
            match frame.opcode {
                Opcode::Ping => {
                    pong(self, &frame.payload)?;
                    continue;
                }
                Opcode::Pong => continue,
                Opcode::Close => return Ok((Opcode::Close, frame.payload)),
                Opcode::Continuation => {
                    let (_, data) = self.partial.as_mut().ok_or_else(invalid)?;
                    if data.len() + frame.payload.len() > MESSAGE_LIMIT {
                        return Err(invalid());
                    }
                    data.extend(frame.payload);
                }
                opcode => {
                    if self.partial.is_some() {
                        return Err(invalid());
                    }
                    self.partial = Some((opcode, frame.payload));
                }
            }
            if frame.fin {
                let (opcode, data) = self.partial.take().ok_or_else(invalid)?;
                if opcode == Opcode::Text && std::str::from_utf8(&data).is_err() {
                    return Err(invalid());
                }
                return Ok((opcode, data));
            }
        }
    }

    /// 读取单帧（跳过 ping/pong 之外的合并逻辑）。
    ///
    /// # Errors
    /// 连接关闭或帧不合法时返回 `io::Error`。
    pub fn read_frame(&mut self) -> io::Result<WsFrame> {
        loop {
            if let [first, second, ..] = self.pending.as_slice() {
                let control = first & 8 != 0;
                if first & 0x70 != 0
                    || Opcode::from_u8(first & 15).is_none()
                    || (second & 128 != 0) == self.client
                    || control && (first & 128 == 0 || second & 127 > 125)
                {
                    return Err(invalid());
                }
                if second & 127 == 127 && self.pending.len() >= 10 {
                    let size =
                        u64::from_be_bytes(self.pending[2..10].try_into().map_err(|_| invalid())?);
                    if !(65536..=MESSAGE_LIMIT as u64).contains(&size) {
                        return Err(invalid());
                    }
                }
                if second & 127 == 126
                    && self.pending.len() >= 4
                    && u16::from_be_bytes([self.pending[2], self.pending[3]]) < 126
                {
                    return Err(invalid());
                }
            }
            if let Some((frame, consumed)) = decode_frame(&self.pending, !self.client) {
                self.pending.drain(..consumed);
                return Ok(frame);
            }
            let mut chunk = [0u8; 4096];
            let read = self.stream.read(&mut chunk)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "websocket closed",
                ));
            }
            self.pending.extend_from_slice(&chunk[..read]);
        }
    }

    /// 发送一条完整消息（单帧）。
    ///
    /// # Errors
    /// 写入失败时返回 `io::Error`。
    pub fn write_message(&mut self, opcode: Opcode, payload: &[u8]) -> io::Result<()> {
        let mask = if self.client {
            let mut key = [0; 4];
            getrandom::fill(&mut key).map_err(|_| io::Error::other("mask generation failed"))?;
            Some(key)
        } else {
            None
        };
        let encoded = encode_frame(
            &WsFrame {
                fin: true,
                opcode,
                payload: payload.to_vec(),
            },
            mask,
        );
        self.stream.write_all(&encoded)?;
        self.stream.flush()
    }

    /// 发送关闭帧（状态码 + 原因）。
    ///
    /// # Errors
    /// 写入失败时返回 `io::Error`。
    pub fn close(&mut self, code: u16, reason: &str) -> io::Result<()> {
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(reason.as_bytes());
        self.write_message(Opcode::Close, &payload)
    }

    /// 底层连接的可变引用（用于设置超时）。
    pub fn stream_mut(&mut self) -> &mut TcpStream {
        &mut self.stream
    }
}
