use crate::types::NodeId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Overlay signaling messages one peer may have waiting or in progress. An ICE
/// candidate generation is at most 64 messages, so normal bursts fit easily.
pub const MAX_PENDING_SIGNALING_PER_PEER: usize = 256;

/// Counts unfinished signaling messages per sender. Overlay signaling is only
/// accepted from direct neighbours, so the total is bounded by their number.
#[derive(Clone, Default)]
pub struct SignalingQuota {
    pending: Arc<Mutex<HashMap<NodeId, usize>>>,
}

/// Held until the message has been handled.
pub struct SignalingPermit {
    pending: Arc<Mutex<HashMap<NodeId, usize>>>,
    peer: NodeId,
}

impl SignalingQuota {
    /// `None` when `peer` already has too many unfinished messages.
    pub fn try_acquire(&self, peer: &NodeId) -> Option<SignalingPermit> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let count = pending.entry(peer.clone()).or_default();
        if *count >= MAX_PENDING_SIGNALING_PER_PEER {
            return None;
        }
        *count += 1;
        Some(SignalingPermit {
            pending: self.pending.clone(),
            peer: peer.clone(),
        })
    }
}

impl Drop for SignalingPermit {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = pending.get_mut(&self.peer) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.peer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_peer_cannot_use_up_another_peers_quota() {
        let quota = SignalingQuota::default();
        let (flooder, other) = (NodeId("flooder".into()), NodeId("other".into()));
        let mut held: Vec<_> = (0..MAX_PENDING_SIGNALING_PER_PEER)
            .map(|_| quota.try_acquire(&flooder).unwrap())
            .collect();
        assert!(quota.try_acquire(&flooder).is_none());
        assert!(quota.try_acquire(&other).is_some());

        held.pop();
        assert!(quota.try_acquire(&flooder).is_some());
        held.clear();
        assert!(quota.pending.lock().unwrap().is_empty());
    }
}
