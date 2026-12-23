//! Browser side of the peer relay (SPEC-26): the room's `Transport`, which
//! sends over WebRTC when a direct link is up and through a native node's
//! sealed circuit otherwise. Browsers only use relays; they never serve.
use crate::transport::webrtc::WasmWebRtcTransport;
use async_trait::async_trait;
use bytes::Bytes;
use mistlib_core::action::SendLane;
use mistlib_core::config::Config;
use mistlib_core::error::Result;
use mistlib_core::signaling::Signaler;
use mistlib_core::transport::peer_relay::{PeerRelay, PeerRelayHost};
use mistlib_core::transport::send::ByteBudget;
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(test)]
mod tests;

struct Host {
    webrtc: Arc<WasmWebRtcTransport>,
    room_id: String,
    signaler: Arc<dyn Signaler>,
    handler: RefCell<Option<Arc<dyn NetworkEventHandler>>>,
}

pub struct RelayedTransport {
    webrtc: Arc<WasmWebRtcTransport>,
    relay: PeerRelay,
    host: Arc<Host>,
    /// WebRTC generations that took over from a circuit. They keep the
    /// circuit's `None` generation, so frames the engine queued before the
    /// switch are written to the direct link instead of being dropped.
    upgraded: RefCell<HashMap<NodeId, u64>>,
}

impl RelayedTransport {
    pub fn new(
        webrtc: Arc<WasmWebRtcTransport>,
        signaler: Arc<dyn Signaler>,
        config: &Config,
        local: NodeId,
        room_id: String,
    ) -> Self {
        let host = Arc::new(Host {
            webrtc: webrtc.clone(),
            room_id,
            signaler,
            handler: RefCell::new(None),
        });
        let mut relay_config = config.peer_relay.clone();
        relay_config.serve = false;
        let weak = Arc::downgrade(&host);
        let relay = PeerRelay::new(
            local,
            relay_config,
            config.limits.max_connection_count as usize,
            config.limits.max_message_bytes as usize,
            Arc::new(crate::runtime::WasmRuntime),
            weak,
        );
        Self {
            webrtc,
            relay,
            host,
            upgraded: RefCell::new(HashMap::new()),
        }
    }

    pub fn relay(&self) -> &PeerRelay {
        &self.relay
    }

    /// Returns whether the application should see a connect event.
    pub fn note_direct_connected(&self, node: &NodeId) -> bool {
        let announce = self.relay.note_direct_connected(node);
        let generation = self.webrtc.send_generation(node);
        let mut upgraded = self.upgraded.borrow_mut();
        match generation.filter(|_| !announce) {
            Some(generation) => upgraded.insert(node.clone(), generation),
            None => upgraded.remove(node),
        };
        announce
    }

    /// Returns whether the application should see a disconnect event.
    pub fn note_direct_disconnected(&self, node: &NodeId) -> bool {
        self.upgraded.borrow_mut().remove(node);
        self.relay.note_direct_disconnected(node)
    }

    fn relayed(&self, node: &NodeId) -> bool {
        self.webrtc.get_connection_state(node) != ConnectionState::Connected
            && self.relay.carries(node)
    }

    fn active_states_with_relays(
        &self,
        relayed: Vec<(NodeId, ConnectionState)>,
    ) -> Vec<(NodeId, ConnectionState)> {
        // Match get_connection_state: a live circuit keeps the peer connected
        // during direct retries and must only occupy one logical slot.
        let mut states = self.webrtc.get_active_connection_states();
        states.retain(|(id, _)| !relayed.iter().any(|(peer, _)| peer == id));
        states.extend(relayed);
        states
    }
}

struct RelayFilter {
    relay: PeerRelay,
    handler: Arc<dyn NetworkEventHandler>,
}

impl NetworkEventHandler for RelayFilter {
    fn on_event(&self, event: NetworkEvent) {
        if !self.relay.on_network_event(&event) {
            self.handler.on_event(event);
        }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl PeerRelayHost for Host {
    fn direct_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.webrtc.get_active_connection_states()
    }

    fn direct_state(&self, node: &NodeId) -> ConnectionState {
        self.webrtc.get_connection_state(node)
    }

    async fn send_direct(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        self.webrtc.send(node, data, method).await
    }

    async fn link_secret(&self, node: &NodeId) -> Option<[u8; 32]> {
        self.signaler.peer_link_secret(node).await
    }

    async fn resolve_key(&self, node: &NodeId) {
        self.signaler.resolve_peer_key(node).await;
    }

    fn rtt_ms(&self, node: &NodeId) -> Option<f32> {
        mistlib_core::stats::STATS.rtt(node)
    }

    fn deliver(&self, event: NetworkEvent) {
        let handler = self.handler.borrow().clone();
        if let Some(handler) = handler {
            handler.on_event(event);
        }
    }

    fn peer_up(&self, node: NodeId) {
        crate::app::emit_relay_connected(node, self.room_id.clone());
    }

    fn peer_down(&self, node: NodeId) {
        crate::app::emit_relay_disconnected(node, self.room_id.clone());
    }

    fn retry_direct(&self, node: NodeId) {
        let webrtc = self.webrtc.clone();
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(error) = webrtc.connect(&node).await {
                tracing::debug!(%node, %error, "peer relay: direct retry failed");
            }
        });
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Transport for RelayedTransport {
    async fn start(&self, handler: Arc<dyn NetworkEventHandler>) -> Result<()> {
        *self.host.handler.borrow_mut() = Some(handler.clone());
        self.relay.start();
        self.webrtc
            .start(Arc::new(RelayFilter {
                relay: self.relay.clone(),
                handler,
            }))
            .await
    }

    async fn send(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        if self.relayed(node) {
            return self.relay.enqueue(node, data, method).await;
        }
        self.webrtc.send(node, data, method).await
    }

    async fn send_wait(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        if self.relayed(node) {
            return self.relay.send_wait(node, data, method).await;
        }
        self.webrtc.send_wait(node, data, method).await
    }

    async fn send_in_lane(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
        lane: SendLane,
        written: bool,
    ) -> Result<()> {
        if self.relayed(node) {
            return if written {
                self.relay.send_wait(node, data, method).await
            } else {
                self.relay.enqueue(node, data, method).await
            };
        }
        self.webrtc
            .send_in_lane(node, data, method, lane, written)
            .await
    }

    async fn broadcast(&self, data: Bytes, method: DeliveryMethod) -> Result<()> {
        // Admission only: a stalled circuit must not delay the direct peers.
        for (node, _) in self.relay.states() {
            if let Err(error) = self.relay.try_enqueue(&node, data.clone(), method) {
                tracing::debug!(%node, %error, "peer relay: broadcast not queued");
            }
        }
        self.webrtc.broadcast(data, method).await
    }

    fn get_connection_state(&self, node: &NodeId) -> ConnectionState {
        self.relay
            .state(node)
            .unwrap_or_else(|| self.webrtc.get_connection_state(node))
    }

    fn is_reachable(&self, node: &NodeId) -> bool {
        self.relayed(node) || self.webrtc.is_reachable(node)
    }

    async fn connect(&self, node: &NodeId) -> Result<()> {
        if !self.webrtc.signaler.peer_protocol(node).can_connect() {
            return Ok(());
        }
        self.relay.note_connect(node);
        self.webrtc.connect(node).await
    }

    async fn disconnect(&self, node: &NodeId) -> Result<()> {
        self.relay.disconnect(node);
        self.webrtc.disconnect(node).await
    }

    fn message_size_limit(&self, node: &NodeId) -> Option<u32> {
        if self.relayed(node) {
            self.relay.message_size_limit(node)
        } else {
            self.webrtc.message_size_limit(node)
        }
    }

    fn bulk_admission_budget(&self, node: &NodeId) -> Option<Arc<ByteBudget>> {
        if self.relayed(node) {
            None
        } else {
            self.webrtc.bulk_admission_budget(node)
        }
    }

    fn send_generation(&self, node: &NodeId) -> Option<u64> {
        if self.relayed(node) {
            return None;
        }
        self.webrtc
            .send_generation(node)
            .filter(|generation| self.upgraded.borrow().get(node) != Some(generation))
    }

    async fn suspect_disconnected(&self, node: &NodeId) -> Result<()> {
        if self.relayed(node) {
            self.relay.suspect(node);
            return Ok(());
        }
        self.webrtc.suspect_disconnected(node).await
    }

    async fn clear_suspect(&self, node: &NodeId) -> Result<()> {
        if self.relayed(node) {
            return Ok(());
        }
        self.webrtc.clear_suspect(node).await
    }

    fn get_connected_nodes(&self) -> Vec<NodeId> {
        let mut nodes = self.webrtc.get_connected_nodes();
        nodes.extend(self.relay.states().into_iter().map(|(node, _)| node));
        nodes
    }

    fn get_active_connection_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.active_states_with_relays(self.relay.states())
    }
}
