//! Browser side of the local link (`mistlib_core::transport::local_link`): a
//! WebSocket to the native node on this machine. It needs no WebRTC, so a
//! browser without it still has one direct peer, and the peer relay reaches
//! the others through that one.
use crate::transport::webrtc::WasmWebRtcTransport;
use bytes::Bytes;
use futures::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use mistlib_core::config::Config;
use mistlib_core::error::{MistError, Result};
use mistlib_core::signaling::Signaler;
use mistlib_core::transport::local_link::{
    decode_frame, encode_frame, Control, Hello, Role, Transcript, HANDSHAKE_TIMEOUT, KEY_POLL,
    KEY_REQUEST_INTERVAL,
};
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{BinaryType, MessageEvent, WebSocket};

#[cfg(test)]
mod tests;

const OPEN_TIMEOUT_MS: u32 = 10_000;
/// Joining the room on the native side comes before its hello, and looking up
/// our key before its proof.
const REPLY_TIMEOUT_MS: u32 = HANDSHAKE_TIMEOUT.as_millis() as u32 + 5_000;
const RETRY_MIN_MS: u32 = 2_000;
const RETRY_MAX_MS: u32 = 60_000;
/// How often to check whether the native node's WebRTC link still makes the
/// local link unnecessary.
const STANDBY_MS: u32 = 5_000;
/// After the overlay dropped the link on purpose.
const DROPPED_MS: u32 = 30_000;
const MAX_BUFFERED_BYTES: u32 = 1024 * 1024;
const BUFFER_POLL_MS: u32 = 5;

enum Incoming {
    Open,
    Text(String),
    Binary(Bytes),
    Closed,
}

struct Socket {
    ws: WebSocket,
    tx: mpsc::UnboundedSender<Incoming>,
    /// Keeps sends in call order while they wait for buffer space.
    order: tokio::sync::Mutex<()>,
    _callbacks: [Closure<dyn FnMut(JsValue)>; 3],
}

impl Socket {
    fn open(url: &str) -> Option<(Rc<Self>, mpsc::UnboundedReceiver<Incoming>)> {
        let ws = WebSocket::new(url).ok()?;
        ws.set_binary_type(BinaryType::Arraybuffer);
        let (tx, rx) = mpsc::unbounded_channel();
        let on = |make: fn(JsValue) -> Option<Incoming>| {
            let tx = tx.clone();
            Closure::wrap(Box::new(move |event: JsValue| {
                if let Some(incoming) = make(event) {
                    let _ = tx.send(incoming);
                }
            }) as Box<dyn FnMut(JsValue)>)
        };
        let open = on(|_| Some(Incoming::Open));
        // `error` is always followed by `close`.
        let close = on(|_| Some(Incoming::Closed));
        let message = on(|event| {
            let data = event.unchecked_into::<MessageEvent>().data();
            if let Some(text) = data.as_string() {
                return Some(Incoming::Text(text));
            }
            let buffer = data.dyn_into::<js_sys::ArrayBuffer>().ok()?;
            let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
            Some(Incoming::Binary(Bytes::from(bytes)))
        });
        ws.set_onopen(Some(open.as_ref().unchecked_ref()));
        ws.set_onclose(Some(close.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(message.as_ref().unchecked_ref()));
        let socket = Self {
            ws,
            tx,
            order: tokio::sync::Mutex::new(()),
            _callbacks: [open, close, message],
        };
        Some((Rc::new(socket), rx))
    }

    fn control(&self, message: Control) -> Option<()> {
        self.ws.send_with_str(&message.encode()).ok()
    }

    /// Ends the session that reads from this socket.
    fn close(&self) {
        let _ = self.ws.close();
        let _ = self.tx.send(Incoming::Closed);
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onclose(None);
        self.ws.set_onmessage(None);
        let _ = self.ws.close();
    }
}

struct Active {
    node: NodeId,
    socket: Rc<Socket>,
    limit: u32,
}

/// Why a session with the native node ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// The link was up and got lost.
    Lost,
    /// The link was up and the overlay dropped it.
    Dropped,
    /// WebRTC reaches the native node, so the link is not needed.
    Standby,
    Failed(&'static str),
}

struct Inner {
    url: String,
    room_id: String,
    local: NodeId,
    max_message: u32,
    signaler: Arc<dyn Signaler>,
    webrtc: Arc<WasmWebRtcTransport>,
    handler: RefCell<Option<Arc<dyn NetworkEventHandler>>>,
    /// The socket of the current session, in handshake or up.
    socket: RefCell<Option<Rc<Socket>>>,
    active: RefCell<Option<Active>>,
    /// The native node, once it has introduced itself.
    gateway: RefCell<Option<NodeId>>,
    dropped: Cell<bool>,
    closed: Cell<bool>,
}

/// One room's local link. Closed when dropped.
pub struct LocalLink(Rc<Inner>);

impl LocalLink {
    /// `None` unless `localLink.connect` is set.
    pub fn new(
        webrtc: Arc<WasmWebRtcTransport>,
        signaler: Arc<dyn Signaler>,
        config: &Config,
        local: NodeId,
        room_id: String,
    ) -> Option<Self> {
        Some(Self(Rc::new(Inner {
            url: config.local_link.connect.clone()?,
            room_id,
            local,
            max_message: config.limits.max_message_bytes,
            signaler,
            webrtc,
            handler: RefCell::default(),
            socket: RefCell::default(),
            active: RefCell::default(),
            gateway: RefCell::default(),
            dropped: Cell::new(false),
            closed: Cell::new(false),
        })))
    }

    pub fn start(&self, handler: Arc<dyn NetworkEventHandler>) {
        if self.0.handler.replace(Some(handler)).is_none() {
            spawn_local(run(Rc::downgrade(&self.0)));
        }
    }

    pub fn close(&self) {
        self.0.closed.set(true);
        self.0.set_active(None);
        if let Some(socket) = self.0.socket.take() {
            socket.close();
        }
    }

    pub fn carries(&self, node: &NodeId) -> bool {
        self.limit(node).is_some()
    }

    pub fn room_id(&self) -> &str {
        &self.0.room_id
    }

    /// The node this link connects to, while it is up.
    pub fn node(&self) -> Option<NodeId> {
        self.0
            .active
            .borrow()
            .as_ref()
            .map(|active| active.node.clone())
    }

    pub fn limit(&self, node: &NodeId) -> Option<u32> {
        let active = self.0.active.borrow();
        let active = active.as_ref().filter(|active| active.node == *node)?;
        Some(active.limit)
    }

    /// The overlay dropped the native node.
    pub fn disconnect(&self) {
        self.0.dropped.set(true);
        if let Some(socket) = self.0.socket.borrow().as_ref() {
            socket.close();
        }
    }

    pub async fn send(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        let route = {
            let active = self.0.active.borrow();
            active
                .as_ref()
                .filter(|active| active.node == *node)
                .map(|active| (active.socket.clone(), active.limit))
        };
        let (socket, limit) = route.ok_or_else(|| MistError::RouteNotFound(node.clone()))?;
        if data.len() > limit as usize {
            return Err(MistError::MessageTooLarge {
                size: data.len(),
                limit,
            });
        }
        let _order = socket.order.lock().await;
        while socket.ws.buffered_amount() > MAX_BUFFERED_BYTES {
            if matches!(
                method,
                DeliveryMethod::Unreliable | DeliveryMethod::UnreliableOrdered
            ) {
                return Ok(());
            }
            if socket.ws.ready_state() != WebSocket::OPEN {
                break;
            }
            TimeoutFuture::new(BUFFER_POLL_MS).await;
        }
        // A closed WebSocket discards data without an error.
        if socket.ws.ready_state() != WebSocket::OPEN {
            return Err(MistError::Network("local link closed".into()));
        }
        socket
            .ws
            .send_with_u8_array(&encode_frame(method, &data))
            .map_err(|error| MistError::Network(format!("local link: {error:?}")))
    }
}

impl Drop for LocalLink {
    fn drop(&mut self) {
        self.close();
    }
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Incoming>, timeout_ms: u32) -> Option<Incoming> {
    let message = std::pin::pin!(rx.recv());
    match select(message, TimeoutFuture::new(timeout_ms)).await {
        Either::Left((message, _)) => message,
        Either::Right(_) => None,
    }
}

async fn next_control(
    rx: &mut mpsc::UnboundedReceiver<Incoming>,
) -> std::result::Result<Control, Ended> {
    match next(rx, REPLY_TIMEOUT_MS).await {
        Some(Incoming::Text(text)) => match Control::decode(&text) {
            Some(Control::Error { reason }) => {
                tracing::info!("local link: refused by the native node: {reason}");
                Err(Ended::Failed("refused"))
            }
            Some(control) => Ok(control),
            None => Err(Ended::Failed("invalid message")),
        },
        Some(Incoming::Closed) => Err(Ended::Failed("closed")),
        Some(_) => Err(Ended::Failed("unexpected message")),
        None => Err(Ended::Failed("no answer")),
    }
}

async fn run(weak: Weak<Inner>) {
    let mut retry = RETRY_MIN_MS;
    loop {
        let Some(inner) = weak.upgrade().filter(|inner| !inner.closed.get()) else {
            return;
        };
        let ended = if inner.webrtc_reaches_gateway() {
            Ended::Standby
        } else {
            inner.session().await
        };
        inner.end_session();
        drop(inner);
        let delay = match ended {
            Ended::Standby => STANDBY_MS,
            Ended::Dropped => DROPPED_MS,
            Ended::Lost => {
                retry = RETRY_MIN_MS;
                RETRY_MIN_MS / 4
            }
            Ended::Failed(reason) => {
                tracing::debug!("local link: {reason}; retrying in {retry} ms");
                let delay = retry;
                retry = (retry * 2).min(RETRY_MAX_MS);
                delay
            }
        };
        TimeoutFuture::new(delay).await;
    }
}

impl Inner {
    fn webrtc_reaches_gateway(&self) -> bool {
        self.gateway.borrow().as_ref().is_some_and(|node| {
            self.webrtc.get_connection_state(node) == ConnectionState::Connected
        })
    }

    fn set_active(&self, active: Option<Active>) -> Option<Active> {
        let count = u32::from(active.is_some());
        self.webrtc.external_links.store(count, Ordering::SeqCst);
        self.active.replace(active)
    }

    fn end_session(&self) {
        self.socket.take();
        let lost = self.set_active(None);
        if let Some(active) = lost.filter(|_| !self.closed.get()) {
            crate::app::emit_peer_disconnected(active.node, self.room_id.clone());
        }
    }

    async fn session(&self) -> Ended {
        self.dropped.set(false);
        let Some((socket, mut rx)) = Socket::open(&self.url) else {
            return Ended::Failed("cannot open");
        };
        self.socket.replace(Some(socket.clone()));
        let (node, limit) = match self.handshake(&socket, &mut rx).await {
            Ok(peer) => peer,
            Err(ended) => return ended,
        };
        // A WebRTC attempt to the same node may still be running.
        self.webrtc.abandon_for_local_link(&node);
        self.set_active(Some(Active {
            node: node.clone(),
            socket,
            limit,
        }));
        self.signaler.note_peer_connected(&node);
        crate::app::emit_peer_connected(node.clone(), self.room_id.clone());
        while let Some(message) = rx.recv().await {
            match message {
                Incoming::Binary(frame) => {
                    let data = decode_frame(frame).filter(|data| data.len() <= limit as usize);
                    let Some(data) = data else { break };
                    let handler = self.handler.borrow().clone();
                    if let Some(handler) = handler {
                        handler.on_event(NetworkEvent {
                            from: node.clone(),
                            data,
                        });
                    }
                }
                Incoming::Closed => break,
                Incoming::Open | Incoming::Text(_) => {}
            }
        }
        if self.dropped.get() {
            Ended::Dropped
        } else {
            Ended::Lost
        }
    }

    async fn handshake(
        &self,
        socket: &Socket,
        rx: &mut mpsc::UnboundedReceiver<Incoming>,
    ) -> std::result::Result<(NodeId, u32), Ended> {
        const CLOSED: Ended = Ended::Failed("closed");
        if !matches!(next(rx, OPEN_TIMEOUT_MS).await, Some(Incoming::Open)) {
            return Err(Ended::Failed("cannot connect"));
        }
        let browser = Hello::new(self.room_id.clone(), self.local.clone(), self.max_message);
        socket
            .control(Control::Hello(browser.clone()))
            .ok_or(CLOSED)?;
        let native = match next_control(rx).await? {
            Control::Hello(native)
                if native.is_valid()
                    && native.room == self.room_id
                    && native.node != self.local =>
            {
                native
            }
            _ => return Err(Ended::Failed("invalid hello")),
        };
        self.gateway.replace(Some(native.node.clone()));
        let transcript = Transcript { browser, native };
        let Control::Proof { mac } = next_control(rx).await? else {
            return Err(Ended::Failed("invalid proof"));
        };
        let node = &transcript.native.node;
        let secret = self.verified_secret(&transcript, &mac).await;
        let secret = secret.ok_or(Ended::Failed("the native node is not verified"))?;
        // WebRTC may have connected meanwhile; then leave the pair to it.
        if self.webrtc_reaches_gateway() {
            return Err(Ended::Standby);
        }
        let mac = transcript.proof(&secret, Role::Browser);
        socket.control(Control::Proof { mac }).ok_or(CLOSED)?;
        Ok((node.clone(), transcript.message_limit()))
    }

    /// Our secret with the native node, once it matches the node's proof. It
    /// may be missing or stale until signaling has identified the node.
    async fn verified_secret(&self, transcript: &Transcript, mac: &str) -> Option<[u8; 32]> {
        let node = &transcript.native.node;
        let polls = HANDSHAKE_TIMEOUT.as_millis() / KEY_POLL.as_millis();
        let per_request = KEY_REQUEST_INTERVAL.as_millis() / KEY_POLL.as_millis();
        for poll in 0..polls {
            if self.closed.get() {
                return None;
            }
            if let Some(secret) = self.signaler.peer_link_secret(node).await {
                if transcript.verify(&secret, Role::Native, mac) {
                    return Some(secret);
                }
            }
            if poll % per_request == 0 {
                self.signaler.resolve_peer_key(node).await;
            }
            TimeoutFuture::new(KEY_POLL.as_millis() as u32).await;
        }
        None
    }
}
