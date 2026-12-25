//! Diagnostic view of how each peer of one room is reached right now
//! (`get_stats().peerRoutes`). Native and WASM build it with the same rules.
use crate::types::{ConnectionState, NodeId};
use serde::Serialize;
use std::collections::BTreeMap;

/// What carries the frames for a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerPath {
    #[serde(rename = "webrtc")]
    WebRtc,
    IceQuic,
    /// QMux over TCP/TLS (SPEC-28).
    Qmux,
    LocalLink,
    PeerRelay,
}

/// A direct link in one of the active states, as its transport reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectLink {
    pub id: NodeId,
    pub state: ConnectionState,
    pub path: PeerPath,
}

/// A peer the relay represents while no direct link is connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayedRoute {
    pub id: NodeId,
    /// First relay of the circuit; `None` while it moves to another relay.
    pub via: Option<NodeId>,
    pub direct_state: ConnectionState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerRoute {
    pub room: String,
    pub id: NodeId,
    /// Whether the peer is reachable, whatever the path.
    #[serde(serialize_with = "lowercase")]
    pub state: ConnectionState,
    /// The path in use; `None` until one is connected.
    pub path: Option<PeerPath>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<NodeId>,
    /// The direct link on its own, e.g. a retry behind a working circuit.
    #[serde(serialize_with = "lowercase")]
    pub direct_state: ConnectionState,
}

/// Same spelling as `nodes[].connectionState`.
fn lowercase<S: serde::Serializer>(state: &ConnectionState, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(state)
}

/// One row per peer, sorted by id. A connected direct link wins over a
/// circuit, as it does for sends: the circuit may still be draining.
///
/// Take `relayed` before `direct`, so that a peer moving from its circuit to
/// a direct link in between is not missing from both.
pub fn peer_routes(
    room: &str,
    relayed: Vec<RelayedRoute>,
    direct: Vec<DirectLink>,
) -> Vec<PeerRoute> {
    let mut routes: BTreeMap<String, PeerRoute> = BTreeMap::new();
    for link in direct {
        let route = PeerRoute {
            room: room.to_owned(),
            id: link.id.clone(),
            state: link.state,
            path: (link.state == ConnectionState::Connected).then_some(link.path),
            via: None,
            direct_state: link.state,
        };
        routes.insert(link.id.0, route);
    }
    for relay in relayed {
        let current = routes.get(&relay.id.0);
        if current.is_some_and(|route| route.state == ConnectionState::Connected) {
            continue;
        }
        let route = PeerRoute {
            room: room.to_owned(),
            id: relay.id.clone(),
            state: ConnectionState::Connected,
            path: Some(PeerPath::PeerRelay),
            via: relay.via,
            direct_state: current.map_or(relay.direct_state, |route| route.direct_state),
        };
        routes.insert(relay.id.0, route);
    }
    routes.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn direct(id: &str, state: ConnectionState, path: PeerPath) -> DirectLink {
        DirectLink {
            id: NodeId(id.into()),
            state,
            path,
        }
    }

    fn relayed(id: &str, via: Option<&str>, direct_state: ConnectionState) -> RelayedRoute {
        RelayedRoute {
            id: NodeId(id.into()),
            via: via.map(|via| NodeId(via.into())),
            direct_state,
        }
    }

    #[test]
    fn json_tells_the_path_from_reachability() {
        use ConnectionState::*;
        let routes = peer_routes(
            "room",
            vec![
                relayed("relay-only", Some("r"), Failed),
                relayed("moving", None, Disconnected),
                relayed("retrying", Some("r"), Connecting),
                relayed("just-upgraded", Some("r"), Connecting),
            ],
            vec![
                direct("rtc", Connected, PeerPath::WebRtc),
                direct("quic", Connected, PeerPath::IceQuic),
                direct("local", Connected, PeerPath::LocalLink),
                direct("pending", Connecting, PeerPath::WebRtc),
                direct("retrying", Reconnecting, PeerPath::WebRtc),
                direct("just-upgraded", Connected, PeerPath::IceQuic),
            ],
        );
        let row = |id: &str, state: &str, path: Option<&str>, direct: &str| json!({ "room": "room", "id": id, "state": state, "path": path, "directState": direct });
        let via = |mut row: serde_json::Value| {
            row["via"] = json!("r");
            row
        };
        assert_eq!(
            serde_json::to_value(routes).unwrap(),
            json!([
                row("just-upgraded", "connected", Some("iceQuic"), "connected"),
                row("local", "connected", Some("localLink"), "connected"),
                row("moving", "connected", Some("peerRelay"), "disconnected"),
                row("pending", "connecting", None, "connecting"),
                row("quic", "connected", Some("iceQuic"), "connected"),
                via(row("relay-only", "connected", Some("peerRelay"), "failed")),
                via(row(
                    "retrying",
                    "connected",
                    Some("peerRelay"),
                    "reconnecting"
                )),
                row("rtc", "connected", Some("webrtc"), "connected"),
            ])
        );
    }
}
