//! Relay TCP 服务：HTTP 路由委托给 `AuthServer`，`/ws/device` 升级为 WebSocket
//! 并交给 [`crate::relayhub::Hub`] 路由（对照 `cmd/sidekick-relay/main.go` 与
//! `relayhub.ServeGin`）。

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auth::handlers::AuthServer;
use crate::frames::ProtocolVersion;
use crate::net::http::{HttpRequest, HttpResponse, read_request, write_response};
use crate::net::ws::{Opcode, WsFrame, WsStream, accept_key, encode_frame};
use crate::relayhub::{
    CLOSE_BACKPRESSURE, CLOSE_FORBIDDEN_ROUTE, CLOSE_REVOKED, Hub, L1Handshake, L1HandshakeAck,
    MessageKind, PeerEntry, PeerTransport, uuid_from_bytes, uuid_to_bytes,
};
use crate::store::Device;

/// 关闭码：策略违规 / 内部错误（RFC 6455）。
const CLOSE_POLICY_VIOLATION: u16 = 1008;
const CLOSE_INTERNAL_ERROR: u16 = 1011;
const CLOSE_NORMAL: u16 = 1000;
/// 同时处理的 TCP 连接上限，避免对端连接耗尽线程与栈内存。
const MAX_ACTIVE_CONNECTIONS: usize = 64;

/// 已接纳连接持有的配额，线程退出或 panic 时自动归还。
struct ConnectionPermit(Arc<AtomicUsize>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 在线连接的可写半部（WS 写帧，服务端不掩码）。
struct WsPeerTransport {
    writer: Mutex<TcpStream>,
}

impl WsPeerTransport {
    fn write_frame(&self, opcode: Opcode, payload: &[u8]) -> bool {
        let bytes = encode_frame(
            &WsFrame {
                fin: true,
                opcode,
                payload: payload.to_vec(),
            },
            None,
        );
        let Ok(mut writer) = self.writer.lock() else {
            return false;
        };
        let sent = writer.write_all(&bytes).is_ok();
        if !sent || opcode == Opcode::Close {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
        sent
    }
}

impl PeerTransport for WsPeerTransport {
    fn send(&self, kind: MessageKind, data: &[u8]) -> bool {
        let opcode = match kind {
            MessageKind::Text => Opcode::Text,
            MessageKind::Binary => Opcode::Binary,
        };
        self.write_frame(opcode, data)
    }

    fn close(&self, code: u16, reason: &str) {
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(reason.as_bytes());
        self.write_frame(Opcode::Close, &payload);
    }
}

/// Relay 服务共享状态。
pub struct RelayState {
    /// 认证与 HTTP 处理。
    pub auth: Arc<AuthServer>,
    /// 在线连接中心。
    pub hub: Arc<Mutex<Hub>>,
}

impl RelayState {
    /// 构造服务状态，并把 Hub 的在线查询/吊销回调接到 `AuthServer`。
    pub fn new(mut auth: AuthServer) -> Arc<Self> {
        let hub = Arc::new(Mutex::new(Hub::new()));
        let hub_for_online = Arc::clone(&hub);
        auth.is_device_online = Some(Arc::new(move |device_id: &str| {
            match hub_for_online.lock() {
                Ok(hub) => hub.is_online(device_id),
                Err(poisoned) => poisoned.into_inner().is_online(device_id),
            }
        }));
        let hub_for_revoke = Arc::clone(&hub);
        auth.on_device_revoked = Some(Arc::new(move |device_id: &str| {
            match hub_for_revoke.lock() {
                Ok(mut hub) => {
                    hub.revoke_device(device_id);
                }
                Err(poisoned) => {
                    poisoned.into_inner().revoke_device(device_id);
                }
            }
        }));
        Arc::new(Self {
            auth: Arc::new(auth),
            hub,
        })
    }

    fn lock_hub(&self) -> std::sync::MutexGuard<'_, Hub> {
        match self.hub.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// 构造 WS 升级应答（101）。
fn upgrade_response() -> HttpResponse {
    HttpResponse {
        status: 101,
        headers: vec![
            ("Upgrade".to_owned(), "websocket".to_owned()),
            ("Connection".to_owned(), "Upgrade".to_owned()),
        ],
        body: Vec::new(),
    }
}

/// 处理一个已接受的 TCP 连接（阻塞直到连接结束）。
pub fn handle_connection(state: Arc<RelayState>, mut stream: TcpStream, peer_addr: &str) {
    if stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .is_err()
    {
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(_) => {
            let response = HttpResponse::text(400, "bad request");
            let _ = write_response(&mut stream, &response);
            return;
        }
    };
    if request.path == "/ws/device" {
        handle_websocket(state, stream, request, peer_addr);
        return;
    }
    if request.method.eq_ignore_ascii_case("GET") && request.path == "/healthz" {
        let _ = write_response(&mut stream, &HttpResponse::text(200, "ok"));
        return;
    }
    let response = state.auth.handle(&request, peer_addr);
    let _ = write_response(&mut stream, &response);
}

fn is_websocket_upgrade(request: &HttpRequest) -> bool {
    let upgrade = request
        .header("upgrade")
        .map(|value| value.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    upgrade && request.header("sec-websocket-key").is_some()
}

fn handle_websocket(
    state: Arc<RelayState>,
    mut stream: TcpStream,
    request: HttpRequest,
    peer_addr: &str,
) {
    // 1) 鉴权：必须登录且有设备凭证。
    let Some(context) = state.auth.authenticate_user(&request) else {
        let response = HttpResponse::text(401, "unauthorized");
        let _ = write_response(&mut stream, &response);
        return;
    };
    if context.device_id.is_empty() {
        let response = HttpResponse::text(403, "device required");
        let _ = write_response(&mut stream, &response);
        return;
    }
    let device = match state.auth.store.get_device(&context.device_id) {
        Ok(device) if device.revoked_at.is_none() && device.user_id == context.user.id => device,
        _ => {
            let response = HttpResponse::text(401, "device revoked");
            let _ = write_response(&mut stream, &response);
            return;
        }
    };
    if !is_websocket_upgrade(&request) {
        let response = HttpResponse::text(400, "expected websocket upgrade");
        let _ = write_response(&mut stream, &response);
        return;
    }
    let Some(key) = request.header("sec-websocket-key").map(str::to_owned) else {
        let response = HttpResponse::text(400, "missing websocket key");
        let _ = write_response(&mut stream, &response);
        return;
    };

    // 2) 101 升级应答。
    let mut headers = upgrade_response();
    headers
        .headers
        .push(("Sec-WebSocket-Accept".to_owned(), accept_key(&key)));
    if write_response(&mut stream, &headers).is_err() {
        return;
    }
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let transport: Arc<WsPeerTransport> = Arc::new(WsPeerTransport {
        writer: Mutex::new(writer),
    });
    let mut ws = WsStream::new(stream);
    let _ = ws
        .stream_mut()
        .set_read_timeout(Some(Duration::from_secs(60)));

    // 心跳和中继数据共享同一写锁，避免并行写半帧。
    let pong = |_: &mut WsStream, data: &[u8]| {
        if transport.write_frame(Opcode::Pong, data) {
            Ok(())
        } else {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    };
    // 3) L1 JSON 握手。
    let (opcode, first) = match ws.read_with_pong(pong) {
        Ok(message) => message,
        Err(_) => return,
    };
    if opcode != Opcode::Text {
        transport.close(CLOSE_POLICY_VIOLATION, "expected L1 JSON handshake");
        return;
    }
    let Some(claimed) = serde_json::from_slice::<L1Handshake>(&first).ok() else {
        transport.close(CLOSE_POLICY_VIOLATION, "invalid L1 handshake");
        return;
    };
    if Hub::validate_handshake(&claimed, &device.id, &device.kind).is_err() {
        transport.close(CLOSE_POLICY_VIOLATION, "invalid L1 handshake");
        return;
    }
    let Some(device_uuid) = uuid_to_bytes(&device.id) else {
        transport.close(CLOSE_INTERNAL_ERROR, "invalid device uuid");
        return;
    };

    // 4) 先发 ack（含配对设备），再登记，避免二进制帧抢在 ack 前。
    let devices = state
        .auth
        .store
        .list_devices_by_user(&device.user_id)
        .unwrap_or_default();
    let paired = {
        let hub = state.lock_hub();
        Hub::paired_devices(&devices, &device.kind, |id| hub.is_online(id))
    };
    let ack = L1HandshakeAck {
        ok: true,
        paired_devices: paired,
    };
    let Ok(bytes) = serde_json::to_vec(&ack) else {
        return;
    };
    if !transport.send(MessageKind::Text, &bytes) {
        return;
    }

    let entry = Arc::new(PeerEntry {
        user_id: device.user_id.clone(),
        kind: device.kind.clone(),
        device_id: device.id.clone(),
        device_uuid,
        transport: transport.clone(),
    });
    {
        let mut hub = state.lock_hub();
        if let Some(old) = hub.register(Arc::clone(&entry)) {
            old.transport.close(CLOSE_NORMAL, "replaced");
        }
        hub.broadcast_status(&device.user_id, &device.id, &device.kind, true);
    }
    let _ = state.auth.store.touch_device(&device.id);

    // 5) 读循环。
    while let Ok((opcode, data)) = ws.read_with_pong(pong) {
        match opcode {
            Opcode::Text => match state.lock_hub().handle_control(&entry, &data) {
                Some(crate::relayhub::ControlAction::Pong) => {
                    transport.send(MessageKind::Text, br#"{"pong":true}"#);
                }
                Some(crate::relayhub::ControlAction::PushNotify { .. }) | None => {}
            },
            Opcode::Binary => {
                let routed = {
                    let hub = state.lock_hub();
                    hub.route_binary(&entry, &data, |target_id| {
                        state.auth.store.get_device(target_id).ok()
                    })
                };
                if let Err(error) = routed {
                    transport.close(error.code, &error.message);
                    break;
                }
            }
            Opcode::Close => break,
            _ => {}
        }
    }

    // 6) 断开：仅当仍是当前登记连接时移除并广播离线。
    let removed = {
        let mut hub = state.lock_hub();
        let removed = hub.unregister(&device.id, &entry);
        if removed {
            hub.broadcast_status(&device.user_id, &device.id, &device.kind, false);
        }
        removed
    };
    let _ = removed;
    let _ = peer_addr;
}

/// 在给定监听地址上启动 relay（阻塞循环）。返回实际监听地址便于测试。
///
/// # Errors
/// 绑定失败时返回 `std::io::Error`。
pub fn serve(listener: TcpListener, state: Arc<RelayState>) -> std::io::Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let permit = active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_ACTIVE_CONNECTIONS).then_some(count + 1)
            })
            .ok()
            .map(|_| ConnectionPermit(Arc::clone(&active)));
        let Some(permit) = permit else {
            reject_over_capacity(stream);
            continue;
        };
        let peer_addr = stream
            .peer_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_default();
        let state = Arc::clone(&state);
        let result = std::thread::Builder::new()
            .name("sidekick-relay-connection".to_owned())
            .spawn(move || {
                let _permit = permit;
                handle_connection(state, stream, &peer_addr);
            });
        // `spawn` 失败时闭包被丢弃，捕获的配额由 RAII 自动归还。
        result?;
    }
    Ok(())
}

/// 以空 503 响应拒绝超额连接，避免保留其 socket 或创建线程。
fn reject_over_capacity(mut stream: TcpStream) {
    let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
    );
    let _ = stream.flush();
}

/// 便于测试与诊断：一个未使用的帧版本引用。
pub fn protocol_version() -> ProtocolVersion {
    ProtocolVersion::V3
}

/// 设备列为在线/离线的便捷封装（测试用）。
pub fn device_is_online(state: &RelayState, device_id: &str) -> bool {
    state.lock_hub().is_online(device_id)
}

/// 校验 `Hub::route_binary` 的错误码常量在本模块可见（避免未使用告警）。
pub fn error_codes() -> [u16; 3] {
    [CLOSE_REVOKED, CLOSE_FORBIDDEN_ROUTE, CLOSE_BACKPRESSURE]
}

/// 从 L2 帧前缀解析目标设备 id 文本（诊断用）。
pub fn l2_target(data: &[u8]) -> Option<String> {
    if data.len() < 17 {
        return None;
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&data[..16]);
    Some(uuid_from_bytes(&uuid))
}

/// 读取设备记录（测试用；保持 [`Device`] 类型在本模块引用）。
pub fn lookup_device(state: &RelayState, device_id: &str) -> Option<Device> {
    state.auth.store.get_device(device_id).ok()
}
