use super::link_proof::LinkGuard;
use crate::node_identity::NodeIdentity;
use crate::overlay::OverlayTransport;
use crate::signaling::{MessageContent, Signaler, SignalingHandler, SignalingType};
use crate::types::NodeId;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalingRoute {
    WebSocket,
    Overlay,
}

pub struct RoutedSignaler {
    bootstrap: Arc<dyn Signaler>,
    overlay: Arc<OverlayTransport>,
    peer_routes: Mutex<HashMap<NodeId, SignalingRoute>>,
    link_guard: LinkGuard,
}

impl RoutedSignaler {
    pub fn new(bootstrap: Arc<dyn Signaler>, overlay: Arc<OverlayTransport>) -> Self {
        Self {
            bootstrap,
            overlay,
            peer_routes: Mutex::new(HashMap::new()),
            link_guard: LinkGuard::default(),
        }
    }

    /// Names this session, which key-bound peers (`NodeId::is_key_bound`) sign
    /// their Offers and Answers for, and the key this node signs its own with.
    /// Without this call every key-bound peer is refused.
    pub fn with_node_identity(
        mut self,
        room: String,
        local: NodeId,
        identity: Option<Arc<NodeIdentity>>,
    ) -> Self {
        self.link_guard = LinkGuard {
            room,
            local: Some(local),
            identity,
        };
        self
    }

    pub fn remember_route(&self, peer: &NodeId, route: SignalingRoute) {
        if peer.is_server() || peer.is_broadcast() {
            return;
        }
        self.peer_routes
            .lock()
            .expect("signaling route lock poisoned")
            .insert(peer.clone(), route);
    }

    pub fn route_for(&self, peer: &NodeId) -> Option<SignalingRoute> {
        self.peer_routes
            .lock()
            .expect("signaling route lock poisoned")
            .get(peer)
            .copied()
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Signaler for RoutedSignaler {
    fn protocols(&self) -> Option<&crate::protocol::PeerProtocols> {
        self.bootstrap.protocols()
    }

    fn has_overlay_route(&self, peer: &NodeId) -> bool {
        self.overlay.has_signaling_route(peer)
    }
    async fn send_signaling(
        &self,
        to: &NodeId,
        mut msg: MessageContent,
    ) -> crate::error::Result<()> {
        if to.is_server() || to.is_broadcast() {
            return self.bootstrap.send_signaling(to, msg).await;
        }

        if !self.peer_protocol(to).can_connect() {
            return Err(crate::error::MistError::RouteNotFound(to.clone()));
        }
        if let MessageContent::Data(data) = &mut msg {
            self.link_guard.seal(data).await?;
        }

        // Receivers only accept overlay signaling from the neighbour that wrote
        // it (`OverlayEnvelope::origin_matches_hop`), because a relayed sender
        // cannot be authenticated. Reach anyone further away over the bootstrap
        // channel. If their key is not known yet, ask for it so that a retry
        // gets through, and keep the overlay as a backup for older receivers.
        if !self.overlay.is_neighbor(to) && self.overlay.has_signaling_route(to) {
            if self.bootstrap.send_signaling(to, msg.clone()).await.is_ok() {
                return Ok(());
            }
            self.bootstrap.resolve_peer_key(to).await;
        }

        if self.overlay.has_signaling_route(to) {
            return self.overlay.send_signaling(to, msg).await;
        }
        if self.overlay.is_sealed(to) {
            return self.bootstrap.send_signaling(to, msg).await;
        }

        match self.route_for(to) {
            Some(SignalingRoute::WebSocket) => self.bootstrap.send_signaling(to, msg).await,
            // `Some(Overlay)` means overlay signaling worked for this peer at
            // some point in the past, not that it's live right now (we
            // already know it isn't -- `has_signaling_route` above just
            // returned false). That gap is routine and short-lived: the
            // routing table's connected-node set is refreshed by a periodic
            // tick (see `MistEngine::tick`, ~1s cadence) rather than the
            // instant a peer's transport connection comes up, and it is
            // briefly empty again while that same peer is mid-reconnect.
            // `to` here is always a direct WebRTC signaling counterpart (an
            // Offer/Answer/Candidate/Request target), never a third node
            // being relayed through someone else, so bootstrap WebSocket is
            // guaranteed reachable for it (every such peer was introduced via
            // a WebSocket `Request`/`Offer` before any overlay route could
            // ever have been recorded for it -- see `remember_route`).
            // Falling back here turns "silently drop the exact signaling
            // needed to recover this peer's own connection" into "briefly use
            // the always-available bootstrap channel until the overlay route
            // resyncs" -- self-limited to the reconnect window, not a general
            // WebSocket fallback for live overlay routing.
            //
            // A peer with no recorded route at all (`None`) is different: it
            // may be a brand-new node discovered purely through the overlay
            // mesh (e.g. the cascade-distribution relay path) that we have
            // never directly exchanged signaling with, so it keeps the
            // original no-silent-fallback behavior and fails with
            // `RouteNotFound` when overlay has no next hop.
            Some(SignalingRoute::Overlay) => self.bootstrap.send_signaling(to, msg).await,
            None => self.overlay.send_signaling(to, msg).await,
        }
    }

    /// Forwarded to the bootstrap signaler, which is the one holding expiring
    /// per-peer state. The overlay keeps none, so there is nothing to refresh
    /// on that side.
    fn note_peer_connected(&self, peer: &NodeId) {
        self.bootstrap.note_peer_connected(peer);
    }

    async fn peer_retry_token(&self, peer: &NodeId) -> Option<String> {
        self.bootstrap.peer_retry_token(peer).await
    }
    async fn retry_peer(&self, peer: &NodeId) -> crate::error::Result<()> {
        self.bootstrap.retry_peer(peer).await
    }

    fn end_connection_attempt(&self, peer: &NodeId) {
        self.bootstrap.end_connection_attempt(peer);
    }

    async fn note_peer_alive(&self, peer: &NodeId) {
        self.bootstrap.note_peer_alive(peer).await;
    }

    async fn note_peer_disconnected(&self, peer: &NodeId) {
        self.bootstrap.note_peer_disconnected(peer).await;
    }

    async fn maintain_bootstrap(&self, connected_peers: usize) {
        self.bootstrap.maintain_bootstrap(connected_peers).await;
    }

    async fn peer_link_secret(&self, peer: &NodeId) -> Option<[u8; 32]> {
        self.bootstrap.peer_link_secret(peer).await
    }

    async fn resolve_peer_key(&self, peer: &NodeId) {
        self.bootstrap.resolve_peer_key(peer).await;
    }

    async fn request_discovery_keys(&self, preferred: &[u64]) {
        self.bootstrap.request_discovery_keys(preferred).await;
    }

    async fn reset_session_with_reason(&self, reason: &str) -> crate::error::Result<()> {
        // Identity rotation does not change a known peer's bootstrap ingress.
        // Clearing this on a no-rotation recovery strands subsequent nudges in
        // the overlay with RouteNotFound, since discovery is already progressed.
        if reason != "isolation_recovery" {
            self.peer_routes
                .lock()
                .expect("signaling route lock poisoned")
                .clear();
        }
        self.bootstrap.reset_session_with_reason(reason).await
    }

    async fn reset_session(&self) -> crate::error::Result<()> {
        self.peer_routes
            .lock()
            .expect("signaling route lock poisoned")
            .clear();
        self.bootstrap.reset_session().await
    }

    async fn close(&self) -> crate::error::Result<()> {
        self.bootstrap.close().await
    }
}

pub struct RoutedSignalingHandler {
    routes: Arc<RoutedSignaler>,
    inner: Arc<dyn SignalingHandler>,
    ingress: SignalingRoute,
}

impl RoutedSignalingHandler {
    pub fn new(
        routes: Arc<RoutedSignaler>,
        inner: Arc<dyn SignalingHandler>,
        ingress: SignalingRoute,
    ) -> Self {
        Self {
            routes,
            inner,
            ingress,
        }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl SignalingHandler for RoutedSignalingHandler {
    async fn handle_message(&self, mut msg: MessageContent) -> crate::error::Result<()> {
        if let MessageContent::Data(data) = &mut msg {
            if !self.routes.peer_protocol(&data.sender_id).can_connect() {
                return Ok(());
            }
            if !self.routes.link_guard.open(data) {
                tracing::warn!(
                    "dropping {:?} from {} over {:?}: no valid proof for this key-bound node ID",
                    data.signaling_type,
                    data.sender_id,
                    self.ingress
                );
                return Ok(());
            }
            self.routes.remember_route(&data.sender_id, self.ingress);
            // Confirmed negotiation traffic refreshes both ingresses. Discovery
            // alone must not complete the exchange that delivers our identity.
            if !matches!(
                data.signaling_type,
                SignalingType::Request | SignalingType::Rejoin
            ) {
                self.routes.note_peer_alive(&data.sender_id).await;
            }
        }
        self.inner.handle_message(msg).await
    }
}

#[cfg(test)]
mod tests;
