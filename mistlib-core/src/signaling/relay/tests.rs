use super::*;
use crate::action::OverlayAction;
use crate::config::Config;
use crate::overlay::{ActionHandler, OverlayRouter};
use crate::signaling::{SignalingData, SignalingType};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Default)]
struct RecordingSignaler {
    sent: Mutex<Vec<NodeId>>,
    resets: AtomicUsize,
    alive: Mutex<Vec<NodeId>>,
    /// Fail like a signaler that does not know the peer's key.
    fail: bool,
    resolved: Mutex<Vec<NodeId>>,
    protocols: Option<Arc<crate::protocol::PeerProtocols>>,
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Signaler for RecordingSignaler {
    fn protocols(&self) -> Option<&crate::protocol::PeerProtocols> {
        self.protocols.as_deref()
    }

    async fn send_signaling(&self, to: &NodeId, _msg: MessageContent) -> crate::error::Result<()> {
        if self.fail {
            return Err(crate::error::MistError::RouteNotFound(to.clone()));
        }
        self.sent.lock().unwrap().push(to.clone());
        Ok(())
    }

    async fn resolve_peer_key(&self, peer: &NodeId) {
        self.resolved.lock().unwrap().push(peer.clone());
    }

    async fn note_peer_alive(&self, peer: &NodeId) {
        self.alive.lock().unwrap().push(peer.clone());
    }

    async fn reset_session(&self) -> crate::error::Result<()> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn close(&self) -> crate::error::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingActionHandler {
    actions: Mutex<Vec<OverlayAction>>,
}

impl ActionHandler for RecordingActionHandler {
    fn handle_action(&self, action: OverlayAction) {
        self.actions.lock().unwrap().push(action);
    }
}

#[derive(Default)]
struct RecordingSignalingHandler {
    handled: Mutex<Vec<MessageContent>>,
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl SignalingHandler for RecordingSignalingHandler {
    async fn handle_message(&self, msg: MessageContent) -> crate::error::Result<()> {
        self.handled.lock().unwrap().push(msg);
        Ok(())
    }
}

fn signaling_msg(from: &str, to: &str) -> MessageContent {
    MessageContent::Data(SignalingData {
        sender_id: NodeId(from.to_string()),
        receiver_id: NodeId(to.to_string()),
        room_id: "room".to_string(),
        data: "{}".to_string(),
        signaling_type: SignalingType::Offer,
    })
}

#[test]
fn discovery_only_ingress_remembers_route_without_confirming_progress() {
    for ingress in [SignalingRoute::WebSocket, SignalingRoute::Overlay] {
        for signaling_type in [SignalingType::Request, SignalingType::Rejoin] {
            let bootstrap = Arc::new(RecordingSignaler::default());
            let (routes, _) = make_relay(
                Arc::new(RecordingActionHandler::default()),
                bootstrap.clone(),
            );
            let inner = Arc::new(RecordingSignalingHandler::default());
            let handler = RoutedSignalingHandler::new(routes.clone(), inner.clone(), ingress);
            let MessageContent::Data(mut data) = signaling_msg("peer", "local") else {
                unreachable!()
            };
            data.signaling_type = signaling_type;
            futures::executor::block_on(handler.handle_message(MessageContent::Data(data)))
                .unwrap();
            assert!(bootstrap.alive.lock().unwrap().is_empty());
            assert_eq!(routes.route_for(&NodeId("peer".into())), Some(ingress));
            assert_eq!(inner.handled.lock().unwrap().len(), 1);
        }
    }
}

fn make_relay(
    handler: Arc<RecordingActionHandler>,
    bootstrap: Arc<RecordingSignaler>,
) -> (Arc<RoutedSignaler>, Arc<OverlayRouter>) {
    let router = Arc::new(OverlayRouter::new(
        &Config::new_default(),
        Arc::new(Mutex::new(crate::overlay::node_store::NodeStore::new())),
        NodeId("local".to_string()),
    ));
    let overlay = Arc::new(OverlayTransport {
        router: router.clone(),
        action_handler: handler,
    });
    (Arc::new(RoutedSignaler::new(bootstrap, overlay)), router)
}

#[test]
fn nd_overlay_route_cannot_replace_discovery_and_the_authenticated_node_binding() {
    use crate::signaling::nostr::DiscoveryTable;
    use futures::executor::block_on;
    let mut table =
        DiscoveryTable::with_nd_features(Some(["nd1.37".into(), "ndp.01abcdef2345".into()]));
    let protocols = table.protocols();
    let bootstrap = Arc::new(RecordingSignaler {
        protocols: Some(protocols.clone()),
        ..Default::default()
    });
    let actions = Arc::new(RecordingActionHandler::default());
    let (relay, router) = make_relay(actions.clone(), bootstrap.clone());
    let inner = Arc::new(RecordingSignalingHandler::default());
    let handler =
        RoutedSignalingHandler::new(relay.clone(), inner.clone(), SignalingRoute::Overlay);
    let peer = NodeId("peer".into());
    router
        .routing_table
        .lock()
        .unwrap()
        .on_connected(peer.clone());
    assert!(relay.has_overlay_route(&peer));
    // Anonymous broadcast discovery must remain available in ND rooms.
    block_on(relay.send_signaling(&NodeId::broadcast(), signaling_msg("local", ""))).unwrap();
    assert_eq!(*bootstrap.sent.lock().unwrap(), [NodeId::broadcast()]);
    let local = protocols.announcement(&[]);
    for announced in [false, true] {
        if announced {
            assert!(protocols.observe("key", &local, &[local.tag()]));
        }
        assert!(block_on(relay.send_signaling(&peer, signaling_msg("local", "peer"))).is_err());
        block_on(handler.handle_message(signaling_msg("peer", "local"))).unwrap();
        assert!(inner.handled.lock().unwrap().is_empty());
        assert!(actions.actions.lock().unwrap().is_empty());
        assert!(relay.route_for(&peer).is_none());
    }
    table.bind_node(peer.clone(), "key".into(), u64::MAX);
    block_on(handler.handle_message(signaling_msg("peer", "local"))).unwrap();
    assert_eq!(inner.handled.lock().unwrap().len(), 1);
    assert_eq!(relay.route_for(&peer), Some(SignalingRoute::Overlay));
    block_on(relay.send_signaling(&peer, signaling_msg("local", "peer"))).unwrap();
    assert!(!actions.actions.lock().unwrap().is_empty());
    assert!(!protocols.observe("key", &local, &[]));
    assert!(block_on(relay.send_signaling(&peer, signaling_msg("local", "peer"))).is_err());
}

#[test]
fn retry_exception_requires_a_live_next_hop_not_a_remembered_ingress() {
    let (relay, router) = make_relay(
        Arc::new(RecordingActionHandler::default()),
        Arc::new(RecordingSignaler::default()),
    );
    let target = NodeId("target".into());
    let hop = NodeId("hop".into());
    relay.remember_route(&target, SignalingRoute::Overlay);
    assert!(!relay.has_overlay_route(&target));
    let mut table = router.routing_table.lock().unwrap();
    table.on_connected(hop.clone());
    drop(table);
    assert!(!relay.has_overlay_route(&target));
    router
        .routing_table
        .lock()
        .unwrap()
        .add_route(target.clone(), hop.clone());
    assert!(relay.has_overlay_route(&target));
    router.routing_table.lock().unwrap().on_disconnected(&hop);
    assert!(!relay.has_overlay_route(&target));
}

#[test]
fn server_signaling_uses_bootstrap_route() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(handler.clone(), bootstrap.clone());

    futures::executor::block_on(relay.send_signaling(
        &NodeId("server".to_string()),
        signaling_msg("local", "server"),
    ))
    .unwrap();

    assert_eq!(
        bootstrap.sent.lock().unwrap().as_slice(),
        &[NodeId("server".to_string())]
    );
    assert!(handler.actions.lock().unwrap().is_empty());
}

#[test]
fn broadcast_signaling_uses_bootstrap_route() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(handler.clone(), bootstrap.clone());

    futures::executor::block_on(
        relay.send_signaling(&NodeId::broadcast(), signaling_msg("local", "")),
    )
    .unwrap();

    assert_eq!(
        bootstrap.sent.lock().unwrap().as_slice(),
        &[NodeId::broadcast()]
    );
    assert!(handler.actions.lock().unwrap().is_empty());
}

#[test]
fn bootstrap_ingress_peer_uses_bootstrap_response_path() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(handler.clone(), bootstrap.clone());
    relay.remember_route(&NodeId("peer-a".to_string()), SignalingRoute::WebSocket);

    futures::executor::block_on(relay.send_signaling(
        &NodeId("peer-a".to_string()),
        signaling_msg("local", "peer-a"),
    ))
    .unwrap();

    assert_eq!(
        bootstrap.sent.lock().unwrap().as_slice(),
        &[NodeId("peer-a".to_string())]
    );
    assert!(handler.actions.lock().unwrap().is_empty());
}

#[test]
fn overlay_route_overrides_stale_bootstrap_ingress_route() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, router) = make_relay(handler.clone(), bootstrap.clone());
    relay.remember_route(&NodeId("peer-a".to_string()), SignalingRoute::WebSocket);
    router
        .routing_table
        .lock()
        .unwrap()
        .on_connected(NodeId("peer-a".to_string()));

    futures::executor::block_on(relay.send_signaling(
        &NodeId("peer-a".to_string()),
        signaling_msg("local", "peer-a"),
    ))
    .unwrap();

    assert!(bootstrap.sent.lock().unwrap().is_empty());
    assert!(matches!(
        handler.actions.lock().unwrap().as_slice(),
        [OverlayAction::SendMessage { to, .. }] if *to == NodeId("peer-a".to_string())
    ));
}

/// Receivers reject overlay signaling that a third node relayed, and a learned
/// route may be dead anyway, so a peer that is not a neighbour is reached over
/// the bootstrap channel. The overlay is only the backup.
#[test]
fn learned_route_is_only_a_backup_for_the_bootstrap_channel() {
    let peer = NodeId("peer-a".to_string());
    let hop = NodeId("hop".to_string());
    for (ingress, bootstrap_works) in [
        (Some(SignalingRoute::WebSocket), true),
        (Some(SignalingRoute::Overlay), true),
        (None, true),
        (None, false),
    ] {
        let handler = Arc::new(RecordingActionHandler::default());
        let bootstrap = Arc::new(RecordingSignaler {
            fail: !bootstrap_works,
            ..Default::default()
        });
        let (relay, router) = make_relay(handler.clone(), bootstrap.clone());
        {
            let mut table = router.routing_table.lock().unwrap();
            table.on_connected(hop.clone());
            table.add_route(peer.clone(), hop.clone());
        }
        if let Some(ingress) = ingress {
            relay.remember_route(&peer, ingress);
        }

        futures::executor::block_on(relay.send_signaling(&peer, signaling_msg("local", "peer-a")))
            .unwrap();

        assert_eq!(
            bootstrap.sent.lock().unwrap().len(),
            bootstrap_works as usize
        );
        assert_eq!(
            handler.actions.lock().unwrap().len(),
            !bootstrap_works as usize
        );
        // An unknown key is asked for, so that the next attempt can use it.
        assert_eq!(
            bootstrap.resolved.lock().unwrap().len(),
            !bootstrap_works as usize
        );
    }
}

#[test]
fn overlay_ingress_peer_uses_overlay_response_path() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, router) = make_relay(handler.clone(), bootstrap.clone());
    router
        .routing_table
        .lock()
        .unwrap()
        .on_connected(NodeId("peer-a".to_string()));
    relay.remember_route(&NodeId("peer-a".to_string()), SignalingRoute::Overlay);

    futures::executor::block_on(relay.send_signaling(
        &NodeId("peer-a".to_string()),
        signaling_msg("local", "peer-a"),
    ))
    .unwrap();

    assert!(bootstrap.sent.lock().unwrap().is_empty());
    assert!(matches!(
        handler.actions.lock().unwrap().as_slice(),
        [OverlayAction::SendMessage { to, .. }] if *to == NodeId("peer-a".to_string())
    ));
}

#[test]
fn routed_handler_records_ingress_route_before_forwarding_message() {
    let action_handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(action_handler, bootstrap);
    let inner = Arc::new(RecordingSignalingHandler::default());
    let handler =
        RoutedSignalingHandler::new(relay.clone(), inner.clone(), SignalingRoute::WebSocket);

    let msg = signaling_msg("peer-a", "local");
    futures::executor::block_on(handler.handle_message(msg)).unwrap();

    assert_eq!(
        relay.route_for(&NodeId("peer-a".to_string())),
        Some(SignalingRoute::WebSocket)
    );
    assert_eq!(inner.handled.lock().unwrap().len(), 1);
}

/// Reproduces the reconnect-flap root cause: a peer that has *previously*
/// exchanged signaling over the overlay (its direct WebRTC connection) but
/// whose live overlay route is currently missing -- e.g. the peer's
/// connection just dropped and is mid-reconnect, or it was just
/// re-established and the routing table's connected-node set hasn't been
/// resynced by the next periodic tick yet (`MistEngine::tick`, ~1s cadence).
/// Before the fix, this hit the same `None => overlay` arm as a genuinely
/// unknown peer and failed with `RouteNotFound`, silently dropping the exact
/// Offer/Answer/ICE-restart message needed to complete or recover this
/// peer's own connection -- wedging it until a full peer teardown occurred.
/// `to` is always a direct signaling counterpart here (never a third node
/// being relayed through someone else), so falling back to the always-on
/// bootstrap WebSocket is safe and self-limited to this reconnect window.
#[test]
fn stale_overlay_route_without_live_connection_falls_back_to_bootstrap() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, router) = make_relay(handler.clone(), bootstrap.clone());
    let peer = NodeId("peer-a".to_string());

    // Simulate history: the peer was a live overlay neighbor before (so its
    // route got remembered as Overlay), then disconnected -- `on_disconnected`
    // clears it from `connected_nodes`, but `RoutedSignaler`'s own per-peer
    // route memory is untouched by that (no link between the two today).
    router
        .routing_table
        .lock()
        .unwrap()
        .on_connected(peer.clone());
    relay.remember_route(&peer, SignalingRoute::Overlay);
    router.routing_table.lock().unwrap().on_disconnected(&peer);

    futures::executor::block_on(relay.send_signaling(&peer, signaling_msg("local", "peer-a")))
        .expect("signaling to a known peer must not be dropped just because its overlay route is momentarily stale");

    assert_eq!(bootstrap.sent.lock().unwrap().as_slice(), &[peer]);
    assert!(
        handler.actions.lock().unwrap().is_empty(),
        "must not attempt to send over the (routeless) overlay path"
    );
}

#[test]
fn peer_without_recorded_route_defaults_to_overlay_without_bootstrap_fallback() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(handler.clone(), bootstrap.clone());

    let err = futures::executor::block_on(relay.send_signaling(
        &NodeId("peer-a".to_string()),
        signaling_msg("local", "peer-a"),
    ))
    .unwrap_err();

    assert!(matches!(err, crate::error::MistError::RouteNotFound(_)));
    assert!(bootstrap.sent.lock().unwrap().is_empty());
    assert!(handler.actions.lock().unwrap().is_empty());
}

#[test]
fn reset_session_clears_recorded_routes_and_resets_bootstrap() {
    let handler = Arc::new(RecordingActionHandler::default());
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(handler, bootstrap.clone());
    let peer = NodeId("peer-a".to_string());
    relay.remember_route(&peer, SignalingRoute::WebSocket);

    futures::executor::block_on(relay.reset_session()).unwrap();

    assert_eq!(relay.route_for(&peer), None);
    assert_eq!(bootstrap.resets.load(Ordering::SeqCst), 1);
}

/// Traffic arriving over the overlay must reach the bootstrap signaler's
/// liveness hook. This is the ingress the refresh path used to miss: once a
/// pair is connected `RoutedSignaler` prefers the overlay, so no relay
/// message ever renews the peer's `DiscoveryTable` binding and it lapses
/// while the peer is plainly alive.
#[test]
fn overlay_ingress_reports_the_peer_as_alive_to_the_bootstrap_signaler() {
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(
        Arc::new(RecordingActionHandler::default()),
        bootstrap.clone(),
    );
    let inner = Arc::new(RecordingSignalingHandler::default());
    let handler = RoutedSignalingHandler::new(relay, inner.clone(), SignalingRoute::Overlay);

    futures::executor::block_on(handler.handle_message(signaling_msg("peer-a", "local"))).unwrap();

    assert_eq!(
        bootstrap.alive.lock().unwrap().as_slice(),
        &[NodeId("peer-a".to_string())],
        "overlay ingress must refresh the bootstrap signaler's per-peer state"
    );
    assert_eq!(
        inner.handled.lock().unwrap().len(),
        1,
        "message still delivered"
    );
}

/// The hook is deliberately unconditional: the WebSocket ingress reports too,
/// even though the Nostr handler already refreshes there. Duplicating an
/// idempotent `max()` refresh is cheaper than another per-ingress condition
/// for a future transport to be forgotten in.
#[test]
fn websocket_ingress_reports_liveness_too() {
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(
        Arc::new(RecordingActionHandler::default()),
        bootstrap.clone(),
    );
    let handler = RoutedSignalingHandler::new(
        relay,
        Arc::new(RecordingSignalingHandler::default()),
        SignalingRoute::WebSocket,
    );

    futures::executor::block_on(handler.handle_message(signaling_msg("peer-b", "local"))).unwrap();

    assert_eq!(
        bootstrap.alive.lock().unwrap().as_slice(),
        &[NodeId("peer-b".to_string())]
    );
}

/// A non-`Data` message carries no sender to attribute liveness to.
#[test]
fn liveness_is_not_reported_for_messages_without_a_sender() {
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _router) = make_relay(
        Arc::new(RecordingActionHandler::default()),
        bootstrap.clone(),
    );
    let handler = RoutedSignalingHandler::new(
        relay,
        Arc::new(RecordingSignalingHandler::default()),
        SignalingRoute::Overlay,
    );

    futures::executor::block_on(handler.handle_message(MessageContent::from(vec![1u8, 2, 3])))
        .unwrap();

    assert!(bootstrap.alive.lock().unwrap().is_empty());
}

#[test]
fn s5_pair_retry_survives_second_isolation_recovery_without_new_ingress() {
    use crate::signaling::courtesy::{IdentityRecovery, PairBackoff};
    use web_time::{Duration, Instant};
    let bootstrap = Arc::new(RecordingSignaler::default());
    let (relay, _) = make_relay(
        Arc::new(RecordingActionHandler::default()),
        bootstrap.clone(),
    );
    let local = NodeId("z".into());
    let peer = NodeId("a".into());
    relay.remember_route(&peer, SignalingRoute::WebSocket);
    let mut identity = IdentityRecovery::default();
    identity.connected();
    assert!(identity.take_rotation());
    futures::executor::block_on(relay.reset_session_with_reason("isolation_recovery")).unwrap();
    // Rotation traffic re-establishes ingress, as in the measured t=18/34s attempts.
    relay.remember_route(&peer, SignalingRoute::WebSocket);
    let now = Instant::now();
    let mut pairs = PairBackoff::default();
    for seconds in [0, 6, 12] {
        pairs.started(&peer);
        pairs.failed(&peer, now + Duration::from_secs(seconds), 0.5);
    }
    assert!(!identity.take_rotation());
    futures::executor::block_on(relay.reset_session_with_reason("isolation_recovery")).unwrap();
    // No new Request/discovery ingress follows the second recovery.
    for seconds in [24, 84, 144, 204] {
        let due = pairs.poll_nudges(
            &local,
            now + Duration::from_secs(seconds),
            0.5,
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(due, vec![peer.clone()]);
        let MessageContent::Data(mut data) = signaling_msg("z", "a") else {
            unreachable!()
        };
        data.signaling_type = SignalingType::Request;
        futures::executor::block_on(relay.send_signaling(&peer, MessageContent::Data(data)))
            .expect("due CONNECT_REQUEST must reach bootstrap after no-rotation recovery");
    }
    assert_eq!(bootstrap.sent.lock().unwrap().len(), 4);
}

/// Neither route lets anyone but the key holder open a link in a key-bound name.
#[tokio::test]
async fn key_bound_offers_pass_only_with_their_proof_on_every_route() {
    use crate::node_identity::tests::test_identity;
    let local = NodeId("local".into());
    let alice = test_identity(1);
    let sent = Arc::new(RecordingSignalingHandler::default());
    struct Capture(Arc<RecordingSignalingHandler>);
    #[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait)]
    impl Signaler for Capture {
        async fn send_signaling(&self, _: &NodeId, msg: MessageContent) -> crate::Result<()> {
            self.0.handle_message(msg).await
        }
        async fn close(&self) -> crate::Result<()> {
            Ok(())
        }
    }
    let overlay = |id: &NodeId| {
        Arc::new(OverlayTransport {
            router: Arc::new(OverlayRouter::new(
                &Config::new_default(),
                Arc::new(Mutex::new(crate::overlay::node_store::NodeStore::new())),
                id.clone(),
            )),
            action_handler: Arc::new(RecordingActionHandler::default()),
        })
    };
    let sender = RoutedSignaler::new(Arc::new(Capture(sent.clone())), overlay(&alice.node_id()))
        .with_node_identity("room".into(), alice.node_id(), Some(alice.clone()));
    sender.remember_route(&local, SignalingRoute::WebSocket);
    let offer = signaling_msg(&alice.node_id().0, "local");
    sender.send_signaling(&local, offer.clone()).await.unwrap();
    let sealed = sent.handled.lock().unwrap().pop().unwrap();

    let receiver = Arc::new(
        RoutedSignaler::new(Arc::new(RecordingSignaler::default()), overlay(&local))
            .with_node_identity("room".into(), local.clone(), None),
    );
    for ingress in [SignalingRoute::WebSocket, SignalingRoute::Overlay] {
        let inner = Arc::new(RecordingSignalingHandler::default());
        let handler = RoutedSignalingHandler::new(receiver.clone(), inner.clone(), ingress);
        handler.handle_message(offer.clone()).await.unwrap();
        assert!(inner.handled.lock().unwrap().is_empty());
        assert_eq!(receiver.route_for(&alice.node_id()), None);
        handler.handle_message(sealed.clone()).await.unwrap();
        let handled = inner.handled.lock().unwrap().pop().unwrap();
        let (MessageContent::Data(handled), MessageContent::Data(offer)) = (handled, &offer) else {
            panic!("expected signaling data");
        };
        assert_eq!(handled, *offer);
        receiver.peer_routes.lock().unwrap().clear();
    }
}
