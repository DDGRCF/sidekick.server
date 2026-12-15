//! Relay 路由：L1 握手校验、对端列表、二进制转发与状态广播。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sidekick_core::relayhub::{
    CLOSE_BACKPRESSURE, CLOSE_FORBIDDEN_ROUTE, CLOSE_REVOKED, ControlAction, Hub, L1Handshake,
    MessageKind, PeerEntry, PeerTransport, uuid_from_bytes, uuid_to_bytes,
};
use sidekick_core::store::Device;

type TResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<(MessageKind, Vec<u8>)>>,
    closed: Mutex<Vec<(u16, String)>>,
    full: AtomicUsize,
}

impl Recorder {
    fn sent(&self) -> Vec<(MessageKind, Vec<u8>)> {
        match self.sent.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl PeerTransport for Recorder {
    fn send(&self, kind: MessageKind, data: &[u8]) -> bool {
        if self.full.load(Ordering::SeqCst) == 1 {
            return false;
        }
        let mut sent = match self.sent.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        sent.push((kind, data.to_vec()));
        true
    }

    fn close(&self, code: u16, reason: &str) {
        let mut closed = match self.closed.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        closed.push((code, reason.to_owned()));
    }
}

/// 由 16 字节生成设备 id（relay 的设备 id 就是 UUID 文本）。
fn device_id(bytes: u8) -> String {
    uuid_from_bytes(&[bytes; 16])
}

fn entry(device_id: &str, kind: &str, user_id: &str, recorder: Arc<Recorder>) -> Arc<PeerEntry> {
    let uuid = uuid_to_bytes(device_id).unwrap_or([0u8; 16]);
    Arc::new(PeerEntry {
        user_id: user_id.to_owned(),
        kind: kind.to_owned(),
        device_id: device_id.to_owned(),
        device_uuid: uuid,
        transport: recorder,
    })
}

fn device(id: &str, kind: &str, user: &str) -> Device {
    Device {
        id: id.to_owned(),
        user_id: user.to_owned(),
        kind: kind.to_owned(),
        name: format!("{kind}-1"),
        pubkey: "pk".to_owned(),
        ..Default::default()
    }
}

#[test]
fn uuid_roundtrip() {
    let bytes = [0x12u8; 16];
    let text = uuid_from_bytes(&bytes);
    assert_eq!(text.len(), 36);
    assert_eq!(text, "12121212-1212-1212-1212-121212121212");
    assert_eq!(uuid_to_bytes(&text), Some(bytes));
    assert_eq!(uuid_to_bytes("nope"), None);
    assert_eq!(uuid_to_bytes("1212121212121212"), None);
}

#[test]
fn handshake_validation() -> TResult {
    let claimed = L1Handshake {
        device_id: "d1".to_owned(),
        kind: "phone".to_owned(),
        protocol_version: 1,
    };
    assert!(Hub::validate_handshake(&claimed, "d1", "phone").is_ok());
    // 设备/类型/版本任一不符都拒绝。
    for (id, kind, version) in [("d2", "phone", 1), ("d1", "bridge", 1), ("d1", "phone", 2)] {
        let candidate = L1Handshake {
            device_id: id.to_owned(),
            kind: kind.to_owned(),
            protocol_version: version,
        };
        let error = Hub::validate_handshake(&candidate, "d1", "phone")
            .err()
            .ok_or("应拒绝")?;
        assert_eq!(error.code, CLOSE_FORBIDDEN_ROUTE);
    }
    Ok(())
}

#[test]
fn paired_devices_exclude_same_kind() {
    let devices = vec![
        device("phone-1", "phone", "u1"),
        device("bridge-1", "bridge", "u1"),
        device("phone-2", "phone", "u1"),
    ];
    let paired = Hub::paired_devices(&devices, "phone", |id| id == "bridge-1");
    assert_eq!(paired.len(), 1);
    assert_eq!(paired[0].id, "bridge-1");
    assert!(paired[0].online);
    let paired = Hub::paired_devices(&devices, "bridge", |_| false);
    assert_eq!(paired.len(), 2);
    assert!(paired.iter().all(|device| !device.online));
}

fn hub_with_peers() -> (
    Hub,
    Arc<Recorder>,
    Arc<Recorder>,
    Arc<PeerEntry>,
    Arc<PeerEntry>,
) {
    let mut hub = Hub::new();
    let phone_recorder = Arc::new(Recorder::default());
    let bridge_recorder = Arc::new(Recorder::default());
    let phone = entry(&device_id(1), "phone", "u1", Arc::clone(&phone_recorder));
    let bridge = entry(&device_id(2), "bridge", "u1", Arc::clone(&bridge_recorder));
    hub.register(Arc::clone(&phone));
    hub.register(Arc::clone(&bridge));
    (hub, phone_recorder, bridge_recorder, phone, bridge)
}

#[test]
fn routes_binary_to_online_peer() -> TResult {
    let (hub, phone_recorder, bridge_recorder, phone, _bridge) = hub_with_peers();
    // 手机发往 bridge：帧头换成手机自己的 UUID。
    let mut frame = uuid_to_bytes(&uuid_from_bytes(&[2u8; 16]))
        .ok_or("uuid")?
        .to_vec();
    frame.extend_from_slice(b"ciphertext");
    hub.route_binary(&phone, &frame, |_| None)?;
    let sent = bridge_recorder.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, MessageKind::Binary);
    assert_eq!(&sent[0].1[..16], &[1u8; 16], "转发时改写为发送方 UUID");
    assert_eq!(&sent[0].1[16..], b"ciphertext");
    // 发送方自己的记录器没有收到文本提示。
    assert!(phone_recorder.sent().is_empty());
    Ok(())
}

#[test]
fn rejects_tiny_or_unauthorized_routes() -> TResult {
    let (hub, _, _, phone, bridge) = hub_with_peers();
    // 帧太短。
    let error = hub
        .route_binary(&phone, b"short", |_| None)
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.code, CLOSE_FORBIDDEN_ROUTE);
    assert!(error.message.contains("16B"));

    // 同类设备（手机 → 手机）：注册表里没有，落到设备查询。
    let other_phone_id = uuid_from_bytes(&[3u8; 16]);
    let mut frame = uuid_to_bytes(&other_phone_id).ok_or("uuid")?.to_vec();
    frame.extend_from_slice(b"x");
    let error = hub
        .route_binary(&phone, &frame, |id| {
            if id == other_phone_id {
                Some(device(&other_phone_id, "phone", "u1"))
            } else {
                None
            }
        })
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.message, "unauthorized target device");

    // 跨用户设备。
    let cross_user = uuid_from_bytes(&[4u8; 16]);
    let mut frame = uuid_to_bytes(&cross_user).ok_or("uuid")?.to_vec();
    frame.push(0);
    let error = hub
        .route_binary(&phone, &frame, |_| {
            Some(device(&cross_user, "bridge", "u2"))
        })
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.code, CLOSE_FORBIDDEN_ROUTE);

    // 在线但跨用户（注册表命中）。
    let mut hub2 = Hub::new();
    let recorder = Arc::new(Recorder::default());
    let stranger = entry(&device_id(9), "bridge", "u2", recorder);
    hub2.register(Arc::clone(&stranger));
    let mut frame = uuid_to_bytes(&uuid_from_bytes(&[9u8; 16]))
        .ok_or("uuid")?
        .to_vec();
    frame.push(1);
    assert!(hub2.route_binary(&phone, &frame, |_| None).is_err());
    let _ = bridge;
    Ok(())
}

#[test]
fn offline_peer_gets_notice() -> TResult {
    let (hub, phone_recorder, _, phone, _) = hub_with_peers();
    let offline_id = uuid_from_bytes(&[7u8; 16]);
    let mut frame = uuid_to_bytes(&offline_id).ok_or("uuid")?.to_vec();
    frame.push(1);
    hub.route_binary(&phone, &frame, |id| Some(device(id, "bridge", "u1")))?;
    let sent = phone_recorder.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, MessageKind::Text);
    let notice: serde_json::Value = serde_json::from_slice(&sent[0].1)?;
    assert_eq!(notice["error"], "peer_offline");
    assert_eq!(notice["to_device_id"], offline_id);

    // 目标设备已吊销。
    let revoked_id = uuid_from_bytes(&[8u8; 16]);
    let mut frame = uuid_to_bytes(&revoked_id).ok_or("uuid")?.to_vec();
    frame.push(1);
    let error = hub
        .route_binary(&phone, &frame, |_| {
            let mut dev = device(&revoked_id, "bridge", "u1");
            dev.revoked_at = Some(1);
            Some(dev)
        })
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.code, CLOSE_FORBIDDEN_ROUTE);
    Ok(())
}

#[test]
fn slow_consumer_is_disconnected() -> TResult {
    let mut hub = Hub::new();
    let phone_recorder = Arc::new(Recorder::default());
    let bridge_recorder = Arc::new(Recorder::default());
    bridge_recorder.full.store(1, Ordering::SeqCst);
    let phone = entry(&device_id(1), "phone", "u1", Arc::clone(&phone_recorder));
    let bridge = entry(&device_id(2), "bridge", "u1", Arc::clone(&bridge_recorder));
    hub.register(Arc::clone(&phone));
    hub.register(Arc::clone(&bridge));

    let mut frame = uuid_to_bytes(&uuid_from_bytes(&[2u8; 16]))
        .ok_or("uuid")?
        .to_vec();
    frame.push(0);
    hub.route_binary(&phone, &frame, |_| None)?;
    let closed = match bridge_recorder.closed.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].0, CLOSE_BACKPRESSURE);
    assert_eq!(closed[0].1, "slow consumer");
    Ok(())
}

#[test]
fn status_broadcast_targets_opposite_kind() -> TResult {
    let (hub, phone_recorder, bridge_recorder, _, _) = hub_with_peers();
    let (payload, targets) = hub.status_broadcast("u1", &device_id(1), "phone", true);
    for target in targets {
        target.transport.send(MessageKind::Text, &payload);
    }
    // 手机上线 → 通知 bridge，手机自己不受影响。
    assert!(phone_recorder.sent().is_empty());
    let sent = bridge_recorder.sent();
    assert_eq!(sent.len(), 1);
    let payload: serde_json::Value = serde_json::from_slice(&sent[0].1)?;
    assert_eq!(payload["event"], "updated");
    assert_eq!(payload["device_id"], device_id(1));
    assert_eq!(payload["online"], true);
    // 其他用户的连接不受影响。
    let (payload, targets) = hub.status_broadcast("u2", "phone-9", "phone", false);
    for target in targets {
        target.transport.send(MessageKind::Text, &payload);
    }
    assert_eq!(bridge_recorder.sent().len(), 1);
    Ok(())
}

#[test]
fn register_unregister_and_revoke() -> TResult {
    let mut hub = Hub::new();
    let recorder = Arc::new(Recorder::default());
    let phone_id = device_id(1);
    let first = entry(&phone_id, "phone", "u1", Arc::clone(&recorder));
    assert!(hub.register(Arc::clone(&first)).is_none());
    assert!(hub.is_online(&phone_id));
    assert_eq!(hub.online_count(), 1);

    // 新连接替换旧连接。
    let second = entry(&phone_id, "phone", "u1", Arc::clone(&recorder));
    let replaced = hub.register(Arc::clone(&second)).ok_or("应返回旧连接")?;
    assert!(Arc::ptr_eq(&replaced, &first));
    // 旧连接被移除时不能误删新连接。
    assert!(!hub.unregister(&phone_id, &first));
    assert!(hub.is_online(&phone_id));
    assert!(hub.unregister(&phone_id, &second));
    assert!(!hub.is_online(&phone_id));

    // 吊销：返回连接并按 4401 关闭。
    hub.register(Arc::clone(&second));
    let revoked = hub.revoke_device(&phone_id).ok_or("应返回连接")?;
    assert!(Arc::ptr_eq(&revoked, &second));
    let closed = match recorder.closed.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert_eq!(closed[0].0, CLOSE_REVOKED);
    assert!(hub.revoke_device("missing").is_none());
    Ok(())
}

#[test]
fn control_frames() -> TResult {
    let (hub, _, _, phone, bridge) = hub_with_peers();
    assert_eq!(
        hub.handle_control(&phone, br#"{"ping":true}"#),
        Some(ControlAction::Pong)
    );
    assert_eq!(
        hub.handle_control(
            &bridge,
            br#"{"type":"push_notify","kind":"turn_completed","sid":"s1","tool":"codex"}"#
        ),
        Some(ControlAction::PushNotify {
            kind: "turn_completed".to_owned(),
            sid: "s1".to_owned(),
            tool: "codex".to_owned(),
        })
    );
    // 只有 bridge 能触发推送。
    assert_eq!(
        hub.handle_control(&phone, br#"{"type":"push_notify","kind":"error"}"#),
        None
    );
    assert_eq!(hub.handle_control(&phone, b"not json"), None);
    assert_eq!(hub.handle_control(&phone, br#"{"other":1}"#), None);
    Ok(())
}
