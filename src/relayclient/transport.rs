//! 显式启用的回环 Relay 客户端。只使用已有设备和固定公钥，不创建或覆盖身份。
use super::{client::Backoff, router::Router};
use crate::{
    bridge::{creds, remote_handler::RemoteHandler},
    net::ws::{Opcode, WsStream, accept_key},
    noise::peers::PeerStore,
    relayhub::{L1Handshake, L1HandshakeAck, uuid_to_bytes},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::{Arc, mpsc::Receiver},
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

    /// 连接断开时退避重连。发送停止信号或释放发送端均可结束循环。
    pub fn run(self, stop: Receiver<()>) {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(15));
        while matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
            let started = Instant::now();
            match self.connected(&stop) {
                Ok(()) => break,
                Err(e) => eprintln!("relay disconnected ({:?})", e.kind()),
            }
            let mut jitter = [128];
            let _ = getrandom::fill(&mut jitter);
            let delay =
                backoff.next_delay(started.elapsed(), 0.8 + 0.4 * f64::from(jitter[0]) / 255.0);
            if !matches!(
                stop.recv_timeout(delay),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
    }

    fn connected(&self, stop: &Receiver<()>) -> io::Result<()> {
        let peers = self.peers()?;
        let mut ws = upgrade(self.addr, &self.token()?)?;
        let login = L1Handshake {
            device_id: self.device_id.clone(),
            kind: "bridge".into(),
            protocol_version: 1,
        };
        ws.write_message(Opcode::Text, &serde_json::to_vec(&login)?)?;
        let (kind, body) = ws.read_message()?;
        if kind != Opcode::Text || !serde_json::from_slice::<L1HandshakeAck>(&body)?.ok {
            return Err(invalid());
        }
        let mut router = Router::new(self.key, peers, self.handler.clone());
        let mut heartbeat = Instant::now();
        let mut received = heartbeat;
        let mut timeout = 0;
        while matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
            if received.elapsed() > Duration::from_secs(55) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if heartbeat.elapsed() >= Duration::from_secs(20) {
                ws.write_message(Opcode::Text, br#"{"ping":true}"#)?;
                heartbeat = Instant::now();
            }
            let backlog = router.flush_events(&mut ws)?;
            let wait = read_wait_ms(backlog, router.pending(), router.subscribed());
            if wait != timeout {
                ws.stream_mut()
                    .set_read_timeout(Some(Duration::from_millis(wait)))?;
                timeout = wait;
            }
            match ws.read_message() {
                Ok((kind, bytes)) => {
                    received = Instant::now();
                    match kind {
                        Opcode::Binary => router.binary(&mut ws, &bytes)?,
                        Opcode::Text => router.control(&bytes)?,
                        Opcode::Close => return Err(io::ErrorKind::ConnectionAborted.into()),
                        _ => return Err(invalid()),
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        let _ = ws.close(1000, "stopping");
        Ok(())
    }
}

fn upgrade(addr: SocketAddr, token: &str) -> io::Result<WsStream> {
    let limit = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&addr, limit)?;
    stream.set_write_timeout(Some(limit))?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_nodelay(true)?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| invalid())?;
    let key = STANDARD.encode(nonce);
    write!(
        stream,
        "GET /ws/device HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\nAuthorization: Bearer {token}\r\n\r\n"
    )?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 2048];
    let started = Instant::now();
    let end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 || started.elapsed() > limit {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if bytes.len() > 16384 {
            return Err(invalid());
        }
    };
    let mut lines = std::str::from_utf8(&bytes[..end])
        .map_err(|_| invalid())?
        .lines();
    let status = lines.next().ok_or_else(invalid)?;
    if !status.starts_with("HTTP/1.1 101 ") {
        return Err(invalid());
    }
    let header = |name: &str| {
        lines
            .clone()
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
            .unwrap_or_default()
    };
    if header("Sec-WebSocket-Accept") != accept_key(&key)
        || !header("Upgrade").eq_ignore_ascii_case("websocket")
        || !header("Connection").eq_ignore_ascii_case("upgrade")
    {
        return Err(invalid());
    }
    Ok(WsStream::client(stream, bytes.split_off(end)))
}

// 慢请求在工作线程上完成，不能等新入站帧或空闲超时才回送。
fn read_wait_ms(backlog: bool, pending: bool, subscribed: bool) -> u64 {
    if backlog {
        1
    } else if pending {
        8
    } else if subscribed {
        40
    } else {
        500
    }
}

#[test]
fn pending_history_never_uses_idle_wait() {
    assert_eq!(read_wait_ms(false, true, false), 8);
    assert_eq!(read_wait_ms(false, true, true), 8);
    assert_eq!(read_wait_ms(true, false, true), 1);
    assert_eq!(read_wait_ms(false, false, false), 500);
}
