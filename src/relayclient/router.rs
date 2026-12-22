//! 每条 Relay 连接独占一组已认证的手机会话。密文一旦写失败，调用方必须丢弃连接。
use super::transport::{Wire, write};
use super::{
    client::{ControlText, SessionEvent, SessionManager, TransportOutcome},
    compress::{marshal_frame_wire, unmarshal_frame_wire},
};
use crate::{
    bridge::remote_handler::{RemoteConnection, RemoteHandler},
    frames::Frame,
    noise::{
        peers::PeerStore,
        session::{PACKET_KK, PACKET_TRANSPORT},
    },
    relayhub::{uuid_from_bytes, uuid_to_bytes},
};
use std::{collections::BTreeMap, io, sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::Message;

pub(super) struct Router {
    manager: SessionManager,
    peers: PeerStore,
    handler: Arc<RemoteHandler>,
    active: BTreeMap<String, RemoteConnection>,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "relay protocol error")
}

impl Router {
    pub(super) fn new(key: [u8; 32], peers: PeerStore, handler: Arc<RemoteHandler>) -> Self {
        Self {
            manager: SessionManager::new(key),
            peers,
            handler,
            active: BTreeMap::new(),
        }
    }

    fn remove(&mut self, id: &str) {
        self.active.remove(id);
        self.manager.drop_peer(id);
    }

    pub(super) fn control(&mut self, bytes: &[u8]) -> io::Result<()> {
        let control = ControlText::parse(bytes).ok_or_else(invalid)?;
        for id in control.peers_to_drop() {
            self.remove(&id);
        }
        Ok(())
    }

    pub(super) async fn binary(&mut self, ws: &mut Wire, bytes: &[u8]) -> io::Result<()> {
        let prefix = bytes.get(..16).ok_or_else(invalid)?;
        let id = uuid_from_bytes(prefix.try_into().map_err(|_| invalid())?);
        let packet = &bytes[16..];
        match packet.first().copied() {
            Some(PACKET_KK) => {
                if self.active.len() >= 8 && !self.active.contains_key(&id) {
                    return Ok(());
                }
                // 首次登记可在连接建立后完成。只接受本地固定文件中的密钥。
                if let Some(path) = self.peers.path() {
                    let Ok(current) = PeerStore::load(Some(path)) else {
                        return Ok(());
                    };
                    self.peers = current;
                }
                let outcome = self.manager.handle_kk(&id, packet, &self.peers);
                if outcome.event == SessionEvent::Connected {
                    let reply = outcome.reply.ok_or_else(invalid)?;
                    write(ws, Message::Binary([prefix, &reply].concat().into())).await?;
                    let mut connection = RemoteConnection::new(self.handler.clone(), id.clone());
                    if let (Some(path), Some(pin)) = (self.peers.path(), self.peers.get(&id)) {
                        connection.bind_preview(path, &id, &pin);
                    }
                    self.active.insert(id, connection);
                }
            }
            Some(PACKET_TRANSPORT) => match self.manager.handle_transport(&id, packet) {
                TransportOutcome::Frame(raw) => {
                    let Ok(frame) = unmarshal_frame_wire(&raw) else {
                        self.remove(&id);
                        return Ok(());
                    };
                    let conn = self.active.get_mut(&id).ok_or_else(invalid)?;
                    if let Some(reply) = conn.process_request(frame) {
                        send(&self.manager, ws, &id, reply).await?;
                    }
                }
                TransportOutcome::Desync(_) => self.remove(&id),
                TransportOutcome::Partial | TransportOutcome::UnknownPeer => {}
            },
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn flush_events(&mut self, ws: &mut Wire) -> io::Result<bool> {
        if let Some(dispatcher) = self.handler.dispatcher() {
            let now = std::time::Instant::now();
            for conn in self.active.values_mut() {
                for frame in dispatcher.drain(conn.instance(), now) {
                    conn.push_response(frame);
                }
            }
        }
        let mut backlog = false;
        for (id, conn) in &mut self.active {
            let mut bytes = 0;
            for index in 1..=12 {
                let Some(frame) = conn.next_event(Duration::ZERO).map_err(|_| invalid())? else {
                    break;
                };
                bytes += send(&self.manager, ws, id, frame).await?;
                if bytes >= 256 * 1024 || index == 12 {
                    backlog = true;
                    break;
                }
            }
        }
        Ok(backlog)
    }

    pub(super) fn preview_deadline(&self) -> Option<std::time::Instant> {
        self.active
            .values()
            .filter_map(RemoteConnection::preview_deadline)
            .min()
    }

    pub(super) fn samples_terminal(&self) -> bool {
        self.active.values().any(RemoteConnection::samples_terminal)
    }
}

async fn send(
    manager: &SessionManager,
    ws: &mut Wire,
    id: &str,
    mut frame: Frame,
) -> io::Result<usize> {
    let prefix = uuid_to_bytes(id).ok_or_else(invalid)?;
    let raw = marshal_frame_wire(&mut frame).map_err(|_| invalid())?;
    let mut written = 0;
    for packet in manager.encrypt_frame(id, &raw).map_err(|_| invalid())? {
        let mut bytes = Vec::with_capacity(16 + packet.len());
        bytes.extend_from_slice(&prefix);
        bytes.extend(packet);
        written += bytes.len();
        write(ws, Message::Binary(bytes.into())).await?;
    }
    Ok(written)
}
