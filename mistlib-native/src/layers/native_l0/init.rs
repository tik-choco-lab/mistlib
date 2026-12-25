use crate::engine::{SessionCtx, ENGINE};
use crate::signaling::{BootstrapSignaler, NostrSignaler, WebSocketSignaler};
use crate::transports::{LinkSelector, WebRtcTransport};
use mistlib_core::config::{Config, SignalingMode};
use mistlib_core::node_identity::{check_local_identity, NodeIdentity};
use mistlib_core::overlay::node_store::NodeStore;
use mistlib_core::overlay::OverlayRouter;
use mistlib_core::overlay::OverlayTransport;
use mistlib_core::signaling::{
    RoutedSignaler, RoutedSignalingHandler, Signaler, SignalingHandler, SignalingRoute,
};
use mistlib_core::types::NodeId;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use tokio_util::sync::CancellationToken;

/// `init`/`init_with_config` only set `self_id`/`Config` now (SPEC-15):
/// building a session stack moved to `join_room` (see `build_session_context`
/// below), so a room isn't constructed -- let alone started -- until someone
/// actually joins one.
///
/// Re-initializing with a different node id first leaves every room, joined or
/// still joining, because those sessions announce the previous id. A host that
/// keeps the library loaded across runs (the Unity Editor across Play Mode
/// sessions) would otherwise rejoin under the previous run's identity.
pub(super) fn initialize(local_id: NodeId, signaling_url: String) {
    let previous_id = ENGINE.self_id.lock().unwrap().clone();
    if ENGINE.initialized.load(Ordering::Relaxed) && previous_id != local_id {
        super::room::leave_room();
    }
    set_local_id(local_id);
    set_signaling_url(signaling_url);
    ENGINE.initialized.store(true, Ordering::Relaxed);
}

fn set_local_id(local_id: NodeId) {
    *ENGINE.self_id.lock().unwrap() = local_id;
}

fn set_signaling_url(url: String) {
    ENGINE.config.lock().unwrap().signaling_url = url;
}

/// Builds one room's full session stack (signaler, WebRTC transport,
/// overlay/DNVE3, node store) but does not start or announce it. The caller
/// (`room::join_room`) inserts the result into the session registry and then
/// starts it before reporting ROOM_JOINED and running the network pump.
pub(super) async fn build_session_context(
    room_id: String,
    local_id: NodeId,
) -> mistlib_core::Result<Arc<SessionCtx>> {
    let node_identity = ENGINE.node_identity.lock().unwrap().clone();
    check_local_identity(&local_id, node_identity.as_deref())?;
    let config = ENGINE.config.lock().unwrap().clone();
    let node_store = Arc::new(StdMutex::new(NodeStore::new()));

    let (overlay_transport, router) =
        build_overlay_transport(&config, &local_id, &node_store, room_id.clone())?;
    let signaler = build_signaler(
        &config,
        &local_id,
        router.nd().map(|nd| nd.protocol_features()),
        node_identity.clone(),
    );
    let routed_signaler = Arc::new(
        RoutedSignaler::new(
            signaler.clone() as Arc<dyn Signaler>,
            overlay_transport.clone(),
        )
        .with_node_identity(room_id.clone(), local_id.clone(), node_identity),
    );
    // Read by each new SCTP association; set before this room's PeerConnections.
    sctp::association::set_default_congestion_control(match config.webrtc.sctp_congestion {
        mistlib_core::config::SctpCongestion::Reno => sctp::association::CongestionControl::Reno,
        mistlib_core::config::SctpCongestion::Bbr3 => sctp::association::CongestionControl::Bbr3,
    });
    let webrtc_transport =
        build_webrtc_transport(&routed_signaler, &local_id, &config, room_id.clone());
    crate::transports::selector::set_ice_quic_enabled(config.webrtc.ice_quic);
    let mut link_selector = LinkSelector::new(webrtc_transport.clone());
    if config.webrtc.ice_quic {
        let quic = crate::transports::ice_quic::IceQuicPeers::new(
            local_id.clone(),
            room_id.clone(),
            routed_signaler.clone() as Arc<dyn Signaler>,
            crate::transports::ice_quic::IceQuicConfig::with_ice_servers(
                &config.webrtc.ice_servers,
            )
            .with_qmux(&config.webrtc),
            &webrtc_transport,
        );
        link_selector = link_selector.with_ice_quic(quic);
    }
    // WebSocket signaling has no per-peer keys, so circuits could never open.
    if (config.peer_relay.enabled || config.peer_relay.serve)
        && config.signaling.mode != SignalingMode::WebSocket
    {
        link_selector = link_selector.with_peer_relay(
            &config,
            local_id.clone(),
            room_id.clone(),
            routed_signaler.clone() as Arc<dyn Signaler>,
            Arc::new(crate::runtime::TokioRuntime::new(
                ENGINE.runtime.handle().clone(),
            )),
        );
        if let Some(relay) = link_selector.peer_relay() {
            router
                .routing_table
                .lock()
                .unwrap()
                .set_sealed_peers(relay.sealed_peers());
        }
    }
    let link_selector = Arc::new(link_selector);
    if let Some(nd) = router.nd() {
        nd.bind_session(&signaler, link_selector.clone());
    }
    let ws_signaling_handler = Arc::new(RoutedSignalingHandler::new(
        routed_signaler.clone(),
        link_selector.clone() as Arc<dyn SignalingHandler>,
        SignalingRoute::WebSocket,
    ));
    let p2p_signaling_handler = Arc::new(RoutedSignalingHandler::new(
        routed_signaler.clone(),
        link_selector.clone() as Arc<dyn SignalingHandler>,
        SignalingRoute::Overlay,
    ));
    let l1 = build_l1_transport(&overlay_transport, &node_store, &local_id, room_id.clone());

    Ok(Arc::new(SessionCtx {
        room_id,
        transport: overlay_transport.clone(),
        link_selector: Some(link_selector),
        ws_signaling_handler,
        p2p_signaling_dispatcher: Some(Arc::new(crate::engine::P2pSignalingDispatcher::new(
            p2p_signaling_handler,
        ))),
        signaling_dispatch: Some(overlay_transport as Arc<dyn Signaler>),
        bootstrap_signaler: Some(signaler),
        l1_transport: Some(l1.clone() as Arc<dyn mistlib_core::layers::L1Transport>),
        l1_notifier: Some(l1 as Arc<dyn mistlib_core::layers::L1Notifier>),
        overlay: Some(router),
        node_store,
        aoi_nodes: Arc::new(StdMutex::new(std::collections::HashSet::new())),
        connection_loss: Default::default(),
        inbound_delivery: Default::default(),
        cancel: CancellationToken::new(),
    }))
}

fn build_signaler(
    config: &Config,
    local_id: &NodeId,
    nd_features: Option<[String; 2]>,
    node_identity: Option<Arc<NodeIdentity>>,
) -> Arc<BootstrapSignaler> {
    match config.signaling.mode {
        SignalingMode::WebSocket => Arc::new(BootstrapSignaler::WebSocket(Arc::new(
            WebSocketSignaler::new(&config.signaling_url),
        ))),
        SignalingMode::Nostr | SignalingMode::NostrAuto => {
            let nostr_config = config
                .signaling
                .nostr
                .clone()
                .expect("Nostr signaling mode requires validated Nostr config");
            Arc::new(BootstrapSignaler::Nostr(Arc::new(
                NostrSignaler::new(local_id.clone(), nostr_config)
                    .with_nd_features(nd_features)
                    .with_node_identity(node_identity)
                    .with_local_relay_preference(config.signaling.mode == SignalingMode::NostrAuto)
                    .with_respond_to_all(config.peer_relay.serve),
            )))
        }
    }
}

fn build_webrtc_transport(
    signaler: &Arc<RoutedSignaler>,
    local_id: &NodeId,
    config: &Config,
    room_id: String,
) -> Arc<WebRtcTransport> {
    let transport = Arc::new(WebRtcTransport::new(
        signaler.clone() as Arc<dyn Signaler>,
        local_id.clone(),
    ));
    transport.set_room_id(room_id);
    transport.set_storage_transfer(config.storage.transfer.clone());
    transport.set_max_connections(config.limits.max_connection_count);
    transport.set_max_message_bytes(config.limits.max_message_bytes);
    transport.set_ice_servers(crate::transports::webrtc::map_ice_servers(
        &config.webrtc.ice_servers,
    ));
    transport
}

// Bind the action handler to the same session as the router. Send admission
// stays synchronous all the way from `dispatch_data` to the peer queue.
pub(crate) struct SessionActionHandler {
    pub(crate) room_id: String,
}

impl mistlib_core::overlay::ActionHandler for SessionActionHandler {
    fn handle_action(&self, action: mistlib_core::action::OverlayAction) {
        ENGINE.handle_action_in_room(self.room_id.clone(), action);
    }

    fn try_dispatch_send(
        &self,
        action: mistlib_core::action::OverlayAction,
    ) -> mistlib_core::error::Result<()> {
        ENGINE.try_dispatch_send_in_room(&self.room_id, action)
    }
    fn reserve_send<'a>(
        &'a self,
        to: &'a NodeId,
        bytes: usize,
        lane: mistlib_core::action::SendLane,
    ) -> mistlib_core::transport::send::SendFuture<
        'a,
        mistlib_core::error::Result<mistlib_core::transport::send::SendReservation>,
    > {
        Box::pin(async move {
            let ctx = ENGINE
                .get_session_sync(&self.room_id)
                .ok_or_else(mistlib_core::transport::send::closed_send)?;
            let transport = ctx
                .link_selector
                .as_ref()
                .ok_or_else(mistlib_core::transport::send::closed_send)?;
            transport.reserve_overlay_send(to, bytes, lane).await
        })
    }
}

fn build_overlay_transport(
    config: &Config,
    local_id: &NodeId,
    node_store: &Arc<StdMutex<NodeStore>>,
    room_id: String,
) -> mistlib_core::Result<(Arc<OverlayTransport>, Arc<OverlayRouter>)> {
    let router = OverlayRouter::for_room(config, node_store.clone(), local_id.clone(), &room_id)?;
    let router_arc = Arc::new(router);

    let transport = Arc::new(OverlayTransport {
        router: router_arc.clone(),
        action_handler: Arc::new(SessionActionHandler { room_id }),
    });
    Ok((transport, router_arc))
}

fn build_l1_transport(
    overlay_transport: &Arc<OverlayTransport>,
    node_store: &Arc<StdMutex<NodeStore>>,
    local_id: &NodeId,
    room_id: String,
) -> Arc<crate::layers::native_l1::NativeL1Transport> {
    Arc::new(crate::layers::native_l1::NativeL1Transport::new(
        overlay_transport.clone(),
        node_store.clone(),
        local_id.clone(),
        room_id,
    ))
}
