pub mod dnve3;
pub mod message;
pub mod nd;
pub mod node_store;
pub mod router;
pub mod routing_table;
pub mod transport;
/// Envelope v4 wire (de)serialization — the single source of truth for the
/// on-wire bincode config. See [`wire`] for why envelope frames must go through
/// here and inner payloads must not.
pub mod wire;

pub use message::{
    OverlayEnvelope, OverlayMessage, ReceivedMessage, OVERLAY_MSG_HEARTBEAT, OVERLAY_MSG_NODE_LIST,
    OVERLAY_MSG_PING, OVERLAY_MSG_PONG, OVERLAY_MSG_POSITION, OVERLAY_MSG_REQUEST_NODE_LIST,
};
pub use node_store::{NodeInfo, NodeStore};
pub use router::OverlayRouter;
pub use transport::OverlayTransport;

use crate::action::OverlayAction;
use crate::config::Config;
use crate::runtime::AsyncRuntime;
use crate::types::NodeId;
use async_trait::async_trait;
use std::sync::Arc;

#[cfg(target_arch = "wasm32")]
pub trait ActionHandler {
    fn handle_action(&self, action: OverlayAction);

    /// Reserve bounded capacity before the router assigns a positive sequence.
    fn reserve_send<'a>(
        &'a self,
        _to: &'a NodeId,
        _bytes: usize,
        _lane: crate::action::SendLane,
    ) -> crate::transport::send::SendFuture<
        'a,
        crate::error::Result<crate::transport::send::SendReservation>,
    > {
        Box::pin(async {
            Err(crate::error::MistError::Network(
                "awaitable send admission is unsupported".into(),
            ))
        })
    }

    /// Synchronously hand a send action to an ordered transport queue.
    /// Called inside the router's sequence critical section: implementations must
    /// be non-blocking, must not re-enter the router, and must return an error if
    /// admission fails. The default accepts the action through `handle_action`;
    /// handlers with fallible queues must override this method.
    fn try_dispatch_send(&self, action: OverlayAction) -> crate::error::Result<()> {
        self.handle_action(action);
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub trait ActionHandler: Send + Sync {
    fn handle_action(&self, action: OverlayAction);

    /// Reserve bounded capacity before the router assigns a positive sequence.
    fn reserve_send<'a>(
        &'a self,
        _to: &'a NodeId,
        _bytes: usize,
        _lane: crate::action::SendLane,
    ) -> crate::transport::send::SendFuture<
        'a,
        crate::error::Result<crate::transport::send::SendReservation>,
    > {
        Box::pin(async {
            Err(crate::error::MistError::Network(
                "awaitable send admission is unsupported".into(),
            ))
        })
    }

    /// Synchronously hand a send action to an ordered transport queue.
    /// Called inside the router's sequence critical section: implementations must
    /// be non-blocking, must not re-enter the router, and must return an error if
    /// admission fails. The default accepts the action through `handle_action`;
    /// handlers with fallible queues must override this method.
    fn try_dispatch_send(&self, action: OverlayAction) -> crate::error::Result<()> {
        self.handle_action(action);
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
#[async_trait(?Send)]
pub trait TopologyStrategy {
    async fn start(
        &self,
        runtime: Arc<dyn AsyncRuntime>,
        config: Arc<Config>,
        action_handler: Arc<dyn ActionHandler>,
    );

    fn handle_message(
        &self,
        from: &NodeId,
        message_type: u32,
        payload: &[u8],
    ) -> Vec<OverlayAction>;

    fn tick(
        &self,
        config: &Config,
        connected_node_states: &[(NodeId, crate::types::ConnectionState)],
    ) -> Vec<OverlayAction>;

    /// Called right after a peer disconnect is confirmed, so a strategy that
    /// manages connection topology can react immediately instead of waiting
    /// for the next periodic `tick`. Default is a no-op.
    fn on_peer_disconnected(
        &self,
        _config: &Config,
        _connected_node_states: &[(NodeId, crate::types::ConnectionState)],
    ) -> Vec<OverlayAction> {
        Vec::new()
    }

    /// Called by the engine's overlay loop (coalesced) after nodes the
    /// overlay did not know before were learned, so a strategy can evaluate
    /// connections without waiting for its periodic timer. Must stay within
    /// the strategy's normal limits. Default is a no-op.
    fn on_nodes_learned(
        &self,
        _config: &Config,
        _connected_node_states: &[(NodeId, crate::types::ConnectionState)],
    ) -> Vec<OverlayAction> {
        Vec::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
pub trait TopologyStrategy: Send + Sync {
    async fn start(
        &self,
        runtime: Arc<dyn AsyncRuntime>,
        config: Arc<Config>,
        action_handler: Arc<dyn ActionHandler>,
    );

    fn handle_message(
        &self,
        from: &NodeId,
        message_type: u32,
        payload: &[u8],
    ) -> Vec<OverlayAction>;

    fn tick(
        &self,
        config: &Config,
        connected_node_states: &[(NodeId, crate::types::ConnectionState)],
    ) -> Vec<OverlayAction>;

    /// Called right after a peer disconnect is confirmed, so a strategy that
    /// manages connection topology can react immediately instead of waiting
    /// for the next periodic `tick`. Default is a no-op.
    fn on_peer_disconnected(
        &self,
        _config: &Config,
        _connected_node_states: &[(NodeId, crate::types::ConnectionState)],
    ) -> Vec<OverlayAction> {
        Vec::new()
    }

    /// Called by the engine's overlay loop (coalesced) after nodes the
    /// overlay did not know before were learned, so a strategy can evaluate
    /// connections without waiting for its periodic timer. Must stay within
    /// the strategy's normal limits. Default is a no-op.
    fn on_nodes_learned(
        &self,
        _config: &Config,
        _connected_node_states: &[(NodeId, crate::types::ConnectionState)],
    ) -> Vec<OverlayAction> {
        Vec::new()
    }
}
