//! `get_stats` against a real circuit: three nodes joined by in-memory local
//! links, so that no signaling, ICE or socket is involved.
use super::*;
use crate::engine::tests::session_registry::{session_with_links, REGISTRY_TEST_LOCK};
use crate::engine::ENGINE;
use crate::transports::{LinkSelector, WebRtcTransport};
use async_trait::async_trait;
use mistlib_core::config::Config;
use mistlib_core::signaling::MessageContent;
use mistlib_core::transport::Transport;
use serde_json::{json, Value};
use std::time::Duration;

struct Keys;

#[async_trait]
impl Signaler for Keys {
    async fn send_signaling(&self, _: &NodeId, _: MessageContent) -> Result<()> {
        Ok(())
    }
    async fn close(&self) -> Result<()> {
        Ok(())
    }
    async fn peer_link_secret(&self, _: &NodeId) -> Option<[u8; 32]> {
        Some([7; 32])
    }
}

struct Ignore;
impl NetworkEventHandler for Ignore {
    fn on_event(&self, _: NetworkEvent) {}
}

fn id(name: &str) -> NodeId {
    NodeId(name.into())
}

async fn node(name: &str, room: &str, serve: bool) -> Arc<LinkSelector> {
    let mut config = Config::new_default();
    config.peer_relay.serve = serve;
    config.peer_relay.fallback_delay_ms = 100;
    let signaler = Arc::new(Keys);
    let wt = Arc::new(WebRtcTransport::new(signaler.clone(), id(name)));
    wt.set_room_id(room.into());
    let runtime = crate::runtime::TokioRuntime::new(ENGINE.runtime.handle().clone());
    let links = Arc::new(LinkSelector::new(wt).with_peer_relay(
        &config,
        id(name),
        room.into(),
        signaler,
        Arc::new(runtime),
    ));
    links.start(Arc::new(Ignore)).await.unwrap();
    // It would drop the states `set_webrtc` writes without a connection.
    links.stop_session_sweeper();
    links
}

/// Installs `to` as a local link of `from` and carries its frames over.
fn pipe(room: &str, from: (&str, &Arc<LinkSelector>), to: (&str, &Arc<LinkSelector>)) {
    let (_, mut queue) = from
        .1
        .local_links()
        .install(room, &id(to.0), 65536, CancellationToken::new(), &Keys)
        .unwrap();
    let (sender, receiver) = (id(from.0), to.1.local_links().clone());
    ENGINE.runtime.spawn(async move {
        while let Some(item) = queue.recv().await {
            receiver.receive(&sender, item.data);
            if let Some(done) = item.done {
                let _ = done.send(Ok(()));
            }
        }
    });
}

fn set_webrtc(links: &LinkSelector, peer: &str, state: ConnectionState) {
    let mut states = links.webrtc().connection_states.write().unwrap();
    states.insert(id(peer), state);
}

async fn stats() -> Value {
    serde_json::from_str(&ENGINE.get_stats_json().await).unwrap()
}

fn route(stats: &Value, room: &str, peer: &str) -> Value {
    let routes = stats["peerRoutes"].as_array().unwrap();
    let mut rows = routes
        .iter()
        .filter(|row| row["room"] == room && row["id"] == peer);
    let row = rows.next().cloned().unwrap_or_default();
    assert!(rows.next().is_none(), "one row per room and peer");
    row
}

fn node_entry(stats: &Value, peer: &str) -> Value {
    let nodes = stats["nodes"].as_array().unwrap();
    let mut rows = nodes.iter().filter(|row| row["id"] == peer);
    let row = rows.next().cloned().unwrap_or_default();
    assert!(rows.next().is_none(), "nodes stays one entry per NodeId");
    row
}

#[test]
fn stats_tell_relayed_peers_from_direct_ones_in_every_room() {
    ENGINE.runtime.block_on(async {
        let _registry = REGISTRY_TEST_LOCK.lock().await;
        ENGINE.remove_all_sessions().await;
        const RELAYED: &str = "route-relayed";
        const DIRECT: &str = "route-direct";
        let (a, b, r) = ("route-a", "route-b", "route-r");
        let (na, nb, nr) = (
            node(a, RELAYED, false).await,
            node(b, RELAYED, false).await,
            node(r, RELAYED, true).await,
        );
        for (end, links) in [(a, &na), (b, &nb)] {
            pipe(RELAYED, (end, links), (r, &nr));
            pipe(RELAYED, (r, &nr), (end, links));
        }
        // `a` meets the same node in a second room, over WebRTC there.
        let other = node(a, DIRECT, false).await;
        set_webrtc(&other, b, ConnectionState::Connected);
        for (room, links) in [(RELAYED, &na), (DIRECT, &other)] {
            let ctx = session_with_links(room, links.clone());
            assert!(ENGINE.insert_session(room.into(), ctx).await);
        }

        // Only the relay reaches the peer.
        na.peer_relay().unwrap().note_connect(&id(b));
        nb.peer_relay().unwrap().note_connect(&id(a));
        tokio::time::timeout(Duration::from_secs(20), async {
            while na.get_connection_state(&id(b)) != ConnectionState::Connected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the circuit opens");
        let seen = stats().await;
        let relayed = json!({ "room": RELAYED, "id": b, "state": "connected",
            "path": "peerRelay", "via": r, "directState": "disconnected" });
        let direct = json!({ "room": DIRECT, "id": b, "state": "connected",
            "path": "webrtc", "directState": "connected" });
        assert_eq!(route(&seen, RELAYED, b), relayed);
        assert_eq!(route(&seen, DIRECT, b), direct);
        assert_eq!(route(&seen, RELAYED, r)["path"], "localLink");
        // Published fields keep their values.
        let entry = node_entry(&seen, b);
        assert_eq!(entry["connectionState"], "connected");
        assert_eq!(entry["link"], "webrtc");
        assert_eq!(
            seen["peerRelay"]["relayedPeers"],
            json!([{ "id": b, "via": r }])
        );

        // A direct attempt behind the circuit does not look like a direct link.
        set_webrtc(&na, b, ConnectionState::Connecting);
        let row = route(&stats().await, RELAYED, b);
        assert_eq!(row["path"], "peerRelay");
        assert_eq!(row["state"], "connected");
        assert_eq!(row["directState"], "connecting");

        // The direct link returns; the circuit is still draining.
        set_webrtc(&na, b, ConnectionState::Connected);
        na.peer_relay().unwrap().note_direct_connected(&id(b));
        let seen = stats().await;
        let back = json!({ "room": RELAYED, "id": b, "state": "connected",
            "path": "webrtc", "directState": "connected" });
        assert_eq!(route(&seen, RELAYED, b), back);
        assert_eq!(
            seen["peerRelay"]["relayedPeers"],
            json!([{ "id": b, "via": r }])
        );

        // The rooms stay apart when the other one loses the peer.
        set_webrtc(&other, b, ConnectionState::Disconnected);
        let seen = stats().await;
        assert_eq!(route(&seen, DIRECT, b), Value::Null);
        assert_eq!(route(&seen, RELAYED, b), back);

        ENGINE.remove_all_sessions().await;
        for links in [&na, &nb, &nr, &other] {
            links.close_all_peer_connections().await;
        }
    });
}
