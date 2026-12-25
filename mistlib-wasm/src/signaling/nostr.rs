use async_trait::async_trait;
use mistlib_core::config::NostrSignalingConfig;
use mistlib_core::node_identity::NodeIdentity;
use mistlib_core::signaling::nostr::measurement::{signaling_label, NostrMeasurements};
use mistlib_core::signaling::nostr::{
    build_discovery_announcement, build_message_event_with_protocol, event_frame_json,
    next_outgoing_sequence as next_nostr_sequence, random_subscription_id, DedupeCache,
    DiscoveryTable, InvitePskCrypto, NostrCodecConfig, TemporarySignalingIdentity,
};
use mistlib_core::signaling::nostr::{
    DiscoveryBootstrap, DiscoveryExchanges, DiscoveryOutbox, DiscoveryPriority,
    KEY_RESOLVE_REQUESTS, TARGET_PEERS,
};
use mistlib_core::signaling::{MessageContent, Signaler, SignalingData, SignalingType};
use mistlib_core::stats::STATS;
use mistlib_core::types::NodeId;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use web_sys::WebSocket;
use web_time::Duration;

mod connection;
mod connection_state;
#[cfg(test)]
mod connection_tests;
mod handler;
mod keepalive;
mod pacing;
mod refresh;
mod relay_source;
#[cfg(test)]
mod tests;

/// Interval between periodic REQ re-subscriptions on each active room.
///
/// Browser `WebSocket` has no ping API, so a JS-side idle proxy/NAT
/// disconnect (typically 30-120s) cannot be detected via WS pings the way
/// `mistlib-native` does. Instead, resending the (unchanged-id) REQ frame at
/// this cadence produces real outbound/inbound relay traffic that doubles as
/// keepalive, and also keeps the subscribed `discovery_filter`/`message_filter`
/// scope windows in sync with `NostrCodecConfig::room_scope_rotation_seconds`
/// (default 600s), which otherwise silently rotates out from under a
/// long-lived, never-refreshed subscription.
#[cfg(not(test))]
pub(super) const RELAY_KEEPALIVE_INTERVAL_MS: u32 = 30_000;
#[cfg(test)]
pub(super) const RELAY_KEEPALIVE_INTERVAL_MS: u32 = 200;

/// How long a relay connection may go without receiving any frame before it
/// is treated as dead and force-closed to trigger reconnection. Two
/// keepalive cycles, mirroring `mistlib-native`'s
/// `RELAY_PING_INTERVAL * 2` dead-connection threshold.
#[cfg(not(test))]
pub(super) const RELAY_IDLE_THRESHOLD_MS: u32 = 60_000;
#[cfg(test)]
pub(super) const RELAY_IDLE_THRESHOLD_MS: u32 = 400;

#[derive(Clone)]
pub struct WasmNostrSignaler {
    governor_worker: Arc<std::sync::atomic::AtomicBool>,
    governor: Arc<std::sync::Mutex<mistlib_core::signaling::nostr::governor::PublishGovernor>>,
    identity_recovery: Arc<std::sync::Mutex<mistlib_core::signaling::courtesy::IdentityRecovery>>,
    measurements: Arc<std::sync::Mutex<NostrMeasurements>>,
    relays: Vec<String>,
    prefer_local_relays: bool,
    relay_list_url: Option<String>,
    /// Set for the public placeholder invite: never use a shared relay.
    local_relays_only: bool,
    retry_incoming: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<MessageContent>>>>,
    local_node_id: NodeId,
    identity: TemporarySignalingIdentity,
    rotated_identity: Arc<Mutex<Option<TemporarySignalingIdentity>>>,
    codec_config: NostrCodecConfig,
    crypto: InvitePskCrypto,
    sockets: Arc<Mutex<Vec<WebSocket>>>,
    socket_handlers: std::rc::Rc<std::cell::RefCell<Vec<connection::SocketHandlers>>>,
    reconnect_state: Arc<Mutex<connection_state::ReconnectState>>,
    reconnect_cancel: tokio::sync::watch::Sender<u64>,
    room_id: Arc<Mutex<Option<String>>>,
    /// The node key that vouches for `identity`, when the host set one.
    node_identity: Option<Arc<NodeIdentity>>,
    protocols: Arc<mistlib_core::protocol::PeerProtocols>,
    discovery_table: Arc<Mutex<DiscoveryTable>>,
    bootstrap: Arc<Mutex<DiscoveryBootstrap>>,
    exchanges: Arc<Mutex<DiscoveryExchanges>>,
    outbox: Arc<Mutex<DiscoveryOutbox>>,
    session_epoch: Arc<Mutex<u64>>,
    connected_peers: Arc<Mutex<usize>>,
    dedupe: Arc<Mutex<DedupeCache>>,
    message_dedupe: Arc<Mutex<DedupeCache>>,
    outgoing_sequences: Arc<Mutex<HashMap<String, u64>>>,
    incoming_sequences: Arc<Mutex<HashMap<String, u64>>>,
    local_joined_at: Arc<Mutex<Option<u64>>>,
    requested_pubkeys: Arc<Mutex<HashSet<String>>>,
    peer_sessions: Arc<Mutex<HashMap<String, u64>>>,
    refresh_epoch: Arc<Mutex<u64>>,
    reconnect_epoch: Arc<Mutex<u64>>,
    keepalive_epoch: Arc<Mutex<u64>>,
    // Stable per-instance subscription ids for the discovery and message
    // REQ filters. Reused across the initial subscribe, every reconnect,
    // and every periodic keepalive re-subscription so that resending a REQ
    // replaces the relay's existing subscription (NIP-01) instead of piling
    // up an additional one each cycle.
    discovery_subscription_id: String,
    message_subscription_id: String,
}

impl WasmNostrSignaler {
    pub fn new(local_node_id: NodeId, config: NostrSignalingConfig) -> Self {
        let discovery_table = DiscoveryTable::default();
        let codec_config = NostrCodecConfig::from_config(&config);
        let crypto = InvitePskCrypto::new(&config.invite_salt, &config.invite_code);
        let dedupe_ttl = Duration::from_secs(config.ttl_seconds.saturating_mul(2).max(1));
        let relay_list_url = config.effective_relay_list_url().map(str::to_owned);
        let local_relays_only = config.uses_default_invite();
        Self {
            governor_worker: Default::default(),
            governor: Default::default(),
            identity_recovery: Default::default(),
            measurements: Default::default(),
            relays: config.relays,
            prefer_local_relays: false,
            relay_list_url,
            local_relays_only,
            retry_incoming: Default::default(),
            local_node_id,
            identity: TemporarySignalingIdentity::generate(),
            rotated_identity: Arc::new(Mutex::new(None)),
            codec_config,
            crypto,
            sockets: Arc::new(Mutex::new(Vec::new())),
            socket_handlers: Default::default(),
            reconnect_state: Default::default(),
            reconnect_cancel: tokio::sync::watch::channel(0).0,
            room_id: Arc::new(Mutex::new(None)),
            node_identity: None,
            protocols: discovery_table.protocols(),
            discovery_table: Arc::new(Mutex::new(discovery_table)),
            bootstrap: Arc::new(Mutex::new(DiscoveryBootstrap::default())),
            exchanges: Arc::new(Mutex::new(DiscoveryExchanges::default())),
            outbox: Arc::new(Mutex::new(DiscoveryOutbox::default())),
            session_epoch: Arc::new(Mutex::new(0)),
            connected_peers: Arc::new(Mutex::new(0)),
            dedupe: Arc::new(Mutex::new(DedupeCache::new(dedupe_ttl))),
            message_dedupe: Arc::new(Mutex::new(DedupeCache::new(dedupe_ttl))),
            outgoing_sequences: Arc::new(Mutex::new(HashMap::new())),
            incoming_sequences: Arc::new(Mutex::new(HashMap::new())),
            local_joined_at: Arc::new(Mutex::new(None)),
            requested_pubkeys: Arc::new(Mutex::new(HashSet::new())),
            peer_sessions: Arc::new(Mutex::new(HashMap::new())),
            refresh_epoch: Arc::new(Mutex::new(0)),
            reconnect_epoch: Arc::new(Mutex::new(0)),
            keepalive_epoch: Arc::new(Mutex::new(0)),
            discovery_subscription_id: random_subscription_id(),
            message_subscription_id: random_subscription_id(),
        }
    }

    /// Configure the mandatory room profile before joining or cloning this signaler.
    pub fn with_nd_features(mut self, features: Option<[String; 2]>) -> Self {
        let table = DiscoveryTable::with_nd_features(features);
        self.protocols = table.protocols();
        self.discovery_table = Arc::new(Mutex::new(table));
        self
    }

    /// Sets the key behind a key-bound `local_node_id`.
    pub fn with_node_identity(mut self, identity: Option<Arc<NodeIdentity>>) -> Self {
        self.node_identity = identity;
        self
    }

    /// Enables loopback relay preference for the initial connection.
    pub fn with_local_relay_preference(mut self, prefer_local_relays: bool) -> Self {
        self.prefer_local_relays = prefer_local_relays;
        self
    }

    /// Has the node key vouch for the signaling key before anything is sent.
    /// Peers drop messages in a key-bound name without this.
    async fn vouch_for_identity(&self) -> mistlib_core::error::Result<()> {
        let identity = self.current_identity();
        if self.node_identity.is_none() || identity.node_proof().is_some() {
            return Ok(());
        }
        let pubkey = identity.public_key.clone();
        let vouched = identity.vouched_by(self.node_identity.as_deref()).await?;
        // A rotation during the await already installed a vouched identity.
        if self.current_identity().public_key == pubkey {
            *self
                .rotated_identity
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(vouched);
        }
        Ok(())
    }

    fn current_identity(&self) -> TemporarySignalingIdentity {
        self.rotated_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| self.identity.clone())
    }

    fn clear_session_state(&self) {
        self.reset_session_state(false);
    }

    fn reset_session_state(&self, preserve_bindings: bool) {
        self.governor.lock().unwrap().reset_session();
        *self.session_epoch.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        *self
            .connected_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = 0;
        *self.outbox.lock().unwrap_or_else(|e| e.into_inner()) = DiscoveryOutbox::default();
        tracing::info!("Nostr discovery retries stopped reason=session change");
        if preserve_bindings {
            self.exchanges.lock().unwrap().cancel_queued();
        } else {
            *self.exchanges.lock().unwrap() = DiscoveryExchanges::default();
            self.discovery_table.lock().unwrap().clear();
        }
        *self.bootstrap.lock().unwrap_or_else(|e| e.into_inner()) = DiscoveryBootstrap::default();

        self.dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.message_dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.outgoing_sequences
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.incoming_sequences
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.requested_pubkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.peer_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Removes every piece of per-peer state keyed by `pubkey` from the
    /// tracking maps/sets that key on signaling pubkey rather than node id.
    ///
    /// Called from `handler.rs` when `DiscoveryTable::bind_node_with_epoch`
    /// reports a `Rebound` outcome (a node id just moved from `pubkey` to a
    /// new one, e.g. because the peer reloaded its page): `pubkey` is now
    /// dead and will never be seen again, so leaving its entries behind
    /// would just leak memory for the lifetime of the session. Does NOT
    /// touch `discovery_table` itself — `bind_node_with_epoch` already
    /// removed the dead pubkey's `by_pubkey` entry as part of the rebind.
    pub(super) fn purge_peer_state(&self, pubkey: &str) {
        self.exchanges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress(pubkey, web_time::Instant::now());
        self.requested_pubkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pubkey);
        self.incoming_sequences
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pubkey);
        self.outgoing_sequences
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pubkey);
        self.peer_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pubkey);
    }

    fn local_joined_at(&self) -> Option<u64> {
        *self
            .local_joined_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn mark_local_joined(&self) {
        let mut joined = self
            .local_joined_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *joined = Some(current_unix_millis().max(joined.unwrap_or(0).saturating_add(1)));
    }

    fn publish_frame(&self, frame: String) -> mistlib_core::error::Result<()> {
        let sockets = self
            .sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if sockets.is_empty() {
            return Err(mistlib_core::error::MistError::Signaling(
                "WasmNostrSignaler: no relay connection is open".to_string(),
            ));
        }
        let mut sent = false;
        for ws in &sockets {
            if ws.ready_state() == WebSocket::OPEN {
                let relay = self.relay_key(ws)?;
                let control = self.governor.lock().unwrap().enqueue(
                    &relay,
                    frame.clone(),
                    web_time::Instant::now(),
                );
                if let Some(frame) = control {
                    ws.send_with_str(&frame).map_err(|e| {
                        mistlib_core::error::MistError::Network(format!("relay send failed: {e:?}"))
                    })?;
                    self.measurements.lock().unwrap().sent(
                        &frame,
                        &relay,
                        web_time::Instant::now(),
                    );
                }
                sent = true;
            }
        }
        self.ensure_governor_worker();
        if !sent {
            return Err(mistlib_core::error::MistError::Signaling(
                "WasmNostrSignaler: relay websocket is not open".to_string(),
            ));
        }
        STATS.add_send(frame.len() as u64);
        Ok(())
    }

    fn ensure_governor_worker(&self) {
        use std::sync::atomic::Ordering;
        if self.governor_worker.swap(true, Ordering::SeqCst) {
            return;
        }
        let signaler = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                gloo_timers::future::TimeoutFuture::new(25).await;
                let sockets = signaler.sockets.lock().unwrap().clone();
                if sockets.is_empty() && !signaler.governor.lock().unwrap().has_pending() {
                    signaler.governor_worker.store(false, Ordering::SeqCst);
                    return;
                }
                for ws in sockets {
                    let Ok(relay) = signaler.relay_key(&ws) else {
                        continue;
                    };
                    if ws.ready_state() != WebSocket::OPEN {
                        continue;
                    }
                    loop {
                        let frame = signaler
                            .governor
                            .lock()
                            .unwrap()
                            .poll(&relay, web_time::Instant::now());
                        let Some(frame) = frame else {
                            break;
                        };
                        if ws.send_with_str(&frame).is_err() {
                            break;
                        }
                        signaler.measurements.lock().unwrap().sent(
                            &frame,
                            &relay,
                            web_time::Instant::now(),
                        );
                    }
                }
            }
        });
    }

    fn publish_event(
        &self,
        event: &mistlib_core::signaling::nostr::NostrEvent,
    ) -> mistlib_core::error::Result<()> {
        self.publish_frame(event_frame_json(event)?)
    }

    fn publish_discovery(&self, room_id: &str) -> mistlib_core::error::Result<()> {
        self.publish_discovery_announcement(room_id, false)
    }

    fn publish_discovery_announcement(
        &self,
        room_id: &str,
        profile_reply: bool,
    ) -> mistlib_core::error::Result<()> {
        let identity = self.current_identity();
        let event = build_discovery_announcement(
            &self.codec_config,
            &self.crypto,
            &identity,
            room_id,
            self.local_joined_at(),
            &[],
            Some(&self.protocols.announcement(&[])),
            profile_reply,
        )?;
        self.measurements.lock().unwrap().register(
            &event,
            "discovery",
            "broadcast",
            web_time::Instant::now(),
        );
        tracing::debug!(
            "[NostrIdentity] node={} pubkey={} joined_at={}",
            self.local_node_id.0,
            identity.public_key,
            self.local_joined_at().unwrap_or(0)
        );
        self.publish_event(&event)
    }

    fn publish_message_to_pubkey(
        &self,
        receiver_pubkey: &str,
        data: &SignalingData,
    ) -> mistlib_core::error::Result<()> {
        self.publish_message_observed(receiver_pubkey, data, None)
    }

    fn publish_message_observed(
        &self,
        receiver_pubkey: &str,
        data: &SignalingData,
        priority: Option<DiscoveryPriority>,
    ) -> mistlib_core::error::Result<()> {
        // Locally-synthesized signals (currently only `Rejoin`) must never
        // reach a relay: they exist purely to notify our own transport layer
        // of a detected peer rebind. This is a defense-in-depth check —
        // `Signaler::send_signaling` already filters these out — kept here
        // too since this is the single choke point every publish path
        // (including the internal `Request` re-announce path) funnels
        // through.
        if data.signaling_type.is_local_only() {
            return Ok(());
        }
        if self
            .discovery_table
            .lock()
            .unwrap()
            .is_superseded(receiver_pubkey)
            || !self.protocols.allows_identity(receiver_pubkey)
        {
            if data.signaling_type == SignalingType::Request && priority.is_none() {
                tracing::info!(
                    "[PairBackoff] action=skip node={} reason=binding_retired",
                    data.receiver_id
                );
                return Err(mistlib_core::error::MistError::Signaling(
                    "request binding retired".into(),
                ));
            }
            tracing::debug!(
                "[DiscoveryRetired] action=drop reason=outbound pubkey={}",
                receiver_pubkey
            );
            return Ok(());
        }
        let sequence = self.next_outgoing_sequence(receiver_pubkey);
        let identity = self.current_identity();
        let event = build_message_event_with_protocol(
            &self.codec_config,
            &self.crypto,
            &identity,
            receiver_pubkey,
            data,
            sequence,
            self.local_joined_at(),
            Some((&self.protocols, &[])),
        )?;
        let label = match priority {
            Some(DiscoveryPriority::Reply) => "request_reply",
            Some(DiscoveryPriority::Probe) => "request_probe",
            Some(DiscoveryPriority::Ordinary) => "request_ordinary",
            None => signaling_label(&data.signaling_type),
        };
        self.measurements.lock().unwrap().register(
            &event,
            label,
            receiver_pubkey,
            web_time::Instant::now(),
        );
        {
            let mut governor = self.governor.lock().unwrap();
            governor.bind_peer(&data.receiver_id.0, receiver_pubkey);
            governor.register(
                &event.id,
                event_frame_json(&event)?,
                label,
                receiver_pubkey,
                web_time::Instant::now(),
            );
        }
        self.publish_event(&event)
    }

    fn next_outgoing_sequence(&self, receiver_pubkey: &str) -> u64 {
        let mut sequences = self
            .outgoing_sequences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        next_nostr_sequence(&mut sequences, receiver_pubkey)
    }

    fn send_request_to_pubkey(
        &self,
        receiver_pubkey: &str,
        room_id: &str,
    ) -> mistlib_core::error::Result<()> {
        if !self
            .exchanges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request(receiver_pubkey, web_time::Instant::now())
        {
            return Ok(());
        }
        self.queue_request(receiver_pubkey, room_id, DiscoveryPriority::Ordinary);
        Ok(())
    }

    fn publish_reserved_request(
        &self,
        receiver_pubkey: &str,
        room_id: &str,
        priority: DiscoveryPriority,
    ) -> mistlib_core::error::Result<()> {
        let request = SignalingData {
            sender_id: self.local_node_id.clone(),
            receiver_id: NodeId::broadcast(),
            room_id: room_id.to_string(),
            data: String::new(),
            signaling_type: SignalingType::Request,
        };
        self.publish_message_observed(receiver_pubkey, &request, Some(priority))
    }

    fn set_room_id(&self, room_id: &str) -> mistlib_core::error::Result<()> {
        if room_id.is_empty() {
            return Ok(());
        }
        let changed = {
            let mut room = self.room_id.lock().unwrap_or_else(|e| e.into_inner());
            if room.as_deref() == Some(room_id) {
                false
            } else {
                *room = Some(room_id.to_string());
                true
            }
        };
        if changed {
            *self.session_epoch.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            *self
                .connected_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = 0;
            *self.outbox.lock().unwrap_or_else(|e| e.into_inner()) = DiscoveryOutbox::default();
            tracing::info!("Nostr discovery retries stopped reason=session change");
            *self.exchanges.lock().unwrap_or_else(|e| e.into_inner()) =
                DiscoveryExchanges::default();
            *self.bootstrap.lock().unwrap_or_else(|e| e.into_inner()) =
                DiscoveryBootstrap::default();
            self.discovery_table
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.dedupe
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.message_dedupe
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.outgoing_sequences
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.incoming_sequences
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.requested_pubkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.peer_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.mark_local_joined();
            self.subscribe_room(room_id)?;
            self.spawn_discovery_refresh(room_id.to_string());
            self.spawn_relay_keepalive(room_id.to_string());
        }
        Ok(())
    }

    fn subscribe_room(&self, room_id: &str) -> mistlib_core::error::Result<()> {
        let sockets = self
            .sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for ws in sockets {
            if ws.ready_state() == WebSocket::OPEN {
                self.send_subscriptions(&ws, room_id)?;
            }
        }
        Ok(())
    }

    pub(super) fn next_reconnect_epoch(&self) -> u64 {
        let mut epoch = self
            .reconnect_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.saturating_add(1);
        let current = *epoch;
        self.reconnect_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset(current);
        self.reconnect_cancel.send_replace(current);
        current
    }

    pub(super) fn reconnect_epoch_matches(&self, expected_epoch: u64) -> bool {
        *self
            .reconnect_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == expected_epoch
    }

    pub(super) fn room_id(&self) -> Option<String> {
        self.room_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn remove_socket(&self, ws: &WebSocket) {
        self.sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|current| !js_sys::Object::is(current.as_ref(), ws.as_ref()));
        let handlers = {
            let mut handlers = self.socket_handlers.borrow_mut();
            handlers
                .iter()
                .position(|handlers| js_sys::Object::is(handlers.ws.as_ref(), ws.as_ref()))
                .map(|index| handlers.remove(index))
        };
        if let Some(handlers) = handlers {
            handlers.detach();
        }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Signaler for WasmNostrSignaler {
    fn protocols(&self) -> Option<&mistlib_core::protocol::PeerProtocols> {
        Some(&self.protocols)
    }

    /// Refreshes this peer's `DiscoveryTable` binding on live traffic from
    /// *any* transport. Without it, a pair that finished its handshake and
    /// moved to the overlay stops producing relay messages, the binding
    /// lapses after `ttl_seconds`, and the next relay fallback (ICE restart,
    /// reconnect after a blip) is rejected in one direction only. See
    /// `Signaler::note_peer_alive`.
    fn note_peer_connected(&self, _peer: &NodeId) {
        self.identity_recovery.lock().unwrap().connected();
    }

    fn end_connection_attempt(&self, peer: &NodeId) {
        self.governor.lock().unwrap().end_peer_attempt(&peer.0);
    }

    async fn note_peer_alive(&self, peer: &NodeId) {
        let pubkey = self
            .discovery_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pubkey_for_node(peer);
        if let Some(pubkey) = pubkey {
            self.exchanges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .progress(&pubkey, web_time::Instant::now());
        }
        self.discovery_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .touch_node(peer, self.codec_config.ttl_seconds);
    }

    async fn note_peer_disconnected(&self, peer: &NodeId) {
        self.discovery_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mark_node_departed(peer);
    }

    async fn peer_retry_token(&self, peer: &NodeId) -> Option<String> {
        self.discovery_table.lock().unwrap().retry_token(peer)
    }

    async fn peer_link_secret(&self, peer: &NodeId) -> Option<[u8; 32]> {
        if !self.peer_protocol(peer).can_connect() {
            return None;
        }
        let pubkey = self
            .discovery_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pubkey_for_node(peer)?;
        self.crypto
            .peer_link_secret(&self.current_identity(), &pubkey)
            .ok()
    }

    async fn resolve_peer_key(&self, _peer: &NodeId) {
        self.request_discovery_keys(&[]).await;
    }

    async fn request_discovery_keys(&self, preferred: &[u64]) {
        let Some(room_id) = self.room_id() else {
            return;
        };
        let unbound = self
            .discovery_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resolution_keys(preferred);
        // Shares the per-identity and per-session budgets of discovery.
        let reserved: Vec<_> = {
            let mut exchanges = self.exchanges.lock().unwrap_or_else(|e| e.into_inner());
            unbound
                .into_iter()
                .filter(|pubkey| exchanges.request(pubkey, web_time::Instant::now()))
                .take(KEY_RESOLVE_REQUESTS)
                .collect()
        };
        for pubkey in reserved {
            self.requested_pubkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pubkey.clone());
            self.queue_request(&pubkey, &room_id, DiscoveryPriority::Ordinary);
        }
    }

    async fn retry_peer(&self, peer: &NodeId) -> mistlib_core::error::Result<()> {
        if self.peer_retry_token(peer).await.is_none() {
            return Err(mistlib_core::error::MistError::Signaling(
                "binding expired".into(),
            ));
        }
        let room_id = self.room_id().unwrap_or_default();
        let tx = self.retry_incoming.lock().unwrap().clone().ok_or_else(|| {
            mistlib_core::error::MistError::Signaling("local dispatcher unavailable".into())
        })?;
        let message = MessageContent::Data(mistlib_core::signaling::SignalingData {
            sender_id: peer.clone(),
            receiver_id: self.local_node_id.clone(),
            room_id,
            data: String::new(),
            signaling_type: SignalingType::Request,
        });
        tx.send(message).map_err(|e| {
            mistlib_core::error::MistError::Signaling(format!("local retry enqueue: {e}"))
        })
    }

    async fn send_signaling(
        &self,
        to: &NodeId,
        msg: MessageContent,
    ) -> mistlib_core::error::Result<()> {
        let MessageContent::Data(data) = msg else {
            return Err(mistlib_core::error::MistError::Signaling(
                "WasmNostrSignaler: unsupported message type".to_string(),
            ));
        };

        // Locally-synthesized signals (e.g. `Rejoin`) are never published to
        // a relay; they only ever travel over the local `incoming_tx`
        // channel from `handler.rs`. This path should be unreachable today
        // (nothing constructs a `Rejoin` and hands it to `send_signaling`),
        // but guard it anyway so a future caller can't leak one onto the
        // wire.
        if data.signaling_type.is_local_only() {
            return Ok(());
        }

        self.set_room_id(&data.room_id)?;

        if to.is_server() || to.is_broadcast() {
            if !data.room_id.is_empty() {
                self.publish_discovery(&data.room_id)?;
            }
            return Ok(());
        }

        let pubkey = self
            .discovery_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pubkey_for_node(to)
            .ok_or_else(|| mistlib_core::error::MistError::RouteNotFound(to.clone()))?;

        self.publish_message_to_pubkey(&pubkey, &data)
    }

    async fn maintain_bootstrap(&self, connected_peers: usize) {
        self.measurements.lock().unwrap().report(
            &self.local_node_id.0,
            web_time::Instant::now(),
            false,
        );
        let previous_connected = {
            let mut count = self
                .connected_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *count, connected_peers)
        };
        if self
            .governor
            .lock()
            .unwrap()
            .suspended(web_time::Instant::now())
        {
            return;
        }
        let Some(room_id) = self.room_id() else {
            return;
        };
        let identity = self.current_identity();
        let rank = self
            .codec_config
            .topology_rank(&room_id, &identity.public_key);
        if connected_peers >= TARGET_PEERS {
            if previous_connected < TARGET_PEERS {
                tracing::info!("Nostr discovery retries stopped reason=target reached");
            }
            self.bootstrap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stop();
            let dropped = self
                .outbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stop_probes();
            for pubkey in dropped {
                self.exchanges
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .release(&pubkey);
            }
            return;
        }
        let retries = {
            let bootstrap = self.bootstrap.lock().unwrap_or_else(|e| e.into_inner());
            self.exchanges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .poll_with_evidence(web_time::Instant::now(), |key| bootstrap.evidence(key))
        };
        for pubkey in retries {
            self.queue_request(&pubkey, &room_id, DiscoveryPriority::Probe);
        }
        let candidates = {
            let mut table = self
                .discovery_table
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut requested = self
                .requested_pubkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut bootstrap = self.bootstrap.lock().unwrap_or_else(|e| e.into_inner());
            let candidates = bootstrap.poll(
                web_time::Instant::now(),
                &mut table,
                &identity.public_key,
                &rank,
                &requested,
                connected_peers,
            );
            requested.extend(candidates.iter().cloned());
            candidates
        };
        for pubkey in candidates {
            if self.room_id().as_deref() != Some(room_id.as_str()) {
                return;
            }
            if self.current_identity().public_key != identity.public_key {
                return;
            }
            if self
                .exchanges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .request(&pubkey, web_time::Instant::now())
            {
                self.queue_request(&pubkey, &room_id, DiscoveryPriority::Probe);
            }
        }
    }

    async fn reset_session(&self) -> mistlib_core::error::Result<()> {
        self.reset_session_with_reason("other").await
    }

    async fn reset_session_with_reason(&self, reason: &str) -> mistlib_core::error::Result<()> {
        let Some(room_id) = self
            .room_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return Ok(());
        };
        let had_connection = self.identity_recovery.lock().unwrap().take_rotation();
        let rotate = reason != "isolation_recovery" || had_connection;
        tracing::info!(
            "[IdentityRecovery] action={} reason={reason}",
            if rotate { "rotate" } else { "skip" }
        );
        if !rotate {
            return self.publish_discovery(&room_id);
        }
        let fresh = TemporarySignalingIdentity::generate()
            .vouched_by(self.node_identity.as_deref())
            .await?;
        if !self.room_is_current(&room_id) {
            // Left while the host was signing.
            return Ok(());
        }
        tracing::info!("[NostrReset] node={} reason={reason}", self.local_node_id.0);
        self.measurements.lock().unwrap().reset();
        self.cancel_discovery_refresh();
        *self
            .rotated_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(fresh);
        self.reset_session_state(true);
        self.mark_local_joined();
        // Replace the `#p`-filtered relay subscription immediately after
        // identity rotation so direct signaling to the new pubkey is visible.
        self.subscribe_room(&room_id)?;
        self.spawn_discovery_refresh(room_id.clone());
        self.publish_discovery(&room_id)?;
        let bindings = self.discovery_table.lock().unwrap().bindings();
        for (node, pubkey) in bindings {
            let request = mistlib_core::signaling::SignalingData {
                sender_id: self.local_node_id.clone(),
                receiver_id: node.clone(),
                room_id: room_id.clone(),
                data: String::new(),
                signaling_type: SignalingType::Request,
            };
            if let Err(err) = self.publish_message_to_pubkey(&pubkey, &request) {
                tracing::info!("[PairBackoff] action=send_failed node={node} reason=rotation_request error={err}");
            }
        }
        Ok(())
    }

    async fn close(&self) -> mistlib_core::error::Result<()> {
        self.retry_incoming.lock().unwrap().take();
        self.measurements.lock().unwrap().report(
            &self.local_node_id.0,
            web_time::Instant::now(),
            true,
        );
        self.cancel_discovery_refresh();
        self.cancel_relay_keepalive();
        self.next_reconnect_epoch();
        self.close_sockets();
        self.room_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.clear_session_state();
        self.local_joined_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.rotated_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ok(())
    }
}

fn current_unix_millis() -> u64 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
