//! 一个设备由一个异步任务持有。关闭通知独立于数据队列，队列满也能主动断开。
use super::server::RelayState;
use crate::{
    relayhub::{
        CLOSE_BACKPRESSURE, ControlAction, Hub, L1Handshake, L1HandshakeAck, MessageKind,
        PeerEntry, PeerTransport, RoutePlan, uuid_to_bytes,
    },
    store::Device,
};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    time::{Instant, sleep_until, timeout},
};

const QUEUE_BYTES: usize = 4 * 1024 * 1024;
type Packet = (Message, OwnedSemaphorePermit);

struct Transport {
    queue: mpsc::Sender<Packet>,
    budget: Arc<Semaphore>,
    close: watch::Sender<Option<CloseFrame>>,
}

fn close(code: u16, reason: &str) -> CloseFrame {
    CloseFrame {
        code,
        reason: reason.to_owned().into(),
    }
}

impl Transport {
    fn new(capacity: usize) -> (Arc<Self>, mpsc::Receiver<Packet>) {
        let (queue, rx) = mpsc::channel(capacity);
        (
            Arc::new(Self {
                queue,
                budget: Arc::new(Semaphore::new(QUEUE_BYTES)),
                close: watch::channel(None).0,
            }),
            rx,
        )
    }
    fn enqueue(&self, message: Message, len: usize) -> bool {
        if self.close.borrow().is_some() {
            return false;
        }
        if let Ok(size) = u32::try_from(len)
            && let Ok(permit) = self.budget.clone().try_acquire_many_owned(size)
            && self.queue.try_send((message, permit)).is_ok()
        {
            return true;
        }
        self.close(CLOSE_BACKPRESSURE, "slow consumer");
        false
    }
}

impl PeerTransport for Transport {
    fn forward(&self, data: Vec<u8>) -> bool {
        let len = data.len();
        self.enqueue(Message::Binary(data.into()), len)
    }
    fn send(&self, kind: MessageKind, data: &[u8]) -> bool {
        match kind {
            MessageKind::Binary => self.forward(data.to_vec()),
            MessageKind::Text => match std::str::from_utf8(data) {
                Ok(text) => self.enqueue(Message::Text(text.to_owned().into()), data.len()),
                Err(_) => false,
            },
        }
    }
    fn close(&self, code: u16, reason: &str) {
        self.close.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(close(code, reason));
            true
        });
    }
}

struct Handshake<'a> {
    state: &'a RelayState,
    id: String,
    ticket: Arc<()>,
}
impl Drop for Handshake<'_> {
    fn drop(&mut self) {
        self.state
            .lock_hub()
            .finish_handshake(&self.id, std::mem::take(&mut self.ticket));
    }
}

struct Registration<'a> {
    state: &'a RelayState,
    entry: Arc<PeerEntry>,
}
impl Registration<'_> {
    fn publish(&self, ticket: Option<&Arc<()>>) -> bool {
        let online = ticket.is_some();
        let entry = &self.entry;
        let (payload, targets) = {
            let mut hub = self.state.lock_hub();
            if let Some(ticket) = ticket {
                if !hub.current_handshake(&entry.device_id, ticket) {
                    return false;
                }
                if let Some(old) = hub.register(entry.clone()) {
                    old.transport.close(1000, "replaced");
                }
            } else if !hub.unregister(&entry.device_id, entry) {
                return false;
            }
            hub.status_broadcast(&entry.user_id, &entry.device_id, &entry.kind, online)
        };
        for target in targets {
            target.transport.send(MessageKind::Text, &payload);
        }
        true
    }
}
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.publish(None);
    }
}

async fn handshake(
    state: &RelayState,
    device: &Device,
    ws: &mut WebSocket,
) -> Result<[u8; 16], CloseFrame> {
    let Some(Ok(Message::Text(text))) = ws.recv().await else {
        return Err(close(1008, "expected L1 JSON handshake"));
    };
    let invalid = || close(1008, "invalid L1 handshake");
    let claimed = serde_json::from_slice::<L1Handshake>(text.as_bytes()).map_err(|_| invalid())?;
    Hub::validate_handshake(&claimed, &device.id, &device.kind).map_err(|_| invalid())?;
    let uuid = uuid_to_bytes(&device.id).ok_or_else(invalid)?;
    let user = device.user_id.clone();
    let id = device.id.clone();
    let devices = state
        .blocking(move |auth| {
            let current = auth.store.get_device(&id).ok()?;
            if current.revoked_at.is_some() || current.user_id != user {
                return None;
            }
            let _ = auth.store.touch_device(&id);
            auth.store.list_devices_by_user(&user).ok()
        })
        .await
        .flatten()
        .ok_or_else(|| close(1011, "device lookup failed"))?;
    let paired_devices = {
        let hub = state.lock_hub();
        Hub::paired_devices(&devices, &device.kind, |id| hub.is_online(id))
    };
    let ack = serde_json::to_string(&L1HandshakeAck {
        ok: true,
        paired_devices,
    })
    .map_err(|_| invalid())?;
    if !matches!(
        timeout(state.write_timeout, ws.send(Message::Text(ack.into()))).await,
        Ok(Ok(()))
    ) {
        return Err(close(1011, "ack failed"));
    }
    Ok(uuid)
}

async fn route(
    state: &RelayState,
    sender: &PeerEntry,
    data: axum::body::Bytes,
) -> Result<(), CloseFrame> {
    let plan = state
        .lock_hub()
        .plan_route(sender, &data)
        .map_err(|e| close(e.code, &e.message))?;
    match plan {
        RoutePlan::Forward(target) => {
            let mut frame = Vec::from(data);
            frame[..16].copy_from_slice(&sender.device_uuid);
            target.transport.forward(frame);
        }
        RoutePlan::Lookup(id) => {
            let key = id.clone();
            let device = state
                .blocking(move |auth| auth.store.get_device(&key).ok())
                .await
                .ok_or_else(|| close(1013, "busy"))?;
            let notice =
                Hub::offline_notice(sender, &id, device).map_err(|e| close(e.code, &e.message))?;
            sender.transport.send(MessageKind::Text, &notice);
        }
    }
    Ok(())
}

async fn exchange(
    state: &RelayState,
    device: Device,
    ws: &mut WebSocket,
    device_uuid: [u8; 16],
    pending: Handshake<'_>,
) -> Option<CloseFrame> {
    let (transport, mut rx) = Transport::new(state.write_queue);
    let mut closing = transport.close.subscribe();
    let entry = Arc::new(PeerEntry {
        user_id: device.user_id,
        kind: device.kind,
        device_id: device.id,
        device_uuid,
        transport,
    });
    let registration = Registration {
        state,
        entry: entry.clone(),
    };
    if !registration.publish(Some(&pending.ticket)) {
        return Some(close(crate::relayhub::CLOSE_REVOKED, "device revoked"));
    }
    drop(pending);
    let mut ping = Instant::now() + state.ping_interval;
    let mut idle = Instant::now() + state.idle_timeout;
    loop {
        if let Some(mark) = closing.borrow().clone() {
            return Some(mark);
        }
        let outgoing = tokio::select! {
            _=closing.changed()=>return closing.borrow().clone(),
            _=sleep_until(idle)=>return Some(close(1001,"idle timeout")),
            _=sleep_until(ping)=>{
                ping=Instant::now()+state.ping_interval;
                (Message::Text(r#"{"ping":true}"#.into()),None)
            }
            packet=rx.recv()=>{
                let (message,permit)=packet?;
                (message,Some(permit))
            }
            incoming=ws.recv()=>{
                idle=Instant::now()+state.idle_timeout;
                match incoming?.ok()? {
                    Message::Close(_)=>return None,
                    Message::Binary(data)=>{
                        if let Err(mark)=route(state,&entry,data).await{return Some(mark)}
                    }
                    Message::Text(text)=>{
                        if let Some(ControlAction::Pong)=state.lock_hub().handle_control(&entry,text.as_bytes()){
                            entry.transport.send(MessageKind::Text,br#"{"pong":true}"#);
                        }
                    }
                    Message::Ping(_)|Message::Pong(_)=>{}
                }
                continue
            }
        };
        if !matches!(
            timeout(state.write_timeout, ws.send(outgoing.0)).await,
            Ok(Ok(()))
        ) {
            return None;
        }
    }
}

pub(super) async fn run(state: Arc<RelayState>, device: Device, mut ws: WebSocket) {
    let result = tokio::select! {
        _=state.stopped()=>Some(close(1001,"server shutting down")),
        mark=async{
            let pending=Handshake{state:&state,id:device.id.clone(),ticket:state.lock_hub().start_handshake(&device.id)};
            match timeout(Duration::from_secs(60),handshake(&state,&device,&mut ws)).await{
                Ok(Ok(uuid))=>exchange(&state,device,&mut ws,uuid,pending).await,
                Ok(Err(mark))=>Some(mark),
                Err(_)=>Some(close(1001,"handshake timeout")),
            }
        }=>mark,
    };
    if let Some(mark) = result {
        let _ = timeout(state.write_timeout, ws.send(Message::Close(Some(mark)))).await;
    }
}

#[test]
fn byte_limit_closes_even_with_free_slots() {
    let (tx, _rx) = Transport::new(256);
    for _ in 0..32 {
        assert!(tx.forward(vec![0; 128 * 1024]));
    }
    assert!(!tx.forward(vec![0]));
    tx.close(1000, "normal");
    assert_eq!(
        tx.close.borrow().as_ref().map(|frame| frame.code),
        Some(CLOSE_BACKPRESSURE)
    );
}
