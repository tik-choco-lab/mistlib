//! Per-peer transport selection layer (SPEC-25 O2).
//!
//! The engine holds a [`LinkSelector`] instead of a concrete
//! `WebRtcTransport`. The selector implements the same
//! [`Transport`] and [`SignalingHandler`] traits the WebRTC transport does,
//! and owns every transport-specific operation the engine needs
//! (send admission, media tracks, room announce, teardown). Each call is
//! routed to the link that carries the peer it is about, or fanned out to
//! every link for room-wide operations.
//!
//! O2.1 has a single link kind, WebRTC, so every call is a plain delegation
//! to the room's `WebRtcTransport`: behavior, timing and wire output are the
//! same as calling that transport directly. Adding a link (ICE+QUIC) means
//! adding a [`LinkKind`] / [`Link`] variant, the capability exchange behind
//! [`LinkTable::remote_caps`], and a rule in [`select_link`]; the compiler
//! then points at every `match` that must route the new variant. Upper
//! layers (overlay, DNVE3, storage, mistlib-core) do not change.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use bytes::Bytes;
use mistlib_core::action::{OverlayAction, SendLane};
use mistlib_core::error::Result;
use mistlib_core::signaling::capabilities::{
    decode_connect_request_transports, encode_connect_request_data, TRANSPORT_ICE_QUIC_V1,
    TRANSPORT_WEBRTC,
};
use mistlib_core::signaling::{MessageContent, Signaler, SignalingHandler, SignalingType};
use mistlib_core::transport::send::{closed_send, ByteBudget, SendFuture, SendReservation};
use mistlib_core::transport::{NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

use mistlib_core::transport::peer_relay::{PeerRelay, PeerRelayStats};
use mistlib_core::transport::peer_route::{peer_routes, DirectLink, PeerPath, PeerRoute};

use super::ice_quic::IceQuicPeers;
use super::local_link::LocalLinkPeers;
use super::peer_relay::RelayHost;
use super::send_queue::{Queued, SendQueue};
use super::webrtc::{MediaTrackEvent, SendCommit, WebRtcTransport};

/// A kind of link a peer can be carried over. The declaration order is not
/// significant; [`select_link`] decides preference explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LinkKind {
    /// WebRTC (ICE + DTLS + SCTP DataChannels, SRTP media). The default for
    /// every pair and the only link that can reach a browser or a peer that
    /// announces no capabilities.
    WebRtc,
    /// Native↔native ICE + QUIC (`transports::ice_quic`, announced as `iq1`).
    /// Enabled by `webrtc.iceQuic` (default true); never chosen unless both sides
    /// announce it.
    IceQuic,
}

/// Whether the ICE+QUIC link is routed (SPEC-25 O2.2). Kept as a single
/// switch: with `false`, every peer is carried by WebRTC even when
/// [`select_link`] would pick ICE+QUIC.
pub(crate) const ICE_QUIC_LINK_WIRED: bool = true;

/// Process-wide switch, set from `Config::webrtc.ice_quic` when a session is
/// built (the native config is process-wide). Read by the signaling layer to
/// decide whether to announce `iq1`.
static ICE_QUIC_ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_ice_quic_enabled(enabled: bool) {
    ICE_QUIC_ENABLED.store(enabled, Ordering::Relaxed);
}

pub(crate) fn ice_quic_enabled() -> bool {
    ICE_QUIC_ENABLED.load(Ordering::Relaxed)
}

/// Link names this build announces: nothing at all unless ICE+QUIC is
/// enabled, so the default wire output is unchanged.
pub(crate) fn announced_transports() -> &'static [&'static str] {
    transports_for(ice_quic_enabled() && !legacy_media_only())
}

/// The app listens for WebRTC media tracks (`register_media_track_handler`)
/// but not for RTP over ICE+QUIC (`register_media_packet_handler`). Such an
/// app would hear nothing from a peer carried by ICE+QUIC, so this build
/// then neither announces nor selects ICE+QUIC and stays on WebRTC.
pub(crate) fn legacy_media_only() -> bool {
    let webrtc_media = super::webrtc::GLOBAL_MEDIA_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    let packet_media = super::media_packet::GLOBAL_MEDIA_PACKET_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    webrtc_media && !packet_media
}

pub(crate) const fn transports_for(ice_quic: bool) -> &'static [&'static str] {
    if ice_quic {
        &[TRANSPORT_WEBRTC, TRANSPORT_ICE_QUIC_V1]
    } else {
        &[]
    }
}

/// `SignalingData::data` for an outgoing CONNECT `Request`: the empty string
/// (exactly as before) unless ICE+QUIC is enabled.
pub(crate) fn connect_request_data() -> String {
    encode_connect_request_data(announced_transports())
}

impl LinkKind {
    const fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// The set of link kinds one side supports. An empty set means the side
/// announced nothing (an older peer, or no capability exchange yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct LinkCaps(u8);

impl LinkCaps {
    /// A side that announced no capabilities.
    pub(crate) const UNANNOUNCED: Self = Self(0);

    pub(crate) const fn of(kinds: &[LinkKind]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < kinds.len() {
            bits |= kinds[i].bit();
            i += 1;
        }
        Self(bits)
    }

    const fn supports(self, kind: LinkKind) -> bool {
        self.0 & kind.bit() != 0
    }

    /// Capabilities from announced link names; unknown names are ignored.
    pub(crate) fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut caps = Self::UNANNOUNCED;
        for name in names {
            let kind = match name {
                TRANSPORT_WEBRTC => LinkKind::WebRtc,
                TRANSPORT_ICE_QUIC_V1 => LinkKind::IceQuic,
                _ => continue,
            };
            caps.0 |= kind.bit();
        }
        caps
    }
}

/// What this native build can carry with `webrtc.iceQuic: false`.
pub(crate) const LOCAL_CAPS: LinkCaps = LinkCaps::of(&[LinkKind::WebRtc]);
/// What this native build can carry with `webrtc.iceQuic` enabled.
pub(crate) const LOCAL_CAPS_ICE_QUIC: LinkCaps =
    LinkCaps::of(&[LinkKind::WebRtc, LinkKind::IceQuic]);

/// Deterministic link choice for a pair. Both sides evaluate it with the
/// arguments swapped and must agree, so the rule has to be symmetric in
/// `local` / `remote`. A link other than WebRTC is chosen only when both
/// sides announce it; everything else, including a remote that announced
/// nothing, falls back to WebRTC (SPEC-25 §1, §6.2).
pub(crate) fn select_link(local: LinkCaps, remote: LinkCaps) -> LinkKind {
    if local.supports(LinkKind::IceQuic) && remote.supports(LinkKind::IceQuic) {
        LinkKind::IceQuic
    } else {
        LinkKind::WebRtc
    }
}

/// A borrowed handle to the link that carries one peer.
pub(crate) enum Link<'a> {
    WebRtc(&'a Arc<WebRtcTransport>),
    IceQuic(&'a Arc<IceQuicPeers>),
    Local(&'a Arc<LocalLinkPeers>),
    /// No direct link: a circuit through another native node (SPEC-26).
    Relay(&'a PeerRelay),
}

/// Per-peer link table: the room's link instances, and which one carries
/// each peer.
///
/// O2.1 keeps no per-peer rows. No peer announces capabilities yet, so every
/// peer is [`LinkCaps::UNANNOUNCED`] and resolves to WebRTC without a lookup
/// or a lock on the send path. The capability exchange adds the rows (remote
/// capabilities, and a pinned WebRTC fallback after a failed attempt) behind
/// [`Self::remote_caps`].
pub(crate) struct LinkTable {
    local: LinkCaps,
    webrtc: Arc<WebRtcTransport>,
    /// Capabilities each peer announced in a CONNECT `Request`. Only kept
    /// (and only consulted) when the local side supports a link other than
    /// WebRTC, so the default send path takes no lock.
    remote: RwLock<HashMap<NodeId, LinkCaps>>,
    /// The room's ICE+QUIC peers; `None` with `webrtc.iceQuic: false`.
    quic: Option<Arc<IceQuicPeers>>,
    local_links: Arc<LocalLinkPeers>,
}

impl LinkTable {
    fn new(webrtc: Arc<WebRtcTransport>, local: LinkCaps) -> Self {
        let local_links = Arc::new(LocalLinkPeers::default());
        let _ = webrtc.local_link_peers.set(Arc::downgrade(&local_links));
        Self {
            local,
            webrtc,
            remote: RwLock::new(HashMap::new()),
            quic: None,
            local_links,
        }
    }

    fn tracks_remote_caps(&self) -> bool {
        self.local != LOCAL_CAPS
    }

    fn remote_caps(&self, node: &NodeId) -> LinkCaps {
        if !self.tracks_remote_caps() {
            return LinkCaps::UNANNOUNCED;
        }
        self.remote
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(node)
            .copied()
            .unwrap_or(LinkCaps::UNANNOUNCED)
    }

    /// Records what `node` announced. A Request that announces nothing
    /// leaves earlier knowledge in place (restart markers and legacy empty
    /// Requests carry no capabilities).
    fn learn_remote_caps(&self, node: &NodeId, caps: LinkCaps) {
        if !self.tracks_remote_caps() || caps == LinkCaps::UNANNOUNCED {
            return;
        }
        self.remote
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node.clone(), caps);
    }

    fn permits_ice_quic(&self, node: &NodeId) -> bool {
        self.webrtc
            .signaler
            .peer_protocol(node)
            .permits(TRANSPORT_ICE_QUIC_V1)
    }

    /// A protocol announcement can restrict, but never replace, CONNECT capabilities.
    pub(crate) fn selected_kind(&self, node: &NodeId) -> LinkKind {
        if self.permits_ice_quic(node) {
            select_link(self.local, self.remote_caps(node))
        } else {
            LinkKind::WebRtc
        }
    }

    /// The link a new connection to `node` should use: the selection rule,
    /// unless the link is not wired/configured or the pair is pinned to
    /// WebRTC after a failed ICE+QUIC setup.
    pub(crate) fn kind_for(&self, node: &NodeId) -> LinkKind {
        match (self.selected_kind(node), &self.quic) {
            (LinkKind::IceQuic, Some(quic))
                if ICE_QUIC_LINK_WIRED && !quic.pinned_to_webrtc(node) && !legacy_media_only() =>
            {
                LinkKind::IceQuic
            }
            _ => LinkKind::WebRtc,
        }
    }

    /// Local links take priority, then established ICE+QUIC links.
    pub(crate) fn link_for(&self, node: &NodeId) -> Link<'_> {
        if self.local_links.carries(node) {
            return Link::Local(&self.local_links);
        }
        match &self.quic {
            Some(quic) if quic.carries(node) => Link::IceQuic(quic),
            _ => Link::WebRtc(&self.webrtc),
        }
    }

    // ---- direct links only (the peer relay runs on top of these) ----

    pub(super) fn direct_state(&self, node: &NodeId) -> ConnectionState {
        if let Some(state) = self
            .local_links
            .state(node)
            .or_else(|| self.quic.as_ref().and_then(|q| q.state(node)))
        {
            return state;
        }
        <WebRtcTransport as Transport>::get_connection_state(&self.webrtc, node)
    }

    pub(super) fn direct_states(&self) -> Vec<(NodeId, ConnectionState)> {
        let mut states = self.webrtc.get_active_connection_states();
        self.merge_direct_states(&mut states);
        states
    }

    fn merge_direct_states(&self, states: &mut Vec<(NodeId, ConnectionState)>) {
        if let Some(quic) = &self.quic {
            let quic_states = quic.active_states();
            states.retain(|(node, _)| !quic_states.iter().any(|(n, _)| n == node));
            states.extend(quic_states);
        }
        let local_states = self.local_links.active_states();
        states.retain(|(node, _)| !local_states.iter().any(|(n, _)| n == node));
        states.extend(local_states);
    }

    fn uses_qmux(&self, node: &NodeId) -> bool {
        self.quic.as_ref().is_some_and(|quic| quic.uses_qmux(node))
    }

    /// [`Self::direct_states`] with the link behind each state.
    fn direct_links(&self) -> Vec<DirectLink> {
        let quic = self.quic.as_ref().map(|quic| quic.active_states());
        let by_path = [
            (PeerPath::WebRtc, self.webrtc.get_active_connection_states()),
            (PeerPath::IceQuic, quic.unwrap_or_default()),
            (PeerPath::LocalLink, self.local_links.active_states()),
        ];
        let mut links = HashMap::new();
        for (path, states) in by_path {
            for (id, state) in states {
                let path = match path {
                    PeerPath::IceQuic if self.uses_qmux(&id) => PeerPath::Qmux,
                    path => path,
                };
                links.insert(id.clone(), DirectLink { id, state, path });
            }
        }
        links.into_values().collect()
    }

    pub(super) async fn send_direct(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> Result<()> {
        match self.link_for(node) {
            Link::Local(local) => local.enqueue(node, data, method).await,
            Link::IceQuic(quic) => quic.enqueue(node, data, method).await,
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::send(wt, node, data, method).await,
            Link::Relay(_) => unreachable!(),
        }
    }

    pub(super) async fn connect_direct(&self, node: &NodeId) -> Result<()> {
        let _guard = self.local_links.takeover.read().await;
        self.connect_direct_inner(node).await
    }

    async fn connect_direct_inner(&self, node: &NodeId) -> Result<()> {
        if self.local_links.carries(node) {
            return Ok(());
        }
        if let Some(quic) = &self.quic {
            if quic.state(node).is_some() {
                return Ok(()); // already connecting or connected over ICE+QUIC
            }
            if self.kind_for(node) == LinkKind::IceQuic {
                return quic.connect(node).await;
            }
        }
        <WebRtcTransport as Transport>::connect(&self.webrtc, node).await
    }
}

/// The per-room transport the engine holds (see the module docs).
///
/// Room-wide operations below go to every link; with WebRTC as the only
/// link they delegate to it directly. Per-peer operations go through
/// [`LinkTable::link_for`].
pub(crate) struct LinkSelector {
    links: Arc<LinkTable>,
    /// SPEC-26; `None` when neither used nor served, or without per-peer keys.
    relay: Option<(PeerRelay, Arc<RelayHost>)>,
}

impl LinkSelector {
    pub(crate) fn new(webrtc: Arc<WebRtcTransport>) -> Self {
        let local = if ice_quic_enabled() {
            LOCAL_CAPS_ICE_QUIC
        } else {
            LOCAL_CAPS
        };
        Self {
            links: Arc::new(LinkTable::new(webrtc, local)),
            relay: None,
        }
    }

    /// Attach the room's ICE+QUIC peers (when `webrtc.iceQuic` is on). Their count
    /// joins WebRTC's for the room-wide connection limit.
    pub(crate) fn with_ice_quic(mut self, quic: Arc<IceQuicPeers>) -> Self {
        self.links.webrtc.set_external_active(quic.active_counter());
        let _ = self.links.webrtc.ice_quic_peers.set(Arc::downgrade(&quic));
        Arc::get_mut(&mut self.links)
            .expect("links are not shared before the peer relay is attached")
            .quic = Some(quic);
        self
    }

    /// Attach the room's peer relay. Call last: it shares the link table.
    pub(crate) fn with_peer_relay(
        mut self,
        config: &mistlib_core::config::Config,
        local: NodeId,
        room_id: String,
        signaler: Arc<dyn mistlib_core::signaling::Signaler>,
        runtime: Arc<dyn mistlib_core::runtime::AsyncRuntime>,
    ) -> Self {
        let host = Arc::new(RelayHost::new(self.links.clone(), room_id, signaler));
        let weak = Arc::downgrade(&host);
        let relay = PeerRelay::new(
            local,
            config.peer_relay.clone(),
            config.limits.max_connection_count as usize,
            config.limits.max_message_bytes as usize,
            runtime,
            weak,
        );
        self.relay = Some((relay, host));
        self
    }

    pub(crate) fn peer_relay(&self) -> Option<&PeerRelay> {
        self.relay.as_ref().map(|(relay, _)| relay)
    }

    pub(crate) fn peer_relay_stats(&self) -> Option<PeerRelayStats> {
        self.peer_relay().map(PeerRelay::stats)
    }

    /// How each peer of this room is reached, for diagnostics.
    pub(crate) fn peer_routes(&self, room: &str) -> Vec<PeerRoute> {
        let relayed = self.peer_relay().map(PeerRelay::routes);
        peer_routes(room, relayed.unwrap_or_default(), self.links.direct_links())
    }

    /// Peers reached only through the peer relay.
    fn relayed_nodes(&self) -> Vec<NodeId> {
        self.peer_relay()
            .map(|relay| {
                relay
                    .states()
                    .into_iter()
                    .map(|(node, _)| node)
                    .filter(|node| !self.local_links().carries(node))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn merge_relay_states(&self, states: &mut Vec<(NodeId, ConnectionState)>) {
        if let Some(relay) = self.peer_relay() {
            let mut relayed = relay.states();
            relayed.retain(|(node, _)| !self.local_links().carries(node));
            states.retain(|(node, _)| !relayed.iter().any(|(n, _)| n == node));
            states.extend(relayed);
        }
    }

    fn quic(&self) -> Option<&Arc<IceQuicPeers>> {
        self.links.quic.as_ref()
    }

    pub(crate) fn local_links(&self) -> &Arc<LocalLinkPeers> {
        &self.links.local_links
    }

    pub(super) async fn install_local_link(
        &self,
        node: &NodeId,
        limit: u32,
        cancel: CancellationToken,
        server_cancel: &CancellationToken,
        signaler: &dyn Signaler,
    ) -> Option<(u64, mpsc::Receiver<Queued>)> {
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            _ = server_cancel.cancelled() => return None,
            guard = self.local_links().takeover.write() => guard,
        };
        if !self.local_links().carries(node) {
            if let Some(quic) = self.quic() {
                quic.disconnect(node);
            }
            let wt = self.webrtc();
            if wt.has_active_session(node) || wt.peers.read().await.contains_key(node) {
                <WebRtcTransport as Transport>::disconnect(wt, node)
                    .await
                    .ok()?;
            }
        }
        if server_cancel.is_cancelled() {
            return None;
        }
        let room = self.webrtc().get_room_id();
        self.local_links()
            .install(&room, node, limit, cancel, signaler)
    }

    /// Learn the capabilities a signaling message announces. The engine
    /// calls this before it registers the sender as a known node: that
    /// registration can trigger an immediate overlay evaluation (and a
    /// connect), which must already see the sender's capabilities.
    /// `handle_message` learns them as well; learning twice is harmless.
    pub(crate) fn observe_signaling(&self, data: &mistlib_core::signaling::SignalingData) {
        if data.signaling_type == SignalingType::Rejoin {
            // The replacement key may be an old build whose Request is empty.
            self.links
                .remote
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&data.sender_id);
        } else if data.signaling_type == SignalingType::Request {
            if let Some(names) = decode_connect_request_transports(&data.data) {
                self.links.learn_remote_caps(
                    &data.sender_id,
                    LinkCaps::from_names(names.iter().map(String::as_str)),
                );
            }
        }
    }

    /// Test constructor with explicit local capabilities (the production
    /// constructor reads the process-wide switch).
    #[cfg(test)]
    fn with_local_caps(webrtc: Arc<WebRtcTransport>, local: LinkCaps) -> Self {
        Self {
            links: Arc::new(LinkTable::new(webrtc, local)),
            relay: None,
        }
    }

    fn link_for(&self, node: &NodeId) -> Link<'_> {
        match self.peer_relay() {
            Some(relay)
                if self.links.direct_state(node) != ConnectionState::Connected
                    && relay.carries(node) =>
            {
                Link::Relay(relay)
            }
            _ => self.links.link_for(node),
        }
    }

    /// The WebRTC link itself, for WebRTC-specific diagnostics (SCTP and
    /// candidate counters in `engine/stats.rs`) and tests. Not a routing
    /// path: sends, connection management and media go through the
    /// selector's own methods.
    pub(crate) fn webrtc(&self) -> &Arc<WebRtcTransport> {
        &self.links.webrtc
    }

    // ---- per-peer send admission ----

    pub(crate) async fn reserve_overlay_send(
        &self,
        node: &NodeId,
        bytes: usize,
        lane: SendLane,
    ) -> Result<SendReservation> {
        match self.link_for(node) {
            Link::WebRtc(wt) => wt.reserve_overlay_send(node, bytes, lane).await,
            Link::IceQuic(q) => q.reserve_overlay_send(node, bytes).await,
            Link::Local(local) => local.reserve_overlay_send(node, bytes).await,
            Link::Relay(r) => {
                let permit = r.reserve(node, bytes).await?;
                let node = node.clone();
                Ok(Box::new(move |action| match action {
                    OverlayAction::SendMessage {
                        to, data, method, ..
                    } if to == node => permit.commit(data, method),
                    _ => Err(closed_send()),
                }))
            }
        }
    }

    pub(crate) async fn enqueue_received_send(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => wt.enqueue_received_send(node, data, method).await,
            Link::IceQuic(q) => q.enqueue(node, data, method).await,
            Link::Local(local) => local.enqueue(node, data, method).await,
            Link::Relay(r) => r.enqueue(node, data, method).await,
        }
    }

    /// `node` may be the broadcast id; the WebRTC link fans that out over its
    /// own connected peers.
    pub(crate) fn retain_received_send(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> SendFuture<'static, Result<()>> {
        if node.is_broadcast() {
            let local = self.local_links();
            let mut sends: Vec<_> = local
                .connected_nodes()
                .iter()
                .map(|target| local.retain(target, data.clone(), method))
                .collect();
            if let Some(relay) = self.peer_relay() {
                sends.extend(
                    self.relayed_nodes()
                        .iter()
                        .map(|target| relay.retain(target, data.clone(), method)),
                );
            }
            sends.push(self.links.webrtc.retain_received_send(node, data, method));
            return Box::pin(async move {
                futures_util::future::join_all(sends)
                    .await
                    .into_iter()
                    .collect()
            });
        }
        match self.link_for(node) {
            Link::WebRtc(wt) => wt.retain_received_send(node, data, method),
            Link::IceQuic(q) => q.retain(node, data, method),
            Link::Local(local) => local.retain(node, data, method),
            Link::Relay(r) => r.retain(node, data, method),
        }
    }

    pub(crate) async fn send_wait_with(
        &self,
        node: &NodeId,
        build: impl FnOnce(&dyn Fn(usize) -> Result<()>, SendCommit<'_>) -> Result<()>,
    ) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => wt.send_wait_with(node, build).await,
            Link::IceQuic(q) => q.send_wait_with(node, build).await,
            Link::Local(local) => local.send_wait_with(node, build).await,
            Link::Relay(r) => {
                // The final size is known only inside `build`; reserve a slot.
                let permit = r.reserve(node, 0).await?;
                let mut receipt = None;
                build(
                    &|size| r.check_size(size),
                    Box::new(|data, method| {
                        receipt = Some(permit.commit(data, method)?);
                        Ok(())
                    }),
                )?;
                receipt
                    .ok_or_else(closed_send)?
                    .await
                    .map_err(|_| closed_send())?
            }
        }
    }

    pub(crate) fn try_enqueue_send_with(
        &self,
        node: &NodeId,
        build: impl FnOnce(&dyn Fn(usize) -> Result<()>, SendCommit<'_>) -> Result<()>,
    ) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => wt.try_enqueue_send_with(node, build),
            Link::IceQuic(q) => q.try_enqueue_with(node, build),
            Link::Local(local) => local.try_enqueue_with(node, build),
            Link::Relay(r) => {
                let permit = r.try_reserve(node, 0)?;
                build(
                    &|size| r.check_size(size),
                    Box::new(|data, method| permit.commit(data, method).map(drop)),
                )
            }
        }
    }

    pub(crate) fn try_enqueue_send(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => wt.try_enqueue_send(node, data, method),
            Link::IceQuic(q) => q.try_enqueue(node, data, method),
            Link::Local(local) => local.try_enqueue(node, data, method),
            Link::Relay(r) => r.try_enqueue(node, data, method),
        }
    }

    // ---- room-wide operations ----

    pub(crate) fn try_enqueue_broadcast(&self, data: Bytes, method: DeliveryMethod) -> Result<()> {
        if let Some(quic) = self.quic() {
            for node in quic.connected_nodes() {
                let _ = quic.try_enqueue(&node, data.clone(), method);
            }
        }
        if let Some(relay) = self.peer_relay() {
            for node in self.relayed_nodes() {
                let _ = relay.try_enqueue(&node, data.clone(), method);
            }
        }
        let local = self.local_links();
        let mut result = Ok(());
        for node in local.connected_nodes() {
            let admitted = local.try_enqueue(&node, data.clone(), method);
            result = result.and(admitted);
        }
        result.and(self.links.webrtc.try_enqueue_broadcast(data, method))
    }

    /// Connected, connecting and reconnecting peers (the overlay's view of
    /// "active"). Note this is the WebRTC transport's inherent method, which
    /// is wider than `Transport::get_active_connection_states`'s default
    /// (connected only); the engine calls this one.
    pub(crate) fn get_active_connection_states(&self) -> Vec<(NodeId, ConnectionState)> {
        let mut states = self.links.direct_states();
        self.merge_relay_states(&mut states);
        states
    }

    /// Whether the ICE+QUIC link to `node` fell back to QMux.
    pub(crate) fn uses_qmux(&self, node: &NodeId) -> bool {
        self.links.uses_qmux(node)
    }

    /// Peers the ICE+QUIC link holds (any state); empty without it.
    pub(crate) fn ice_quic_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.quic()
            .map(|quic| quic.active_states())
            .unwrap_or_default()
    }

    pub(crate) async fn announce_to_room(&self) -> Result<()> {
        self.links.webrtc.announce_to_room().await
    }

    pub(crate) async fn close_all_peer_connections(&self) {
        if let Some(relay) = self.peer_relay() {
            let relayed = !relay.stats().relayed_peers.is_empty();
            relay.close();
            if relayed {
                // Let the sealed goodbyes leave before their links close.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        if let Some(quic) = self.quic() {
            quic.close_all();
        }
        self.local_links()
            .close_all(&self.links.webrtc.get_room_id());
        self.links.webrtc.close_all_peer_connections().await;
    }

    pub(crate) fn stop_session_sweeper(&self) {
        self.links.webrtc.stop_session_sweeper();
    }

    // ---- media (WebRTC only; QUIC DATAGRAM media is SPEC-25 KR 2.5) ----

    pub(crate) fn set_media_track_handler(&self, tx: mpsc::UnboundedSender<MediaTrackEvent>) {
        self.links.webrtc.set_media_track_handler(tx);
    }

    pub(crate) async fn publish_local_track(
        &self,
        track: Arc<TrackLocalStaticRTP>,
    ) -> crate::error::Result<()> {
        self.links.webrtc.publish_local_track(track).await
    }

    pub(crate) async fn unpublish_local_track(
        &self,
        track: Arc<TrackLocalStaticRTP>,
    ) -> crate::error::Result<()> {
        self.links.webrtc.unpublish_local_track(track).await
    }

    pub(crate) async fn register_local_track(
        &self,
        track: Arc<TrackLocalStaticRTP>,
    ) -> crate::error::Result<()> {
        self.links.webrtc.register_local_track(track).await
    }

    pub(crate) async fn set_local_track_audience(
        &self,
        track_id: &str,
        nodes: Option<Vec<NodeId>>,
    ) -> crate::error::Result<()> {
        self.links
            .webrtc
            .set_local_track_audience(track_id, nodes)
            .await
    }

    pub(crate) async fn remove_local_track(&self, track_id: &str) -> crate::error::Result<()> {
        self.links.webrtc.remove_local_track(track_id).await
    }

    pub(crate) async fn request_keyframe(&self, peer: &NodeId, track: &str) -> crate::Result<()> {
        match self.link_for(peer) {
            Link::IceQuic(q) => Ok(q.request_keyframe(peer, track)?),
            // Media is never relayed; WebRTC reports the missing peer.
            Link::WebRtc(_) | Link::Local(_) | Link::Relay(_) => {
                self.links.webrtc.request_keyframe(peer, track).await
            }
        }
    }

    /// Write one RTP packet of a published local track to every peer in the
    /// track's audience: WebRTC peers through the track itself, ICE+QUIC
    /// peers as a QUIC DATAGRAM (SPEC-25 KR 2.5). Packets for a track that
    /// is registered but not published go nowhere, as with WebRTC.
    pub(crate) async fn write_local_rtp(
        &self,
        track_id: &str,
        packet: &webrtc::rtp::packet::Packet,
    ) -> crate::error::Result<()> {
        use webrtc::track::track_local::TrackLocalWriter;
        let (track, generation) = self.rtp_publication(track_id)?;
        // WebRTC peers (no bound sender = nothing to do, not an error).
        let _ = track.write_rtp(packet).await;
        self.commit_ice_quic_rtp(track_id, &track, &generation, packet)
    }

    fn rtp_publication(
        &self,
        track_id: &str,
    ) -> crate::Result<(Arc<TrackLocalStaticRTP>, Arc<()>)> {
        let published = self.links.webrtc.published_tracks.read().unwrap();
        let registered = self.links.webrtc.registered_tracks.read().unwrap();
        let track = published.get(track_id).cloned().ok_or_else(|| {
            crate::error::MistError::Internal(format!("Unpublished local track: {track_id}"))
        })?;
        let generation = registered
            .get(track_id)
            .ok_or_else(|| {
                crate::error::MistError::Internal(format!("Unregistered local track: {track_id}"))
            })?
            .generation
            .clone();
        Ok((track, generation))
    }

    fn commit_ice_quic_rtp(
        &self,
        track_id: &str,
        track: &Arc<TrackLocalStaticRTP>,
        generation: &Arc<()>,
        packet: &webrtc::rtp::packet::Packet,
    ) -> crate::Result<()> {
        use webrtc::track::track_local::TrackLocal;
        use webrtc::util::Marshal;
        let Some(quic) = self.quic() else {
            return Ok(());
        };
        // Keep the publication and audience stable until all synchronous iq1 submissions
        // finish. An in-flight WebRTC write may have overlapped a removal or replacement.
        let published = self.links.webrtc.published_tracks.read().unwrap();
        if !published
            .get(track_id)
            .is_some_and(|current| Arc::ptr_eq(current, track))
        {
            return Ok(());
        }
        let audiences = self.links.webrtc.registered_tracks.read().unwrap();
        // Conservatively skip the entire stale write on any audience edit, not just
        // peers whose membership changed. Checking while holding both guards keeps
        // announcement/send and End mutually exclusive.
        if !audiences
            .get(track_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.generation, generation))
        {
            return Ok(());
        }
        let targets: Vec<_> = quic
            .connected_nodes()
            .into_iter()
            .filter(|node| {
                audiences
                    .get(track_id)
                    .is_none_or(|entry| entry.audience.allows(node))
            })
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        let codec = track.codec();
        let desc = crate::transports::media_packet::TrackDescriptor {
            no: 0,
            id: track.id().to_string(),
            stream_id: track.stream_id().to_string(),
            kind: track.kind().to_string(),
            mime_type: codec.mime_type.clone(),
            clock_rate: codec.clock_rate,
            channels: codec.channels,
        };
        let rtp = packet
            .marshal()
            .map_err(|e| crate::error::MistError::Internal(format!("RTP marshal: {e}")))?;
        for node in targets {
            if let Err(error) = quic.send_rtp(&node, &desc, rtp.clone()) {
                super::media_packet::record_send_drop(&quic.room_id, &node, track_id, &error);
            }
        }
        Ok(())
    }
}

/// Every method is forwarded explicitly, including the ones `Transport`
/// gives a default body, so the selector always matches whatever the
/// WebRTC link implements.
#[async_trait]
impl Transport for LinkSelector {
    async fn start(&self, handler: Arc<dyn NetworkEventHandler>) -> Result<()> {
        let handler = match &self.relay {
            Some((relay, host)) => {
                let handler = host.attach(relay.clone(), handler);
                relay.start();
                handler
            }
            None => handler,
        };
        self.local_links().set_handler(handler.clone());
        if let Some(quic) = self.quic() {
            quic.set_handler(handler.clone());
        }
        <WebRtcTransport as Transport>::start(&self.links.webrtc, handler).await
    }

    async fn send(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::send(wt, node, data, method).await,
            Link::IceQuic(q) => q.enqueue(node, data, method).await,
            Link::Local(local) => local.enqueue(node, data, method).await,
            Link::Relay(r) => r.enqueue(node, data, method).await,
        }
    }

    async fn send_wait(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => {
                <WebRtcTransport as Transport>::send_wait(wt, node, data, method).await
            }
            Link::IceQuic(q) => q.send_wait(node, data, method).await,
            Link::Local(local) => local.send_wait(node, data, method).await,
            Link::Relay(r) => r.send_wait(node, data, method).await,
        }
    }

    async fn send_response(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => {
                <WebRtcTransport as Transport>::send_response(wt, node, data, method).await
            }
            Link::IceQuic(q) => q.send_wait(node, data, method).await,
            Link::Local(local) => local.send_wait(node, data, method).await,
            Link::Relay(r) => r.send_wait(node, data, method).await,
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
        match self.link_for(node) {
            Link::WebRtc(wt) => {
                <WebRtcTransport as Transport>::send_in_lane(wt, node, data, method, lane, written)
                    .await
            }
            Link::IceQuic(q) if written => q.send_wait(node, data, method).await,
            Link::IceQuic(q) => q.enqueue(node, data, method).await,
            Link::Local(local) if written => local.send_wait(node, data, method).await,
            Link::Local(local) => local.enqueue(node, data, method).await,
            Link::Relay(r) if written => r.send_wait(node, data, method).await,
            Link::Relay(r) => r.enqueue(node, data, method).await,
        }
    }

    async fn broadcast(&self, data: Bytes, method: DeliveryMethod) -> Result<()> {
        if let Some(quic) = self.quic() {
            for node in quic.connected_nodes() {
                let _ = quic.enqueue(&node, data.clone(), method).await;
            }
        }
        if let Some(relay) = self.peer_relay() {
            for node in self.relayed_nodes() {
                let _ = relay.enqueue(&node, data.clone(), method).await;
            }
        }
        let local = self.local_links();
        for node in local.connected_nodes() {
            let _ = local.enqueue(&node, data.clone(), method).await;
        }
        <WebRtcTransport as Transport>::broadcast(&self.links.webrtc, data, method).await
    }

    fn get_connection_state(&self, node: &NodeId) -> ConnectionState {
        self.local_links()
            .state(node)
            .or_else(|| self.peer_relay().and_then(|relay| relay.state(node)))
            .unwrap_or_else(|| self.links.direct_state(node))
    }

    fn is_reachable(&self, node: &NodeId) -> bool {
        match self.link_for(node) {
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::is_reachable(wt, node),
            Link::IceQuic(q) => q.carries(node),
            Link::Local(local) => local.carries(node),
            Link::Relay(_) => true,
        }
    }

    async fn connect(&self, node: &NodeId) -> Result<()> {
        let _guard = self.local_links().takeover.read().await;
        if self.local_links().carries(node)
            || !self.links.webrtc.signaler.peer_protocol(node).can_connect()
        {
            return Ok(());
        }
        if let Some(relay) = self.peer_relay() {
            relay.note_connect(node);
        }
        self.links.connect_direct_inner(node).await
    }

    async fn disconnect(&self, node: &NodeId) -> Result<()> {
        let _guard = self.local_links().takeover.read().await;
        if let Some(relay) = self.peer_relay() {
            relay.disconnect(node);
        }
        if self
            .local_links()
            .disconnect(&self.links.webrtc.get_room_id(), node)
        {
            return Ok(());
        }
        if let Some(quic) = self.quic() {
            if quic.state(node).is_some() {
                quic.disconnect(node);
                return Ok(());
            }
        }
        <WebRtcTransport as Transport>::disconnect(&self.links.webrtc, node).await
    }

    fn message_size_limit(&self, node: &NodeId) -> Option<u32> {
        match self.link_for(node) {
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::message_size_limit(wt, node),
            Link::IceQuic(q) => q.message_size_limit(node),
            Link::Local(local) => local.message_size_limit(node),
            Link::Relay(r) => r.message_size_limit(node),
        }
    }

    fn bulk_admission_budget(&self, node: &NodeId) -> Option<Arc<ByteBudget>> {
        match self.link_for(node) {
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::bulk_admission_budget(wt, node),
            // Both bound their own queues; no SCTP bulk budget.
            Link::IceQuic(_) | Link::Local(_) | Link::Relay(_) => None,
        }
    }

    fn send_generation(&self, node: &NodeId) -> Option<u64> {
        match self.link_for(node) {
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::send_generation(wt, node),
            Link::IceQuic(_) | Link::Local(_) | Link::Relay(_) => None,
        }
    }

    async fn suspect_disconnected(&self, node: &NodeId) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => {
                <WebRtcTransport as Transport>::suspect_disconnected(wt, node).await
            }
            Link::IceQuic(_) | Link::Local(_) => Ok(()),
            Link::Relay(r) => {
                r.suspect(node);
                Ok(())
            }
        }
    }

    async fn clear_suspect(&self, node: &NodeId) -> Result<()> {
        match self.link_for(node) {
            Link::WebRtc(wt) => <WebRtcTransport as Transport>::clear_suspect(wt, node).await,
            Link::IceQuic(_) | Link::Local(_) | Link::Relay(_) => Ok(()),
        }
    }

    fn get_connected_nodes(&self) -> Vec<NodeId> {
        let mut nodes = <WebRtcTransport as Transport>::get_connected_nodes(&self.links.webrtc);
        if let Some(quic) = self.quic() {
            for node in quic.connected_nodes() {
                if !nodes.contains(&node) {
                    nodes.push(node);
                }
            }
        }
        for node in self.local_links().connected_nodes() {
            if !nodes.contains(&node) {
                nodes.push(node);
            }
        }
        nodes.extend(self.relayed_nodes());
        nodes
    }

    fn get_active_connection_states(&self) -> Vec<(NodeId, ConnectionState)> {
        let mut states =
            <WebRtcTransport as Transport>::get_active_connection_states(&self.links.webrtc);
        self.links.merge_direct_states(&mut states);
        self.merge_relay_states(&mut states);
        states
    }
}

/// Bootstrap and overlay-relayed signaling. Every message today is WebRTC
/// signaling (offer/answer/candidate/request). A second link adds its own
/// `SignalingType` values and is routed here by type.
#[async_trait]
impl SignalingHandler for LinkSelector {
    async fn handle_message(&self, msg: MessageContent) -> Result<()> {
        let _guard = self.local_links().takeover.read().await;
        if let MessageContent::Data(data) = &msg {
            if self.local_links().carries(&data.sender_id)
                && matches!(
                    data.signaling_type,
                    SignalingType::Offer
                        | SignalingType::Answer
                        | SignalingType::Candidate
                        | SignalingType::Candidates
                        | SignalingType::Request
                        | SignalingType::IceQuicOffer
                        | SignalingType::IceQuicAnswer
                )
            {
                return Ok(());
            }
            self.observe_signaling(data);
            match data.signaling_type {
                SignalingType::Request => {
                    // WebRTC answers a CONNECT Request by offering; for a pair
                    // that selects ICE+QUIC, offer ICE+QUIC instead.
                    if let Some(quic) = self.quic() {
                        let from = &data.sender_id;
                        if data.data != super::webrtc::RESTART_REQUEST_MARKER
                            && self.links.kind_for(from) == LinkKind::IceQuic
                        {
                            if quic.state(from).is_none() {
                                let _ = quic.connect(from).await;
                            }
                            return Ok(());
                        }
                    }
                }
                SignalingType::IceQuicOffer | SignalingType::IceQuicAnswer => {
                    match self.quic() {
                        Some(quic) if ICE_QUIC_LINK_WIRED && self.links.permits_ice_quic(&data.sender_id) => {
                            if data.signaling_type == SignalingType::IceQuicOffer {
                                quic.handle_offer(&data.sender_id, &data.data);
                            } else {
                                quic.handle_answer(&data.sender_id, &data.data);
                            }
                        }
                        _ => tracing::debug!(
                            "[LinkSelector] action=ignore type={:?} peer={} reason=ice_quic_disabled",
                            data.signaling_type,
                            data.sender_id.0
                        ),
                    }
                    return Ok(());
                }
                SignalingType::Offer => {
                    // The peer negotiates WebRTC: it fell back or does not
                    // select ICE+QUIC for us. Do not keep a competing attempt.
                    if let Some(quic) = self.quic() {
                        quic.abandon_pending(&data.sender_id);
                    }
                }
                SignalingType::Rejoin => {
                    // The peer restarted under the same NodeId (see
                    // `SignalingType::Rejoin`). A killed process never closes
                    // its QUIC connection, so ours would stay "connected" until
                    // the idle timeout (about 8 s) and its fresh Request would
                    // be ignored because a link already exists. Tear the stale
                    // link down now; WebRTC handles its own peer below.
                    if let Some(quic) = self.quic() {
                        if quic.state(&data.sender_id).is_some() {
                            tracing::info!(
                                "[LinkSelector] action=rejoin_teardown link=ice_quic peer={}",
                                data.sender_id.0
                            );
                            quic.disconnect(&data.sender_id);
                        }
                    }
                }
                _ => {}
            }
        }
        <WebRtcTransport as SignalingHandler>::handle_message(&self.links.webrtc, msg).await
    }
}

#[cfg(test)]
mod key_bound_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use mistlib_core::signaling::Signaler;

    #[test]
    fn local_caps_include_webrtc() {
        assert!(LOCAL_CAPS.supports(LinkKind::WebRtc));
        assert!(!LinkCaps::UNANNOUNCED.supports(LinkKind::WebRtc));
        assert_eq!(LinkCaps::default(), LinkCaps::UNANNOUNCED);
    }

    #[test]
    fn unannounced_or_webrtc_only_peers_select_webrtc() {
        for remote in [LinkCaps::UNANNOUNCED, LinkCaps::of(&[LinkKind::WebRtc])] {
            assert_eq!(select_link(LOCAL_CAPS, remote), LinkKind::WebRtc);
        }
    }

    #[test]
    fn selection_is_symmetric() {
        let all = [LinkCaps::UNANNOUNCED, LOCAL_CAPS];
        for a in all {
            for b in all {
                assert_eq!(select_link(a, b), select_link(b, a));
            }
        }
    }

    #[test]
    fn every_peer_resolves_to_the_webrtc_link() {
        let signaler: Arc<dyn Signaler> = Arc::new(NoopSignaler);
        let webrtc = Arc::new(WebRtcTransport::new(signaler, NodeId("local".into())));
        let selector = LinkSelector::new(webrtc.clone());
        for node in ["a", "b", ""] {
            let node = NodeId(node.into());
            assert_eq!(selector.links.kind_for(&node), LinkKind::WebRtc);
            let Link::WebRtc(link) = selector.link_for(&node) else {
                panic!("expected the WebRTC link");
            };
            assert!(Arc::ptr_eq(link, &webrtc));
        }
        assert!(Arc::ptr_eq(selector.webrtc(), &webrtc));
    }

    #[test]
    fn ice_quic_is_chosen_only_when_both_sides_announce_it() {
        let quic = LOCAL_CAPS_ICE_QUIC;
        let cases = [
            (LOCAL_CAPS, LinkCaps::UNANNOUNCED, LinkKind::WebRtc),
            (LOCAL_CAPS, quic, LinkKind::WebRtc),
            (quic, LinkCaps::UNANNOUNCED, LinkKind::WebRtc),
            (quic, LOCAL_CAPS, LinkKind::WebRtc),
            (quic, quic, LinkKind::IceQuic),
        ];
        for (local, remote, expected) in cases {
            assert_eq!(select_link(local, remote), expected, "{local:?} {remote:?}");
            assert_eq!(select_link(remote, local), expected, "symmetry");
        }
    }

    #[test]
    fn caps_from_announced_names_ignore_unknown_ones() {
        assert_eq!(LinkCaps::from_names([]), LinkCaps::UNANNOUNCED);
        assert_eq!(LinkCaps::from_names(["webrtc"]), LOCAL_CAPS);
        assert_eq!(
            LinkCaps::from_names(["webrtc", "iq1", "future-x"]),
            LOCAL_CAPS_ICE_QUIC
        );
        assert!(LinkCaps::from_names(["iq1"]).supports(LinkKind::IceQuic));
    }

    #[test]
    fn announcements_are_empty_unless_opted_in() {
        assert!(transports_for(false).is_empty());
        assert_eq!(encode_connect_request_data(transports_for(false)), "");
        let data = encode_connect_request_data(transports_for(true));
        let names = decode_connect_request_transports(&data).unwrap();
        assert_eq!(
            LinkCaps::from_names(names.iter().map(String::as_str)),
            LOCAL_CAPS_ICE_QUIC
        );
    }

    #[test]
    fn learned_caps_select_ice_quic_but_without_quic_peers_routing_stays_webrtc() {
        let signaler: Arc<dyn Signaler> = Arc::new(NoopSignaler);
        let webrtc = Arc::new(WebRtcTransport::new(signaler, NodeId("local".into())));
        let table = LinkTable::new(webrtc.clone(), LOCAL_CAPS_ICE_QUIC);
        let peer = NodeId("peer".into());
        assert_eq!(table.selected_kind(&peer), LinkKind::WebRtc);
        table.learn_remote_caps(&peer, LOCAL_CAPS_ICE_QUIC);
        // A later Request that announces nothing keeps what was learned.
        table.learn_remote_caps(&peer, LinkCaps::UNANNOUNCED);
        assert_eq!(table.selected_kind(&peer), LinkKind::IceQuic);
        // No IceQuicPeers attached (`webrtc.iceQuic: false` at session build): WebRTC.
        assert_eq!(table.kind_for(&peer), LinkKind::WebRtc);
        let Link::WebRtc(link) = table.link_for(&peer) else {
            panic!("expected the WebRTC link");
        };
        assert!(Arc::ptr_eq(link, &webrtc));
    }

    #[test]
    fn rejoin_cannot_inherit_ice_quic_from_a_previous_identity() {
        let webrtc = Arc::new(WebRtcTransport::new(
            Arc::new(NoopSignaler),
            NodeId("local".into()),
        ));
        let selector = LinkSelector::with_local_caps(webrtc, LOCAL_CAPS_ICE_QUIC);
        let MessageContent::Data(mut request) = capability_request("peer", "local") else {
            unreachable!()
        };
        selector.observe_signaling(&request);
        assert_eq!(
            selector.links.selected_kind(&request.sender_id),
            LinkKind::IceQuic
        );
        request.signaling_type = SignalingType::Rejoin;
        selector.observe_signaling(&request);
        request.signaling_type = SignalingType::Request;
        request.data.clear();
        selector.observe_signaling(&request);
        assert_eq!(
            selector.links.selected_kind(&request.sender_id),
            LinkKind::WebRtc
        );
    }

    #[test]
    fn without_the_opt_in_no_caps_are_kept() {
        let signaler: Arc<dyn Signaler> = Arc::new(NoopSignaler);
        let webrtc = Arc::new(WebRtcTransport::new(signaler, NodeId("local".into())));
        let table = LinkTable::new(webrtc, LOCAL_CAPS);
        let peer = NodeId("peer".into());
        table.learn_remote_caps(&peer, LOCAL_CAPS_ICE_QUIC);
        assert!(table.remote.read().unwrap().is_empty());
        assert_eq!(table.selected_kind(&peer), LinkKind::WebRtc);
    }

    /// In-memory signaling between two selectors: whatever one sends is
    /// handled by the other (JSON round trip, like Nostr), unless `drop_quic`
    /// discards ICE+QUIC offers/answers to simulate a silent peer.
    struct PairSignaler {
        peer: std::sync::RwLock<std::sync::Weak<LinkSelector>>,
        drop_quic: bool,
        /// Drop only the first ICE+QUIC offer (a lost signaling message).
        drop_first_offer: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Signaler for PairSignaler {
        async fn send_signaling(&self, _to: &NodeId, content: MessageContent) -> Result<()> {
            if let MessageContent::Data(data) = &content {
                if self.drop_quic
                    && matches!(
                        data.signaling_type,
                        SignalingType::IceQuicOffer | SignalingType::IceQuicAnswer
                    )
                {
                    return Ok(());
                }
                if data.signaling_type == SignalingType::IceQuicOffer
                    && self
                        .drop_first_offer
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Ok(());
                }
                let json = serde_json::to_string(data).unwrap();
                let data: mistlib_core::signaling::SignalingData =
                    serde_json::from_str(&json).unwrap();
                let peer = self.peer.read().unwrap().upgrade();
                if let Some(peer) = peer {
                    tokio::spawn(async move {
                        let _ = peer.handle_message(MessageContent::Data(data)).await;
                    });
                }
            }
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    impl PairSignaler {
        /// Delivers everything sent from now on to `peer`.
        fn point_to(&self, peer: &Arc<LinkSelector>) {
            *self.peer.write().unwrap() = Arc::downgrade(peer);
        }
    }

    struct Collect(mpsc::UnboundedSender<mistlib_core::transport::NetworkEvent>);
    impl NetworkEventHandler for Collect {
        fn on_event(&self, event: mistlib_core::transport::NetworkEvent) {
            let _ = self.0.send(event);
        }
    }

    fn quic_selector(
        id: &str,
        signaler: Arc<PairSignaler>,
    ) -> (Arc<LinkSelector>, Arc<WebRtcTransport>) {
        quic_selector_with(
            id,
            signaler,
            crate::transports::ice_quic::IceQuicConfig {
                loopback_only: true,
                connect_timeout: std::time::Duration::from_secs(20),
                ..Default::default()
            },
        )
    }

    fn quic_selector_with(
        id: &str,
        signaler: Arc<PairSignaler>,
        config: crate::transports::ice_quic::IceQuicConfig,
    ) -> (Arc<LinkSelector>, Arc<WebRtcTransport>) {
        let webrtc = Arc::new(WebRtcTransport::new(
            signaler.clone() as Arc<dyn Signaler>,
            NodeId(id.into()),
        ));
        let quic = IceQuicPeers::new(
            NodeId(id.into()),
            "room".into(),
            signaler as Arc<dyn Signaler>,
            config,
            &webrtc,
        );
        let selector = Arc::new(
            LinkSelector::with_local_caps(webrtc.clone(), LOCAL_CAPS_ICE_QUIC).with_ice_quic(quic),
        );
        (selector, webrtc)
    }

    fn capability_request(from: &str, to: &str) -> MessageContent {
        MessageContent::Data(mistlib_core::signaling::SignalingData {
            sender_id: NodeId(from.into()),
            receiver_id: NodeId(to.into()),
            room_id: "room".into(),
            data: encode_connect_request_data(transports_for(true)),
            signaling_type: SignalingType::Request,
        })
    }

    async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "{what} timed out");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// QUIC is blocked: the pair must connect once, over QMux, without the
    /// WebRTC fallback, and reconnect the same way.
    #[cfg(feature = "qmux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pair_with_blocked_quic_uses_qmux_instead_of_webrtc() {
        use crate::transports::ice_quic::{qmux::Endpoint, IceQuicConfig};
        let signaler = || {
            Arc::new(PairSignaler {
                peer: Default::default(),
                drop_quic: false,
                drop_first_offer: Default::default(),
            })
        };
        let config = || IceQuicConfig {
            loopback_only: true,
            drop_outgoing_quic: true,
            qmux: Some(Endpoint::loopback()),
            ..Default::default()
        };
        let (sig_a, sig_b) = (signaler(), signaler());
        let (a, webrtc_a) = quic_selector_with("a", sig_a.clone(), config());
        let (b, webrtc_b) = quic_selector_with("b", sig_b.clone(), config());
        sig_a.point_to(&b);
        sig_b.point_to(&a);
        let (tx_a, _rx_a) = mpsc::unbounded_channel();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel();
        a.start(Arc::new(Collect(tx_a))).await.unwrap();
        b.start(Arc::new(Collect(tx_b))).await.unwrap();
        let (na, nb) = (NodeId("a".into()), NodeId("b".into()));
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        b.handle_message(capability_request("a", "b"))
            .await
            .unwrap();
        for round in 0..2 {
            a.connect(&nb).await.unwrap();
            wait_for("QMux link", || a.uses_qmux(&nb) && b.uses_qmux(&na)).await;
            let routes = serde_json::to_value(a.peer_routes("room")).unwrap();
            assert_eq!(routes[0]["path"], "qmux", "{routes}");
            assert!(!webrtc_a.has_active_session(&nb) && !webrtc_b.has_active_session(&na));

            let data = Bytes::from(format!("round {round}"));
            a.send(&nb, data.clone(), DeliveryMethod::ReliableOrdered)
                .await
                .unwrap();
            assert_eq!(rx_b.recv().await.unwrap().data, data);
            a.disconnect(&nb).await.unwrap();
            wait_for("teardown", || {
                a.ice_quic_states().is_empty() && b.ice_quic_states().is_empty()
            })
            .await;
        }
        assert!(rx_b.try_recv().is_err(), "a message arrived twice");

        // A path that failed is replaced without waiting for the overlay.
        let failed = crate::transports::ice_quic::IceQuicState::Failed;
        a.quic().unwrap().recover(&nb, failed);
        wait_for("new link", || a.uses_qmux(&nb) && b.uses_qmux(&na)).await;
    }

    /// Losing the last link over ICE+QUIC announces the node again, as losing
    /// one over WebRTC does. Without it two peers stay apart for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn losing_the_last_ice_quic_link_starts_isolation_recovery() {
        let signaler = || {
            Arc::new(PairSignaler {
                peer: Default::default(),
                drop_quic: false,
                drop_first_offer: Default::default(),
            })
        };
        let (sig_a, sig_b) = (signaler(), signaler());
        let (a, webrtc_a) = quic_selector("a", sig_a.clone());
        let (b, _) = quic_selector("b", sig_b.clone());
        sig_a.point_to(&b);
        sig_b.point_to(&a);
        let (na, nb) = (NodeId("a".into()), NodeId("b".into()));
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        wait_for("link", || {
            a.quic().unwrap().carries(&nb) && b.quic().unwrap().carries(&na)
        })
        .await;
        let epoch = || webrtc_a.isolation_recovery_epoch.load(Ordering::SeqCst);
        let before = epoch();
        b.disconnect(&na).await.unwrap();
        wait_for("isolation recovery", || epoch() == before + 2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn announced_pair_connects_over_ice_quic_and_exchanges_messages() {
        let sig_a = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: false,
            drop_first_offer: Default::default(),
        });
        let sig_b = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: false,
            drop_first_offer: Default::default(),
        });
        let (a, _) = quic_selector("a", sig_a.clone());
        let (b, _) = quic_selector("b", sig_b.clone());
        sig_a.point_to(&b);
        sig_b.point_to(&a);
        let (tx_a, mut rx_a) = mpsc::unbounded_channel();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel();
        a.start(Arc::new(Collect(tx_a))).await.unwrap();
        b.start(Arc::new(Collect(tx_b))).await.unwrap();
        let (na, nb) = (NodeId("a".into()), NodeId("b".into()));

        // b (higher id) announces iq1 to a; a (lower id) then offers ICE+QUIC.
        b.handle_message(capability_request("a", "b"))
            .await
            .unwrap();
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        wait_for("ICE+QUIC connected on both sides", || {
            a.get_connection_state(&nb) == ConnectionState::Connected
                && b.get_connection_state(&na) == ConnectionState::Connected
        })
        .await;
        assert!(matches!(a.link_for(&nb), Link::IceQuic(_)));
        assert_eq!(a.get_connected_nodes(), vec![nb.clone()]);
        // Stats report the pair under the ICE+QUIC link.
        assert_eq!(
            a.ice_quic_states(),
            vec![(nb.clone(), ConnectionState::Connected)]
        );

        for method in [
            DeliveryMethod::ReliableOrdered,
            DeliveryMethod::ReliableUnordered,
            DeliveryMethod::Unreliable,
        ] {
            a.send(&nb, Bytes::from_static(b"to-b"), method)
                .await
                .unwrap();
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), rx_b.recv())
                .await
                .expect("b received")
                .unwrap();
            assert_eq!(event.from, na);
            assert_eq!(&event.data[..], b"to-b");
        }
        // Large unreliable payloads move to a reliable stream instead of failing.
        let big = Bytes::from(vec![7u8; 8 * 1024]);
        b.send(&na, big.clone(), DeliveryMethod::Unreliable)
            .await
            .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), rx_a.recv())
            .await
            .expect("a received")
            .unwrap();
        assert_eq!(event.data, big);

        a.disconnect(&nb).await.unwrap();
        wait_for("b observes the close", || {
            b.get_connection_state(&na) != ConnectionState::Connected
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rtp_reaches_ice_quic_peers_as_media_packet_events() {
        use webrtc::api::media_engine::MIME_TYPE_OPUS;
        use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
        use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

        let sig_a = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: false,
            drop_first_offer: Default::default(),
        });
        let sig_b = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: false,
            drop_first_offer: Default::default(),
        });
        let (a, _) = quic_selector("a", sig_a.clone());
        let (b, _) = quic_selector("b", sig_b.clone());
        sig_a.point_to(&b);
        sig_b.point_to(&a);
        let (tx_a, _rx_a) = mpsc::unbounded_channel();
        let (tx_b, _rx_b) = mpsc::unbounded_channel();
        a.start(Arc::new(Collect(tx_a))).await.unwrap();
        b.start(Arc::new(Collect(tx_b))).await.unwrap();
        let (na, nb) = (NodeId("a".into()), NodeId("b".into()));
        let _handlers = super::super::media_packet::FEEDBACK_TEST.lock().await;
        let (media_tx, mut media_rx) = mpsc::unbounded_channel();
        crate::app::register_media_packet_handler(media_tx);

        b.handle_message(capability_request("a", "b"))
            .await
            .unwrap();
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        wait_for("ICE+QUIC connected", || {
            a.get_connection_state(&nb) == ConnectionState::Connected
                && b.get_connection_state(&na) == ConnectionState::Connected
        })
        .await;

        let track = Arc::new(TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                ..Default::default()
            },
            "voice".to_owned(),
            "stream-a".to_owned(),
        ));
        a.publish_local_track(track).await.unwrap();
        for seq in 0..3u16 {
            let packet = webrtc::rtp::packet::Packet {
                header: webrtc::rtp::header::Header {
                    version: 2,
                    payload_type: 111,
                    sequence_number: seq,
                    timestamp: 960 * seq as u32,
                    ssrc: 42,
                    ..Default::default()
                },
                payload: Bytes::from(vec![seq as u8; 80]),
            };
            a.write_local_rtp("voice", &packet).await.unwrap();
        }
        let mut seen = Vec::new();
        while seen.len() < 3 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), media_rx.recv())
                .await
                .expect("media packet received")
                .unwrap();
            assert_eq!(event.remote_id, na);
            assert_eq!(event.room_id, "room");
            assert_eq!(event.track_id, "voice");
            assert_eq!(event.stream_id, "stream-a");
            assert_eq!(event.kind, "audio");
            assert_eq!(event.mime_type, MIME_TYPE_OPUS);
            assert_eq!(event.clock_rate, 48_000);
            assert_eq!(event.packet.payload.len(), 80);
            seen.push(event.packet.header.sequence_number);
        }
        seen.sort();
        assert_eq!(seen, vec![0, 1, 2]);
        // Both publishers use the same application track id. Feedback and ends must
        // identify the correct direction, even after a publication number changes.
        let (feedback, mut requests) = mpsc::channel(8);
        crate::register_media_feedback_handler(feedback);
        let (ended, mut ends) = mpsc::channel(8);
        crate::register_media_track_ended_handler(ended);
        let video = Arc::new(TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: "video/H264".into(),
                clock_rate: 90_000,
                ..Default::default()
            },
            "screen".into(),
            "desktop".into(),
        ));
        let timeout = std::time::Duration::from_secs(5);
        a.publish_local_track(video.clone()).await.unwrap();
        b.publish_local_track(video.clone()).await.unwrap();
        for (publisher, viewer, source, viewer_id, size) in
            [(&a, &b, &na, &nb, 1400usize), (&b, &a, &nb, &na, 5120)]
        {
            let packet = webrtc::rtp::packet::Packet {
                header: webrtc::rtp::header::Header {
                    version: 2,
                    marker: true,
                    sequence_number: 65535,
                    ssrc: 73,
                    payload_type: 96,
                    ..Default::default()
                },
                payload: Bytes::from((0..size - 12).map(|n| n as u8).collect::<Vec<_>>()),
            };
            publisher.write_local_rtp("screen", &packet).await.unwrap();
            let event = tokio::time::timeout(timeout, media_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&event.remote_id, source);
            assert_eq!(event.mime_type, "video/H264");
            assert_eq!(event.track_id, "screen");
            assert_eq!(event.packet, packet);
            viewer.request_keyframe(source, "screen").await.unwrap();
            let request = tokio::time::timeout(timeout, requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                request,
                crate::MediaFeedbackEvent::KeyframeRequest {
                    room_id: "room".into(),
                    remote_id: viewer_id.clone(),
                    track_id: "screen".into(),
                    publication: Some(event.publication),
                }
            );
        }

        let packet = webrtc::rtp::packet::Packet {
            header: webrtc::rtp::header::Header {
                version: 2,
                ..Default::default()
            },
            payload: Bytes::from_static(b"republished"),
        };
        // Deliberately leave one old packet queued until after its End arrives.
        let mut previous_publication = 1;
        for operation in ["unpublish", "exclude", "remove"] {
            a.write_local_rtp("screen", &packet).await.unwrap();
            wait_for("old RTP queued", || !media_rx.is_empty()).await;
            let (old_track, old_generation) = a.rtp_publication("screen").unwrap();
            // Model suspension precisely between the WebRTC write and iq1 commit.
            match operation {
                "unpublish" => a.unpublish_local_track(video.clone()).await.unwrap(),
                "exclude" => a
                    .set_local_track_audience("screen", Some(vec![]))
                    .await
                    .unwrap(),
                _ => a.remove_local_track("screen").await.unwrap(),
            }
            let end = tokio::time::timeout(timeout, ends.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                end,
                crate::MediaTrackEnded {
                    room_id: "room".into(),
                    remote_id: na.clone(),
                    track_id: "screen".into(),
                    publication: previous_publication,
                }
            );
            let old_packet = tokio::time::timeout(timeout, media_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(old_packet.publication, end.publication);
            assert!(b.request_keyframe(&na, "screen").await.is_err());
            if operation == "exclude" {
                a.write_local_rtp("screen", &packet).await.unwrap();
                a.set_local_track_audience("screen", None).await.unwrap();
            } else {
                a.publish_local_track(video.clone()).await.unwrap();
            }
            a.commit_ice_quic_rtp("screen", &old_track, &old_generation, &packet)
                .unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), media_rx.recv())
                    .await
                    .is_err()
            );
            a.write_local_rtp("screen", &packet).await.unwrap();
            let event = tokio::time::timeout(timeout, media_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.packet, packet);
            assert_eq!(event.track_id, "screen");
            assert!(event.publication > previous_publication);
            previous_publication = event.publication;
        }
        let drops = &super::super::media_packet::SEND_DROPS;
        let before = drops.load(Ordering::Relaxed);
        let oversized = webrtc::rtp::packet::Packet {
            payload: Bytes::from(vec![0; 65_536]),
            ..packet.clone()
        };
        a.write_local_rtp("screen", &oversized).await.unwrap();
        assert!(drops.load(Ordering::Relaxed) > before);
        // Closing a link ends each still-live incoming publication on both peers.
        a.disconnect(&nb).await.unwrap();
        let mut closed = Vec::new();
        for _ in 0..3 {
            let end = tokio::time::timeout(timeout, ends.recv())
                .await
                .unwrap()
                .unwrap();
            closed.push((end.remote_id.0, end.track_id));
        }
        closed.sort();
        assert_eq!(
            closed,
            [
                ("a".into(), "screen".into()),
                ("a".into(), "voice".into()),
                ("b".into(), "screen".into())
            ]
        );
        // An unpublished track is an error, as before.
        assert!(a
            .write_local_rtp("missing", &webrtc::rtp::packet::Packet::default())
            .await
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lost_offer_is_resent_and_the_pair_still_uses_ice_quic() {
        let sig_a = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: false,
            drop_first_offer: std::sync::atomic::AtomicBool::new(true),
        });
        let sig_b = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: false,
            drop_first_offer: Default::default(),
        });
        let (a, _) = quic_selector("a", sig_a.clone());
        let (b, _) = quic_selector("b", sig_b.clone());
        sig_a.point_to(&b);
        sig_b.point_to(&a);
        let (tx_a, _rx_a) = mpsc::unbounded_channel();
        let (tx_b, _rx_b) = mpsc::unbounded_channel();
        a.start(Arc::new(Collect(tx_a))).await.unwrap();
        b.start(Arc::new(Collect(tx_b))).await.unwrap();
        let (na, nb) = (NodeId("a".into()), NodeId("b".into()));
        b.handle_message(capability_request("a", "b"))
            .await
            .unwrap();
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        wait_for("ICE+QUIC connected after the offer resend", || {
            a.get_connection_state(&nb) == ConnectionState::Connected
                && b.get_connection_state(&na) == ConnectionState::Connected
        })
        .await;
        assert!(matches!(a.link_for(&nb), Link::IceQuic(_)));
        assert!(!a.quic().unwrap().pinned_to_webrtc(&nb));
    }

    /// b's process is killed and restarted under the same NodeId. The old
    /// process never closes its QUIC connection, so without a teardown on
    /// `Rejoin` a keeps the stale link "connected" and ignores the restarted
    /// peer until the link idles out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejoin_replaces_a_stale_ice_quic_link_with_the_restarted_peer() {
        let signaler = || {
            Arc::new(PairSignaler {
                peer: Default::default(),
                drop_quic: false,
                drop_first_offer: Default::default(),
            })
        };
        let (sig_a, sig_b) = (signaler(), signaler());
        let (a, _) = quic_selector("a", sig_a.clone());
        let (old_b, _) = quic_selector("b", sig_b.clone());
        sig_a.point_to(&old_b);
        sig_b.point_to(&a);
        let (tx_a, _rx_a) = mpsc::unbounded_channel();
        let (tx_b, _rx_b) = mpsc::unbounded_channel();
        a.start(Arc::new(Collect(tx_a))).await.unwrap();
        old_b.start(Arc::new(Collect(tx_b))).await.unwrap();
        let (na, nb) = (NodeId("a".into()), NodeId("b".into()));
        old_b
            .handle_message(capability_request("a", "b"))
            .await
            .unwrap();
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        wait_for("first ICE+QUIC link", || {
            a.get_connection_state(&nb) == ConnectionState::Connected
                && old_b.get_connection_state(&na) == ConnectionState::Connected
        })
        .await;

        // The restarted b. The old one stays alive and silent toward a's
        // signaling, standing in for a killed process whose link has not
        // timed out yet.
        let sig_new_b = signaler();
        let (new_b, _) = quic_selector("b", sig_new_b.clone());
        sig_new_b.point_to(&a);
        sig_a.point_to(&new_b);
        let (tx_new_b, mut rx_new_b) = mpsc::unbounded_channel();
        new_b.start(Arc::new(Collect(tx_new_b))).await.unwrap();

        // Nostr injects Rejoin ahead of the restarted peer's first message.
        a.handle_message(MessageContent::Data(
            mistlib_core::signaling::SignalingData {
                sender_id: nb.clone(),
                receiver_id: na.clone(),
                room_id: "room".into(),
                data: "1".into(),
                signaling_type: SignalingType::Rejoin,
            },
        ))
        .await
        .unwrap();
        new_b
            .handle_message(capability_request("a", "b"))
            .await
            .unwrap();
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        wait_for("ICE+QUIC link to the restarted peer", || {
            new_b.get_connection_state(&na) == ConnectionState::Connected
                && a.get_connection_state(&nb) == ConnectionState::Connected
        })
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "reconnect took {:?}; the stale link was not torn down",
            started.elapsed()
        );
        a.send(
            &nb,
            Bytes::from_static(b"after-restart"),
            DeliveryMethod::ReliableOrdered,
        )
        .await
        .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), rx_new_b.recv())
            .await
            .expect("the restarted peer received")
            .unwrap();
        assert_eq!(&event.data[..], b"after-restart");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silent_peer_pins_the_pair_to_webrtc() {
        let sig_a = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: true,
            drop_first_offer: Default::default(),
        });
        let sig_b = Arc::new(PairSignaler {
            peer: Default::default(),
            drop_quic: true,
            drop_first_offer: Default::default(),
        });
        let (a, _) = quic_selector("a", sig_a.clone());
        let (b, _) = quic_selector("b", sig_b.clone());
        sig_a.point_to(&b);
        sig_b.point_to(&a);
        let nb = NodeId("b".into());
        a.handle_message(capability_request("b", "a"))
            .await
            .unwrap();
        assert_eq!(a.links.selected_kind(&nb), LinkKind::IceQuic);
        // The offer never arrives; after the answer timeout a falls back.
        wait_for("fallback", || a.quic().unwrap().pinned_to_webrtc(&nb)).await;
        assert_eq!(a.links.kind_for(&nb), LinkKind::WebRtc);
        assert!(a.quic().unwrap().state(&nb).is_none());
    }

    struct NoopSignaler;
    #[async_trait]
    impl Signaler for NoopSignaler {
        async fn send_signaling(&self, _to: &NodeId, _content: MessageContent) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }
}
