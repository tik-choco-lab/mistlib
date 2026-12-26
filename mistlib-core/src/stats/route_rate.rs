//! Storage payload rates for a single observed route, shared by native and WASM.
use crate::storage::telemetry::StorageSnapshot;
use crate::transport::peer_route::{PeerPath, PeerRoute};
use crate::types::{ConnectionState, NodeId};
use std::time::Duration;

/// The cumulative storage counters and peerRoutes from one observation.
pub struct StorageSample<'a> {
    pub storage: &'a StorageSnapshot,
    pub routes: &'a [PeerRoute],
}

/// Average payload throughput. Submitted bytes do not imply delivery.
#[derive(Debug)]
pub struct RouteRate<'a> {
    pub route: &'a PeerRoute,
    pub submitted_bytes_per_second: f64,
    pub accepted_bytes_per_second: f64,
}

impl<'a> StorageSample<'a> {
    /// Storage counters cover the whole process. Supply all transfers contributing
    /// to either direction over the entire interval as (room, remote peer) pairs,
    /// including transfers that already finished. Connected peers alone do not
    /// identify transfers (a relay may itself have a direct connection).
    ///
    /// Pass an empty slice if attribution is unknown or the path changed between
    /// observations and changed back. Endpoint snapshots cannot detect such a switch.
    /// Use consecutive samples so an invalid interval does not affect the next one.
    pub fn rate_since(
        &self,
        previous: &StorageSample<'_>,
        elapsed: Duration,
        transfers: &[(&str, &NodeId)],
    ) -> Option<RouteRate<'a>> {
        let &[(room, peer)] = transfers else {
            return None;
        };
        let route = self.connected_route(room, peer)?;
        let old = previous.connected_route(room, peer)?;
        if elapsed.is_zero() || old.path != route.path || old.via != route.via {
            return None;
        }

        let sent = self
            .storage
            .responder_bytes_submitted
            .checked_sub(previous.storage.responder_bytes_submitted)?;
        let received = self
            .storage
            .accepted_bytes
            .checked_sub(previous.storage.accepted_bytes)?;
        let seconds = elapsed.as_secs_f64();
        Some(RouteRate {
            route,
            submitted_bytes_per_second: sent as f64 / seconds,
            accepted_bytes_per_second: received as f64 / seconds,
        })
    }

    fn connected_route(&self, room: &str, peer: &NodeId) -> Option<&'a PeerRoute> {
        let mut rows = self
            .routes
            .iter()
            .filter(|r| r.room == room && &r.id == peer);
        let route = rows.next()?;
        if rows.next().is_some() || route.state != ConnectionState::Connected {
            return None;
        }
        // A circuit without a first hop is moving to another relay.
        if (route.path? == PeerPath::PeerRelay) != route.via.is_some() {
            return None;
        }
        Some(route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PeerPath::*;

    fn route(path: PeerPath, via: Option<&str>) -> PeerRoute {
        PeerRoute {
            room: "dummy-room".into(),
            id: NodeId("dummy-peer".into()),
            state: ConnectionState::Connected,
            path: Some(path),
            via: via.map(|id| NodeId(id.into())),
            direct_state: if path == PeerRelay {
                ConnectionState::Connecting
            } else {
                ConnectionState::Connected
            },
        }
    }

    fn counters(sent: u64, received: u64) -> StorageSnapshot {
        StorageSnapshot {
            responder_bytes_submitted: sent,
            accepted_bytes: received,
            ..Default::default()
        }
    }

    #[test]
    fn attributes_payload_deltas_to_the_room_peer_and_path() {
        for path in [WebRtc, IceQuic, Qmux, LocalLink, PeerRelay] {
            let target = route(path, (path == PeerRelay).then_some("dummy-hop"));
            let mut other_room = route(WebRtc, None);
            other_room.room = "dummy-other".into();
            let mut hop = route(WebRtc, None);
            hop.id = NodeId("dummy-hop".into());
            let routes = &[other_room, hop, target];
            let before = StorageSample {
                storage: &counters(100, 200),
                routes,
            };
            let after = StorageSample {
                storage: &counters(150, 325),
                routes,
            };
            let transfers = [("dummy-room", &routes[2].id)];
            let rate = after
                .rate_since(&before, Duration::from_millis(500), &transfers)
                .unwrap();
            assert_eq!(rate.route, &routes[2]);
            assert_eq!(rate.submitted_bytes_per_second, 100.0);
            assert_eq!(rate.accepted_bytes_per_second, 250.0);
        }
    }

    #[test]
    fn skips_changed_or_unresolved_routes_then_resumes() {
        let direct = route(WebRtc, None);
        let relay = route(PeerRelay, Some("dummy-hop"));
        let transfers = [(direct.room.as_str(), &direct.id)];
        let before = StorageSample {
            storage: &counters(10, 20),
            routes: std::slice::from_ref(&relay),
        };
        let mut disconnected = relay.clone();
        disconnected.state = ConnectionState::Disconnected;
        for routes in [
            vec![direct.clone()],
            vec![route(PeerRelay, Some("dummy-other"))],
            vec![route(PeerRelay, None)],
            vec![disconnected],
            vec![relay.clone(), relay.clone()],
            vec![],
        ] {
            let after = StorageSample {
                storage: &counters(20, 40),
                routes: &routes,
            };
            assert!(after
                .rate_since(&before, Duration::from_secs(1), &transfers)
                .is_none());
        }
        let switched = StorageSample {
            storage: &counters(20, 40),
            routes: std::slice::from_ref(&direct),
        };
        let changed_direct = StorageSample {
            storage: &counters(25, 40),
            routes: &[route(IceQuic, None)],
        };
        assert!(changed_direct
            .rate_since(&switched, Duration::from_secs(1), &transfers)
            .is_none());
        let next = StorageSample {
            storage: &counters(25, 40),
            routes: switched.routes,
        };
        let rate = next
            .rate_since(&switched, Duration::from_secs(1), &transfers)
            .unwrap();
        assert_eq!(rate.submitted_bytes_per_second, 5.0);
        assert_eq!(rate.accepted_bytes_per_second, 0.0);
    }

    #[test]
    fn rejects_unknown_or_parallel_transfers_zero_time_and_counter_resets() {
        let mut other = route(PeerRelay, Some("dummy-hop"));
        other.id = NodeId("dummy-other".into());
        let routes = &[route(WebRtc, None), other];
        let transfers = [("dummy-room", &routes[0].id), ("dummy-room", &routes[1].id)];
        let single = &transfers[..1];
        let before = StorageSample {
            storage: &counters(10, 20),
            routes,
        };
        let after = StorageSample {
            storage: &counters(15, 25),
            routes,
        };
        assert!(after
            .rate_since(&before, Duration::from_secs(1), &[])
            .is_none());
        assert!(after
            .rate_since(&before, Duration::from_secs(1), &transfers)
            .is_none());
        assert!(after.rate_since(&before, Duration::ZERO, single).is_none());
        for storage in [counters(0, 25), counters(15, 0)] {
            let reset = StorageSample {
                storage: &storage,
                routes,
            };
            assert!(reset
                .rate_since(&before, Duration::from_secs(1), single)
                .is_none());
            assert!(after
                .rate_since(&reset, Duration::from_secs(1), single)
                .is_some());
        }
    }
}
