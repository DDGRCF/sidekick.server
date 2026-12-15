//! Relay 客户端：线缆压缩、Noise 会话分发与退避/控制帧。
#![forbid(unsafe_code)]

use std::time::Duration;

use sidekick_core::frames::{Frame, FrameBody, GetMediaResponse, ProtocolVersion};
use sidekick_core::noise::peers::PeerStore;
use sidekick_core::noise::session::{
    PACKET_KK, PACKET_TRANSPORT, PACKET_XXPSK3, Session, generate_psk,
};
use sidekick_core::relayclient::client::{
    Backoff, ControlText, SessionEvent, SessionManager, TransportOutcome, push_notify_payload,
    short_device_id,
};
use sidekick_core::relayclient::compress::{
    WIRE_COMPRESS_THRESHOLD, marshal_frame_wire, should_skip_wire_compression, unmarshal_frame_wire,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn temp_store(tag: &str) -> Result<PeerStore, Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("sk-relaycl-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(PeerStore::load(Some(&dir.join("peers.json")))?)
}

fn keypair(seed: u8) -> ([u8; 32], [u8; 32]) {
    // 用固定种子生成 x25519 密钥对（与 noise 包相同的曲线）。
    use x25519_dalek::{PublicKey, StaticSecret};
    let secret = StaticSecret::from([seed; 32]);
    let public = PublicKey::from(&secret);
    (secret.to_bytes(), public.to_bytes())
}

#[test]
fn small_frame_stays_raw_and_defaults_to_v3() -> TResult {
    let mut frame = Frame {
        version: ProtocolVersion::Unspecified,
        id: 7,
        reply_to: 0,
        body: None,
    };
    let wire = marshal_frame_wire(&mut frame).map_err(|e| e.to_string())?;
    assert_eq!(frame.version, ProtocolVersion::V3);
    assert!(wire.len() < WIRE_COMPRESS_THRESHOLD);
    assert_ne!(&wire[..2], b"\x1f\x8b");
    let decoded = unmarshal_frame_wire(&wire).map_err(|e| e.to_string())?;
    assert_eq!(decoded.version, ProtocolVersion::V3);
    assert_eq!(decoded.id, 7);
    Ok(())
}

#[test]
fn large_frame_compresses_and_roundtrips() -> TResult {
    let mut frame = Frame {
        version: ProtocolVersion::V3,
        id: 9,
        reply_to: 3,
        body: Some(FrameBody::Media(GetMediaResponse {
            media_id: "m".to_owned(),
            mime_type: "text/plain".to_owned(),
            data: vec![b'a'; 4000],
            total_size: 4000,
            next_offset: 0,
            eof: true,
            ..Default::default()
        })),
    };
    let wire = marshal_frame_wire(&mut frame).map_err(|e| e.to_string())?;
    assert_eq!(&wire[..2], b"\x1f\x8b", "大帧应被 gzip 压缩");
    assert!(wire.len() < 1000, "重复字节应显著压缩");
    let decoded = unmarshal_frame_wire(&wire).map_err(|e| e.to_string())?;
    match decoded.body {
        Some(FrameBody::Media(response)) => {
            assert_eq!(response.data.len(), 4000);
            assert!(response.eof);
        }
        other => return Err(format!("意外 body: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn media_mime_types_skip_compression() -> TResult {
    for mime in [
        "image/png",
        "VIDEO/MP4",
        " audio/ogg ",
        "application/zip",
        "application/gzip",
        "application/x-7z-compressed",
        "application/vnd.android.package-archive",
    ] {
        let frame = Frame {
            version: ProtocolVersion::V3,
            id: 1,
            reply_to: 0,
            body: Some(FrameBody::Media(GetMediaResponse {
                media_id: "m".to_owned(),
                mime_type: mime.to_owned(),
                data: vec![0u8; 5000],
                total_size: 5000,
                next_offset: 0,
                eof: true,
                ..Default::default()
            })),
        };
        assert!(should_skip_wire_compression(&frame), "{mime} 应跳过压缩");
    }
    // 非媒体 body 与普通 mime 不跳过。
    assert!(!should_skip_wire_compression(&Frame {
        version: ProtocolVersion::V3,
        id: 1,
        reply_to: 0,
        body: None,
    }));
    let plain = Frame {
        version: ProtocolVersion::V3,
        id: 1,
        reply_to: 0,
        body: Some(FrameBody::Media(GetMediaResponse {
            media_id: "m".to_owned(),
            mime_type: "text/plain".to_owned(),
            data: vec![0u8; 5000],
            total_size: 5000,
            next_offset: 0,
            eof: true,
            ..Default::default()
        })),
    };
    assert!(!should_skip_wire_compression(&plain));
    Ok(())
}

#[test]
fn corrupt_gzip_is_rejected() {
    // magic 对但内容坏。
    let error = unmarshal_frame_wire(b"\x1f\x8b\x00\x00bad");
    assert!(error.is_err());
    // 非 gzip 垃圾按 protobuf 解也失败。
    assert!(unmarshal_frame_wire(b"not a frame").is_err());
}

#[test]
fn debugs_short_id_and_push_payload() -> TResult {
    assert_eq!(short_device_id("short"), "short");
    assert_eq!(short_device_id("0123456789abcdef"), "01234567");
    // 多字节字符不会被切坏。
    assert_eq!(short_device_id("一二三四五六七八九"), "一二三四五六七八");
    let payload = push_notify_payload("turn_completed", "s1", "codex");
    let parsed: serde_json::Value = serde_json::from_slice(&payload)?;
    assert_eq!(parsed["type"], "push_notify");
    assert_eq!(parsed["sid"], "s1");
    assert_eq!(parsed["kind"], "turn_completed");
    assert_eq!(parsed["tool"], "codex");
    Ok(())
}

#[test]
fn backoff_doubles_with_jitter_and_resets() -> TResult {
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(15));
    assert_eq!(backoff.current(), Duration::from_secs(1));
    let delay = backoff.next_delay(Duration::ZERO, 1.0);
    assert_eq!(delay, Duration::from_secs(1));
    assert_eq!(backoff.current(), Duration::from_secs(2));
    // 抖动被夹到 ±20%。
    assert_eq!(
        backoff.next_delay(Duration::ZERO, 5.0),
        Duration::from_millis(2400)
    );
    assert_eq!(backoff.current(), Duration::from_secs(4));
    assert_eq!(
        backoff.next_delay(Duration::ZERO, 0.0),
        Duration::from_millis(3200)
    );
    // 上限封顶。
    for _ in 0..6 {
        let _ = backoff.next_delay(Duration::ZERO, 1.0);
    }
    assert_eq!(backoff.current(), Duration::from_secs(15));
    // 连接维持超过 10 秒则重置。
    let delay = backoff.next_delay(Duration::from_secs(11), 1.0);
    assert_eq!(delay, Duration::from_secs(1));
    assert_eq!(backoff.current(), Duration::from_secs(2));
    // 非法配置回落默认值。
    let fallback = Backoff::new(Duration::ZERO, Duration::ZERO);
    assert_eq!(fallback.current(), Duration::from_secs(1));
    let mut fallback = fallback;
    assert_eq!(
        fallback.next_delay(Duration::ZERO, 1.0),
        Duration::from_secs(1)
    );
    Ok(())
}

#[test]
fn control_text_peers_to_drop() -> TResult {
    let offline = ControlText::parse(br#"{"event":"updated","device_id":"d1","online":false}"#)
        .ok_or("应解析")?;
    assert_eq!(offline.peers_to_drop(), vec!["d1".to_owned()]);
    let online = ControlText::parse(br#"{"event":"updated","device_id":"d1","online":true}"#)
        .ok_or("应解析")?;
    assert!(online.peers_to_drop().is_empty());
    let peer_offline =
        ControlText::parse(br#"{"error":"peer_offline","to_device_id":"d2"}"#).ok_or("应解析")?;
    assert_eq!(peer_offline.peers_to_drop(), vec!["d2".to_owned()]);
    // 空字段与坏 JSON。
    let empty = ControlText::parse(br#"{"event":"updated","online":false}"#).ok_or("应解析")?;
    assert!(empty.peers_to_drop().is_empty());
    assert!(ControlText::parse(b"nope").is_none());
    Ok(())
}

#[test]
fn xxpsk3_pairing_establishes_session() -> TResult {
    let psk = generate_psk().map_err(|e| e.to_string())?;
    let (phone_priv, phone_pub) = keypair(11);
    let (bridge_priv, bridge_pub) = keypair(22);
    let mut manager = SessionManager::new(bridge_priv);
    let peers = temp_store("xx")?;

    // 没有 PSK 时拒绝。
    let initiator = Session::new_xxpsk3(true, &phone_priv, &psk).map_err(|e| e.to_string())?;
    let (msg1, _) = initiator.write_handshake(&[]).map_err(|e| e.to_string())?;
    let rejected = manager.handle_xxpsk3("phone-1", &msg1, Some(&peers));
    assert_eq!(rejected.reply, None);
    assert!(matches!(rejected.event, SessionEvent::Rejected(_)));
    assert_eq!(manager.session_count(), 0);

    // 安装 PSK 后完成三步握手。
    manager.set_enroll_psk(&psk, Duration::from_secs(60));
    assert!(manager.has_active_psk());
    let first = manager.handle_xxpsk3("phone-1", &msg1, Some(&peers));
    let reply = first.reply.ok_or("应回握手包")?;
    assert_eq!(first.event, SessionEvent::None);
    let (_, done) = initiator
        .read_handshake(&reply)
        .map_err(|e| e.to_string())?;
    assert!(!done, "XXpsk3 需要第三条消息");
    let (msg3, done) = initiator.write_handshake(&[]).map_err(|e| e.to_string())?;
    assert!(done);
    let third = manager.handle_xxpsk3("phone-1", &msg3, Some(&peers));
    assert_eq!(third.reply, None);
    let SessionEvent::Paired(remote) = third.event else {
        return Err(format!("应配对成功: {:?}", third.event).into());
    };
    assert!(!remote.is_empty());
    // PSK 已清零，固定了手机公钥。
    assert!(!manager.has_active_psk());
    assert_eq!(peers.get("phone-1"), Some(phone_pub.to_vec()));
    assert_eq!(manager.session_count(), 1);
    let _ = bridge_pub;

    // 传输：手机加密 → bridge 解密还原出原帧。
    let frame = b"hello-frame";
    let packets = initiator.encrypt_frame(frame).map_err(|e| e.to_string())?;
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0][0], PACKET_TRANSPORT);
    assert_eq!(
        manager.handle_transport("phone-1", &packets[0]),
        TransportOutcome::Frame(frame.to_vec())
    );
    // 未知对端与坏密文。
    assert_eq!(
        manager.handle_transport("ghost", &packets[0]),
        TransportOutcome::UnknownPeer
    );
    let mut bad = packets[0].clone();
    if let Some(last) = bad.last_mut() {
        *last ^= 0xff;
    }
    assert!(matches!(
        manager.handle_transport("phone-1", &bad),
        TransportOutcome::Desync(_)
    ));
    assert_eq!(manager.session_count(), 0, "失步后应丢弃会话");
    Ok(())
}

#[test]
fn kk_reconnect_requires_pinned_peer() -> TResult {
    let (phone_priv, phone_pub) = keypair(33);
    let (bridge_priv, bridge_pub) = keypair(44);
    let peers = temp_store("kk")?;
    let mut manager = SessionManager::new(bridge_priv);

    let initiator = Session::new_kk(true, &phone_priv, &bridge_pub).map_err(|e| e.to_string())?;
    let (msg1, _) = initiator.write_handshake(&[]).map_err(|e| e.to_string())?;

    // 未固定公钥 → 拒绝。
    let unpinned = manager.handle_kk("phone-1", &msg1, &peers);
    assert_eq!(unpinned.event, SessionEvent::Unpinned);

    // 固定后成功。
    peers
        .pin("phone-1", &phone_pub)
        .map_err(|e| e.to_string())?;
    let connected = manager.handle_kk("phone-1", &msg1, &peers);
    assert_eq!(connected.event, SessionEvent::Connected);
    let reply = connected.reply.ok_or("应回握手包")?;
    let (_, done) = initiator
        .read_handshake(&reply)
        .map_err(|e| e.to_string())?;
    assert!(done);

    // 双向传输：bridge → 手机。
    let packets = manager
        .encrypt_frame("phone-1", b"from-bridge")
        .map_err(|e| e.to_string())?;
    let frame = initiator
        .decrypt_chunk(&packets[0])
        .map_err(|e| e.to_string())?;
    assert_eq!(frame, Some(b"from-bridge".to_vec()));

    // 固定公钥不匹配 → PinMismatch。
    let other_priv = [99u8; 32];
    let bad_initiator =
        Session::new_kk(true, &other_priv, &bridge_pub).map_err(|e| e.to_string())?;
    let (bad_msg, _) = bad_initiator
        .write_handshake(&[])
        .map_err(|e| e.to_string())?;
    let mismatch = manager.handle_kk("phone-1", &bad_msg, &peers);
    assert!(matches!(mismatch.event, SessionEvent::PinMismatch(_)));
    // 未就绪会话无法加密。
    assert!(manager.encrypt_frame("ghost", b"x").is_err());
    Ok(())
}

#[test]
fn dispatch_binary_routes_by_packet_type() -> TResult {
    let psk = generate_psk().map_err(|e| e.to_string())?;
    let (phone_priv, _) = keypair(55);
    let (bridge_priv, _) = keypair(66);
    let mut manager = SessionManager::new(bridge_priv);
    manager.set_enroll_psk(&psk, Duration::from_secs(60));
    let peers = temp_store("dispatch")?;

    let initiator = Session::new_xxpsk3(true, &phone_priv, &psk).map_err(|e| e.to_string())?;
    let (msg1, _) = initiator.write_handshake(&[]).map_err(|e| e.to_string())?;
    // 拼成 L2 帧：16 字节对端 UUID + 1 字节包类型 + 握手包。
    // 握手包自带类型字节（0x01）。
    assert_eq!(msg1[0], PACKET_XXPSK3);
    let mut data = [7u8; 16].to_vec();
    data.extend_from_slice(&msg1);
    let (peer_id, outcome) = manager
        .dispatch_binary(&data, Some(&peers))
        .ok_or("应分发")?;
    assert_eq!(
        peer_id,
        sidekick_core::relayhub::uuid_from_bytes(&[7u8; 16])
    );
    assert!(outcome.reply.is_some());

    // 未知包类型不报错；过短帧返回 None。
    let mut unknown = [7u8; 16].to_vec();
    unknown.push(0x7f);
    unknown.push(0);
    let (_, outcome) = manager
        .dispatch_binary(&unknown, Some(&peers))
        .ok_or("应分发")?;
    assert_eq!(outcome.event, SessionEvent::None);
    assert!(manager.dispatch_binary(&[0u8; 16], Some(&peers)).is_none());
    // KK 在无 peers 时安全跳过。
    let mut kk = [7u8; 16].to_vec();
    kk.push(PACKET_KK);
    kk.push(0);
    let (_, outcome) = manager.dispatch_binary(&kk, None).ok_or("应分发")?;
    assert_eq!(outcome.event, SessionEvent::None);
    Ok(())
}
