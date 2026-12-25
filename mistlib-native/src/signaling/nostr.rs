use async_trait::async_trait;
use mistlib_core::config::NostrSignalingConfig;
use mistlib_core::node_identity::NodeIdentity;
use mistlib_core::signaling::nostr::measurement::{signaling_label, NostrMeasurements};
use mistlib_core::signaling::nostr::{
    random_subscription_id, DedupeCache, DiscoveryTable, InvitePskCrypto, NostrCodecConfig,
    TemporarySignalingIdentity,
};
use mistlib_core::signaling::nostr::{
    DiscoveryBootstrap, DiscoveryExchanges, DiscoveryOutbox, DiscoveryPriority,
    DEFAULT_MAX_DISCOVERY_RESPONDERS_PER_PEER, KEY_RESOLVE_REQUESTS, TARGET_PEERS,
};
use mistlib_core::signaling::{MessageContent, Signaler, SignalingType};
use mistlib_core::types::NodeId;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use web_time::{Duration, SystemTime, UNIX_EPOCH};

mod connection;
mod pacing;
mod processing;
mod publish;
mod refresh;
mod relay_source;
mod resubscribe;

#[cfg(test)]
mod tests;

/// Subscription ids for a room's active discovery/message REQ filters.
///
/// These are generated once per room join and reused across relay
/// (re)connects and periodic filter refreshes so that re-issuing a REQ with
/// the same subscription id replaces the relay-side filter (NIP-01) instead
/// of opening an ever-growing set of parallel subscriptions.
#[derive(Clone)]
struct RoomSubscriptionIds {
    discovery: String,
    message: String,
}

impl RoomSubscriptionIds {
    fn generate() -> Self {
        Self {
            discovery: random_subscription_id(),
            message: random_subscription_id(),
        }
    }
}

#[derive(Clone)]
pub struct NostrSignaler {
    governor: Arc<std::sync::Mutex<mistlib_core::signaling::nostr::governor::PublishGovernor>>,
    identity_recovery: Arc<std::sync::Mutex<mistlib_core::signaling::courtesy::IdentityRecovery>>,
    measurements: Arc<std::sync::Mutex<NostrMeasurements>>,
    relays: Vec<String>,
    prefer_local_relays: bool,
    max_responders: usize,
    relay_list_url: Option<String>,
    /// Set for the public placeholder invite: never use a shared relay.
    local_relays_only: bool,
    retry_incoming: Arc<Mutex<Option<mpsc::Sender<MessageContent>>>>,
    local_node_id: NodeId,
    identity: TemporarySignalingIdentity,
    rotated_identity: Arc<Mutex<Option<TemporarySignalingIdentity>>>,
    session_epoch: Arc<AtomicU64>,
    connected_peers: Arc<AtomicUsize>,
    codec_config: NostrCodecConfig,
    crypto: InvitePskCrypto,
    /// Serializes targeted (per-receiver) publishes end-to-end: held from
    /// sequence assignment through the `senders` mpsc enqueue in
    /// `publish_message_to_pubkey`. Without this, two concurrent targeted
    /// publishes to the same receiver can assign sequences in one order
    /// (T0: assign 5, T1: assign 6) but enqueue onto the relay channel in the
    /// other order (T1 enqueues 6, then T0 enqueues 5) because the
    /// CPU-bound crypto (ECDH + HKDF + AES-GCM + schnorr sign) between
    /// assignment and enqueue has no ordering guarantee across tasks. The
    /// receiver's monotonic sequence gate would then see 6 before 5 and
    /// silently discard 5 forever (no retransmit). Holding this mutex across
    /// both steps makes sequence-assignment order and wire-enqueue order the
    /// same order, at the cost of serializing outbound targeted publishes
    /// per node (acceptable: tens of messages/sec, ~100us of crypto each).
    /// Discovery (broadcast) publishes carry no sequence and do not take it.
    send_order: Arc<Mutex<()>>,
    governor_notify: Arc<tokio::sync::Notify>,
    senders: Arc<Mutex<Vec<mpsc::Sender<String>>>>,
    room_id: Arc<Mutex<Option<String>>>,
    /// The node key that vouches for `identity`, when the host set one.
    node_identity: Option<Arc<NodeIdentity>>,
    protocols: Arc<mistlib_core::protocol::PeerProtocols>,
    discovery_table: Arc<Mutex<DiscoveryTable>>,
    bootstrap: Arc<Mutex<DiscoveryBootstrap>>,
    exchanges: Arc<Mutex<DiscoveryExchanges>>,
    outbox: Arc<Mutex<DiscoveryOutbox>>,
    pacing_cancel: Arc<Mutex<CancellationToken>>,
    #[cfg(test)]
    request_jitter: Duration,
    dedupe: Arc<Mutex<DedupeCache>>,
    message_dedupe: Arc<Mutex<DedupeCache>>,
    outgoing_sequences: Arc<Mutex<HashMap<String, u64>>>,
    incoming_sequences: Arc<Mutex<HashMap<String, u64>>>,
    local_joined_at: Arc<Mutex<Option<u64>>>,
    requested_pubkeys: Arc<Mutex<HashSet<String>>>,
    peer_sessions: Arc<Mutex<HashMap<String, u64>>>,
    refresh_epoch: Arc<AtomicU64>,
    resubscribe_epoch: Arc<AtomicU64>,
    subscription_ids: Arc<Mutex<Option<RoomSubscriptionIds>>>,
    reconnect_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

impl NostrSignaler {
    pub fn new(local_node_id: NodeId, config: NostrSignalingConfig) -> Self {
        let discovery_table = DiscoveryTable::default();
        let codec_config = NostrCodecConfig::from_config(&config);
        let crypto = InvitePskCrypto::new(&config.invite_salt, &config.invite_code);
        let dedupe_ttl = Duration::from_secs(config.ttl_seconds.saturating_mul(2).max(1));
        let relay_list_url = config.effective_relay_list_url().map(str::to_owned);
        let local_relays_only = config.uses_default_invite();
        Self {
            governor: Default::default(),
            identity_recovery: Default::default(),
            measurements: Default::default(),
            relays: config.relays,
            prefer_local_relays: false,
            max_responders: DEFAULT_MAX_DISCOVERY_RESPONDERS_PER_PEER,
            relay_list_url,
            local_relays_only,
            retry_incoming: Default::default(),
            local_node_id,
            identity: TemporarySignalingIdentity::generate(),
            rotated_identity: Arc::new(Mutex::new(None)),
            session_epoch: Arc::new(AtomicU64::new(0)),
            connected_peers: Arc::new(AtomicUsize::new(0)),
            codec_config,
            crypto,
            send_order: Arc::new(Mutex::new(())),
            governor_notify: Default::default(),
            senders: Arc::new(Mutex::new(Vec::new())),
            room_id: Arc::new(Mutex::new(None)),
            node_identity: None,
            protocols: discovery_table.protocols(),
            discovery_table: Arc::new(Mutex::new(discovery_table)),
            bootstrap: Arc::new(Mutex::new(DiscoveryBootstrap::default())),
            exchanges: Arc::new(Mutex::new(DiscoveryExchanges::default())),
            outbox: Arc::new(Mutex::new(DiscoveryOutbox::default())),
            pacing_cancel: Arc::new(Mutex::new(CancellationToken::new())),
            #[cfg(test)]
            request_jitter: Duration::ZERO,
            dedupe: Arc::new(Mutex::new(DedupeCache::new(dedupe_ttl))),
            message_dedupe: Arc::new(Mutex::new(DedupeCache::new(dedupe_ttl))),
            outgoing_sequences: Arc::new(Mutex::new(HashMap::new())),
            incoming_sequences: Arc::new(Mutex::new(HashMap::new())),
            local_joined_at: Arc::new(Mutex::new(None)),
            requested_pubkeys: Arc::new(Mutex::new(HashSet::new())),
            peer_sessions: Arc::new(Mutex::new(HashMap::new())),
            refresh_epoch: Arc::new(AtomicU64::new(0)),
            resubscribe_epoch: Arc::new(AtomicU64::new(0)),
            subscription_ids: Arc::new(Mutex::new(None)),
            reconnect_cancel: Arc::new(Mutex::new(None)),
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

    /// Peer relays (SPEC-26) must be reachable by every member, so they answer
    /// every discovery instead of leaving it to the two ranked responders.
    pub fn with_respond_to_all(mut self, respond_to_all: bool) -> Self {
        if respond_to_all {
            self.max_responders = usize::MAX;
        }
        self
    }

    /// Returns the current room's discovery/message subscription ids,
    /// generating and persisting them on first use so that all relay
    /// connections and later filter refreshes reuse the same ids.
    async fn current_subscription_ids(&self) -> RoomSubscriptionIds {
        let mut lock = self.subscription_ids.lock().await;
        if let Some(ids) = lock.as_ref() {
            return ids.clone();
        }
        let ids = RoomSubscriptionIds::generate();
        *lock = Some(ids.clone());
        ids
    }

    async fn set_room_id(&self, room_id: &str) -> mistlib_core::error::Result<()> {
        if room_id.is_empty() {
            return Ok(());
        }
        let changed = {
            let mut lock = self.room_id.lock().await;
            if lock.as_deref() == Some(room_id) {
                false
            } else {
                *lock = Some(room_id.to_string());
                true
            }
        };
        if changed {
            tracing::info!("Nostr discovery retries stopped reason=session change");
            self.session_epoch.fetch_add(1, Ordering::SeqCst);
            self.connected_peers.store(0, Ordering::SeqCst);
            {
                let mut cancel = self.pacing_cancel.lock().await;
                cancel.cancel();
                *cancel = CancellationToken::new();
            }
            *self.outbox.lock().await = DiscoveryOutbox::default();
            *self.exchanges.lock().await = DiscoveryExchanges::default();
            self.discovery_table.lock().await.clear();
            *self.bootstrap.lock().await = DiscoveryBootstrap::default();
            self.dedupe.lock().await.clear();
            self.message_dedupe.lock().await.clear();
            self.outgoing_sequences.lock().await.clear();
            self.incoming_sequences.lock().await.clear();
            self.requested_pubkeys.lock().await.clear();
            self.peer_sessions.lock().await.clear();
            self.subscription_ids.lock().await.take();
            *self.local_joined_at.lock().await = Some(current_unix_millis());
            self.subscribe_room(room_id).await?;
            self.spawn_discovery_refresh(room_id.to_string());
            self.spawn_room_resubscribe(room_id.to_string());
        }
        Ok(())
    }

    async fn subscribe_room(&self, room_id: &str) -> mistlib_core::error::Result<()> {
        let mut senders = self.senders.lock().await;
        if senders.is_empty() {
            return Ok(());
        }

        let mut subscribed = 0_usize;
        let mut alive = Vec::with_capacity(senders.len());
        for tx in senders.drain(..) {
            if tx.is_closed() {
                tracing::warn!("NostrSignaler: dropping closed relay sender while subscribing");
                continue;
            }
            match self.subscribe(&tx, room_id).await {
                Ok(()) => {
                    subscribed += 1;
                    alive.push(tx);
                }
                Err(err) => {
                    tracing::warn!(
                        "NostrSignaler: dropping dead relay sender while subscribing: {:?}",
                        err
                    );
                }
            }
        }
        *senders = alive;

        if subscribed == 0 {
            return Err(mistlib_core::error::MistError::Signaling(
                "NostrSignaler: no relay connection is open".to_string(),
            ));
        }
        Ok(())
    }

    async fn current_room_id(&self) -> Option<String> {
        self.room_id.lock().await.clone()
    }

    async fn current_identity(&self) -> TemporarySignalingIdentity {
        self.rotated_identity
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| self.identity.clone())
    }

    /// Has the node key vouch for the signaling key before anything is sent.
    /// Peers drop messages in a key-bound name without this.
    async fn vouch_for_identity(&self) -> mistlib_core::error::Result<()> {
        let mut rotated = self.rotated_identity.lock().await;
        let identity = rotated.as_ref().unwrap_or(&self.identity);
        if self.node_identity.is_some() && identity.node_proof().is_none() {
            let vouched = identity.clone().vouched_by(self.node_identity.as_deref());
            *rotated = Some(vouched.await?);
        }
        Ok(())
    }

    fn session_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::SeqCst)
    }

    fn session_is_current(&self, expected_epoch: u64) -> bool {
        self.session_epoch() == expected_epoch
    }

    async fn clear_session_state(&self) {
        self.reset_session_state(false).await;
    }

    async fn reset_session_state(&self, preserve_bindings: bool) {
        self.governor.lock().unwrap().reset_session();
        tracing::info!("Nostr discovery retries stopped reason=session change");
        self.connected_peers.store(0, Ordering::SeqCst);
        {
            let mut cancel = self.pacing_cancel.lock().await;
            cancel.cancel();
            *cancel = CancellationToken::new();
        }
        *self.outbox.lock().await = DiscoveryOutbox::default();
        if preserve_bindings {
            self.exchanges.lock().await.cancel_queued();
        } else {
            *self.exchanges.lock().await = DiscoveryExchanges::default();
            self.discovery_table.lock().await.clear();
        }
        *self.bootstrap.lock().await = DiscoveryBootstrap::default();
        self.dedupe.lock().await.clear();
        self.message_dedupe.lock().await.clear();
        self.outgoing_sequences.lock().await.clear();
        self.incoming_sequences.lock().await.clear();
        self.requested_pubkeys.lock().await.clear();
        self.peer_sessions.lock().await.clear();
    }
}

#[async_trait]
impl Signaler for NostrSignaler {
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
        let pubkey = self.discovery_table.lock().await.pubkey_for_node(peer);
        if let Some(pubkey) = pubkey {
            self.exchanges
                .lock()
                .await
                .progress(&pubkey, web_time::Instant::now());
        }
        self.discovery_table
            .lock()
            .await
            .touch_node(peer, self.codec_config.ttl_seconds);
    }

    async fn note_peer_disconnected(&self, peer: &NodeId) {
        self.discovery_table.lock().await.mark_node_departed(peer);
    }

    async fn peer_retry_token(&self, peer: &NodeId) -> Option<String> {
        self.discovery_table.lock().await.retry_token(peer)
    }

    async fn peer_link_secret(&self, peer: &NodeId) -> Option<[u8; 32]> {
        if !self.peer_protocol(peer).can_connect() {
            return None;
        }
        let pubkey = self.discovery_table.lock().await.pubkey_for_node(peer)?;
        let identity = self.current_identity().await;
        self.crypto.peer_link_secret(&identity, &pubkey).ok()
    }

    async fn resolve_peer_key(&self, _peer: &NodeId) {
        self.request_discovery_keys(&[]).await;
    }

    async fn request_discovery_keys(&self, preferred: &[u64]) {
        let Some(room_id) = self.current_room_id().await else {
            return;
        };
        let epoch = self.session_epoch();
        let unbound = self.discovery_table.lock().await.resolution_keys(preferred);
        let mut sent = 0;
        for pubkey in unbound {
            if sent == KEY_RESOLVE_REQUESTS {
                return;
            }
            // Shares the per-identity and per-session budgets of discovery.
            let reserved = self
                .exchanges
                .lock()
                .await
                .request(&pubkey, web_time::Instant::now());
            if !reserved {
                continue;
            }
            sent += 1;
            self.requested_pubkeys.lock().await.insert(pubkey.clone());
            self.queue_request(
                &pubkey,
                &room_id,
                epoch,
                DiscoveryPriority::Ordinary,
                Duration::ZERO,
            )
            .await;
        }
    }

    async fn retry_peer(&self, peer: &NodeId) -> mistlib_core::error::Result<()> {
        if self.peer_retry_token(peer).await.is_none() {
            return Err(mistlib_core::error::MistError::Signaling(
                "binding expired".into(),
            ));
        }
        let room_id = self.current_room_id().await.unwrap_or_default();
        let tx = self.retry_incoming.lock().await.clone().ok_or_else(|| {
            mistlib_core::error::MistError::Signaling("local dispatcher unavailable".into())
        })?;
        let message = MessageContent::Data(mistlib_core::signaling::SignalingData {
            sender_id: peer.clone(),
            receiver_id: self.local_node_id.clone(),
            room_id,
            data: String::new(),
            signaling_type: SignalingType::Request,
        });
        tx.try_send(message).map_err(|e| {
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
                "NostrSignaler: unsupported message type".to_string(),
            ));
        };

        // `Rejoin` is synthesized locally by this signaler purely to notify
        // its own transport (see `SignalingType::Rejoin`'s doc comment) and
        // must never be published to a relay. No caller is expected to reach
        // this with one -- the transport reacts to it without ever routing
        // it back through `Signaler::send_signaling` -- but guard here too
        // rather than rely on that.
        if data.signaling_type.is_local_only() {
            return Ok(());
        }

        self.set_room_id(&data.room_id).await?;

        if to.is_server() || to.is_broadcast() {
            if !data.room_id.is_empty() {
                self.publish_discovery(&data.room_id).await?;
            }
            return Ok(());
        }

        let pubkey = {
            let mut table = self.discovery_table.lock().await;
            table.pubkey_for_node(to)
        }
        .ok_or_else(|| mistlib_core::error::MistError::RouteNotFound(to.clone()))?;

        self.publish_message_to_pubkey(&pubkey, &data).await
    }

    async fn maintain_bootstrap(&self, connected_peers: usize) {
        self.measurements.lock().unwrap().report(
            &self.local_node_id.0,
            web_time::Instant::now(),
            false,
        );
        let previous_connected = self.connected_peers.swap(connected_peers, Ordering::SeqCst);
        if self
            .governor
            .lock()
            .unwrap()
            .suspended(web_time::Instant::now())
        {
            return;
        }
        let Some(room_id) = self.current_room_id().await else {
            return;
        };
        let identity = self.current_identity().await;
        let rank = self
            .codec_config
            .topology_rank(&room_id, &identity.public_key);
        let session_epoch = self.session_epoch();
        if connected_peers >= TARGET_PEERS {
            if previous_connected < TARGET_PEERS {
                tracing::info!("Nostr discovery retries stopped reason=target reached");
            }
            self.bootstrap.lock().await.stop();
            let dropped = self.outbox.lock().await.stop_probes();
            for pubkey in dropped {
                self.exchanges.lock().await.release(&pubkey);
            }
            return;
        }
        let retries = {
            let bootstrap = self.bootstrap.lock().await;
            self.exchanges
                .lock()
                .await
                .poll_with_evidence(web_time::Instant::now(), |key| bootstrap.evidence(key))
        };
        for pubkey in retries {
            if !self.session_is_current(session_epoch)
                || self.current_room_id().await.as_deref() != Some(room_id.as_str())
            {
                return;
            }
            self.queue_request(
                &pubkey,
                &room_id,
                session_epoch,
                DiscoveryPriority::Probe,
                Duration::ZERO,
            )
            .await;
        }
        let candidates = {
            let mut table = self.discovery_table.lock().await;
            let mut requested = self.requested_pubkeys.lock().await;
            let mut bootstrap = self.bootstrap.lock().await;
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
            if !self.session_is_current(session_epoch)
                || self.current_room_id().await.as_deref() != Some(room_id.as_str())
            {
                return;
            }
            if self.current_identity().await.public_key != identity.public_key {
                return;
            }
            if self
                .exchanges
                .lock()
                .await
                .request(&pubkey, web_time::Instant::now())
            {
                self.queue_request(
                    &pubkey,
                    &room_id,
                    session_epoch,
                    DiscoveryPriority::Probe,
                    Duration::ZERO,
                )
                .await;
            }
        }
    }

    async fn reset_session(&self) -> mistlib_core::error::Result<()> {
        self.reset_session_with_reason("other").await
    }

    async fn reset_session_with_reason(&self, reason: &str) -> mistlib_core::error::Result<()> {
        let Some(room_id) = self.current_room_id().await else {
            return Ok(());
        };
        let had_connection = self.identity_recovery.lock().unwrap().take_rotation();
        let rotate = reason != "isolation_recovery" || had_connection;
        tracing::info!(
            "[IdentityRecovery] action={} reason={reason}",
            if rotate { "rotate" } else { "skip" }
        );
        if !rotate {
            return self.publish_discovery(&room_id).await;
        }
        let fresh = TemporarySignalingIdentity::generate()
            .vouched_by(self.node_identity.as_deref())
            .await?;
        tracing::info!("[NostrReset] node={} reason={reason}", self.local_node_id.0);
        self.measurements.lock().unwrap().reset();
        self.cancel_discovery_refresh();
        self.session_epoch.fetch_add(1, Ordering::SeqCst);
        *self.rotated_identity.lock().await = Some(fresh);
        self.reset_session_state(true).await;
        {
            let mut joined = self.local_joined_at.lock().await;
            *joined = Some(current_unix_millis().max(joined.unwrap_or(0).saturating_add(1)));
        }
        // `message_filter` contains the current identity pubkey in `#p`.
        // Replace the relay-side REQ immediately after rotation; otherwise
        // broadcast Requests still arrive while direct Answers/Candidates
        // sent to the new identity are filtered out. Existing subscription
        // ids are reused, so NIP-01 replaces the filters in place.
        self.subscribe_room(&room_id).await?;
        self.spawn_discovery_refresh(room_id.clone());
        self.publish_discovery(&room_id).await?;
        let bindings = self.discovery_table.lock().await.bindings();
        for (node, pubkey) in bindings {
            let request = mistlib_core::signaling::SignalingData {
                sender_id: self.local_node_id.clone(),
                receiver_id: node.clone(),
                room_id: room_id.clone(),
                data: crate::transports::selector::connect_request_data(),
                signaling_type: SignalingType::Request,
            };
            if let Err(err) = self.publish_message_to_pubkey(&pubkey, &request).await {
                tracing::info!("[PairBackoff] action=send_failed node={node} reason=rotation_request error={err}");
            }
        }
        Ok(())
    }

    async fn close(&self) -> mistlib_core::error::Result<()> {
        self.retry_incoming.lock().await.take();
        self.measurements.lock().unwrap().report(
            &self.local_node_id.0,
            web_time::Instant::now(),
            true,
        );
        self.cancel_discovery_refresh();
        self.cancel_room_resubscribe();
        self.session_epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(cancel) = self.reconnect_cancel.lock().await.take() {
            cancel.cancel();
        }
        // A paced send can hold senders while waiting for relay queue space.
        // Cancel it before acquiring that lock.
        self.pacing_cancel.lock().await.cancel();
        self.senders.lock().await.clear();
        self.room_id.lock().await.take();
        self.clear_session_state().await;
        self.local_joined_at.lock().await.take();
        self.rotated_identity.lock().await.take();
        self.subscription_ids.lock().await.take();
        Ok(())
    }
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
