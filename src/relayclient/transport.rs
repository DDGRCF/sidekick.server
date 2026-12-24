//! 显式启用的回环 Relay 客户端。只使用已有设备和固定公钥，不创建或覆盖身份。
use super::{client::Backoff, router::Router};
use crate::{
    bridge::{creds, remote_handler::RemoteHandler},
    noise::peers::PeerStore,
    relayhub::{L1Handshake, L1HandshakeAck, uuid_to_bytes},
};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpStream,
    sync::oneshot,
    time::{sleep_until, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
pub(super) type Wire = WebSocketStream<TcpStream>;
const LIMIT: Duration = Duration::from_secs(5);

use std::{
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid relay handshake")
}
fn identity_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid isolated relay identity or endpoint",
    )
}

/// 独立的出站客户端配置，应用会话仅在当前连接内有效。
pub struct RelayClient {
    dir: PathBuf,
    addr: SocketAddr,
    device_id: String,
    key: [u8; 32],
    handler: Arc<RemoteHandler>,
}

impl RelayClient {
    /// 读取已登记的实验身份。仅支持明确指定的本机回环地址。
    ///
    /// # Errors
    /// 配置地址与登记不一致、身份不匹配或缺少凭据时拒绝启动。
    pub fn load(dir: PathBuf, url: &str, handler: Arc<RemoteHandler>) -> io::Result<Self> {
        let endpoint = creds::relay_ws_url(url);
        let addr: SocketAddr = endpoint
            .strip_prefix("ws://")
            .ok_or_else(identity_error)?
            .parse()
            .map_err(|_| identity_error())?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(identity_error());
        }
        let device = creds::load_device(&dir).map_err(|_| identity_error())?;
        if creds::relay_ws_url(&device.relay_url) != endpoint
            || uuid_to_bytes(&device.device_id).is_none()
        {
            return Err(identity_error());
        }
        let path = dir.join("identity.key");
        let identity = creds::load_identity(&path).map_err(|_| identity_error())?;
        if identity.pubkey_base64() != device.pubkey {
            return Err(identity_error());
        }
        let client = Self {
            dir,
            addr,
            device_id: device.device_id,
            key: identity.private_bytes(),
            handler,
        };
        client.token()?;
        client.peers()?;
        Ok(client)
    }

    fn peers(&self) -> io::Result<PeerStore> {
        let peers =
            PeerStore::load(Some(&self.dir.join("peers.json"))).map_err(|_| identity_error())?;
        if !self.dir.join("peers.json").is_file() {
            return Err(identity_error());
        }
        Ok(peers)
    }

    fn token(&self) -> io::Result<String> {
        let token = creds::load_credentials(&self.dir)
            .map_err(|_| identity_error())?
            .access_token;
        if token.is_empty() || token.len() > 16384 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(identity_error());
        }
        Ok(token)
    }

    /// 驱动出站连接。停止或释放发送端会取消当前握手、收发或退避。
    ///
    /// # Errors
    /// 运行时创建失败时返回系统错误。网络断开会在内部退避重连。
    pub fn run(self, stop: oneshot::Receiver<()>) -> io::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (shutdown, stop_tasks) = std::sync::mpsc::sync_channel::<()>(1);
        let handler = self.handler.clone();
        let scheduler = std::thread::Builder::new()
            .name("rig-clock".into())
            .spawn(move || {
                handler.schedule_rig(true);
                while matches!(
                    stop_tasks.recv_timeout(Duration::from_secs(5)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    handler.schedule_rig(false);
                }
            })?;
        rt.block_on(async {
            tokio::select! {_=stop=>{},_=self.reconnect()=>{}}
        });
        drop(shutdown);
        scheduler
            .join()
            .map_err(|_| io::Error::other("Rig scheduler stopped"))?;
        Ok(())
    }

    async fn reconnect(&self) {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(15));
        loop {
            let started = Instant::now();
            if let Err(error) = self.connected().await {
                eprintln!("relay disconnected ({:?})", error.kind());
            }
            let mut jitter = [128];
            let _ = getrandom::fill(&mut jitter);
            let delay =
                backoff.next_delay(started.elapsed(), 0.8 + 0.4 * f64::from(jitter[0]) / 255.0);
            tokio::time::sleep(delay).await;
        }
    }

    async fn login(&self) -> io::Result<Wire> {
        let mut request = format!("ws://{}/ws/device", self.addr)
            .into_client_request()
            .map_err(|_| invalid())?;
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.token()?)
                .parse()
                .map_err(|_| invalid())?,
        );
        let stream = TcpStream::connect(self.addr).await?;
        stream.set_nodelay(true)?;
        let config = WebSocketConfig::default()
            .read_buffer_size(crate::net::READ_BUFFER)
            .write_buffer_size(0)
            .max_frame_size(Some(crate::net::MESSAGE_LIMIT))
            .max_message_size(Some(crate::net::MESSAGE_LIMIT));
        let (mut ws, _) = client_async_with_config(request, stream, Some(config))
            .await
            .map_err(wire_error)?;
        let login = L1Handshake {
            device_id: self.device_id.clone(),
            kind: "bridge".into(),
            protocol_version: 1,
        };
        write(
            &mut ws,
            Message::Text(serde_json::to_string(&login)?.into()),
        )
        .await?;
        let Message::Text(body) = read(&mut ws).await? else {
            return Err(invalid());
        };
        if !serde_json::from_slice::<L1HandshakeAck>(body.as_bytes())?.ok {
            return Err(invalid());
        }
        Ok(ws)
    }

    async fn connected(&self) -> io::Result<()> {
        let peers = self.peers()?;
        let mut ws = timeout(LIMIT, self.login())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        let dispatcher = self.handler.ensure_dispatcher();
        let mut router = Router::new(self.key, peers, self.handler.clone());
        let mut heartbeat = Instant::now() + Duration::from_secs(20);
        let mut idle = Instant::now() + Duration::from_secs(55);
        loop {
            let backlog = router.flush_events(&mut ws).await?;
            let now = Instant::now();
            if now >= idle {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if now >= heartbeat {
                write(&mut ws, Message::Text(r#"{"ping":true}"#.into())).await?;
                heartbeat = Instant::now() + Duration::from_secs(20);
            }
            let mut next = heartbeat.min(idle);
            if let Some(deadline) = dispatcher.deadline() {
                next = next.min(deadline)
            }
            if let Some(deadline) = router.preview_deadline() {
                next = next.min(deadline);
            }
            if router.samples_terminal() {
                next = next.min(now + Duration::from_millis(40))
            }
            // 有积压时让出执行权，允许读侧接收控制帧，不为每批插入固定睡眠。
            tokio::select! {
                _=dispatcher.ready.notified()=>{},
                _=self.handler.rig_changed()=>{},
                _=tokio::task::yield_now(),if backlog=>{},
                _=sleep_until(next.into())=>{},
                message=read(&mut ws)=>{
                    idle=Instant::now()+Duration::from_secs(55);
                    match message?{
                        Message::Binary(bytes)=>router.binary(&mut ws,&bytes).await?,
                        Message::Text(text)=>router.control(text.as_bytes())?,
                        Message::Close(_)=>return Err(io::ErrorKind::ConnectionAborted.into()),
                        Message::Ping(_)|Message::Pong(_)=>{},
                        Message::Frame(_)=>return Err(invalid()),
                    }
                }
            }
        }
    }
}

fn wire_error(error: tokio_tungstenite::tungstenite::Error) -> io::Error {
    match error {
        tokio_tungstenite::tungstenite::Error::Io(e) => e,
        tokio_tungstenite::tungstenite::Error::ConnectionClosed => {
            io::ErrorKind::ConnectionAborted.into()
        }
        _ => invalid(),
    }
}

async fn read(ws: &mut Wire) -> io::Result<Message> {
    ws.next()
        .await
        .ok_or(io::ErrorKind::UnexpectedEof)?
        .map_err(wire_error)
}

pub(super) async fn write(ws: &mut Wire, message: Message) -> io::Result<()> {
    timeout(LIMIT, ws.send(message))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(wire_error)
}
