//! 每条 Relay 连接独占一组已认证的手机会话。密文一旦写失败，调用方必须丢弃连接。
use super::{
    client::{ControlText, SessionEvent, SessionManager, TransportOutcome},
    compress::{marshal_frame_wire, unmarshal_frame_wire},
};
use crate::{
    bridge::remote_handler::{RemoteConnection, RemoteHandler},
    frames::Frame,
    net::ws::{Opcode, WsStream},
    noise::{
        peers::PeerStore,
        session::{PACKET_KK, PACKET_TRANSPORT},
    },
    relayhub::{uuid_from_bytes, uuid_to_bytes},
};
use std::{collections::BTreeMap, io, sync::Arc, time::Duration};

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
        handler.ensure_dispatcher();
        Self {
            manager: SessionManager::new(key),
            peers,
            handler,
            active: BTreeMap::new(),
        }
    }

    fn remove(&mut self, id: &str) {
        if let Some(conn) = self.active.remove(id)
            && let Some(dispatcher) = self.handler.dispatcher()
        {
            dispatcher.cancel_instance(conn.instance());
        }
        self.manager.drop_peer(id);
    }

    pub(super) fn control(&mut self, bytes: &[u8]) -> io::Result<()> {
        let control = ControlText::parse(bytes).ok_or_else(invalid)?;
        for id in control.peers_to_drop() {
            self.remove(&id);
        }
        Ok(())
    }

    pub(super) fn binary(&mut self, ws: &mut WsStream, bytes: &[u8]) -> io::Result<()> {
        let prefix = bytes.get(..16).ok_or_else(invalid)?;
        let id = uuid_from_bytes(prefix.try_into().map_err(|_| invalid())?);
        let packet = &bytes[16..];
        match packet.first().copied() {
            Some(PACKET_KK) => {
                if self.active.len() >= 8 && !self.active.contains_key(&id) {
                    return Ok(());
                }
                let outcome = self.manager.handle_kk(&id, packet, &self.peers);
                if outcome.event == SessionEvent::Connected {
                    let reply = outcome.reply.ok_or_else(invalid)?;
                    ws.write_message(Opcode::Binary, &[prefix, &reply].concat())?;
                    self.active
                        .insert(id.clone(), RemoteConnection::new(self.handler.clone(), id));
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
                        send(&self.manager, ws, &id, reply)?;
                    }
                }
                TransportOutcome::Desync(_) => self.remove(&id),
                TransportOutcome::Partial | TransportOutcome::UnknownPeer => {}
            },
            _ => {}
        }
        Ok(())
    }

    pub(super) fn flush_events(&mut self, ws: &mut WsStream) -> io::Result<bool> {
        if let Some(dispatcher) = self.handler.dispatcher() {
            let now = std::time::Instant::now();
            for conn in self.active.values_mut() {
                for frame in dispatcher.drain(conn.instance(), now) {
                    conn.push_response(frame);
                }
            }
        }
        let mut sent = false;
        for (id, conn) in &mut self.active {
            if let Some(frame) = conn.next_event(Duration::ZERO).map_err(|_| invalid())? {
                send(&self.manager, ws, id, frame)?;
                sent = true;
            }
        }
        Ok(sent)
    }

    pub(super) fn subscribed(&self) -> bool {
        self.active
            .values()
            .any(RemoteConnection::has_subscriptions)
    }
}

fn send(manager: &SessionManager, ws: &mut WsStream, id: &str, mut frame: Frame) -> io::Result<()> {
    let prefix = uuid_to_bytes(id).ok_or_else(invalid)?;
    let raw = marshal_frame_wire(&mut frame).map_err(|_| invalid())?;
    for packet in manager.encrypt_frame(id, &raw).map_err(|_| invalid())? {
        let mut bytes = Vec::with_capacity(16 + packet.len());
        bytes.extend_from_slice(&prefix);
        bytes.extend(packet);
        ws.write_message(Opcode::Binary, &bytes)?;
    }
    Ok(())
}
