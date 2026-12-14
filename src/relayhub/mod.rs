//! Relay 的 `/ws/device` 路由中心（对照基线 `internal/relayhub`）。
//!
//! 只检查 L1 JSON 握手与二进制帧头的 16 字节目标 id，加密的 Noise 载荷原样转发。
//! WebSocket 收发由注入的 [`PeerTransport`](crate::relayhub::PeerTransport) 完成，因此路由与鉴权可以离线测试。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 设备被吊销时的关闭码。
pub const CLOSE_REVOKED: u16 = 4401;
/// 路由到未授权/非法对端时的关闭码。
pub const CLOSE_FORBIDDEN_ROUTE: u16 = 4404;
/// 消费者过慢时必须断开（不能丢有序密文）。
pub const CLOSE_BACKPRESSURE: u16 = 4429;

/// 客户端 → relay 的首个 JSON 帧。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct L1Handshake {
    /// 设备 id。
    pub device_id: String,
    /// `phone` 或 `bridge`。
    pub kind: String,
    /// 协议版本。
    pub protocol_version: i64,
}

/// L1 应答里的对端设备。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    /// 设备 id。
    pub id: String,
    /// 设备类型。
    pub kind: String,
    /// 名称。
    pub name: String,
    /// 公钥。
    pub pubkey: String,
    /// 是否在线。
    pub online: bool,
}

/// L1 握手应答。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct L1HandshakeAck {
    /// 是否成功。
    pub ok: bool,
    /// 对端设备列表。
    pub paired_devices: Vec<PairedDevice>,
}

/// 路由失败原因（带关闭码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteError {
    /// 关闭码。
    pub code: u16,
    /// 原因文案。
    pub message: String,
}

impl RouteError {
    fn new(code: u16, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
        }
    }
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RouteError {}

/// 发送给某个对端的消息类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    /// 文本（JSON 控制帧）。
    Text,
    /// 二进制（L2 密文）。
    Binary,
}

/// 一个在线连接的最小接口（服务层用真实 WS，测试用桩）。
pub trait PeerTransport: Send + Sync {
    /// 投递一条消息；返回 `false` 表示消费者已满/已断开。
    fn send(&self, kind: MessageKind, data: &[u8]) -> bool;
    /// 以给定关闭码断开连接。
    fn close(&self, code: u16, reason: &str);
}

/// 在线连接的登记信息。
pub struct PeerEntry {
    /// 用户 id。
    pub user_id: String,
    /// 设备类型。
    pub kind: String,
    /// 设备 id。
    pub device_id: String,
    /// 设备 UUID 原始 16 字节。
    pub device_uuid: [u8; 16],
    /// 传输层。
    pub transport: std::sync::Arc<dyn PeerTransport>,
}

/// 设备 id → 在线连接。
#[derive(Default)]
pub struct Hub {
    peers: BTreeMap<String, std::sync::Arc<PeerEntry>>,
}

impl Hub {
    /// 新建空中心。
    pub fn new() -> Self {
        Self::default()
    }

    /// 在线设备数。
    pub fn online_count(&self) -> usize {
        self.peers.len()
    }

    /// 设备是否在线。
    pub fn is_online(&self, device_id: &str) -> bool {
        self.peers.contains_key(device_id)
    }

    /// 注册连接，返回被替换的旧连接（调用方负责优雅关闭）。
    pub fn register(
        &mut self,
        entry: std::sync::Arc<PeerEntry>,
    ) -> Option<std::sync::Arc<PeerEntry>> {
        self.peers.insert(entry.device_id.clone(), entry)
    }

    /// 仅当当前连接仍是 `device_id` 对应的那个时移除（避免旧连接误报离线）。
    pub fn unregister(&mut self, device_id: &str, expected: &std::sync::Arc<PeerEntry>) -> bool {
        match self.peers.get(device_id) {
            Some(current) if std::sync::Arc::ptr_eq(current, expected) => {
                self.peers.remove(device_id);
                true
            }
            _ => false,
        }
    }

    /// 吊销设备：断开连接并移除登记。
    pub fn revoke_device(&mut self, device_id: &str) -> Option<std::sync::Arc<PeerEntry>> {
        let removed = self.peers.remove(device_id);
        if let Some(entry) = &removed {
            entry.transport.close(CLOSE_REVOKED, "device revoked");
        }
        removed
    }

    /// 校验 L1 握手与设备记录是否一致。
    ///
    /// # Errors
    /// 设备 id/类型/版本不匹配时返回 `RouteError`（关闭码 4404）。
    pub fn validate_handshake(
        claimed: &L1Handshake,
        device_id: &str,
        device_kind: &str,
    ) -> Result<(), RouteError> {
        if claimed.device_id != device_id
            || claimed.kind != device_kind
            || claimed.protocol_version != 1
        {
            return Err(RouteError::new(
                CLOSE_FORBIDDEN_ROUTE,
                "invalid L1 handshake",
            ));
        }
        Ok(())
    }

    /// 组装 L1 应答：只包含用户的「异类」设备（手机看 bridge，bridge 看手机）。
    pub fn paired_devices(
        devices: &[crate::store::Device],
        my_kind: &str,
        is_online: impl Fn(&str) -> bool,
    ) -> Vec<PairedDevice> {
        devices
            .iter()
            .filter(|device| device.kind != my_kind)
            .map(|device| PairedDevice {
                id: device.id.clone(),
                kind: device.kind.clone(),
                name: device.name.clone(),
                pubkey: device.pubkey.clone(),
                online: is_online(&device.id),
            })
            .collect()
    }

    /// 广播「设备上线/离线」给同一用户的异类对端。
    pub fn broadcast_status(&self, user_id: &str, device_id: &str, kind: &str, online: bool) {
        let payload = serde_json::json!({
            "event": "updated",
            "device_id": device_id,
            "kind": kind,
            "online": online,
        });
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        for entry in self.peers.values() {
            if entry.user_id == user_id && entry.kind != kind && entry.device_id != device_id {
                entry.transport.send(MessageKind::Text, &bytes);
            }
        }
    }

    /// 按 16 字节目标前缀转发二进制帧。
    ///
    /// 目标在线时直接转发（在线连接已通过鉴权且吊销时会同步断开）；目标离线时
    /// 回一条 `peer_offline` 文本，让发送方知道对方不在。
    ///
    /// # Errors
    /// 帧太短、目标越权（跨用户/同类设备）时返回带关闭码的错误。
    pub fn route_binary(
        &self,
        sender: &PeerEntry,
        data: &[u8],
        lookup_device: impl Fn(&str) -> Option<crate::store::Device>,
    ) -> Result<(), RouteError> {
        if data.len() < 17 {
            return Err(RouteError::new(
                CLOSE_FORBIDDEN_ROUTE,
                "missing 16B destination device id",
            ));
        }
        let mut target_uuid = [0u8; 16];
        target_uuid.copy_from_slice(&data[..16]);
        let target_id = uuid_from_bytes(&target_uuid);
        if let Some(target) = self.peers.get(&target_id) {
            if target.user_id != sender.user_id || target.kind == sender.kind {
                return Err(RouteError::new(
                    CLOSE_FORBIDDEN_ROUTE,
                    "unauthorized target device",
                ));
            }
            let mut forwarded = data.to_vec();
            forwarded[..16].copy_from_slice(&sender.device_uuid);
            if !target.transport.send(MessageKind::Binary, &forwarded) {
                // 消费者落后：Noise 是有序 AEAD 流，丢一帧就永久失步，只能断开。
                target.transport.close(CLOSE_BACKPRESSURE, "slow consumer");
            }
            return Ok(());
        }

        let unauthorized = || RouteError::new(CLOSE_FORBIDDEN_ROUTE, "unauthorized target device");
        let Some(device) = lookup_device(&target_id) else {
            return Err(unauthorized());
        };
        if device.revoked_at.is_some()
            || device.user_id != sender.user_id
            || device.kind == sender.kind
        {
            return Err(unauthorized());
        }
        let notice = serde_json::json!({ "error": "peer_offline", "to_device_id": target_id });
        let bytes = serde_json::to_vec(&notice).unwrap_or_default();
        sender.transport.send(MessageKind::Text, &bytes);
        Ok(())
    }

    /// 处理一条文本控制帧（`ping` / `push_notify`）；返回是否被识别。
    pub fn handle_control(&self, sender: &PeerEntry, data: &[u8]) -> Option<ControlAction> {
        let parsed: Value = serde_json::from_slice(data).ok()?;
        if parsed.get("ping").and_then(Value::as_bool) == Some(true) {
            return Some(ControlAction::Pong);
        }
        if parsed.get("type").and_then(Value::as_str) == Some("push_notify")
            && sender.kind == "bridge"
        {
            return Some(ControlAction::PushNotify {
                kind: parsed
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                sid: parsed
                    .get("sid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                tool: parsed
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            });
        }
        None
    }
}

/// 文本控制帧的处理结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlAction {
    /// 回 `{"pong":true}`。
    Pong,
    /// 触发离线推送（bridge 发起）。
    PushNotify {
        /// 事件类型。
        kind: String,
        /// 会话 id。
        sid: String,
        /// 工具名。
        tool: String,
    },
}

/// 16 字节 UUID → 带连字符的小写字符串（RFC 4122 文本形式）。
pub fn uuid_from_bytes(bytes: &[u8; 16]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 带连字符的 UUID → 16 字节。
pub fn uuid_to_bytes(text: &str) -> Option<[u8; 16]> {
    let cleaned: String = text.chars().filter(|ch| *ch != '-').collect();
    if cleaned.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (index, chunk) in cleaned.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(chunk).ok()?;
        out[index] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}
