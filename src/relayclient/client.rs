//! Relay 出站连接的状态机：Noise 会话管理、重连退避与控制帧解析。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::noise::peers::PeerStore;
use crate::noise::session::{
    PACKET_KK, PACKET_TRANSPORT, PACKET_XXPSK3, PSK_LEN, Session, zero_bytes,
};

/// 握手或传输处理的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    /// XXpsk3 配对成功（含固定下来的对端公钥 base64）。
    Paired(String),
    /// KK 重连成功。
    Connected,
    /// 握手被拒绝（无有效 PSK、握手解析失败等）。
    Rejected(String),
    /// 对端未固定公钥。
    Unpinned,
    /// 固定公钥与握手结果不符。
    PinMismatch(String),
    /// 无需上报事件。
    None,
}

/// 握手一步的产出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandshakeOutcome {
    /// 需要回给对端的握手包。
    pub reply: Option<Vec<u8>>,
    /// 审计事件。
    pub event: SessionEvent,
}

/// 传输密文块的处理结果。
#[derive(Debug, PartialEq, Eq)]
pub enum TransportOutcome {
    /// 解出一条完整帧（线缆编码的原始字节）。
    Frame(Vec<u8>),
    /// 分片尚未聚合完整。
    Partial,
    /// 解密失败：有序 AEAD 流已失步，需断开重连。
    Desync(String),
    /// 会话不存在或尚未就绪。
    UnknownPeer,
}

/// 每对端的 Noise 会话与待配对 PSK。
pub struct SessionManager {
    static_key: [u8; 32],
    sessions: BTreeMap<String, Arc<Session>>,
    pending_psk: Option<Vec<u8>>,
    pending_exp: Option<Instant>,
}

impl SessionManager {
    /// 用本机静态私钥新建管理器。
    pub fn new(static_key: [u8; 32]) -> Self {
        Self {
            static_key,
            sessions: BTreeMap::new(),
            pending_psk: None,
            pending_exp: None,
        }
    }

    /// 安装一次性配对 PSK（有效期 `ttl`）。
    pub fn set_enroll_psk(&mut self, psk: &[u8], ttl: Duration) {
        self.clear_enroll_psk();
        self.pending_psk = Some(psk.to_vec());
        self.pending_exp = Some(Instant::now() + ttl);
    }

    /// 清零并丢弃待配对 PSK。
    pub fn clear_enroll_psk(&mut self) {
        if let Some(psk) = &mut self.pending_psk {
            zero_bytes(psk);
        }
        self.pending_psk = None;
        self.pending_exp = None;
    }

    /// 是否存在未过期且长度正确的待配对 PSK。
    pub fn has_active_psk(&self) -> bool {
        match (&self.pending_psk, self.pending_exp) {
            (Some(psk), Some(exp)) => psk.len() == PSK_LEN && Instant::now() < exp,
            _ => false,
        }
    }

    /// 会话数量（测试/诊断用）。
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 丢弃某对端会话（对端下线或失败时）。
    pub fn drop_peer(&mut self, peer_id: &str) {
        self.sessions.remove(peer_id);
    }

    /// 处理 XXpsk3 首配握手（responder 视角）。
    pub fn handle_xxpsk3(
        &mut self,
        peer_id: &str,
        packet: &[u8],
        peers: Option<&PeerStore>,
    ) -> HandshakeOutcome {
        let existing = self
            .sessions
            .get(peer_id)
            .filter(|session| session.packet_type() == PACKET_XXPSK3)
            .cloned();
        let session = match existing {
            Some(session) => session,
            None => {
                if !self.has_active_psk() {
                    // 过期的一次性凭据立即擦除，避免后续被复用。
                    self.clear_enroll_psk();
                    return HandshakeOutcome {
                        reply: None,
                        event: SessionEvent::Rejected("no active enroll psk".to_owned()),
                    };
                }
                let Some(psk) = self.pending_psk.clone() else {
                    return HandshakeOutcome {
                        reply: None,
                        event: SessionEvent::Rejected("no active enroll psk".to_owned()),
                    };
                };
                match Session::new_xxpsk3(false, &self.static_key, &psk) {
                    Ok(session) => {
                        let session = Arc::new(session);
                        self.sessions
                            .insert(peer_id.to_owned(), Arc::clone(&session));
                        session
                    }
                    Err(error) => {
                        return HandshakeOutcome {
                            reply: None,
                            event: SessionEvent::Rejected(error.to_string()),
                        };
                    }
                }
            }
        };

        match session.read_handshake(packet) {
            Err(error) => {
                self.sessions.remove(peer_id);
                HandshakeOutcome {
                    reply: None,
                    event: SessionEvent::Rejected(error.to_string()),
                }
            }
            Ok((_, false)) => match session.write_handshake(&[]) {
                Ok((reply, done)) => {
                    let event = if done {
                        self.finalize_xx(peer_id, &session, peers)
                    } else {
                        SessionEvent::None
                    };
                    // 固定公钥失败时不得把完成包发给对端，否则对端会误以为配对成功。
                    let reply = if matches!(event, SessionEvent::Rejected(_)) {
                        None
                    } else {
                        Some(reply)
                    };
                    HandshakeOutcome { reply, event }
                }
                Err(error) => {
                    self.sessions.remove(peer_id);
                    HandshakeOutcome {
                        reply: None,
                        event: SessionEvent::Rejected(error.to_string()),
                    }
                }
            },
            Ok((_, true)) => {
                let event = self.finalize_xx(peer_id, &session, peers);
                HandshakeOutcome { reply: None, event }
            }
        }
    }

    fn finalize_xx(
        &mut self,
        peer_id: &str,
        session: &Arc<Session>,
        peers: Option<&PeerStore>,
    ) -> SessionEvent {
        let remote = session.remote_static();
        if remote.len() != 32 {
            self.sessions.remove(peer_id);
            self.clear_enroll_psk();
            return SessionEvent::Rejected("peer static key must be 32 bytes".to_owned());
        }
        let Some(peers) = peers else {
            self.sessions.remove(peer_id);
            self.clear_enroll_psk();
            return SessionEvent::Rejected(
                "peer store is unavailable; pairing cannot be persisted".to_owned(),
            );
        };
        if let Err(error) = peers.pin(peer_id, &remote) {
            // 半建立的会话必须清理，业务帧不能再转发。
            self.sessions.remove(peer_id);
            self.clear_enroll_psk();
            return SessionEvent::Rejected(format!("could not persist peer pin: {error}"));
        }
        self.clear_enroll_psk();
        SessionEvent::Paired(session.remote_static_base64())
    }

    /// 处理 KK 重连握手（responder 视角，对端公钥必须已固定）。
    pub fn handle_kk(
        &mut self,
        peer_id: &str,
        packet: &[u8],
        peers: &PeerStore,
    ) -> HandshakeOutcome {
        let Some(pinned) = peers.get(peer_id) else {
            return HandshakeOutcome {
                reply: None,
                event: SessionEvent::Unpinned,
            };
        };
        let session = match Session::new_kk(false, &self.static_key, &pinned) {
            Ok(session) => Arc::new(session),
            Err(error) => {
                return HandshakeOutcome {
                    reply: None,
                    event: SessionEvent::Rejected(error.to_string()),
                };
            }
        };
        if let Err(error) = session.read_handshake(packet) {
            return HandshakeOutcome {
                reply: None,
                event: SessionEvent::PinMismatch(error.to_string()),
            };
        }
        if let Err(error) = peers.verify(peer_id, &session.remote_static()) {
            return HandshakeOutcome {
                reply: None,
                event: SessionEvent::PinMismatch(error),
            };
        }
        match session.write_handshake(&[]) {
            Ok((reply, true)) => {
                self.sessions.insert(peer_id.to_owned(), session);
                HandshakeOutcome {
                    reply: Some(reply),
                    event: SessionEvent::Connected,
                }
            }
            Ok((_, false)) => HandshakeOutcome {
                reply: None,
                event: SessionEvent::None,
            },
            Err(error) => HandshakeOutcome {
                reply: None,
                event: SessionEvent::Rejected(error.to_string()),
            },
        }
    }

    /// 处理传输密文块；返回完整帧字节或失步信号。
    pub fn handle_transport(&mut self, peer_id: &str, packet: &[u8]) -> TransportOutcome {
        let Some(session) = self.sessions.get(peer_id).cloned() else {
            return TransportOutcome::UnknownPeer;
        };
        if !session.is_ready() {
            return TransportOutcome::UnknownPeer;
        }
        match session.decrypt_chunk(packet) {
            Err(error) => {
                self.sessions.remove(peer_id);
                TransportOutcome::Desync(error.to_string())
            }
            Ok(None) => TransportOutcome::Partial,
            Ok(Some(frame)) => TransportOutcome::Frame(frame),
        }
    }

    /// 分发一条 L2 二进制帧（首 16 字节为目标 UUID + 1 字节包类型）。
    pub fn dispatch_binary(
        &mut self,
        data: &[u8],
        peers: Option<&PeerStore>,
    ) -> Option<(String, HandshakeOutcome)> {
        if data.len() < 17 {
            return None;
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&data[..16]);
        let peer_id = crate::relayhub::uuid_from_bytes(&uuid);
        let packet = &data[16..];
        let outcome = match packet[0] {
            PACKET_XXPSK3 => self.handle_xxpsk3(&peer_id, packet, peers),
            PACKET_KK => match peers {
                Some(peers) => self.handle_kk(&peer_id, packet, peers),
                None => HandshakeOutcome {
                    reply: None,
                    event: SessionEvent::None,
                },
            },
            PACKET_TRANSPORT => HandshakeOutcome {
                reply: None,
                event: SessionEvent::None,
            },
            _ => HandshakeOutcome {
                reply: None,
                event: SessionEvent::None,
            },
        };
        Some((peer_id, outcome))
    }

    /// 加密并分片一条帧，返回 L2 密文包列表与对应分片数。
    ///
    /// # Errors
    /// 会话不存在、未就绪或加密失败时返回错误文本。
    pub fn encrypt_frame(&self, peer_id: &str, frame: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let Some(session) = self.sessions.get(peer_id) else {
            return Err("handshake incomplete".to_owned());
        };
        if !session.is_ready() {
            return Err("handshake incomplete".to_owned());
        }
        session
            .encrypt_frame(frame)
            .map_err(|error| error.to_string())
    }
}

/// 重连退避（±20% 抖动，连接维持超过 10 秒则重置）。
#[derive(Clone, Debug)]
pub struct Backoff {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl Backoff {
    /// 新建退避器（非法值回落到默认 1s/15s）。
    pub fn new(initial: Duration, max: Duration) -> Self {
        let initial = if initial.is_zero() {
            Duration::from_secs(1)
        } else {
            initial
        };
        let max = if max.is_zero() {
            Duration::from_secs(15)
        } else {
            max
        };
        Self {
            initial,
            max,
            current: initial,
        }
    }

    /// 当前退避基数。
    pub fn current(&self) -> Duration {
        self.current
    }

    /// 计算下一次等待时长并推进退避。
    ///
    /// `uptime` 是上一次连接存活时长：超过 10 秒则重置为初始值。
    /// `jitter` 会夹到 `[0.8, 1.2]`。
    pub fn next_delay(&mut self, uptime: Duration, jitter: f64) -> Duration {
        if uptime > Duration::from_secs(10) {
            self.current = self.initial;
        }
        let factor = jitter.clamp(0.8, 1.2);
        let millis = (self.current.as_secs_f64() * factor * 1000.0).round();
        let delay = Duration::from_millis(u64::try_from(millis as i64).unwrap_or(1000));
        let doubled = self.current.saturating_mul(2);
        self.current = if doubled > self.max {
            self.max
        } else {
            doubled
        };
        delay
    }

    /// 立即回到初始退避。
    pub fn reset(&mut self) {
        self.current = self.initial;
    }
}

/// Relay 文本控制帧。
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct ControlText {
    /// 事件名（`updated`）。
    #[serde(default)]
    pub event: String,
    /// 错误码（`peer_offline`）。
    #[serde(default)]
    pub error: String,
    /// 设备 id。
    #[serde(default)]
    pub device_id: String,
    /// 目标设备 id。
    #[serde(default)]
    pub to_device_id: String,
    /// 是否在线。
    #[serde(default)]
    pub online: bool,
}

impl ControlText {
    /// 解析 JSON 控制帧。
    pub fn parse(raw: &[u8]) -> Option<Self> {
        serde_json::from_slice(raw).ok()
    }

    /// 需要丢弃会话的对端 id（对端下线或投递时对方已离线）。
    pub fn peers_to_drop(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.event == "updated" && !self.online && !self.device_id.is_empty() {
            out.push(self.device_id.clone());
        }
        if self.error == "peer_offline" && !self.to_device_id.is_empty() {
            out.push(self.to_device_id.clone());
        }
        out
    }
}

/// 取日志用的短设备 id（最多前 8 个字符，按字符边界切）。
pub fn short_device_id(id: &str) -> &str {
    match id.char_indices().nth(8) {
        Some((index, _)) => &id[..index],
        None => id,
    }
}

/// 组装 `push_notify` 控制帧。
pub fn push_notify_payload(kind: &str, session_id: &str, tool: &str) -> Vec<u8> {
    let payload = serde_json::json!({
        "type": "push_notify",
        "kind": kind,
        "sid": session_id,
        "tool": tool,
    });
    serde_json::to_vec(&payload).unwrap_or_default()
}
