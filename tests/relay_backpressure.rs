//! Relay 背压与退出：慢设备关闭、正常设备不断流、替换连接与端口复用。
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::config::{RelayConfig, default_relay_config};
#[path = "support/ws.rs"]
mod ws;
use sidekick_core::relay::server::{RelayLimits, RelayState};
use sidekick_core::relayhub::uuid_from_bytes;
use sidekick_core::store::{Device, Store};
use ws::{Opcode, WsFrame, accept_key, decode_frame, encode_frame};

type TResult = Result<(), Box<dyn std::error::Error>>;

const BRIDGE_UUID: [u8; 16] = [0x31; 16];
const PHONE_UUID: [u8; 16] = [0x32; 16];

struct TestRelay {
    state: Arc<RelayState>,
    addr: std::net::SocketAddr,
    bridge_token: String,
    phone_token: String,
    handle: Option<std::thread::JoinHandle<()>>,
    listener_thread: std::thread::JoinHandle<Result<(), std::io::Error>>,
}

fn start_relay(limits: RelayLimits) -> Result<TestRelay, Box<dyn std::error::Error>> {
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
    config.dev_login = false;
    config.public_url = "https://relay.example.com".to_owned();
    let auth = AuthServer::new(config, store, SigningKey::from_bytes(&[31u8; 32]));
    let state = RelayState::with_limits(auth, limits);
    let (bridge_token, phone_token) = {
        let token = |uuid: [u8; 16]| -> Result<String, Box<dyn std::error::Error>> {
            let response = state.auth.issue_token_pair("u1", &uuid_from_bytes(&uuid));
            let body: serde_json::Value = serde_json::from_slice(&response.body)?;
            Ok(body["access_token"]
                .as_str()
                .ok_or("缺 access_token")?
                .to_owned())
        };
        (token(BRIDGE_UUID)?, token(PHONE_UUID)?)
    };
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let serve_state = Arc::clone(&state);
    let listener_thread =
        std::thread::spawn(move || sidekick_core::relay::server::serve(listener, serve_state));
    Ok(TestRelay {
        state,
        addr,
        bridge_token,
        phone_token,
        handle: None,
        listener_thread,
    })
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
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        stream.write_all(
            format!(
                "GET /ws/device HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {token}\r\n\r\n"
            )
            .as_bytes(),
        )?;
        stream.flush()?;
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        let end = loop {
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                return Err("握手前断开".into());
            }
            head.extend_from_slice(&chunk[..read]);
            if let Some(index) = head.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let text = String::from_utf8_lossy(&head[..end]).to_string();
        if !text.starts_with("HTTP/1.1 101 ") || !text.contains(&accept_key(key)) {
            return Err(format!("升级失败: {text}").into());
        }
        Ok(Self {
            stream,
            pending: head[end..].to_vec(),
        })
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

    fn send_json(&mut self, value: &serde_json::Value) -> TResult {
        let bytes = serde_json::to_vec(value)?;
        self.send(Opcode::Text, &bytes)
    }

    fn read_frame(&mut self) -> Result<Option<WsFrame>, Box<dyn std::error::Error>> {
        loop {
            if let Some((frame, consumed)) = decode_frame(&self.pending, false) {
                self.pending.drain(..consumed);
                return Ok(Some(frame));
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(read) => self.pending.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err("读超时".into());
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn handshake(client: &mut WsClient, uuid: &[u8; 16], kind: &str) -> TResult {
    client.send_json(&serde_json::json!({
        "device_id": uuid_from_bytes(uuid),
        "kind": kind,
        "protocol_version": 1,
    }))?;
    let frame = client.read_frame()?.ok_or("缺少 ack")?;
    if frame.opcode != Opcode::Text {
        return Err("ack 不是文本帧".into());
    }
    Ok(())
}

#[test]
fn disconnected_device_does_not_block_healthy_peer() -> TResult {
    let relay = start_relay(RelayLimits {
        ping: Duration::from_secs(5),
        idle: Duration::from_secs(30),
        write_queue: 16,
        write_timeout: Duration::from_millis(200),
    })?;
    let mut bridge = WsClient::connect(relay.addr, &relay.bridge_token)?;
    handshake(&mut bridge, &BRIDGE_UUID, "bridge")?;
    let mut phone = WsClient::connect(relay.addr, &relay.phone_token)?;
    handshake(&mut phone, &PHONE_UUID, "phone")?;
    // bridge 断开后，phone 继续向它发帧：服务端应回 peer_offline 且不阻塞。
    drop(bridge);
    std::thread::sleep(Duration::from_millis(150));
    let mut frame = BRIDGE_UUID.to_vec();
    frame.extend_from_slice(b"ciphertext");
    let started = Instant::now();
    for _ in 0..20 {
        phone.send(Opcode::Binary, &frame)?;
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "向离线设备发帧不能阻塞正常设备"
    );
    // 正常设备仍在线，并收到 peer_offline 提示。
    assert!(sidekick_core::relay::server::device_is_online(
        &relay.state,
        &uuid_from_bytes(&PHONE_UUID)
    ));
    let mut saw_offline = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match phone.read_frame() {
            Ok(Some(frame)) if frame.opcode == Opcode::Text => {
                let value: serde_json::Value = serde_json::from_slice(&frame.payload)?;
                if value["error"] == "peer_offline" {
                    saw_offline = true;
                    break;
                }
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert!(saw_offline, "离线目标应回 peer_offline");
    relay.state.shutdown();
    Ok(())
}

#[test]
fn replacing_connection_keeps_device_online() -> TResult {
    let mut relay = start_relay(RelayLimits {
        ping: Duration::from_millis(40),
        idle: Duration::from_secs(5),
        write_queue: 16,
        write_timeout: Duration::from_millis(200),
    })?;
    let mut first = WsClient::connect(relay.addr, &relay.bridge_token)?;
    handshake(&mut first, &BRIDGE_UUID, "bridge")?;
    let mut second = WsClient::connect(relay.addr, &relay.bridge_token)?;
    handshake(&mut second, &BRIDGE_UUID, "bridge")?;

    // 旧连接收到 "replaced" 关闭；设备仍在线（新连接）。
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut replaced = false;
    while Instant::now() < deadline {
        match first.read_frame() {
            Ok(Some(frame)) if frame.opcode == Opcode::Close => {
                replaced = true;
                break;
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert!(replaced, "旧连接应被替换关闭");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        sidekick_core::relay::server::device_is_online(
            &relay.state,
            &uuid_from_bytes(&BRIDGE_UUID)
        ),
        "旧连接退出不能把新连接标记为离线"
    );
    relay.state.shutdown();
    drop(relay.handle.take());
    Ok(())
}

#[test]
fn shutdown_stops_accepting_and_frees_port() -> TResult {
    let relay = start_relay(RelayLimits::default())?;
    let addr = relay.addr;
    let mut client = WsClient::connect(addr, &relay.bridge_token)?;
    handshake(&mut client, &BRIDGE_UUID, "bridge")?;
    relay.state.shutdown();
    // serve 在 shutdown 后等待连接线程退出并释放监听套接字。
    relay
        .listener_thread
        .join()
        .map_err(|_| "serve 线程 panic")?
        .map_err(|error| error.to_string())?;
    assert_eq!(relay.state.connection_count(), 0, "退出后连接线程必须清空");
    // 端口可复用。
    let rebound = TcpListener::bind(addr);
    assert!(rebound.is_ok(), "关闭后应能重新绑定同一端口: {rebound:?}");
    drop(rebound);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn idle_handshakes_share_workers_and_shutdown_promptly() -> TResult {
    let relay = start_relay(RelayLimits::default())?;
    let threads = || std::fs::read_dir("/proc/self/task").map(|entries| entries.count());
    let before = threads()?;
    let sockets = (0..64)
        .map(|_| TcpStream::connect(relay.addr))
        .collect::<Result<Vec<_>, _>>()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while relay.state.connection_count() < sockets.len() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(relay.state.connection_count(), sockets.len());
    let after = threads()?;
    eprintln!("idle={} threads={before}->{after}", sockets.len());
    assert!(after <= before + 8, "空闲握手不应各占一个线程");
    let start = Instant::now();
    relay.state.shutdown();
    relay
        .listener_thread
        .join()
        .map_err(|_| "serve 线程 panic")??;
    assert_eq!(relay.state.connection_count(), 0);
    assert!(start.elapsed() < Duration::from_secs(2));
    drop(sockets);
    Ok(())
}

#[test]
fn ordered_relay_roundtrips() -> TResult {
    let relay = start_relay(RelayLimits::default())?;
    let start = Instant::now();
    let mut bridge = WsClient::connect(relay.addr, &relay.bridge_token)?;
    handshake(&mut bridge, &BRIDGE_UUID, "bridge")?;
    let mut phone = WsClient::connect(relay.addr, &relay.phone_token)?;
    handshake(&mut phone, &PHONE_UUID, "phone")?;
    assert_eq!(
        bridge.read_frame()?.ok_or("missing status")?.opcode,
        Opcode::Text
    );
    eprintln!("connect_us={}", start.elapsed().as_micros());
    for size in [512, 65536] {
        let mut payload = vec![0; size];
        payload[..16].copy_from_slice(&PHONE_UUID);
        let mut samples = Vec::new();
        for seq in 0u32..200 {
            payload[16..20].copy_from_slice(&seq.to_be_bytes());
            let start = Instant::now();
            bridge.send(Opcode::Binary, &payload)?;
            let frame = phone.read_frame()?.ok_or("lost request")?;
            assert_eq!(&frame.payload[..16], &BRIDGE_UUID);
            phone.send(Opcode::Binary, &frame.payload)?;
            assert_eq!(bridge.read_frame()?.ok_or("lost reply")?.payload, payload);
            samples.push(start.elapsed().as_micros());
        }
        samples.sort_unstable();
        eprintln!(
            "bytes={size} p50_us={} p95_us={}",
            samples[99], samples[189]
        );
    }
    relay.state.shutdown();
    relay.listener_thread.join().map_err(|_| "serve failed")??;
    Ok(())
}

#[test]
fn bridge_and_relay_deliver_encrypted_worker_result_without_another_request() -> TResult {
    use sidekick_core::{
        bridge::{creds, remote_handler::RemoteHandler},
        frames::{Frame, FrameBody, Hello, ProtocolVersion},
        local_rpc::{
            AgentBackend, HistoryBackend, SessionBackend, TerminalBackend, WorkspaceBackend,
        },
        noise::{peers::PeerStore, session::Session},
        relayclient::{compress::unmarshal_frame_wire, transport::RelayClient},
    };
    struct Backend;
    impl SessionBackend for Backend {}
    impl HistoryBackend for Backend {}
    impl AgentBackend for Backend {}
    impl TerminalBackend for Backend {}
    impl WorkspaceBackend for Backend {}

    let relay = start_relay(RelayLimits::default())?;
    let mut phone = WsClient::connect(relay.addr, &relay.phone_token)?;
    handshake(&mut phone, &PHONE_UUID, "phone")?;
    let dir = std::env::temp_dir().join(format!(
        "relay-kk-{}-{}",
        std::process::id(),
        relay.addr.port()
    ));
    std::fs::create_dir(&dir)?;
    let url = format!("ws://{}", relay.addr);
    let bridge_key = creds::load_or_create_identity(&dir.join("identity.key"))?;
    let phone_key = creds::load_or_create_identity(&dir.join("test-phone.key"))?;
    creds::save_device(
        &dir,
        &creds::DeviceRecord {
            device_id: uuid_from_bytes(&BRIDGE_UUID),
            device_name: "lab".into(),
            relay_url: url.clone(),
            pubkey: bridge_key.pubkey_base64(),
        },
    )?;
    creds::save_credentials(
        &dir,
        &creds::Credentials {
            access_token: relay.bridge_token.clone(),
            ..Default::default()
        },
    )?;
    PeerStore::load(Some(&dir.join("peers.json")))?
        .pin(&uuid_from_bytes(&PHONE_UUID), &phone_key.public_bytes())?;
    let handler = Arc::new(RemoteHandler::new("test", Arc::new(Backend)));
    let bridge = RelayClient::load(dir.clone(), &url, handler)?;
    let (stop, rx) = tokio::sync::oneshot::channel();
    let worker = std::thread::spawn(move || bridge.run(rx));
    let status = phone.read_frame()?.ok_or("missing online event")?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&status.payload)?["online"],
        true
    );
    let session = Session::new_kk(true, &phone_key.private_bytes(), &bridge_key.public_bytes())?;
    let (hello, _) = session.write_handshake(&[])?;
    phone.send(Opcode::Binary, &[BRIDGE_UUID.as_slice(), &hello].concat())?;
    let ack = phone.read_frame()?.ok_or("missing KK")?;
    assert_eq!(&ack.payload[..16], &BRIDGE_UUID);
    assert!(session.read_handshake(&ack.payload[16..])?.1);
    let bodies = [
        FrameBody::Hello(Hello {
            agent: "test".into(),
            capabilities: vec!["chat_identity_v2".into()],
            ..Default::default()
        }),
        FrameBody::ListSessions(sidekick_core::frames::ListSessionsRequest { quotas_only: true }),
    ];
    for (index, body) in bodies.into_iter().enumerate() {
        let id = index as u64 + 1;
        let request = Frame {
            version: ProtocolVersion::V3,
            id,
            reply_to: 0,
            body: Some(body),
        };
        for packet in session.encrypt_frame(&request.encode())? {
            phone.send(Opcode::Binary, &[BRIDGE_UUID.as_slice(), &packet].concat())?;
        }
        let response = phone.read_frame()?.ok_or("missing reply")?;
        let raw = session
            .decrypt_chunk(&response.payload[16..])?
            .ok_or("partial reply")?;
        let frame = unmarshal_frame_wire(&raw)?;
        assert_eq!(frame.reply_to, id);
        assert!(matches!(
            (id, frame.body),
            (1, Some(FrameBody::Hello(_))) | (2, Some(FrameBody::Sessions(_)))
        ));
    }
    drop(stop);
    worker.join().map_err(|_| "bridge failed")??;
    relay.state.shutdown();
    relay.listener_thread.join().map_err(|_| "relay failed")??;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
