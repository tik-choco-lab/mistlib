//! Per-room ICE+QUIC peer management for the selection layer (SPEC-25 O2.2).
//!
//! [`IceQuicPeers`] owns every ICE+QUIC link of one room: setup (the lower
//! node ID offers, as for WebRTC), the per-peer send queue and writer task,
//! delivery of inbound messages to the room's [`NetworkEventHandler`],
//! connection events, and the fallback to WebRTC.
//!
//! Rules:
//! - Only a peer whose link is `Connected` is carried by ICE+QUIC; while an
//!   attempt is still connecting, sends keep going to WebRTC (which then has
//!   no session either, exactly as during a WebRTC attempt).
//! - Any setup failure (gathering, missing answer, ICE, TLS pin, timeout)
//!   pins the pair to WebRTC for [`FALLBACK_PIN`] and immediately starts a
//!   WebRTC connection to it. An established link that later fails is torn
//!   down normally; the next connect chooses again.
//! - With `webrtc.qmux`, a setup attempt also tries QMux over TCP/TLS and
//!   yields one link, over either (SPEC-28). Only when both fail is the pair
//!   pinned to WebRTC, and then for [`FALLBACK_PIN_WITH_QMUX`].
//! - The room-wide connection limit counts ICE+QUIC peers together with
//!   WebRTC peers: WebRTC adds [`IceQuicPeers::active_counter`] to its own
//!   count, and ICE+QUIC checks the WebRTC count before starting.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use mistlib_core::error::{MistError, Result};
use mistlib_core::signaling::{MessageContent, Signaler, SignalingData, SignalingType};
use mistlib_core::transport::send::closed_send;
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use tokio::sync::{mpsc, oneshot};

use super::media::MediaTracks;
use super::{
    IceQuicAnswer, IceQuicAnswerer, IceQuicConfig, IceQuicError, IceQuicLink, IceQuicOffer,
    IceQuicOfferer, IceQuicState,
};
use crate::transports::media_packet::TrackDescriptor;
use crate::transports::send_queue::{Queued, RetainedTails, SendQueue, SEND_QUEUE};
use crate::transports::webrtc::WebRtcTransport;

/// How long a pair whose ICE+QUIC setup failed stays on WebRTC.
pub(crate) const FALLBACK_PIN: Duration = Duration::from_secs(600);
/// Shorter, because WebRTC needs UDP too: a pair that only TCP can connect
/// must not wait long for its next chance.
const FALLBACK_PIN_WITH_QMUX: Duration = Duration::from_secs(60);
/// How long a peer last reached over QMux is expected to need it again.
const QMUX_MEMORY: Duration = Duration::from_secs(600);
/// How long the offerer waits for the iq1 answer before falling back.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(8);
/// Messages each lane of [`write_in_lanes`] holds beside [`SEND_QUEUE`].
const LANE_QUEUE: usize = 256;
/// When the offerer resends an unanswered offer (same payload), as WebRTC
/// resends its Offer: a lost offer costs ~1.5 s instead of a fallback.
const OFFER_RESEND_AFTER: [Duration; 2] =
    [Duration::from_millis(1500), Duration::from_millis(3000)];
struct Peer {
    attempt: u64,
    state: ConnectionState,
    tx: Option<mpsc::Sender<Queued>>,
    link: Option<Arc<IceQuicLink>>,
    media: Mutex<MediaTracks>,
    /// Answerer side: the ICE ufrag of the offer this attempt answers, and
    /// the answer sent for it, so a resent offer gets the same answer.
    offer_ufrag: Option<String>,
    answer: Option<String>,
}

pub(crate) struct IceQuicPeers {
    local: NodeId,
    pub(crate) room_id: String,
    signaler: Arc<dyn Signaler>,
    config: IceQuicConfig,
    webrtc: Weak<WebRtcTransport>,
    max_connections: Arc<dyn Fn() -> usize + Send + Sync>,
    handler: Mutex<Option<Arc<dyn NetworkEventHandler>>>,
    peers: RwLock<HashMap<NodeId, Peer>>,
    answers: Mutex<HashMap<NodeId, (u64, oneshot::Sender<IceQuicAnswer>)>>,
    pinned: Mutex<HashMap<NodeId, Instant>>,
    /// When each peer was last reached over QMux.
    used_qmux: Mutex<HashMap<NodeId, Instant>>,
    retained_tails: RetainedTails,
    active: Arc<AtomicUsize>,
    next_attempt: AtomicU64,
}

pub(super) fn link_error(error: IceQuicError) -> MistError {
    match error {
        IceQuicError::TooLarge { size, limit, .. } => MistError::MessageTooLarge {
            size,
            limit: u32::try_from(limit).unwrap_or(u32::MAX),
        },
        other => MistError::Network(format!("ice-quic: {other}")),
    }
}

impl IceQuicPeers {
    pub(crate) fn new(
        local: NodeId,
        room_id: String,
        signaler: Arc<dyn Signaler>,
        config: IceQuicConfig,
        webrtc: &Arc<WebRtcTransport>,
    ) -> Arc<Self> {
        let max_webrtc = Arc::downgrade(webrtc);
        Arc::new(Self {
            local,
            room_id,
            signaler,
            config,
            webrtc: Arc::downgrade(webrtc),
            max_connections: Arc::new(move || {
                max_webrtc
                    .upgrade()
                    .map(|wt| wt.max_connections.load(Ordering::Relaxed) as usize)
                    .unwrap_or(0)
            }),
            handler: Mutex::new(None),
            peers: RwLock::new(HashMap::new()),
            answers: Mutex::new(HashMap::new()),
            pinned: Mutex::new(HashMap::new()),
            used_qmux: Mutex::new(HashMap::new()),
            retained_tails: Mutex::new(HashMap::new()),
            active: Arc::new(AtomicUsize::new(0)),
            next_attempt: AtomicU64::new(1),
        })
    }

    /// Number of ICE+QUIC peers that are connecting or connected; WebRTC
    /// adds it to its own count when enforcing the connection limit.
    pub(crate) fn active_counter(&self) -> Arc<AtomicUsize> {
        self.active.clone()
    }

    pub(crate) fn set_handler(&self, handler: Arc<dyn NetworkEventHandler>) {
        *self.handler.lock().unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    // ---- state ----

    pub(crate) fn pinned_to_webrtc(&self, node: &NodeId) -> bool {
        let mut pinned = self.pinned.lock().unwrap_or_else(|e| e.into_inner());
        match pinned.get(node) {
            Some(until) if Instant::now() < *until => true,
            Some(_) => {
                pinned.remove(node);
                false
            }
            None => false,
        }
    }

    fn pin(&self, node: &NodeId) {
        let period = if self.config.has_qmux() {
            FALLBACK_PIN_WITH_QMUX
        } else {
            FALLBACK_PIN
        };
        self.pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node.clone(), Instant::now() + period);
    }

    /// The configuration for an attempt with `node`.
    fn config_for(&self, node: &NodeId) -> IceQuicConfig {
        let used = self.used_qmux.lock().unwrap_or_else(|e| e.into_inner());
        match used.get(node) {
            Some(at) if at.elapsed() < QMUX_MEMORY => self.config.clone().expecting_qmux(),
            _ => self.config.clone(),
        }
    }

    fn remember(&self, node: &NodeId, qmux: bool) {
        let mut used = self.used_qmux.lock().unwrap_or_else(|e| e.into_inner());
        used.retain(|_, at| at.elapsed() < QMUX_MEMORY);
        if qmux {
            used.insert(node.clone(), Instant::now());
        } else {
            used.remove(node);
        }
    }

    /// Whether `node`'s link runs over QMux.
    pub(crate) fn uses_qmux(&self, node: &NodeId) -> bool {
        let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
        let link = peers.get(node).and_then(|peer| peer.link.as_ref());
        link.is_some_and(|link| link.is_qmux())
    }

    /// The state of `node`'s ICE+QUIC attempt or link, if there is one.
    pub(crate) fn state(&self, node: &NodeId) -> Option<ConnectionState> {
        self.peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(node)
            .map(|peer| peer.state)
    }

    /// Whether `node` is carried by an established ICE+QUIC link.
    pub(crate) fn carries(&self, node: &NodeId) -> bool {
        self.state(node) == Some(ConnectionState::Connected)
    }

    pub(crate) fn active_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(node, peer)| (node.clone(), peer.state))
            .collect()
    }

    pub(crate) fn connected_nodes(&self) -> Vec<NodeId> {
        self.peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, peer)| peer.state == ConnectionState::Connected)
            .map(|(node, _)| node.clone())
            .collect()
    }

    pub(crate) fn message_size_limit(&self, node: &NodeId) -> Option<u32> {
        let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
        let link = peers.get(node)?.link.as_ref()?;
        link.message_size_limit(DeliveryMethod::ReliableOrdered)
            .map(|limit| u32::try_from(limit).unwrap_or(u32::MAX))
    }

    // ---- setup ----

    /// Reserve a slot for a new attempt, enforcing the shared connection
    /// limit. `None` when `node` already has an attempt/link or the room is
    /// at its limit.
    fn begin(&self, node: &NodeId, replace: bool) -> Option<u64> {
        let webrtc_active = self
            .webrtc
            .upgrade()
            .map(|wt| wt.get_active_connection_states().len())
            .unwrap_or(0);
        let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = peers.get(node) {
            if !replace {
                return None;
            }
            if let Some(link) = existing.link.clone() {
                tokio::spawn(async move { link.close().await });
            }
            existing.media.lock().unwrap().close(&self.room_id, node);
            let was_connected = existing.state == ConnectionState::Connected;
            peers.remove(node);
            self.active.fetch_sub(1, Ordering::Relaxed);
            if was_connected {
                crate::events::on_disconnected_internal(self.room_id.clone(), node.clone());
            }
        }
        if webrtc_active + peers.len() >= (self.max_connections)() {
            return None;
        }
        let attempt = self.next_attempt.fetch_add(1, Ordering::Relaxed);
        peers.insert(
            node.clone(),
            Peer {
                attempt,
                state: ConnectionState::Connecting,
                tx: None,
                link: None,
                media: Mutex::default(),
                offer_ufrag: None,
                answer: None,
            },
        );
        self.active.fetch_add(1, Ordering::Relaxed);
        Some(attempt)
    }

    async fn send_signal(&self, node: &NodeId, kind: SignalingType, data: String) -> Result<()> {
        self.signaler
            .send_signaling(
                node,
                MessageContent::Data(SignalingData {
                    sender_id: self.local.clone(),
                    receiver_id: node.clone(),
                    room_id: self.room_id.clone(),
                    data,
                    signaling_type: kind,
                }),
            )
            .await
    }

    /// Start (or nudge) an ICE+QUIC connection to `node`. As for WebRTC, the
    /// lower node ID offers; the higher one sends a CONNECT `Request`
    /// (carrying its capabilities) so the lower one offers.
    pub(crate) async fn connect(self: &Arc<Self>, node: &NodeId) -> Result<()> {
        if self.local.0 < node.0 {
            if let Some(attempt) = self.begin(node, false) {
                let this = self.clone();
                let node = node.clone();
                tokio::spawn(async move { this.run_offer(node, attempt).await });
            }
            Ok(())
        } else {
            self.send_signal(
                node,
                SignalingType::Request,
                crate::transports::selector::connect_request_data(),
            )
            .await
        }
    }

    async fn run_offer(self: Arc<Self>, node: NodeId, attempt: u64) {
        match self.offer(&node, attempt).await {
            Ok(link) => self.install(&node, attempt, link),
            Err(error) => self.fail(&node, attempt, &error.to_string()),
        }
    }

    /// Signal an offer to `node` and connect with its answer.
    async fn offer(
        &self,
        node: &NodeId,
        attempt: u64,
    ) -> std::result::Result<IceQuicLink, IceQuicError> {
        let result = async {
            let offerer = IceQuicOfferer::gather(self.config_for(node)).await?;
            let payload = serde_json::to_string(&offerer.offer())
                .map_err(|e| IceQuicError::Signal(e.to_string()))?;
            let (tx, rx) = oneshot::channel();
            self.answers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(node.clone(), (attempt, tx));
            self.send_signal(node, SignalingType::IceQuicOffer, payload.clone())
                .await
                .map_err(|e| IceQuicError::Signal(e.to_string()))?;
            let sent_at = tokio::time::Instant::now();
            let deadline = sent_at + ANSWER_TIMEOUT;
            let mut resends = OFFER_RESEND_AFTER.iter().map(|after| sent_at + *after);
            let mut next_resend = resends.next();
            tokio::pin!(rx);
            let answer = loop {
                let wake = next_resend.unwrap_or(deadline).min(deadline);
                tokio::select! {
                    answer = &mut rx => break answer.map_err(|_| IceQuicError::Closed)?,
                    _ = tokio::time::sleep_until(wake) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(IceQuicError::Timeout(ANSWER_TIMEOUT));
                        }
                        tracing::debug!("[LinkSelector] action=resend_offer peer={}", node.0);
                        let _ = self
                            .send_signal(node, SignalingType::IceQuicOffer, payload.clone())
                            .await;
                        next_resend = resends.next();
                    }
                }
            };
            offerer.connect(answer).await
        }
        .await;
        self.answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(node);
        result
    }

    /// An iq1 offer from `from` (we are the higher node ID).
    pub(crate) fn handle_offer(self: &Arc<Self>, from: &NodeId, data: &str) {
        if self.pinned_to_webrtc(from) {
            tracing::debug!(
                "[LinkSelector] action=ignore_offer peer={} reason=pinned",
                from.0
            );
            return;
        }
        let offer: IceQuicOffer = match serde_json::from_str(data) {
            Ok(offer) => offer,
            Err(error) => {
                tracing::warn!(
                    "[LinkSelector] invalid iq1 offer from {}: {}",
                    from.0,
                    error
                );
                return;
            }
        };
        // A resent copy of the offer we are already answering: resend the
        // same answer (or wait until it exists) instead of restarting.
        let ufrag = offer.0.ice_ufrag.clone();
        let duplicate = {
            let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
            peers
                .get(from)
                .filter(|peer| {
                    peer.state == ConnectionState::Connecting
                        && peer.offer_ufrag.as_deref() == Some(ufrag.as_str())
                })
                .map(|peer| peer.answer.clone())
        };
        if let Some(answer) = duplicate {
            if let Some(answer) = answer {
                let this = self.clone();
                let from = from.clone();
                tokio::spawn(async move {
                    let _ = this
                        .send_signal(&from, SignalingType::IceQuicAnswer, answer)
                        .await;
                });
            }
            return;
        }
        // A new offer supersedes whatever we had for this peer (it restarted
        // or retried).
        let Some(attempt) = self.begin(from, true) else {
            tracing::info!(
                "[LinkSelector] action=reject_offer peer={} reason=limit",
                from.0
            );
            return;
        };
        if let Some(peer) = self
            .peers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(from)
            .filter(|peer| peer.attempt == attempt)
        {
            peer.offer_ufrag = Some(ufrag);
        }
        let this = self.clone();
        let from = from.clone();
        tokio::spawn(async move {
            let result = async {
                let answerer = IceQuicAnswerer::gather(this.config_for(&from), offer).await?;
                let payload = serde_json::to_string(&answerer.answer())
                    .map_err(|e| IceQuicError::Signal(e.to_string()))?;
                if let Some(peer) = this
                    .peers
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&from)
                    .filter(|peer| peer.attempt == attempt)
                {
                    peer.answer = Some(payload.clone());
                }
                this.send_signal(&from, SignalingType::IceQuicAnswer, payload)
                    .await
                    .map_err(|e| IceQuicError::Signal(e.to_string()))?;
                answerer.connect().await
            }
            .await;
            match result {
                Ok(link) => this.install(&from, attempt, link),
                Err(error) => this.fail(&from, attempt, &error.to_string()),
            }
        });
    }

    /// An iq1 answer from `from` (we offered).
    pub(crate) fn handle_answer(&self, from: &NodeId, data: &str) {
        let answer: IceQuicAnswer = match serde_json::from_str(data) {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(
                    "[LinkSelector] invalid iq1 answer from {}: {}",
                    from.0,
                    error
                );
                return;
            }
        };
        let waiter = self
            .answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(from);
        if let Some((_, tx)) = waiter {
            let _ = tx.send(answer);
        }
    }

    /// A WebRTC negotiation arrived from `node`: the peer chose WebRTC, so
    /// abandon a pending ICE+QUIC attempt and keep the pair on WebRTC.
    pub(crate) fn abandon_pending(&self, node: &NodeId) {
        let removed = {
            let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
            match peers.get(node) {
                Some(peer) if peer.state == ConnectionState::Connecting => peers.remove(node),
                _ => None,
            }
        };
        if removed.is_some() {
            self.active.fetch_sub(1, Ordering::Relaxed);
            self.answers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(node);
            self.pin(node);
            tracing::info!(
                "[LinkSelector] action=fallback peer={} reason=remote_chose_webrtc",
                node.0
            );
        }
    }

    fn install(self: &Arc<Self>, node: &NodeId, attempt: u64, link: IceQuicLink) {
        let link = Arc::new(link);
        let link_name = if link.is_qmux() { "qmux" } else { "ice_quic" };
        let (tx, mut rx) = mpsc::channel::<Queued>(SEND_QUEUE);
        {
            let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
            match peers.get_mut(node) {
                Some(peer) if peer.attempt == attempt => {
                    peer.state = ConnectionState::Connected;
                    peer.tx = Some(tx);
                    peer.link = Some(link.clone());
                }
                _ => {
                    drop(peers);
                    tokio::spawn(async move { link.close().await });
                    return;
                }
            }
        }
        self.remember(node, link.is_qmux());
        tracing::debug!(
            target: "mistlib::ice_quic::congestion",
            connection_id = link.connection_id(),
            room = %self.room_id,
            peer = %node.0,
            "ICE+QUIC: congestion sample peer"
        );
        // Writer: one task per peer keeps per-peer submission order.
        let writer_link = link.clone();
        tokio::spawn(async move {
            if writer_link.is_qmux() {
                write_in_lanes(rx, writer_link).await;
                return;
            }
            while let Some(item) = rx.recv().await {
                send_item(&*writer_link, item).await;
            }
        });
        // Reader: deliver inbound messages like WebRTC DataChannel messages.
        if let Some(mut incoming) = link.take_receiver() {
            let handler = self
                .handler
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let from = node.clone();
            tokio::spawn(async move {
                while let Some((_, data)) = incoming.recv().await {
                    if let Some(handler) = &handler {
                        handler.on_event(NetworkEvent {
                            from: from.clone(),
                            data,
                        });
                    }
                }
            });
        }
        // Media: RTP over DATAGRAM, labelled by the peer's announcements.
        if let Some(mut media) = link.take_media_receiver() {
            let owner = Arc::downgrade(self);
            let from = node.clone();
            let modern = link.media_v2();
            tokio::spawn(async move {
                while let Some(item) = media.recv().await {
                    let Some(owner) = owner.upgrade() else { break };
                    let peers = owner.peers.read().unwrap();
                    let Some(peer) = peers.get(&from).filter(|p| p.attempt == attempt) else {
                        break;
                    };
                    peer.media
                        .lock()
                        .unwrap()
                        .receive(&owner.room_id, &from, item, modern);
                }
            });
        }
        // Watcher: tear down when the link ends.
        let this = self.clone();
        let watched = node.clone();
        let mut state = link.state();
        tokio::spawn(async move {
            loop {
                let current = *state.borrow_and_update();
                if matches!(current, IceQuicState::Disconnected | IceQuicState::Failed) {
                    break;
                }
                if state.changed().await.is_err() {
                    break;
                }
            }
            let end = *state.borrow();
            if this.teardown(&watched, attempt, &format!("{end:?}")) {
                this.recover(&watched, end);
            }
        });
        self.signaler.note_peer_connected(node);
        if let Some(webrtc) = self.webrtc.upgrade() {
            let mut backoff = webrtc.recovery_backoff.lock().unwrap();
            backoff.connected();
        }
        tracing::info!(
            "[LinkSelector] action=connected link={} peer={} total_ice_quic={}",
            link_name,
            node.0,
            self.connected_nodes().len()
        );
        crate::events::on_connected_internal(self.room_id.clone(), node.clone());
    }

    /// A link ended without our doing. As after a lost WebRTC link, a node left
    /// without peers announces itself again. When the path failed and QMux may
    /// get around that, the offerer also tries again at once.
    pub(crate) fn recover(self: &Arc<Self>, node: &NodeId, end: IceQuicState) {
        if let Some(webrtc) = self.webrtc.upgrade() {
            webrtc.peer_handles().schedule_isolation_recovery();
        }
        if end != IceQuicState::Failed || !self.config.has_qmux() || self.local.0 > node.0 {
            return;
        }
        if let Some(attempt) = self.begin(node, false) {
            let this = self.clone();
            let node = node.clone();
            tokio::spawn(async move {
                match this.offer(&node, attempt).await {
                    Ok(link) => this.install(&node, attempt, link),
                    // The peer is probably gone: no reason to avoid ICE+QUIC.
                    Err(error) => {
                        this.teardown(&node, attempt, &error.to_string());
                    }
                }
            });
        }
    }

    fn teardown(&self, node: &NodeId, attempt: u64, reason: &str) -> bool {
        let removed = {
            let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
            match peers.get(node) {
                Some(peer) if peer.attempt == attempt => {
                    peer.media.lock().unwrap().close(&self.room_id, node);
                    peers.remove(node)
                }
                _ => None,
            }
        };
        let Some(peer) = removed else {
            return false;
        };
        self.active.fetch_sub(1, Ordering::Relaxed);
        if let Some(link) = peer.link {
            tokio::spawn(async move { link.close().await });
        }
        if peer.state == ConnectionState::Connected {
            tracing::info!(
                "[LinkSelector] action=disconnected link=ice_quic peer={} reason={}",
                node.0,
                reason
            );
            crate::events::on_disconnected_internal(self.room_id.clone(), node.clone());
        }
        true
    }

    /// Setup failed: tear down, pin the pair to WebRTC and connect it there.
    fn fail(&self, node: &NodeId, attempt: u64, reason: &str) {
        if !self.teardown(node, attempt, reason) {
            return;
        }
        self.pin(node);
        tracing::info!(
            "[LinkSelector] action=fallback peer={} reason={}",
            node.0,
            reason.replace(char::is_whitespace, "_")
        );
        if let Some(webrtc) = self.webrtc.upgrade() {
            let node = node.clone();
            tokio::spawn(async move {
                let local = webrtc.local_link_peers.get().and_then(Weak::upgrade);
                let _guard = if let Some(local) = &local {
                    let guard = local.takeover.read().await;
                    if local.carries(&node) {
                        return;
                    }
                    Some(guard)
                } else {
                    None
                };
                let _ = <WebRtcTransport as Transport>::connect(&webrtc, &node).await;
            });
        }
    }

    pub(crate) fn disconnect(&self, node: &NodeId) {
        let attempt = self
            .peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(node)
            .map(|peer| peer.attempt);
        if let Some(attempt) = attempt {
            self.teardown(node, attempt, "local_disconnect");
        }
    }

    pub(crate) fn close_all(&self) {
        let all: Vec<(NodeId, u64)> = self
            .peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(node, peer)| (node.clone(), peer.attempt))
            .collect();
        for (node, attempt) in all {
            self.teardown(&node, attempt, "room_close_all");
        }
    }
}

impl SendQueue for IceQuicPeers {
    fn sender(&self, node: &NodeId) -> Result<(mpsc::Sender<Queued>, u32)> {
        let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
        let peer = peers
            .get(node)
            .filter(|peer| peer.state == ConnectionState::Connected)
            .ok_or_else(|| MistError::RouteNotFound(node.clone()))?;
        let tx = peer.tx.clone().ok_or_else(closed_send)?;
        let limit = peer
            .link
            .as_ref()
            .and_then(|link| link.message_size_limit(DeliveryMethod::ReliableOrdered))
            .map(|limit| u32::try_from(limit).unwrap_or(u32::MAX))
            .unwrap_or(u32::MAX);
        Ok((tx, limit))
    }

    fn retained_tails(&self) -> &RetainedTails {
        &self.retained_tails
    }
}

impl IceQuicPeers {
    pub(crate) fn send_rtp(&self, node: &NodeId, desc: &TrackDescriptor, rtp: Bytes) -> Result<()> {
        let peers = self.peers.read().unwrap();
        let peer = peers
            .get(node)
            .ok_or_else(|| MistError::RouteNotFound(node.clone()))?;
        let link = peer.link.as_ref().ok_or_else(closed_send)?;
        let result = peer.media.lock().unwrap().send(link, desc, rtp);
        result
    }

    pub(crate) fn end_tracks(&self, track: &str, remove: impl Fn(&NodeId) -> bool) {
        for (node, peer) in self.peers.read().unwrap().iter() {
            if remove(node) {
                peer.media.lock().unwrap().end(track);
            }
        }
    }

    pub(crate) fn request_keyframe(&self, node: &NodeId, track: &str) -> Result<()> {
        let peers = self.peers.read().unwrap();
        let peer = peers
            .get(node)
            .ok_or_else(|| MistError::RouteNotFound(node.clone()))?;
        let link = peer.link.as_ref().ok_or_else(closed_send)?;
        let result = peer.media.lock().unwrap().request(link, track);
        result
    }
}

/// Send one message; unreliable payloads that do not fit a datagram go on a
/// per-message reliable stream instead (best effort either way).
/// What the writer of a peer sends on.
trait Outlet: Send + Sync + 'static {
    /// How a message of this size is sent.
    fn method_for(&self, method: DeliveryMethod, size: usize) -> DeliveryMethod;
    fn write(
        &self,
        method: DeliveryMethod,
        data: Bytes,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

async fn send_item(outlet: &impl Outlet, item: Queued) {
    let method = outlet.method_for(item.method, item.data.len());
    let result = outlet.write(method, item.data).await;
    if let Some(done) = item.done {
        let _ = done.send(result);
    }
}

/// QMux accepts data only as fast as TCP does. Sending in one line would leave
/// a position update waiting behind a storage transfer, so datagrams, ordered
/// and unordered messages do not wait for each other. QUIC buffers more, and
/// needs no lanes.
async fn write_in_lanes(mut rx: mpsc::Receiver<Queued>, outlet: Arc<impl Outlet>) {
    let lane = || {
        let (tx, mut rx) = mpsc::channel::<Queued>(LANE_QUEUE);
        let outlet = outlet.clone();
        tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                send_item(&*outlet, item).await;
            }
        });
        tx
    };
    let (ordered, unordered) = (lane(), lane());
    while let Some(item) = rx.recv().await {
        let lane = match outlet.method_for(item.method, item.data.len()) {
            DeliveryMethod::ReliableOrdered => &ordered,
            DeliveryMethod::ReliableUnordered => &unordered,
            DeliveryMethod::Unreliable | DeliveryMethod::UnreliableOrdered => {
                send_item(&*outlet, item).await;
                continue;
            }
        };
        if lane.send(item).await.is_err() {
            return;
        }
    }
}

impl Outlet for IceQuicLink {
    /// A datagram that does not fit goes out as a message of its own.
    fn method_for(&self, method: DeliveryMethod, size: usize) -> DeliveryMethod {
        match method {
            DeliveryMethod::Unreliable | DeliveryMethod::UnreliableOrdered
                if self
                    .max_datagram_payload(method)
                    .is_none_or(|max| size > max) =>
            {
                DeliveryMethod::ReliableUnordered
            }
            other => other,
        }
    }

    async fn write(&self, method: DeliveryMethod, data: Bytes) -> Result<()> {
        self.send(method, data).await.map_err(link_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes what is written, except unordered messages, which never finish.
    struct Stalled(mpsc::UnboundedSender<Bytes>);

    impl Outlet for Stalled {
        fn method_for(&self, method: DeliveryMethod, size: usize) -> DeliveryMethod {
            match method {
                DeliveryMethod::Unreliable if size > 4 => DeliveryMethod::ReliableUnordered,
                other => other,
            }
        }

        async fn write(&self, method: DeliveryMethod, data: Bytes) -> Result<()> {
            if method == DeliveryMethod::ReliableUnordered {
                std::future::pending::<()>().await;
            }
            self.0.send(data).map_err(|_| closed_send())
        }
    }

    #[tokio::test]
    async fn lanes_do_not_wait_for_a_stalled_transfer() {
        let (tx, rx) = mpsc::channel(8);
        let (written, mut out) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_in_lanes(rx, Arc::new(Stalled(written))));
        for (method, data) in [
            (DeliveryMethod::ReliableUnordered, "bulk"),
            (DeliveryMethod::Unreliable, "too long"),
            (DeliveryMethod::ReliableOrdered, "one"),
            (DeliveryMethod::Unreliable, "pos"),
            (DeliveryMethod::ReliableOrdered, "two"),
        ] {
            let data = Bytes::from_static(data.as_bytes());
            let item = Queued {
                data,
                method,
                done: None,
            };
            tx.send(item).await.unwrap();
        }
        let mut seen = Vec::new();
        for _ in 0..3 {
            let next = tokio::time::timeout(Duration::from_secs(5), out.recv());
            seen.push(next.await.expect("stuck behind the transfer").unwrap());
        }
        let ordered: Vec<_> = seen.iter().filter(|data| *data != "pos").collect();
        assert_eq!(ordered, ["one", "two"]);
        assert!(seen.iter().any(|data| data == "pos"));
        drop(tx);
        writer.await.unwrap();
    }
}
