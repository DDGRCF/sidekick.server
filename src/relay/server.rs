//! Tokio 驱动的 HTTP/1 服务。一个连接许可覆盖 HTTP、升级和整个设备生命周期。
use super::device;
use crate::{
    auth::handlers::AuthServer,
    net::http::{HttpRequest, HttpResponse},
    relayhub::Hub,
    store::Device,
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::{FromRequestParts, Request, State, WebSocketUpgrade},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    time::timeout,
};
const MAX_CONNECTIONS: usize = 1024;
const MAX_BODY_BYTES: usize = 8 << 20;
const BODY_BUDGET: usize = 32 << 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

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
/// Relay 服务共享状态。
pub struct RelayState {
    /// 认证与 HTTP 处理。
    pub auth: Arc<AuthServer>,
    /// 在线连接中心（锁内只计算目标，发送在锁外）。
    pub hub: Arc<Mutex<Hub>>,
    pub(super) ping_interval: Duration,
    pub(super) idle_timeout: Duration,
    pub(super) write_queue: usize,
    pub(super) write_timeout: Duration,
    shutdown: watch::Sender<bool>,
    slots: Arc<Semaphore>,
    jobs: Arc<Semaphore>,
    bodies: Arc<Semaphore>,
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
            write_queue: limits.write_queue.clamp(1, 4096),
            write_timeout: limits.write_timeout,
            shutdown: watch::channel(false).0,
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            jobs: Arc::new(Semaphore::new(16)),
            bodies: Arc::new(Semaphore::new(BODY_BUDGET)),
        })
    }

    /// 通知监听器和所有连接退出，重复调用安全。
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }
    /// 已请求停止接入。
    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }
    /// 包含尚未完成 HTTP 握手的连接数。
    pub fn connection_count(&self) -> usize {
        MAX_CONNECTIONS - self.slots.available_permits()
    }

    pub(super) async fn stopped(&self) {
        let mut rx = self.shutdown.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }

    pub(super) fn lock_hub(&self) -> std::sync::MutexGuard<'_, Hub> {
        self.hub.lock().unwrap_or_else(|e| e.into_inner())
    }

    // 即使上层超时取消，阻塞任务仍持有许可直到真正退出，防止堆积。
    pub(super) async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&AuthServer) -> T + Send + 'static,
    ) -> Option<T> {
        let permit = self.jobs.clone().try_acquire_owned().ok()?;
        let auth = self.auth.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(&auth)
        })
        .await
        .ok()
    }
}

struct Connection {
    _permit: OwnedSemaphorePermit,
    address: std::net::SocketAddr,
}

fn response(reply: HttpResponse) -> Response {
    let mut builder = Response::builder().status(reply.status);
    for (key, value) in reply.headers {
        builder = builder.header(key, value);
    }
    builder
        .body(Body::from(reply.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn authenticate(auth: &AuthServer, request: &HttpRequest) -> Result<Device, StatusCode> {
    let context = auth
        .authenticate_user(request)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if context.device_id.is_empty() {
        return Err(StatusCode::FORBIDDEN);
    }
    auth.store
        .get_device(&context.device_id)
        .ok()
        .filter(|d| d.revoked_at.is_none() && d.user_id == context.user.id)
        .ok_or(StatusCode::UNAUTHORIZED)
}

// 读取前预留整个请求体。无长度声明时按单请求上限收费，实际读取也使用同一上限。
fn reserve_body(
    budget: &Arc<Semaphore>,
    body: &Body,
) -> Result<(usize, OwnedSemaphorePermit), StatusCode> {
    use hyper::body::Body as _;
    let size = body.size_hint().upper().unwrap_or(MAX_BODY_BYTES as u64);
    if size > MAX_BODY_BYTES as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let permit = budget
        .clone()
        .try_acquire_many_owned(size as u32)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((size as usize, permit))
}

async fn dispatch(
    State(state): State<Arc<RelayState>>,
    Extension(connection): Extension<Arc<Connection>>,
    request: Request,
) -> Result<Response, StatusCode> {
    let (mut parts, body) = request.into_parts();
    let mut headers = std::collections::BTreeMap::new();
    for (name, value) in &parts.headers {
        let value = value.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        if headers.insert(name.to_string(), value.to_owned()).is_some() && name == "authorization" {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let (size, reservation) = reserve_body(&state.bodies, &body)?;
    let request = HttpRequest {
        method: parts.method.to_string(),
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().unwrap_or_default().to_owned(),
        headers,
        body: to_bytes(body, size)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?
            .into(),
    };
    if request.path != "/ws/device" {
        return state
            .blocking(move |auth| {
                let _reservation = reservation;
                auth.handle(&request, &connection.address.to_string())
            })
            .await
            .map(response)
            .ok_or(StatusCode::SERVICE_UNAVAILABLE);
    }
    let device = state
        .blocking(move |auth| {
            let _reservation = reservation;
            authenticate(auth, &request)
        })
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)??;
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(upgrade
        .read_buffer_size(crate::net::READ_BUFFER)
        .write_buffer_size(0)
        .max_frame_size(crate::net::MESSAGE_LIMIT)
        .max_message_size(crate::net::MESSAGE_LIMIT)
        .on_upgrade(move |socket| async move {
            let _connection = connection;
            device::run(state, device, socket).await;
        }))
}

async fn listen(listener: TcpListener, state: Arc<RelayState>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let app = Router::new().fallback(dispatch).with_state(state.clone());
    let accept = async {
        loop {
            let (stream, address) = match listener.accept().await {
                Ok(pair) => pair,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let Ok(permit) = state.slots.clone().try_acquire_owned() else {
                continue;
            };
            let _ = stream.set_nodelay(true);
            let connection = Arc::new(Connection {
                _permit: permit,
                address,
            });
            let service = TowerToHyperService::new(app.clone().layer(Extension(connection)));
            let state = state.clone();
            tokio::spawn(async move {
                let http = hyper::server::conn::http1::Builder::new()
                    .max_buf_size(64 * 1024)
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades();
                tokio::select! { _=state.stopped()=>{}, _=timeout(HTTP_TIMEOUT,http)=>{} }
            });
        }
    };
    tokio::select! { _=state.stopped()=>{}, result=accept=>return result }
    drop(listener);
    let _ = timeout(
        Duration::from_secs(5),
        state.slots.acquire_many(MAX_CONNECTIONS as u32),
    )
    .await;
    Ok(())
}

/// 在传入的 TCP 监听器运行 Relay，停机时最多等待五秒排空连接。
///
/// # Errors
/// 返回运行时初始化、监听器配置或接入错误。
pub fn serve(listener: TcpListener, state: Arc<RelayState>) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .build()?;
    let result = runtime.block_on(listen(listener, state));
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// 查询设备是否仍登记在当前 Hub。
pub fn device_is_online(state: &RelayState, device_id: &str) -> bool {
    state.lock_hub().is_online(device_id)
}

#[test]
fn body_budget_reserved_before_buffering() -> Result<(), StatusCode> {
    let budget = Arc::new(Semaphore::new(4));
    let body = Body::from("test");
    let (_, permit) = reserve_body(&budget, &body)?;
    assert!(matches!(
        reserve_body(&budget, &body),
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    assert!(reserve_body(&budget, &Body::empty()).is_ok());
    drop(permit);
    assert_eq!(budget.available_permits(), 4);
    Ok(())
}
