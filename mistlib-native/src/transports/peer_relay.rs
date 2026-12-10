//! Native side of the peer relay (SPEC-26): exposes this room's direct links
//! to `mistlib_core::transport::peer_relay` and filters its frames from the
//! inbound stream.
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use bytes::Bytes;
use mistlib_core::error::Result;
use mistlib_core::signaling::Signaler;
use mistlib_core::transport::peer_relay::{PeerRelay, PeerRelayHost};
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};

use super::selector::LinkTable;

pub(crate) struct RelayHost {
    links: Arc<LinkTable>,
    room_id: String,
    signaler: Arc<dyn Signaler>,
    handler: OnceLock<Arc<dyn NetworkEventHandler>>,
}

impl RelayHost {
    pub(super) fn new(links: Arc<LinkTable>, room_id: String, signaler: Arc<dyn Signaler>) -> Self {
        Self {
            links,
            room_id,
            signaler,
            handler: OnceLock::new(),
        }
    }

    /// Returns the handler the direct links must report to.
    pub(super) fn attach(
        &self,
        relay: PeerRelay,
        handler: Arc<dyn NetworkEventHandler>,
    ) -> Arc<dyn NetworkEventHandler> {
        let _ = self.handler.set(handler.clone());
        Arc::new(RelayFilter { relay, handler })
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

#[async_trait]
impl PeerRelayHost for RelayHost {
    fn direct_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.links.direct_states()
    }

    fn direct_state(&self, node: &NodeId) -> ConnectionState {
        self.links.direct_state(node)
    }

    async fn send_direct(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        self.links.send_direct(node, data, method).await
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
        if let Some(handler) = self.handler.get() {
            handler.on_event(event);
        }
    }

    fn peer_up(&self, node: NodeId) {
        crate::events::on_relay_connected(self.room_id.clone(), node);
    }

    fn peer_down(&self, node: NodeId) {
        crate::events::on_relay_disconnected(self.room_id.clone(), node);
    }

    fn retry_direct(&self, node: NodeId) {
        let links = self.links.clone();
        crate::engine::ENGINE.runtime.spawn(async move {
            if let Err(error) = links.connect_direct(&node).await {
                tracing::debug!(%node, %error, "peer relay: direct retry failed");
            }
        });
    }
}
