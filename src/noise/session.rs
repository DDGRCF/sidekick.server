//! Noise 会话（对照基线 `noise.go`）。
//!
//! 首次配对走 `XXpsk3`（带 32 字节预共享密钥），重连走 `KK`（对端静态公钥已
//! 固定）。握手完成后把传输包按 9 字节头分块、加密，并在接收侧重组。

use std::sync::Mutex;

use snow::{Builder, HandshakeState, TransportState};

use crate::noise::chunk::{Reassembler, chunk as split_frame};

/// XXpsk3 握手包类型。
pub const PACKET_XXPSK3: u8 = 0x01;
/// KK 握手包类型。
pub const PACKET_KK: u8 = 0x02;
/// 加密传输包类型。
pub const PACKET_TRANSPORT: u8 = 0x03;
/// 预共享密钥长度。
pub const PSK_LEN: usize = 32;

/// Noise 错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoiseError {
    /// 握手尚未完成就尝试加密。
    HandshakeIncomplete,
    /// 信封首字节不是期望的包类型。
    UnexpectedPacketType(String),
    /// 预共享密钥/公钥长度不对。
    InvalidLength(String),
    /// 握手已完成却又调用握手接口。
    HandshakeFinished,
    /// 底层 Noise 错误。
    Noise(String),
}

impl std::fmt::Display for NoiseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HandshakeIncomplete => f.write_str("noise handshake incomplete"),
            Self::UnexpectedPacketType(detail) => {
                write!(f, "unexpected noise packet type: {detail}")
            }
            Self::InvalidLength(detail) => f.write_str(detail),
            Self::HandshakeFinished => f.write_str("handshake already finished"),
            Self::Noise(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for NoiseError {}

/// 会话模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// `Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s`。
    XxPsk3,
    /// `Noise_KK_25519_ChaChaPoly_BLAKE2s`。
    Kk,
}

impl Pattern {
    fn params(self) -> &'static str {
        match self {
            Self::XxPsk3 => "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s",
            Self::Kk => "Noise_KK_25519_ChaChaPoly_BLAKE2s",
        }
    }

    /// 信封首字节。
    pub fn packet_type(self) -> u8 {
        match self {
            Self::XxPsk3 => PACKET_XXPSK3,
            Self::Kk => PACKET_KK,
        }
    }
}

/// 生成 32 字节预共享密钥。
///
/// # Errors
/// 随机源失败时返回错误。
pub fn generate_psk() -> Result<[u8; PSK_LEN], NoiseError> {
    let mut psk = [0u8; PSK_LEN];
    getrandom::fill(&mut psk).map_err(|error| NoiseError::Noise(error.to_string()))?;
    Ok(psk)
}

/// 就地清零敏感字节。
pub fn zero_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
}

/// 一次握手 + 之后的加密传输通道。
pub struct Session {
    pattern: Pattern,
    initiator: bool,
    state: Mutex<Inner>,
    reasm: Reassembler,
}

#[derive(Debug, Default)]
struct Inner {
    handshake: Option<HandshakeState>,
    transport: Option<TransportState>,
    remote_static: Vec<u8>,
    next_msg_id: u64,
    psk: Vec<u8>,
}

impl Session {
    fn build(
        pattern: Pattern,
        initiator: bool,
        static_private: &[u8; 32],
        peer: Option<&[u8]>,
        psk: Option<&[u8]>,
    ) -> Result<Self, NoiseError> {
        let params = pattern
            .params()
            .parse()
            .map_err(|error| NoiseError::Noise(format!("noise params: {error}")))?;
        let mut builder = Builder::new(params).local_private_key(static_private);
        if let Some(peer) = peer {
            builder = builder.remote_public_key(peer);
        }
        if let Some(psk) = psk {
            builder = builder.psk(3, psk);
        }
        let handshake = if initiator {
            builder
                .build_initiator()
                .map_err(|error| NoiseError::Noise(format!("noise initiator setup: {error}")))?
        } else {
            builder
                .build_responder()
                .map_err(|error| NoiseError::Noise(format!("noise responder setup: {error}")))?
        };
        Ok(Self {
            pattern,
            initiator,
            state: Mutex::new(Inner {
                handshake: Some(handshake),
                remote_static: peer.map(<[u8]>::to_vec).unwrap_or_default(),
                psk: psk.map(<[u8]>::to_vec).unwrap_or_default(),
                ..Default::default()
            }),
            reasm: Reassembler::new(),
        })
    }

    /// 初始化 XXpsk3 会话（首次配对）。
    ///
    /// # Errors
    /// 预共享密钥长度不为 32、或 Noise 初始化失败时返回错误。
    pub fn new_xxpsk3(
        initiator: bool,
        static_private: &[u8; 32],
        psk: &[u8],
    ) -> Result<Self, NoiseError> {
        if psk.len() != PSK_LEN {
            return Err(NoiseError::InvalidLength("psk must be 32 bytes".to_owned()));
        }
        Self::build(Pattern::XxPsk3, initiator, static_private, None, Some(psk))
    }

    /// 初始化 KK 会话（重连，对端公钥已固定）。
    ///
    /// # Errors
    /// 对端公钥长度不为 32、或 Noise 初始化失败时返回错误。
    pub fn new_kk(
        initiator: bool,
        static_private: &[u8; 32],
        peer_static: &[u8],
    ) -> Result<Self, NoiseError> {
        if peer_static.len() != 32 {
            return Err(NoiseError::InvalidLength(
                "peer static key must be 32 bytes".to_owned(),
            ));
        }
        Self::build(
            Pattern::Kk,
            initiator,
            static_private,
            Some(peer_static),
            None,
        )
    }

    /// 本地是否为发起方。
    pub fn is_initiator(&self) -> bool {
        self.initiator
    }

    /// 信封首字节（XXpsk3 或 KK）。
    pub fn packet_type(&self) -> u8 {
        self.pattern.packet_type()
    }

    /// 握手是否完成。
    pub fn is_ready(&self) -> bool {
        lock(&self.state).transport.is_some()
    }

    /// 对端静态公钥（副本）。
    pub fn remote_static(&self) -> Vec<u8> {
        lock(&self.state).remote_static.clone()
    }

    /// 对端静态公钥的 base64。
    pub fn remote_static_base64(&self) -> String {
        use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
        BASE64.encode(self.remote_static())
    }

    /// 产生下一个握手包（首字节为包类型）。
    ///
    /// # Errors
    /// 握手已完成或底层失败时返回错误。
    pub fn write_handshake(&self, payload: &[u8]) -> Result<(Vec<u8>, bool), NoiseError> {
        let mut inner = lock(&self.state);
        let mut handshake = inner
            .handshake
            .take()
            .ok_or(NoiseError::HandshakeFinished)?;
        let mut message = vec![0u8; 65535];
        let written = handshake
            .write_message(payload, &mut message)
            .map_err(|error| NoiseError::Noise(error.to_string()));
        let result = match written {
            Ok(len) => {
                message.truncate(len);
                if handshake.is_handshake_finished() {
                    complete(&mut inner, handshake)?;
                    Ok((true, message))
                } else {
                    inner.handshake = Some(handshake);
                    Ok((false, message))
                }
            }
            Err(error) => {
                // 失败时保留状态，允许重试。
                inner.handshake = Some(handshake);
                Err(error)
            }
        };
        let (done, message) = result?;
        let mut packet = vec![self.pattern.packet_type()];
        packet.extend_from_slice(&message);
        Ok((packet, done))
    }

    /// 处理一个握手包，返回内嵌载荷与是否完成。
    ///
    /// # Errors
    /// 包类型不符、握手已完成或底层失败时返回错误。
    pub fn read_handshake(&self, packet: &[u8]) -> Result<(Vec<u8>, bool), NoiseError> {
        let Some(first) = packet.first() else {
            return Err(NoiseError::UnexpectedPacketType("empty packet".to_owned()));
        };
        if *first != self.pattern.packet_type() {
            return Err(NoiseError::UnexpectedPacketType(format!(
                "got 0x{first:02x} want 0x{:02x}",
                self.pattern.packet_type()
            )));
        }
        let mut inner = lock(&self.state);
        let mut handshake = inner
            .handshake
            .take()
            .ok_or(NoiseError::HandshakeFinished)?;
        let mut payload = vec![0u8; 65535];
        let read = handshake
            .read_message(&packet[1..], &mut payload)
            .map_err(|error| NoiseError::Noise(error.to_string()));
        let result = match read {
            Ok(len) => {
                payload.truncate(len);
                if handshake.is_handshake_finished() {
                    complete(&mut inner, handshake)?;
                    Ok((true, payload))
                } else {
                    inner.handshake = Some(handshake);
                    Ok((false, payload))
                }
            }
            Err(error) => {
                inner.handshake = Some(handshake);
                Err(error)
            }
        };
        let (done, payload) = result?;
        Ok((payload, done))
    }

    /// 为一帧分配 msg_id 并切成明文分块（加密由调用方按优先级交错进行）。
    ///
    /// # Errors
    /// 握手未完成或帧超限时返回错误。
    pub fn chunk_frame(&self, frame: &[u8]) -> Result<Vec<Vec<u8>>, NoiseError> {
        let mut inner = lock(&self.state);
        if inner.transport.is_none() {
            return Err(NoiseError::HandshakeIncomplete);
        }
        inner.next_msg_id += 1;
        let msg_id = inner.next_msg_id;
        split_frame(msg_id, frame).map_err(|error| NoiseError::Noise(error.to_string()))
    }

    /// 加密一个明文分块（首字节为 `PACKET_TRANSPORT`）。
    ///
    /// # Errors
    /// 握手未完成或加密失败时返回错误。
    pub fn encrypt_chunk(&self, plain: &[u8]) -> Result<Vec<u8>, NoiseError> {
        let mut inner = lock(&self.state);
        let transport = inner
            .transport
            .as_mut()
            .ok_or(NoiseError::HandshakeIncomplete)?;
        let mut buffer = vec![0u8; plain.len() + 16];
        let written = transport
            .write_message(plain, &mut buffer)
            .map_err(|error| NoiseError::Noise(error.to_string()))?;
        buffer.truncate(written);
        let mut packet = vec![PACKET_TRANSPORT];
        packet.extend_from_slice(&buffer);
        Ok(packet)
    }

    /// 切片并加密整帧。
    ///
    /// # Errors
    /// 握手未完成、帧超限或加密失败时返回错误。
    pub fn encrypt_frame(&self, frame: &[u8]) -> Result<Vec<Vec<u8>>, NoiseError> {
        let chunks = self.chunk_frame(frame)?;
        let mut packets = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            packets.push(self.encrypt_chunk(&chunk)?);
        }
        Ok(packets)
    }

    /// 解密一个传输包并喂给重组器；最后一块到达时返回完整帧。
    ///
    /// # Errors
    /// 包类型不符、握手未完成、解密或重组失败时返回错误。
    pub fn decrypt_chunk(&self, packet: &[u8]) -> Result<Option<Vec<u8>>, NoiseError> {
        if packet.first() != Some(&PACKET_TRANSPORT) {
            return Err(NoiseError::UnexpectedPacketType(format!(
                "got 0x{:02x} want 0x03",
                packet.first().copied().unwrap_or(0)
            )));
        }
        let mut inner = lock(&self.state);
        let transport = inner
            .transport
            .as_mut()
            .ok_or(NoiseError::HandshakeIncomplete)?;
        let mut plain = vec![0u8; packet.len()];
        let read = transport
            .read_message(&packet[1..], &mut plain)
            .map_err(|error| NoiseError::Noise(error.to_string()))?;
        plain.truncate(read);
        self.reasm
            .feed(&plain)
            .map_err(|error| NoiseError::Noise(error.to_string()))
    }
}

/// 握手完成：切到传输模式、记录对端公钥并清掉 PSK。
fn complete(inner: &mut Inner, handshake: HandshakeState) -> Result<(), NoiseError> {
    let peer = handshake.get_remote_static().map(<[u8]>::to_vec);
    let transport = handshake
        .into_transport_mode()
        .map_err(|error| NoiseError::Noise(error.to_string()))?;
    inner.transport = Some(transport);
    if let Some(peer) = peer {
        inner.remote_static = peer;
    }
    zero_bytes(&mut inner.psk);
    inner.psk.clear();
    inner.handshake = None;
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
