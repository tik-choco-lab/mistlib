//! The links that reach a peer without the peer relay: WebRTC, and the local
//! link for the one native node it connects to. The local link has priority.
use crate::transport::local_link::LocalLink;
use crate::transport::webrtc::WasmWebRtcTransport;
use async_trait::async_trait;
use bytes::Bytes;
use mistlib_core::action::SendLane;
use mistlib_core::error::Result;
use mistlib_core::signaling::{MessageContent, SignalingHandler, SignalingType};
use mistlib_core::transport::peer_route::{DirectLink, PeerPath};
use mistlib_core::transport::send::ByteBudget;
use mistlib_core::transport::{NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use std::sync::Arc;

pub struct DirectLinks {
    pub webrtc: Arc<WasmWebRtcTransport>,
    pub local: Option<LocalLink>,
}

impl DirectLinks {
    /// The local link, if it carries `node`.
    fn local(&self, node: &NodeId) -> Option<&LocalLink> {
        self.local.as_ref().filter(|local| local.carries(node))
    }

    fn local_node(&self) -> Option<NodeId> {
        self.local.as_ref()?.node()
    }

    /// The active states with the link behind each one.
    pub fn direct_links(&self) -> Vec<DirectLink> {
        let local = self.local_node();
        self.get_active_connection_states()
            .into_iter()
            .map(|(id, state)| {
                let path = if local.as_ref() == Some(&id) {
                    PeerPath::LocalLink
                } else {
                    PeerPath::WebRtc
                };
                DirectLink { id, state, path }
            })
            .collect()
    }

    pub fn close(&self) {
        if let Some(local) = &self.local {
            local.close();
        }
    }
}

#[async_trait(?Send)]
impl Transport for DirectLinks {
    async fn start(&self, handler: Arc<dyn NetworkEventHandler>) -> Result<()> {
        if let Some(local) = &self.local {
            local.start(handler.clone());
        }
        self.webrtc.start(handler).await
    }

    async fn send(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        match self.local(node) {
            Some(local) => local.send(node, data, method).await,
            None => self.webrtc.send(node, data, method).await,
        }
    }

    async fn send_wait(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        match self.local(node) {
            Some(local) => local.send(node, data, method).await,
            None => self.webrtc.send_wait(node, data, method).await,
        }
    }

    async fn send_in_lane(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
        lane: SendLane,
        written: bool,
    ) -> Result<()> {
        match self.local(node) {
            Some(local) => local.send(node, data, method).await,
            None => {
                self.webrtc
                    .send_in_lane(node, data, method, lane, written)
                    .await
            }
        }
    }

    async fn broadcast(&self, data: Bytes, method: DeliveryMethod) -> Result<()> {
        if let (Some(local), Some(node)) = (&self.local, self.local_node()) {
            if let Err(error) = local.send(&node, data.clone(), method).await {
                tracing::debug!(%node, %error, "local link: broadcast not sent");
            }
        }
        self.webrtc.broadcast(data, method).await
    }

    fn get_connection_state(&self, node: &NodeId) -> ConnectionState {
        match self.local(node) {
            Some(_) => ConnectionState::Connected,
            None => self.webrtc.get_connection_state(node),
        }
    }

    fn is_reachable(&self, node: &NodeId) -> bool {
        self.local(node).is_some() || self.webrtc.is_reachable(node)
    }

    async fn connect(&self, node: &NodeId) -> Result<()> {
        match self.local(node) {
            Some(_) => Ok(()),
            None => self.webrtc.connect(node).await,
        }
    }

    async fn disconnect(&self, node: &NodeId) -> Result<()> {
        match self.local(node) {
            Some(local) => {
                local.disconnect();
                Ok(())
            }
            None => self.webrtc.disconnect(node).await,
        }
    }

    fn message_size_limit(&self, node: &NodeId) -> Option<u32> {
        match &self.local {
            Some(local) if local.carries(node) => local.limit(node),
            _ => self.webrtc.message_size_limit(node),
        }
    }

    fn bulk_admission_budget(&self, node: &NodeId) -> Option<Arc<ByteBudget>> {
        match self.local(node) {
            Some(_) => None,
            None => self.webrtc.bulk_admission_budget(node),
        }
    }

    fn send_generation(&self, node: &NodeId) -> Option<u64> {
        match self.local(node) {
            Some(_) => None,
            None => self.webrtc.send_generation(node),
        }
    }

    async fn suspect_disconnected(&self, node: &NodeId) -> Result<()> {
        match self.local(node) {
            // The socket reports its own end.
            Some(_) => Ok(()),
            None => self.webrtc.suspect_disconnected(node).await,
        }
    }

    async fn clear_suspect(&self, node: &NodeId) -> Result<()> {
        match self.local(node) {
            Some(_) => Ok(()),
            None => self.webrtc.clear_suspect(node).await,
        }
    }

    fn get_connected_nodes(&self) -> Vec<NodeId> {
        let mut nodes = self.webrtc.get_connected_nodes();
        if let Some(local) = self.local_node() {
            nodes.retain(|node| *node != local);
            nodes.push(local);
        }
        nodes
    }

    fn get_active_connection_states(&self) -> Vec<(NodeId, ConnectionState)> {
        let mut states = self.webrtc.get_active_connection_states();
        if let Some(local) = self.local_node() {
            states.retain(|(node, _)| *node != local);
            states.push((local, ConnectionState::Connected));
        }
        states
    }
}

#[async_trait(?Send)]
impl SignalingHandler for DirectLinks {
    async fn handle_message(&self, msg: MessageContent) -> Result<()> {
        // No second link to a node the local link already reaches.
        let negotiates = matches!(&msg, MessageContent::Data(data)
            if data.signaling_type != SignalingType::Rejoin
                && self.local(&data.sender_id).is_some());
        if negotiates {
            return Ok(());
        }
        self.webrtc.handle_message(msg).await
    }
}
