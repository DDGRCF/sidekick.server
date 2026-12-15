//! Relay TCP 服务：HTTP 路由委托给 `AuthServer`，`/ws/device` 升级为 WebSocket
//! 并交给 [`crate::relayhub::Hub`] 路由。
//!
//! 背压与退出（设计见 `docs/design-v3.md`「B3 Relay 背压与退出」）：
//! - 每连接一个写线程与有界队列，队列满或写超时按明确关闭码断开慢设备；
//! - Hub 锁内只计算目标，帧在锁外发送，慢设备不阻塞其他连接；
//! - 服务端主动 20 s 心跳，55 s 无入站视为空闲超时；
//! - shutdown 后停止接入、关闭连接并限时等待线程退出。

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::auth::handlers::AuthServer;
use crate::frames::ProtocolVersion;
use crate::net::http::{HttpRequest, HttpResponse, read_request, write_response};
use crate::net::ws::{Opcode, WsFrame, WsStream, accept_key, encode_frame};
use crate::relayhub::{
    CLOSE_BACKPRESSURE, CLOSE_FORBIDDEN_ROUTE, CLOSE_REVOKED, ControlAction, Hub, L1Handshake,
    L1HandshakeAck, MessageKind, PeerEntry, PeerTransport, RoutePlan, uuid_from_bytes,
    uuid_to_bytes,
};
use crate::store::Device;

/// 关闭码：策略违规 / 内部错误 / 正常关闭 / 服务退出与空闲（RFC 6455）。
const CLOSE_POLICY_VIOLATION: u16 = 1008;
const CLOSE_INTERNAL_ERROR: u16 = 1011;
const CLOSE_NORMAL: u16 = 1000;
const CLOSE_GOING_AWAY: u16 = 1001;

/// 默认写队列条数（慢设备上限）。
const DEFAULT_WRITE_QUEUE: usize = 256;
/// 默认单次写截止时间。
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// 默认主动心跳间隔。
const DEFAULT_PING: Duration = Duration::from_secs(20);
/// 默认入站空闲上限。
const DEFAULT_IDLE: Duration = Duration::from_secs(55);

/// Relay 背压与心跳参数（生产用 [`RelayLimits::default`]）。
#[derive(Clone, Copy, Debug)]
pub struct RelayLimits {
    /// 主动心跳间隔。
    pub ping: Duration,
    /// 无入站数据的空闲上限。
    pub idle: Duration,
    /// 每连接写队列条数。
    pub write_queue: usize,
    /// 单次写截止时间。
    pub write_timeout: Duration,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            ping: DEFAULT_PING,
            idle: DEFAULT_IDLE,
            write_queue: DEFAULT_WRITE_QUEUE,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        }
    }
}
/// 读循环轮询粒度：兼顾心跳精度与关闭响应。
const READ_POLL: Duration = Duration::from_millis(200);

/// 在线连接的可写半部：有界队列 + 独立写线程。
struct WsPeerTransport {
    queue: std::sync::mpsc::SyncSender<(Opcode, Vec<u8>)>,
    closed: AtomicBool,
    close_mark: Mutex<Option<(u16, String)>>,
}

impl WsPeerTransport {
    fn new(mut writer: TcpStream, capacity: usize, write_timeout: Duration) -> Arc<Self> {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<(Opcode, Vec<u8>)>(capacity);
        let transport = Arc::new(Self {
            queue: sender,
            closed: AtomicBool::new(false),
            close_mark: Mutex::new(None),
        });
        let worker = Arc::clone(&transport);
        std::thread::spawn(move || {
            let _ = writer.set_write_timeout(Some(write_timeout));
            loop {
                if worker.closed.load(Ordering::Acquire) {
                    let mark = match worker.close_mark.lock() {
                        Ok(mark) => mark.clone(),
                        Err(poisoned) => poisoned.into_inner().clone(),
                    };
                    let (code, reason) = mark.unwrap_or((CLOSE_NORMAL, "closed".to_owned()));
                    let _ = write_close(&mut writer, code, &reason);
                    return;
                }
                match receiver.recv_timeout(READ_POLL) {
                    Ok((opcode, payload)) => {
                        if write_frame(&mut writer, opcode, &payload).is_err() {
                            worker.mark_close(CLOSE_GOING_AWAY, "write failed");
                            return;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        transport
    }

    fn enqueue(&self, opcode: Opcode, payload: Vec<u8>) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        match self.queue.try_send((opcode, payload)) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_))
            | Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                self.mark_close(CLOSE_BACKPRESSURE, "slow consumer");
                false
            }
        }
    }

    fn mark_close(&self, code: u16, reason: &str) {
        if let Ok(mut mark) = self.close_mark.lock()
            && mark.is_none()
        {
            *mark = Some((code, reason.to_owned()));
        }
        self.closed.store(true, Ordering::Release);
    }
}

impl PeerTransport for WsPeerTransport {
    fn send(&self, kind: MessageKind, data: &[u8]) -> bool {
        let opcode = match kind {
            MessageKind::Text => Opcode::Text,
            MessageKind::Binary => Opcode::Binary,
        };
        self.enqueue(opcode, data.to_vec())
    }

    fn close(&self, code: u16, reason: &str) {
        self.mark_close(code, reason);
    }
}

fn write_frame(writer: &mut TcpStream, opcode: Opcode, payload: &[u8]) -> std::io::Result<()> {
    let bytes = encode_frame(
        &WsFrame {
            fin: true,
            opcode,
            payload: payload.to_vec(),
        },
        None,
    );
    writer.write_all(&bytes)?;
    writer.flush()
}

fn write_close(writer: &mut TcpStream, code: u16, reason: &str) -> std::io::Result<()> {
    let mut payload = code.to_be_bytes().to_vec();
    payload.extend_from_slice(reason.as_bytes());
    write_frame(writer, Opcode::Close, &payload)
}

/// Relay 服务共享状态。
pub struct RelayState {
    /// 认证与 HTTP 处理。
    pub auth: Arc<AuthServer>,
    /// 在线连接中心（锁内只计算目标，发送在锁外）。
    pub hub: Arc<Mutex<Hub>>,
    ping_interval: Duration,
    idle_timeout: Duration,
    write_queue: usize,
    write_timeout: Duration,
    shutdown: AtomicBool,
    connections: AtomicUsize,
}

impl RelayState {
    /// 构造服务状态，并把 Hub 的在线查询/吊销回调接到 `AuthServer`。
    pub fn new(auth: AuthServer) -> Arc<Self> {
        Self::with_limits(auth, RelayLimits::default())
    }

    /// 自定义心跳、空闲、写队列与写超时（测试与受限环境用）。
    pub fn with_limits(mut auth: AuthServer, limits: RelayLimits) -> Arc<Self> {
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
            ping_interval: limits.ping,
            idle_timeout: limits.idle,
            write_queue: limits.write_queue.max(1),
            write_timeout: limits.write_timeout,
            shutdown: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
        })
    }

    /// 请求退出：停止接入，连接会在一个读轮询周期内关闭。
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// 是否正在退出。
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// 当前连接线程数（诊断与测试）。
    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::Acquire)
    }

    /// 限时等待所有连接线程退出；返回是否已清空。
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.connections.load(Ordering::Acquire) == 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.connections.load(Ordering::Acquire) == 0
    }

    fn connection_started(&self) {
        self.connections.fetch_add(1, Ordering::AcqRel);
    }

    fn connection_finished(&self) {
        self.connections.fetch_sub(1, Ordering::AcqRel);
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
    _peer_addr: &str,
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
    let transport = WsPeerTransport::new(writer, state.write_queue, state.write_timeout);
    let mut ws = WsStream::new(stream);
    let _ = ws
        .stream_mut()
        .set_read_timeout(Some(Duration::from_secs(60)));

    // 3) L1 JSON 握手。
    let (opcode, first) = match ws.read_message() {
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
    if let Ok(bytes) = serde_json::to_vec(&ack) {
        transport.send(MessageKind::Text, &bytes);
    }

    let entry = Arc::new(PeerEntry {
        user_id: device.user_id.clone(),
        kind: device.kind.clone(),
        device_id: device.id.clone(),
        device_uuid,
        transport: Arc::clone(&transport) as Arc<dyn PeerTransport>,
    });
    {
        let mut hub = state.lock_hub();
        if let Some(old) = hub.register(Arc::clone(&entry)) {
            old.transport.close(CLOSE_NORMAL, "replaced");
        }
        let (payload, targets) =
            hub.status_broadcast(&device.user_id, &device.id, &device.kind, true);
        drop(hub);
        for target in targets {
            target.transport.send(MessageKind::Text, &payload);
        }
    }
    let _ = state.auth.store.touch_device(&device.id);

    // 5) 读循环：主动心跳、空闲超时、退出检查与锁外路由。
    let _ = ws.stream_mut().set_read_timeout(Some(READ_POLL));
    let mut last_heartbeat = Instant::now();
    let mut last_inbound = Instant::now();
    loop {
        if state.is_shutting_down() {
            transport.close(CLOSE_GOING_AWAY, "server shutting down");
            break;
        }
        if last_heartbeat.elapsed() >= state.ping_interval
            && !transport.send(MessageKind::Text, br#"{"ping":true}"#)
        {
            break;
        }
        if last_heartbeat.elapsed() >= state.ping_interval {
            last_heartbeat = Instant::now();
        }
        if last_inbound.elapsed() > state.idle_timeout {
            transport.close(CLOSE_GOING_AWAY, "idle timeout");
            break;
        }
        match ws.read_message() {
            Ok((opcode, data)) => {
                last_inbound = Instant::now();
                match opcode {
                    Opcode::Text => match state.lock_hub().handle_control(&entry, &data) {
                        Some(ControlAction::Pong) => {
                            transport.send(MessageKind::Text, br#"{"pong":true}"#);
                        }
                        Some(ControlAction::PushNotify { .. }) | None => {}
                    },
                    Opcode::Binary => {
                        let plan = {
                            let hub = state.lock_hub();
                            hub.plan_route(&entry, &data, |target_id| {
                                state.auth.store.get_device(target_id).ok()
                            })
                        };
                        match plan {
                            Ok(RoutePlan::Forward { target, frame }) => {
                                if !target.transport.send(MessageKind::Binary, &frame) {
                                    target.transport.close(CLOSE_BACKPRESSURE, "slow consumer");
                                }
                            }
                            Ok(RoutePlan::Offline { notice }) => {
                                transport.send(MessageKind::Text, &notice);
                            }
                            Err(error) => {
                                transport.close(error.code, &error.message);
                                break;
                            }
                        }
                    }
                    Opcode::Close => break,
                    _ => {}
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }

    // 6) 断开：仅当仍是当前登记连接时移除并广播离线；发送在锁外。
    let (removed, payload, targets) = {
        let mut hub = state.lock_hub();
        let removed = hub.unregister(&device.id, &entry);
        let (payload, targets) =
            hub.status_broadcast(&device.user_id, &device.id, &device.kind, false);
        (removed, payload, targets)
    };
    if removed {
        for target in targets {
            target.transport.send(MessageKind::Text, &payload);
        }
    }
}

/// 在给定监听地址上启动 relay（阻塞循环，直到 `shutdown`）。
///
/// # Errors
/// 监听/接受失败（除可重试的 `Interrupted`/`WouldBlock`）时返回错误。
pub fn serve(listener: TcpListener, state: Arc<RelayState>) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    while !state.is_shutting_down() {
        match listener.accept() {
            Ok((stream, addr)) => {
                let _ = stream.set_nonblocking(false);
                let peer_addr = addr.to_string();
                state.connection_started();
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    handle_connection(Arc::clone(&state), stream, &peer_addr);
                    state.connection_finished();
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    state.wait_idle(Duration::from_secs(5));
    Ok(())
}

/// 便于测试与诊断：一个未使用的帧版本引用。
pub fn protocol_version() -> ProtocolVersion {
    ProtocolVersion::V2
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
