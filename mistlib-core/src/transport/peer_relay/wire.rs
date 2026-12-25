//! Peer-relay frames, carried as `Raw` content of an ordinary `OverlayEnvelope`
//! addressed to the pseudo node `~peer-relay` with hop count 0. Older routers
//! neither deliver (not addressed to them) nor forward (hop count 0) it.
use crate::overlay::OverlayEnvelope;
use crate::signaling::MessageContent;
use crate::types::NodeId;
use bincode::Options;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub const PEER_RELAY_NODE_ID: &str = "~peer-relay";
const VERSION: u8 = 1;
pub(super) const MAX_ID_LEN: usize = 256;
pub(super) const MAX_ADVERT_PEERS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum CloseReason {
    Normal = 0,
    Refused = 1,
    Glare = 2,
    Limit = 3,
    Timeout = 4,
    Violation = 5,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Frame {
    Advert {
        accepting: bool,
        load: u8,
        registered: bool,
        peers: Vec<NodeId>,
    },
    Register,
    /// endpoint → relay; `peer` is the requested responder.
    Open {
        circuit: u64,
        peer: NodeId,
        nonce: [u8; 32],
        tag: [u8; 16],
    },
    /// relay → responder; `peer` is the initiator as attested by the relay's
    /// link (never the initiator's own claim). A separate variant because a
    /// node can be relay and endpoint at once.
    RelayedOpen {
        circuit: u64,
        peer: NodeId,
        nonce: [u8; 32],
        tag: [u8; 16],
    },
    Accept {
        circuit: u64,
        nonce: [u8; 32],
        tag: [u8; 16],
    },
    Data {
        circuit: u64,
        method: u8,
        counter: u64,
        sealed: Bytes,
    },
    Close {
        circuit: u64,
        reason: u8,
    },
    // The variants below were added later: append only, so that older nodes
    // keep decoding the ones above and ignore these.
    /// relay → relay: members registered with and directly connected to the
    /// sender, i.e. the targets it accepts `TransitOpen` for.
    RelayPeers {
        accepting: bool,
        peers: Vec<NodeId>,
    },
    /// relay → relay: `initiator` (a neighbour of the sending relay) wants
    /// `peer` (a neighbour of the receiving one). Never forwarded again.
    TransitOpen {
        circuit: u64,
        initiator: NodeId,
        peer: NodeId,
        nonce: [u8; 32],
        tag: [u8; 16],
    },
}

pub(super) fn encode(from: &NodeId, frame: &Frame) -> Bytes {
    let mut body = vec![VERSION];
    body.extend(crate::overlay::wire::serialize(frame).expect("frame encoding cannot fail"));
    let envelope = OverlayEnvelope::without_msg_id(
        from.clone(),
        NodeId(PEER_RELAY_NODE_ID.to_string()),
        0,
        MessageContent::Raw(Bytes::from(body)),
    );
    Bytes::from(crate::overlay::wire::serialize(&envelope).expect("envelope encoding cannot fail"))
}

/// bincode varint length: < 251 inline, then 251/252/253 = u16/u32/u64 LE.
fn read_len(data: &[u8]) -> Option<(usize, usize)> {
    let (len, used) = match *data.first()? {
        n @ 0..=250 => (n as u64, 1),
        251 => (
            u16::from_le_bytes(data.get(1..3)?.try_into().ok()?) as u64,
            3,
        ),
        252 => (
            u32::from_le_bytes(data.get(1..5)?.try_into().ok()?) as u64,
            5,
        ),
        253 => (u64::from_le_bytes(data.get(1..9)?.try_into().ok()?), 9),
        _ => return None,
    };
    Some((usize::try_from(len).ok()?, used))
}

/// Cheap check on raw link bytes: parses only the envelope's `from` and `to`.
pub fn is_relay_frame(data: &[u8]) -> bool {
    let Some((from_len, used)) = read_len(data) else {
        return false;
    };
    let Some(rest) = data.get(used.saturating_add(from_len)..) else {
        return false;
    };
    let Some((to_len, used)) = read_len(rest) else {
        return false;
    };
    to_len == PEER_RELAY_NODE_ID.len()
        && rest.get(used..used + to_len) == Some(PEER_RELAY_NODE_ID.as_bytes())
}

pub(super) fn decode(data: &[u8]) -> Option<Frame> {
    let envelope: OverlayEnvelope = crate::overlay::wire::deserialize(data).ok()?;
    if envelope.to.0 != PEER_RELAY_NODE_ID {
        return None;
    }
    let MessageContent::Raw(body) = envelope.content else {
        return None;
    };
    let (&version, frame) = body.split_first()?;
    if version != VERSION {
        return None;
    }
    let frame: Frame = bincode::DefaultOptions::new()
        .with_limit(frame.len() as u64)
        .deserialize(frame)
        .ok()?;
    let id_ok = |id: &NodeId| !id.0.is_empty() && id.0.len() <= MAX_ID_LEN;
    let valid = match &frame {
        Frame::Advert { peers, load, .. } => {
            peers.len() <= MAX_ADVERT_PEERS && *load <= 100 && peers.iter().all(id_ok)
        }
        Frame::RelayPeers { peers, .. } => {
            peers.len() <= MAX_ADVERT_PEERS && peers.iter().all(id_ok)
        }
        Frame::Open { peer, .. } | Frame::RelayedOpen { peer, .. } => id_ok(peer),
        Frame::TransitOpen {
            initiator, peer, ..
        } => id_ok(initiator) && id_ok(peer),
        _ => true,
    };
    valid.then_some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::overlay::node_store::NodeStore;
    use crate::overlay::OverlayRouter;
    use std::sync::{Arc, Mutex};

    fn data_frame() -> Frame {
        Frame::Data {
            circuit: 7,
            method: 0,
            counter: 1,
            sealed: Bytes::from_static(b"sealed"),
        }
    }

    #[test]
    fn frames_round_trip_and_peek_only_matches_relay_frames() {
        let from = NodeId("a".repeat(300));
        for frame in [
            data_frame(),
            Frame::Register,
            Frame::Advert {
                accepting: true,
                load: 3,
                registered: false,
                peers: vec![NodeId("b".into())],
            },
            Frame::RelayPeers {
                accepting: true,
                peers: vec![NodeId("b".into())],
            },
            Frame::TransitOpen {
                circuit: 1,
                initiator: NodeId("a".into()),
                peer: NodeId("b".into()),
                nonce: [1; 32],
                tag: [2; 16],
            },
        ] {
            let bytes = encode(&from, &frame);
            assert!(is_relay_frame(&bytes));
            assert_eq!(decode(&bytes), Some(frame));
        }
        let ordinary = OverlayEnvelope::new(
            NodeId("a".into()),
            NodeId("~peer-relayx".into()),
            0,
            MessageContent::Raw(Bytes::from_static(b"x")),
        );
        let ordinary = crate::overlay::wire::serialize(&ordinary).unwrap();
        assert!(!is_relay_frame(&ordinary));
        assert!(!is_relay_frame(b""));
        assert!(!is_relay_frame(&[255, 1, 2]));
    }

    #[test]
    fn decode_bounds_lists_and_ids() {
        let peers = vec![NodeId("p".into()); MAX_ADVERT_PEERS + 1];
        let frame = Frame::Advert {
            accepting: true,
            load: 0,
            registered: true,
            peers,
        };
        assert_eq!(decode(&encode(&NodeId("r".into()), &frame)), None);
        let open = Frame::Open {
            circuit: 1,
            peer: NodeId("x".repeat(MAX_ID_LEN + 1)),
            nonce: [0; 32],
            tag: [0; 16],
        };
        assert_eq!(decode(&encode(&NodeId("r".into()), &open)), None);
    }

    #[test]
    fn existing_router_silently_ignores_relay_frames() {
        let router = OverlayRouter::new(
            &Config::default(),
            Arc::new(Mutex::new(NodeStore::new())),
            NodeId("old".into()),
        );
        let link = NodeId("wire-ignore-link".into());
        router.sync_connection_states(&[(link.clone(), crate::types::ConnectionState::Connected)]);
        let bytes = encode(&link, &data_frame());
        let envelope: OverlayEnvelope = crate::overlay::wire::deserialize(&bytes).unwrap();
        // The engine delivers only envelopes addressed to itself or broadcast.
        assert!(envelope.to != router.local_node_id && !envelope.to.is_broadcast());
        router.learn_route(&envelope.from, &link);
        let result = router.handle_envelope(envelope, link.clone());
        assert!(!result
            .actions
            .iter()
            .any(|a| matches!(a, crate::action::OverlayAction::SendMessage { .. })));
        let relay_id = NodeId(PEER_RELAY_NODE_ID.into());
        assert_eq!(
            router.routing_table.lock().unwrap().get_next_hop(&relay_id),
            None
        );
        crate::stats::STATS.remove_node(&link);
    }
}
