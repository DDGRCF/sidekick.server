//! Relay 服务骨架：HTTP 路由与 /ws/device 升级、L1 握手、ping、二进制转发。
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::config::{RelayConfig, default_relay_config};
#[path = "support/ws.rs"]
mod ws;
use sidekick_core::relay::server::RelayState;
use sidekick_core::relayhub::uuid_from_bytes;
use sidekick_core::store::{Device, Store};
use ws::{Opcode, WsFrame, accept_key, decode_frame, encode_frame};

type TResult = Result<(), Box<dyn std::error::Error>>;

const BRIDGE_UUID: [u8; 16] = [0x11; 16];
const PHONE_UUID: [u8; 16] = [0x22; 16];

struct TestServer {
    addr: std::net::SocketAddr,
    _listener_thread: std::thread::JoinHandle<()>,
}

fn start_relay() -> Result<(TestServer, String, String), Box<dyn std::error::Error>> {
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let store = Store::open(
        std::path::Path::new(":memory:"),
        Arc::new(move || clock.load(Ordering::SeqCst)),
    )?;
    store.migrate()?;
    let user = store.upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let now = 1_700_000_000_000i64;
    for (uuid, kind) in [(BRIDGE_UUID, "bridge"), (PHONE_UUID, "phone")] {
        store.create_device(Device {
            id: uuid_from_bytes(&uuid),
            user_id: user.id.clone(),
            kind: kind.to_owned(),
            name: format!("{kind}-1"),
            pubkey: "pk".to_owned(),
            enroll_state: "approved".to_owned(),
            push_endpoint: String::new(),
            push_kind: String::new(),
            created_at: now,
            last_seen_at: now,
            revoked_at: None,
        })?;
    }
    let mut config: RelayConfig = default_relay_config();
    config.require_totp = false;
    config.public_url = "https://relay.example.com".to_owned();
    config.dev_login = true;
    let auth = AuthServer::new(config, store, SigningKey::from_bytes(&[23u8; 32]));
    let state = RelayState::new(auth);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let serve_state = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        let _ = sidekick_core::relay::server::serve(listener, serve_state);
    });

    // 通过开发登录拿管理员令牌，再为两台设备各签发绑定设备的令牌。
    let (bridge_token, phone_token) = {
        let mut bridge_token = String::new();
        let mut phone_token = String::new();
        let response = state
            .auth
            .issue_token_pair("u1", &uuid_from_bytes(&BRIDGE_UUID));
        let body: serde_json::Value = serde_json::from_slice(&response.body)?;
        bridge_token.push_str(body["access_token"].as_str().ok_or("缺 bridge token")?);
        let response = state
            .auth
            .issue_token_pair("u1", &uuid_from_bytes(&PHONE_UUID));
        let body: serde_json::Value = serde_json::from_slice(&response.body)?;
        phone_token.push_str(body["access_token"].as_str().ok_or("缺 phone token")?);
        (bridge_token, phone_token)
    };
    Ok((
        TestServer {
            addr,
            _listener_thread: handle,
        },
        bridge_token,
        phone_token,
    ))
}

struct WsClient {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl WsClient {
    fn connect(
        addr: std::net::SocketAddr,
        token: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let request = format!(
            "GET /ws/device HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        let mut head = Vec::new();
        let mut chunk = [0u8; 512];
        let head_end = loop {
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                return Err("握手前断开".into());
            }
            head.extend_from_slice(&chunk[..read]);
            if let Some(index) = head.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let text = String::from_utf8_lossy(&head[..head_end]).to_string();
        if !text.starts_with("HTTP/1.1 101 ") {
            return Err(format!("期望 101，得到: {text}").into());
        }
        if !text.contains(&accept_key(key)) {
            return Err("缺少正确的 Sec-WebSocket-Accept".into());
        }
        let pending = head[head_end..].to_vec();
        Ok(Self { stream, pending })
    }

    fn send(&mut self, opcode: Opcode, payload: &[u8]) -> TResult {
        let frame = encode_frame(
            &WsFrame {
                fin: true,
                opcode,
                payload: payload.to_vec(),
            },
            Some([1, 2, 3, 4]),
        );
        self.stream.write_all(&frame)?;
        self.stream.flush()?;
        Ok(())
    }

    fn read_frame(&mut self) -> Result<WsFrame, Box<dyn std::error::Error>> {
        loop {
            if let Some((frame, consumed)) = decode_frame(&self.pending, false) {
                self.pending.drain(..consumed);
                return Ok(frame);
            }
            let mut chunk = [0u8; 2048];
            let read = self.stream.read(&mut chunk)?;
            if read == 0 {
                return Err("连接已关闭".into());
            }
            self.pending.extend_from_slice(&chunk[..read]);
        }
    }

    fn read_text(&mut self) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let frame = self.read_frame()?;
        if frame.opcode != Opcode::Text {
            return Err(format!("期望文本帧，得到 {:?}", frame.opcode).into());
        }
        Ok(serde_json::from_slice(&frame.payload)?)
    }
}

fn l1_handshake(device_uuid: &[u8; 16], kind: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "device_id": uuid_from_bytes(device_uuid),
        "kind": kind,
        "protocol_version": 1,
    }))
    .unwrap_or_default()
}

#[test]
fn http_routes_served_over_tcp() -> TResult {
    let (server, _bridge, _phone) = start_relay()?;
    let mut stream = TcpStream::connect(server.addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET /auth/relay HTTP/1.1\r\nHost: relay\r\n\r\n")?;
    stream.flush()?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
        if response.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&response).to_string();
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    assert!(
        text.contains("\"public_url\":\"https://relay.example.com\""),
        "{text}"
    );
    // 缺少鉴权的 ws 升级请求 → 401。
    let mut stream = TcpStream::connect(server.addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET /ws/device HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: abc\r\n\r\n")?;
    stream.flush()?;
    let mut response = Vec::new();
    let read = stream.read(&mut chunk)?;
    response.extend_from_slice(&chunk[..read]);
    let text = String::from_utf8_lossy(&response).to_string();
    assert!(text.starts_with("HTTP/1.1 401"), "{text}");
    Ok(())
}

#[test]
fn websocket_handshake_ping_and_forwarding() -> TResult {
    let (server, bridge_token, phone_token) = start_relay()?;

    // bridge 连接：L1 握手 → ack 含手机（离线）。
    let mut bridge = WsClient::connect(server.addr, &bridge_token)?;
    bridge.send(Opcode::Text, &l1_handshake(&BRIDGE_UUID, "bridge"))?;
    let ack = bridge.read_text()?;
    assert_eq!(ack["ok"], true);
    let paired = ack["paired_devices"]
        .as_array()
        .ok_or("缺 paired_devices")?;
    assert_eq!(paired.len(), 1);
    assert_eq!(paired[0]["kind"], "phone");
    assert_eq!(paired[0]["online"], false);

    // ping → pong。
    bridge.send(Opcode::Text, br#"{"ping":true}"#)?;
    let pong = bridge.read_text()?;
    assert_eq!(pong["pong"], true);

    // phone 连接：ack 里 bridge 在线；bridge 收到 phone 上线广播。
    let mut phone = WsClient::connect(server.addr, &phone_token)?;
    phone.send(Opcode::Text, &l1_handshake(&PHONE_UUID, "phone"))?;
    let phone_ack = phone.read_text()?;
    let paired = phone_ack["paired_devices"].as_array().ok_or("缺 paired")?;
    assert_eq!(paired.len(), 1);
    assert_eq!(paired[0]["kind"], "bridge");
    assert_eq!(paired[0]["online"], true);
    let status = bridge.read_text()?;
    assert_eq!(status["event"], "updated");
    assert_eq!(status["kind"], "phone");
    assert_eq!(status["online"], true);
    assert_eq!(status["device_id"], uuid_from_bytes(&PHONE_UUID));

    // bridge 发往 phone 的二进制帧：phone 收到，前缀改写为 bridge UUID。
    let mut frame = PHONE_UUID.to_vec();
    frame.extend_from_slice(b"ciphertext");
    bridge.send(Opcode::Binary, &frame)?;
    let forwarded = phone.read_frame()?;
    assert_eq!(forwarded.opcode, Opcode::Binary);
    assert_eq!(&forwarded.payload[..16], &BRIDGE_UUID);
    assert_eq!(&forwarded.payload[16..], b"ciphertext");

    // 授权校验：bridge 发往自己（同类）→ 收到 4404 关闭帧。
    let mut self_frame = BRIDGE_UUID.to_vec();
    self_frame.push(0);
    bridge.send(Opcode::Binary, &self_frame)?;
    let close = bridge.read_frame()?;
    assert_eq!(close.opcode, Opcode::Close);
    assert_eq!(&close.payload[..2], &4404u16.to_be_bytes());

    // 断开 bridge 不误报（已被服务端关闭）；phone 断开 → 状态更新。
    drop(bridge);
    drop(phone);
    Ok(())
}

#[test]
fn invalid_handshake_is_closed() -> TResult {
    let (server, bridge_token, _phone) = start_relay()?;
    let mut client = WsClient::connect(server.addr, &bridge_token)?;
    // 声称是手机（类型不符）→ 1008 关闭。
    client.send(Opcode::Text, &l1_handshake(&PHONE_UUID, "phone"))?;
    let close = client.read_frame()?;
    assert_eq!(close.opcode, Opcode::Close);
    assert_eq!(&close.payload[..2], &1008u16.to_be_bytes());
    let reason = String::from_utf8_lossy(&close.payload[2..]).to_string();
    assert!(reason.contains("invalid L1 handshake"), "{reason}");
    Ok(())
}

#[test]
fn bad_token_rejected_before_upgrade() -> TResult {
    let (server, _bridge, _phone) = start_relay()?;
    let mut stream = TcpStream::connect(server.addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(
        b"GET /ws/device HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: abc\r\nAuthorization: Bearer bogus\r\n\r\n",
    )?;
    stream.flush()?;
    let mut chunk = [0u8; 512];
    let read = stream.read(&mut chunk)?;
    let text = String::from_utf8_lossy(&chunk[..read]).to_string();
    assert!(text.starts_with("HTTP/1.1 401"), "{text}");
    Ok(())
}
