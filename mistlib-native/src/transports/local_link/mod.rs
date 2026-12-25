#[cfg(test)]
mod route_tests;
mod server;
#[cfg(test)]
mod tests;

pub use server::local_link_addr;
pub(crate) use server::{apply_config, stop};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use bytes::Bytes;
use mistlib_core::error::{MistError, Result};
use mistlib_core::signaling::Signaler;
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler};
use mistlib_core::types::{ConnectionState, NodeId};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::send_queue::{Queued, RetainedTails, SendQueue, SEND_QUEUE};

struct Peer {
    id: u64,
    tx: mpsc::Sender<Queued>,
    limit: u32,
    cancel: CancellationToken,
}

#[derive(Default)]
pub(crate) struct LocalLinkPeers {
    peers: RwLock<HashMap<NodeId, Peer>>,
    retained_tails: RetainedTails,
    handler: Mutex<Option<Arc<dyn NetworkEventHandler>>>,
    next_id: AtomicU64,
    closed: AtomicBool,
    // Takeover waits for in-flight connect and negotiation operations.
    pub(super) takeover: tokio::sync::RwLock<()>,
}

impl LocalLinkPeers {
    pub(super) fn set_handler(&self, handler: Arc<dyn NetworkEventHandler>) {
        *self.handler.lock().unwrap() = Some(handler);
    }

    pub(super) fn carries(&self, node: &NodeId) -> bool {
        self.peers.read().unwrap().contains_key(node)
    }

    pub(super) fn state(&self, node: &NodeId) -> Option<ConnectionState> {
        self.carries(node).then_some(ConnectionState::Connected)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.peers.read().unwrap().is_empty()
    }

    pub(crate) fn connected_nodes(&self) -> Vec<NodeId> {
        self.peers.read().unwrap().keys().cloned().collect()
    }

    pub(super) fn active_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.connected_nodes()
            .into_iter()
            .map(|node| (node, ConnectionState::Connected))
            .collect()
    }

    pub(super) fn message_size_limit(&self, node: &NodeId) -> Option<u32> {
        self.peers.read().unwrap().get(node).map(|peer| peer.limit)
    }

    pub(super) fn install(
        &self,
        room: &str,
        node: &NodeId,
        limit: u32,
        cancel: CancellationToken,
        signaler: &dyn Signaler,
    ) -> Option<(u64, mpsc::Receiver<Queued>)> {
        let mut peers = self.peers.write().unwrap();
        if self.closed.load(Ordering::Relaxed) || cancel.is_cancelled() {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(SEND_QUEUE);
        if let Some(old) = peers.insert(
            node.clone(),
            Peer {
                id,
                tx,
                limit,
                cancel,
            },
        ) {
            old.cancel.cancel();
        } else {
            signaler.note_peer_connected(node);
            crate::events::on_connected_internal(room.to_owned(), node.clone());
        }
        Some((id, rx))
    }

    fn remove_if_current(&self, room: &str, node: &NodeId, id: u64) {
        let mut peers = self.peers.write().unwrap();
        if peers.get(node).is_some_and(|peer| peer.id == id) {
            self.remove(room, node, &mut peers);
        }
    }

    pub(super) fn disconnect(&self, room: &str, node: &NodeId) -> bool {
        self.remove(room, node, &mut self.peers.write().unwrap())
    }

    fn remove(&self, room: &str, node: &NodeId, peers: &mut HashMap<NodeId, Peer>) -> bool {
        let Some(peer) = peers.remove(node) else {
            return false;
        };
        self.retained_tails.lock().unwrap().remove(node);
        peer.cancel.cancel();
        crate::events::on_disconnected_internal(room.to_owned(), node.clone());
        true
    }

    pub(super) fn close_all(&self, room: &str) {
        let mut peers = self.peers.write().unwrap();
        self.closed.store(true, Ordering::Relaxed);
        self.retained_tails.lock().unwrap().clear();
        for (node, peer) in peers.drain() {
            peer.cancel.cancel();
            crate::events::on_disconnected_internal(room.to_owned(), node);
        }
    }

    fn receive(&self, from: &NodeId, data: Bytes) {
        let handler = self.handler.lock().unwrap().clone();
        if let Some(handler) = handler {
            handler.on_event(NetworkEvent {
                from: from.clone(),
                data,
            });
        }
    }
}

impl SendQueue for LocalLinkPeers {
    fn sender(&self, node: &NodeId) -> Result<(mpsc::Sender<Queued>, u32)> {
        self.peers
            .read()
            .unwrap()
            .get(node)
            .map(|peer| (peer.tx.clone(), peer.limit))
            .ok_or_else(|| MistError::RouteNotFound(node.clone()))
    }

    fn retained_tails(&self) -> &RetainedTails {
        &self.retained_tails
    }
}
