mod lane_policy;

use async_trait::async_trait;
use bytes::Bytes;
use js_sys::Reflect;
use mistlib_core::config::IceServer;
use mistlib_core::signaling::{
    CandidateAck, CandidateEnvelope, MessageContent, NegotiationAck, NegotiationEnvelope, Signaler,
    SignalingData, SignalingHandler, SignalingType,
};
use mistlib_core::transport::{NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    MediaStreamTrack, RtcConfiguration, RtcDataChannelInit, RtcIceCandidateInit,
    RtcIceConnectionState, RtcPeerConnection, RtcRtpSender, RtcSdpType, RtcSessionDescriptionInit,
    RtcSignalingState,
};
use web_time::Instant;

#[allow(clippy::too_many_arguments)]
async fn send_negotiation_reliably(
    signaler: Arc<dyn Signaler>,
    local_id: NodeId,
    remote_id: NodeId,
    room_id: String,
    delivery: Arc<RwLock<NegotiationDelivery>>,
    signaling_type: SignalingType,
    sdp: String,
) {
    let id = rand::random::<u64>();
    let Ok(payload) = serde_json::to_string(&NegotiationEnvelope {
        id,
        sdp,
        reliable_unordered: Some(1),
    }) else {
        tracing::error!(
            "Failed to serialize {:?} transaction for {}",
            signaling_type,
            remote_id.0
        );
        return;
    };
    let tracked = matches!(
        delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .track(remote_id.clone(), id),
        NegotiationTrackStatus::New
    );

    let initial_result = signaler
        .send_signaling(
            &remote_id,
            MessageContent::Data(SignalingData {
                sender_id: local_id.clone(),
                receiver_id: remote_id.clone(),
                room_id: room_id.clone(),
                data: payload.clone(),
                signaling_type: signaling_type.clone(),
            }),
        )
        .await;
    if let Err(error) = initial_result {
        tracing::warn!(
            "Negotiation signal {:?} to {} id={:016x} attempt=1 failed: {}",
            signaling_type,
            remote_id.0,
            id,
            error
        );
    }
    if !tracked {
        return;
    }

    wasm_bindgen_futures::spawn_local(async move {
        for (index, delay_ms) in NEGOTIATION_RETRY_DELAYS_MS.iter().copied().enumerate() {
            gloo_timers::future::TimeoutFuture::new(delay_ms).await;
            if !delivery
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&remote_id, id)
            {
                return;
            }
            let result = signaler
                .send_signaling(
                    &remote_id,
                    MessageContent::Data(SignalingData {
                        sender_id: local_id.clone(),
                        receiver_id: remote_id.clone(),
                        room_id: room_id.clone(),
                        data: payload.clone(),
                        signaling_type: signaling_type.clone(),
                    }),
                )
                .await;
            tracing::warn!(
                "Negotiation signal {:?} to {} id={:016x} attempt={} result={}",
                signaling_type,
                remote_id.0,
                id,
                index + 2,
                if result.is_ok() { "sent" } else { "failed" }
            );
        }
        if delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .expire(&remote_id, id)
        {
            tracing::warn!(
                "Negotiation ACK exhausted for {:?} to {} id={:016x}",
                signaling_type,
                remote_id.0,
                id
            );
        }
    });
}

#[cfg(test)]
const DISCONNECTED_GRACE_MS: u64 = 50;
#[cfg(not(test))]
const DISCONNECTED_GRACE_MS: u64 = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionWatchdogPhase {
    Legacy,
    Negotiation,
    Connectivity,
}

impl ConnectionWatchdogPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Negotiation => "negotiation",
            Self::Connectivity => "connectivity",
        }
    }
}

/// What triggered a peer's current reconnect-grace period. `clear_suspect` may
/// only cancel a `LivenessSuspect`-origin grace: an `Ice`-origin one is left
/// alone for ICE's own recovery signal to end (see
/// `WasmWebRtcTransport::clear_suspect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraceOrigin {
    Ice,
    LivenessSuspect,
}

/// A single entry in `disconnected_since`: when the grace period started, and
/// what triggered it.
#[derive(Debug, Clone, Copy)]
pub struct DisconnectGrace {
    pub started_at: Instant,
    pub origin: GraceOrigin,
}

/// Whether `cleanup_peer_connection` should arm `schedule_isolation_recovery`
/// after tearing a peer down. `Schedule` (the historical, always-on behavior)
/// is correct for a genuine teardown with nothing queued up to replace it --
/// `disconnect()`, the session sweeper, failure rollbacks, the watchdog's own
/// cleanup. `Skip` is for the restart-driven call sites where the very next
/// statement rebuilds the connection (`RequestAction::CleanupAndConnect` ->
/// `connect()`, `OfferAction::ReplacePeer` -> create-from-scratch, and the
/// `SignalingType::Rejoin` arm, whose real Offer/Request follows immediately
/// on the same ordered signaling stream): arming isolation recovery there
/// used to fire `schedule_isolation_recovery` on a peer that is *not*
/// actually isolated, just mid-rebuild, and its remedy
/// (`signaler.reset_session()`) rotates our own signaling identity -- which
/// the remote sees as another restart and answers with its own `Rejoin`,
/// tearing down the reconnect we were about to complete. That round-trip is
/// exactly the self-sustaining livelock this type exists to break; if a
/// future change "restores" an unconditional call here, the livelock comes
/// back. See also `is_isolated`'s in-flight-attempt check, which closes the
/// same hole from the read side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationRecovery {
    Schedule,
    Skip,
}
mod answer_sdp;
#[cfg(test)]
#[path = "webrtc/answer_tests.rs"]
mod answer_tests;
pub mod backpressure;
pub mod candidate_delivery;
mod disconnect_grace;
#[cfg(test)]
mod ice_callback_tests;
pub mod ice_config;
pub mod ice_restart;
mod ice_state;
pub mod isolation;
mod media;
#[cfg(all(test, target_arch = "wasm32"))]
mod media_tests;
pub mod message_guard;
pub mod negotiation_delivery;
mod offer_failure;
#[cfg(test)]
#[path = "webrtc/offer_failure_tests.rs"]
mod offer_failure_tests;
pub mod offer_guard;
pub mod pacing;
pub mod peer;
pub mod pending_candidates;
pub mod recovery;
mod remote_tracks;
pub mod request_guard;
mod restart;
use restart::trigger_ice_restart;
pub mod sctp_limit;
pub mod sdp_lines;
pub mod send_queue;
mod transport_activity;
use backpressure::{
    backpressure_action, drain_timeout_action, BackpressureAction, DrainTimeoutAction,
};
use candidate_delivery::{CandidateDelivery, CANDIDATE_ACK_DEBOUNCE_MS};
use ice_config::{build_ice_server_plans, ice_server_plans_to_js};
use isolation::is_isolated;
pub use media::ChangedPeers;
use message_guard::{check_message_size, SizeCheck};
use negotiation_delivery::{
    NegotiationDelivery, TrackStatus as NegotiationTrackStatus, NEGOTIATION_RETRY_DELAYS_MS,
};
use offer_failure::{should_rebuild_after_offer_failure, OfferApplyOutcome};
use offer_guard::{
    active_connection_count, create_failure_rollback, offer_action_for_snapshot, OfferAction,
    OfferCreateFailureRollback, SignalingSnapshot,
};
pub use peer::Peer;
pub use pending_candidates::PendingCandidates;
use pending_candidates::{
    should_buffer_candidate, MAX_PENDING_CANDIDATES_PER_NODE, MAX_PENDING_CANDIDATE_NODES,
};
pub use request_guard::RequestAction;
use request_guard::{request_action_for_snapshot, RequestState};
use sctp_limit::effective_message_limit;
use sdp_lines::mline_signature;
use send_queue::{send_action, SendAction, MAX_QUEUED_BYTES, MAX_QUEUED_MESSAGES};

/// Backpressure watermarks for a DataChannel's `bufferedAmount`
/// (`RTCDataChannel::send()` is fire-and-forget and never surfaces this on
/// its own -- see `backpressure` module and `WasmWebRtcTransport::send`).
/// `BUFFERED_AMOUNT_LOW_THRESHOLD` is set on every channel in
/// `Peer::setup_dc_handlers` so the browser fires `onbufferedamountlow` once
/// the queue drains back down to it.
const BUFFERED_AMOUNT_HIGH_WATERMARK: u32 = 1024 * 1024; // 1 MiB
const BUFFERED_AMOUNT_LOW_THRESHOLD: u32 = 256 * 1024; // 256 KiB
/// Browsers can fail/close a channel around 16 MiB of `bufferedAmount` (Chrome),
/// so keep this defensive limit well below that. Normal pacing waits until
/// bufferedAmount is at most the high watermark before every reliable write.
const BUFFERED_AMOUNT_HARD_LIMIT: u32 = 8 * 1024 * 1024; // 8 MiB
/// Recheck interval if Firefox misses `onbufferedamountlow`. An expiry never
/// grants permission to send while still above the high watermark.
const BUFFERED_AMOUNT_WAIT_TIMEOUT_MS: u32 = 3000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackEncoding {
    pub max_bitrate_bps: Option<u32>,
    pub max_framerate: Option<f64>,
    /// "maintain-framerate", "maintain-resolution", or "balanced".
    pub degradation_preference: Option<String>,
}

/// Copies the reference to a track. `track.clone()` must not be used for this:
/// it resolves to web_sys' binding of the DOM method `MediaStreamTrack.clone()`,
/// which creates an independent track with a new id that keeps the camera,
/// microphone or screen captured after the host stops its own track.
pub(crate) fn share_track(track: &MediaStreamTrack) -> MediaStreamTrack {
    Clone::clone(track)
}

#[derive(Clone)]
pub struct LocalTrack {
    pub track: MediaStreamTrack,
    pub kind: String,
    pub published: bool,
    pub audience: mistlib_core::transport::track_audience::TrackAudience,
    pub encoding: Option<TrackEncoding>,
    encoding_updates: Arc<tokio::sync::Mutex<()>>,
}

pub struct WasmWebRtcTransport {
    storage_transfer: RwLock<mistlib_core::config::StorageTransferConfig>,
    pub signaler: Arc<dyn Signaler>,
    pub local_node_id: NodeId,
    pub peers: Arc<RwLock<HashMap<NodeId, Arc<Peer>>>>,
    pub event_handler: Arc<Mutex<Option<Arc<dyn NetworkEventHandler>>>>,
    pub connection_states: Arc<RwLock<HashMap<NodeId, ConnectionState>>>,
    pub connection_attempt_ids: Arc<RwLock<HashMap<NodeId, u32>>>,
    pub pending_candidates: Arc<RwLock<PendingCandidates>>,
    pub candidate_delivery: Arc<RwLock<CandidateDelivery>>,
    pub negotiation_delivery: Arc<RwLock<NegotiationDelivery>>,
    pub disconnected_since: Arc<RwLock<HashMap<NodeId, DisconnectGrace>>>,
    pub room_id: Arc<RwLock<String>>,
    pub ice_servers: RwLock<Vec<IceServer>>,
    pub max_connections: AtomicU32,
    /// Mirrors `config.limits.max_message_bytes` (SPEC-13), set once from
    /// `build_session` the same way `max_connections`/`ice_servers` are --
    /// see `set_max_message_bytes`.
    pub max_message_bytes: AtomicU32,
    /// Per-phase watchdog budget. Set from `Config::webrtc` at session build.
    pub connection_timeout_ms: AtomicU32,
    /// A/B knob: false reproduces the legacy eager one-shot watchdog.
    pub defer_connection_watchdog_until_negotiated: AtomicBool,
    /// A/B knob: true preserves candidates that beat their Offer to dispatch.
    pub buffer_early_ice_candidates: AtomicBool,
    pub next_connection_attempt_id: AtomicU32,
    pub next_candidate_generation: AtomicU32,
    pub sweeper_started: AtomicBool,
    pub sweeper_generation: Arc<AtomicU32>,
    pub recovery_backoff: Arc<std::sync::Mutex<mistlib_core::signaling::courtesy::RecoveryBackoff>>,
    pub pair_backoff: Arc<std::sync::Mutex<mistlib_core::signaling::courtesy::PairBackoff>>,
    pub isolation_recovery_epoch: Arc<AtomicU32>,
    /// Direct links this transport does not own (the local link). With one, we
    /// are not isolated even if WebRTC never connects.
    pub external_links: Arc<AtomicU32>,
    pub local_tracks: Arc<RwLock<HashMap<String, LocalTrack>>>,
    pub peer_senders: Arc<RwLock<HashMap<NodeId, HashMap<String, RtcRtpSender>>>>,
    /// One-shot latch recording that a peer's signaling identity rebound to a
    /// fresh session (browser reload, process restart) without ever cleanly
    /// closing the old `RTCPeerConnection` -- see `SignalingType::Rejoin`'s
    /// doc and the `Rejoin` arm of `SignalingHandler::handle_message`, which
    /// populates this. Keyed by the peer's `NodeId`, valued by the newest
    /// restart epoch observed (the restarted peer's `joined_at`, decimal unix
    /// millis, "0" if unknown) -- a later `Rejoin` for the same peer just
    /// overwrites the epoch rather than stacking.
    ///
    /// Consumed (removed) via `take_remote_restarted` the first time
    /// `request_action_for`/`handle_offer` reads it while deciding a
    /// `RequestAction`/`OfferAction` for that peer, so a restart forces
    /// exactly one teardown-and-rebuild rather than permanently marking the
    /// peer. Also cleared alongside the other per-peer maps wherever they are
    /// (`cleanup_peer_connection`, the session sweeper's per-node cleanup,
    /// `close_all_peer_connections`) so a peer that never sends a follow-up
    /// Request/Offer doesn't leave a dangling entry behind.
    pub restarted_peers: Arc<RwLock<HashMap<NodeId, u64>>>,
    /// Records the session epoch (the restarted peer's `joined_at`, same
    /// units as `restarted_peers`) that the *currently held* `Peer` for a
    /// node was built in response to -- written once a peer connection is
    /// (re)built as a result of consuming `restarted_peers` (in
    /// `RequestAction::CleanupAndConnect`'s `connect()` call and
    /// `OfferAction::ReplacePeer`'s accept path), read at the top of the
    /// `SignalingType::Rejoin` arm before any teardown happens.
    ///
    /// Exists because `restarted_peers` alone is one-shot and consumed by the
    /// *next* Request/Offer, not by the `Rejoin` that produced it -- so
    /// nothing previously recorded which epoch the live peer actually
    /// belongs to. A duplicate or reordered-late `Rejoin` carrying an epoch
    /// we've already rebuilt for would otherwise tear down a connection that
    /// is already the newest session, which is its own (smaller) instance of
    /// the isolation-recovery livelock this restart mechanism can trigger --
    /// see `IsolationRecovery`'s doc for the larger one. Cleared alongside
    /// `restarted_peers` everywhere that map is cleared, since it is the same
    /// per-peer, restart-scoped bookkeeping.
    pub peer_epochs: Arc<RwLock<HashMap<NodeId, u64>>>,
}

// --- Construction & configuration ---
impl WasmWebRtcTransport {
    pub fn new(signaler: Arc<dyn Signaler>, local_node_id: NodeId) -> Self {
        Self {
            storage_transfer: RwLock::new(Default::default()),
            signaler,
            local_node_id,
            peers: Arc::new(RwLock::new(HashMap::new())),
            event_handler: Arc::new(Mutex::new(None)),
            connection_states: Arc::new(RwLock::new(HashMap::new())),
            connection_attempt_ids: Arc::new(RwLock::new(HashMap::new())),
            pending_candidates: Arc::new(RwLock::new(PendingCandidates::default())),
            candidate_delivery: Arc::new(RwLock::new(CandidateDelivery::default())),
            negotiation_delivery: Arc::new(RwLock::new(NegotiationDelivery::default())),
            disconnected_since: Arc::new(RwLock::new(HashMap::new())),
            room_id: Arc::new(RwLock::new("lobby".to_string())),
            // Mirrors `Config::new_default()`'s `webrtc.ice_servers`, same as
            // `max_connections` below defaulting to that config's
            // `limits.max_connection_count`. `build_session` overwrites this via
            // `set_ice_servers` with the actual config, so this default only
            // matters for callers that construct the transport directly.
            ice_servers: RwLock::new(mistlib_core::config::default_ice_servers()),
            max_connections: AtomicU32::new(30),
            // Mirrors `Config::new_default()`'s `limits.max_message_bytes`;
            // `build_session` overwrites this via `set_max_message_bytes`,
            // same caveat as `ice_servers`/`max_connections` above.
            max_message_bytes: AtomicU32::new(65536),
            connection_timeout_ms: AtomicU32::new(15_000),
            defer_connection_watchdog_until_negotiated: AtomicBool::new(true),
            buffer_early_ice_candidates: AtomicBool::new(true),
            next_connection_attempt_id: AtomicU32::new(1),
            next_candidate_generation: AtomicU32::new(rand::random()),
            sweeper_started: AtomicBool::new(false),
            sweeper_generation: Arc::new(AtomicU32::new(0)),
            recovery_backoff: Default::default(),
            pair_backoff: Default::default(),
            isolation_recovery_epoch: Arc::new(AtomicU32::new(0)),
            external_links: Default::default(),
            local_tracks: Arc::new(RwLock::new(HashMap::new())),
            peer_senders: Arc::new(RwLock::new(HashMap::new())),
            restarted_peers: Arc::new(RwLock::new(HashMap::new())),
            peer_epochs: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn ensure_session_sweeper(&self) {
        if self.sweeper_started.swap(true, Ordering::SeqCst) {
            return;
        }

        let generation = self
            .sweeper_generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let peers = self.peers.clone();
        let states = self.connection_states.clone();
        let attempts = self.connection_attempt_ids.clone();
        let pending_candidates = self.pending_candidates.clone();
        let candidate_delivery = self.candidate_delivery.clone();
        let negotiation_delivery = self.negotiation_delivery.clone();
        let disconnected_since = self.disconnected_since.clone();
        let senders = self.peer_senders.clone();
        let restarted_peers = self.restarted_peers.clone();
        let peer_epochs = self.peer_epochs.clone();
        let sweeper_generation = self.sweeper_generation.clone();
        let signaler = self.signaler.clone();
        let pair_backoff = self.pair_backoff.clone();
        let recovery_backoff = self.recovery_backoff.clone();
        let external_links = self.external_links.clone();
        let isolation_recovery_epoch = self.isolation_recovery_epoch.clone();
        let room_id = self.room_id.clone();
        let local_node_id = self.local_node_id.clone();

        wasm_bindgen_futures::spawn_local(async move {
            let mut cleanup_tick = false;
            loop {
                gloo_timers::future::TimeoutFuture::new(1000).await;
                for (node, state) in states.read().unwrap().iter() {
                    if *state == ConnectionState::Connected {
                        recovery_backoff.lock().unwrap().connected();
                        pair_backoff.lock().unwrap().connected(node);
                    }
                }
                if sweeper_generation.load(Ordering::Relaxed) != generation {
                    break;
                }
                let connected = states
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .filter(|state| **state == ConnectionState::Connected)
                    .count();
                signaler.maintain_bootstrap(connected).await;
                let busy: std::collections::HashSet<_> = states
                    .read()
                    .unwrap()
                    .iter()
                    .filter(|(_, state)| {
                        matches!(
                            state,
                            ConnectionState::Connected
                                | ConnectionState::Connecting
                                | ConnectionState::Reconnecting
                        )
                    })
                    .map(|(node, _)| node.clone())
                    .collect();
                let retry_nodes = pair_backoff.lock().unwrap().nodes();
                for node in retry_nodes {
                    let token = signaler.peer_retry_token(&node).await;
                    pair_backoff.lock().unwrap().refresh_binding(
                        &node,
                        token,
                        web_time::Instant::now(),
                    );
                }
                let overlay = pair_backoff
                    .lock()
                    .unwrap()
                    .nodes()
                    .into_iter()
                    .filter(|node| signaler.has_overlay_route(node))
                    .collect();
                let nudges = pair_backoff.lock().unwrap().poll_nudges(
                    &local_node_id,
                    web_time::Instant::now(),
                    js_sys::Math::random(),
                    &busy,
                    &overlay,
                );
                for node in nudges {
                    let room = room_id.read().unwrap().clone();
                    let signaler = signaler.clone();
                    let local = local_node_id.clone();
                    let pair_backoff = pair_backoff.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        let result = if local.0 < node.0 {
                            signaler.retry_peer(&node).await
                        } else {
                            signaler
                                .send_signaling(
                                    &node,
                                    MessageContent::Data(SignalingData {
                                        sender_id: local.clone(),
                                        receiver_id: node.clone(),
                                        room_id: room,
                                        data: String::new(),
                                        signaling_type: SignalingType::Request,
                                    }),
                                )
                                .await
                        };
                        match result {
                            Ok(()) => tracing::info!("[PairBackoff] action=sent node={node}"),
                            Err(err) => {
                                tracing::info!(
                                    "[PairBackoff] action=send_failed node={node} reason={err}"
                                );
                                if local.0 < node.0 {
                                    pair_backoff.lock().unwrap().failed(
                                        &node,
                                        web_time::Instant::now(),
                                        js_sys::Math::random(),
                                    );
                                }
                            }
                        }
                    });
                }
                // Preserve the two-second cleanup cadence.
                cleanup_tick = !cleanup_tick;
                if cleanup_tick {
                    continue;
                }

                // Sample at the existing cleanup cadence, in parallel under one
                // bounded wait. No timers or stats tasks accumulate per peer.
                let established: Vec<_> = peers
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .filter(|(_, peer)| peer.connection_announced.load(Ordering::Relaxed))
                    .map(|(node, peer)| (node.clone(), peer.clone()))
                    .collect();
                let sample_started = web_time::Instant::now();
                let samples = futures::future::join_all(established.into_iter().map(
                    |(node, peer)| async move {
                        let pending = peer
                            .liveness_stats
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take();
                        let reused = pending.is_some();
                        let stats = pending
                            .unwrap_or_else(|| Box::pin(JsFuture::from(peer.pc.get_stats())));
                        let timeout = gloo_timers::future::TimeoutFuture::new(250);
                        futures::pin_mut!(timeout);
                        let (sample, outcome) = match futures::future::select(stats, timeout).await
                        {
                            futures::future::Either::Left((Ok(stats), _)) => {
                                (transport_activity::received_bytes(&stats), "result")
                            }
                            futures::future::Either::Left((Err(_), _)) => (None, "rejection"),
                            futures::future::Either::Right((_, pending)) => {
                                *peer
                                    .liveness_stats
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = Some(pending);
                                (None, "timeout")
                            }
                        };
                        (node, peer, sample, outcome, reused)
                    },
                ))
                .await;
                if sweeper_generation.load(Ordering::Relaxed) != generation {
                    break;
                }
                tracing::debug!(room = %*room_id.read().unwrap_or_else(|e| e.into_inner()), peers = samples.len(),
                    results = samples.iter().filter(|sample| sample.3 == "result").count(),
                    with_counters = samples.iter().filter(|sample| sample.2.is_some()).count(),
                    timeouts = samples.iter().filter(|sample| sample.3 == "timeout").count(),
                    rejections = samples.iter().filter(|sample| sample.3 == "rejection").count(),
                    reused = samples.iter().filter(|sample| sample.4).count(),
                    elapsed_ms = sample_started.elapsed().as_millis(), "WebRTC: getStats sweep");
                for (node, peer, sample, _, _) in samples {
                    // getStats may finish after a same-NodeId replacement. Never
                    // credit the old association's bytes to the replacement.
                    let is_current = {
                        let current = peers.read().unwrap_or_else(|e| e.into_inner());
                        current.get(&node).is_some_and(|p| Arc::ptr_eq(p, &peer))
                    };
                    if !is_current {
                        continue;
                    }
                    if let Some((id, bytes)) = sample {
                        if peer.inbound_activity.record_transport_bytes(&id, bytes)
                            && mistlib_core::stats::note_transport_activity(&*signaler, &node)
                        {
                            cancel_suspect_grace(
                                &node,
                                &states,
                                &disconnected_since,
                                &pair_backoff,
                            );
                        }
                    }
                }

                let nodes: Vec<NodeId> = {
                    let lock = states.read().unwrap_or_else(|e| e.into_inner());
                    lock.keys().cloned().collect()
                };

                for node in nodes {
                    let peer_opt = {
                        let lock = peers.read().unwrap_or_else(|e| e.into_inner());
                        lock.get(&node).cloned()
                    };

                    let Some(peer) = peer_opt else {
                        let mut lock = states.write().unwrap_or_else(|e| e.into_inner());
                        lock.remove(&node);
                        let mut disconnected = disconnected_since
                            .write()
                            .unwrap_or_else(|e| e.into_inner());
                        disconnected.remove(&node);
                        pending_candidates
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&node);
                        candidate_delivery
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove_node(&node);
                        negotiation_delivery
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove_node(&node);
                        restarted_peers
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&node);
                        peer_epochs
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&node);
                        continue;
                    };

                    let state_snapshot = {
                        let lock = states.read().unwrap_or_else(|e| e.into_inner());
                        lock.get(&node)
                            .copied()
                            .unwrap_or(ConnectionState::Disconnected)
                    };

                    let ice_state = peer.pc.ice_connection_state();
                    let has_open_channel = {
                        let channels = peer.channels.read().unwrap_or_else(|e| e.into_inner());
                        channels.values().any(|dc| {
                            matches!(
                                dc.ready_state(),
                                web_sys::RtcDataChannelState::Open
                                    | web_sys::RtcDataChannelState::Connecting
                            )
                        })
                    };

                    let grace_start = disconnected_since
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&node)
                        .map(|grace| grace.started_at);
                    let grace_decision = disconnect_grace::decide_grace_expiry(
                        ice_state,
                        state_snapshot,
                        grace_start,
                        peer.inbound_activity.last_rx(),
                        Instant::now(),
                        DISCONNECTED_GRACE_MS,
                    );
                    if grace_decision == disconnect_grace::GraceExpiryDecision::ExtendedByTraffic
                        && grace_start
                            .is_some_and(|start| peer.inbound_activity.log_extension_once(start))
                    {
                        tracing::debug!(
                            "[Sweeper] disconnected grace extended by inbound traffic for {}",
                            node.0
                        );
                    }
                    let failed_or_closed = matches!(
                        ice_state,
                        RtcIceConnectionState::Failed | RtcIceConnectionState::Closed
                    );
                    let disconnected_grace_expired = !failed_or_closed
                        && grace_decision == disconnect_grace::GraceExpiryDecision::Reap;
                    let missing_channel =
                        state_snapshot == ConnectionState::Connected && !has_open_channel;

                    if failed_or_closed || disconnected_grace_expired || missing_channel {
                        if disconnected_grace_expired {
                            tracing::warn!("[Sweeper] disconnected grace expired for {}", node.0);
                        }
                        {
                            let mut lock = attempts.write().unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        {
                            let mut lock = disconnected_since
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        {
                            let mut lock = pending_candidates
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        candidate_delivery
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove_node(&node);
                        negotiation_delivery
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove_node(&node);
                        {
                            let mut lock = states.write().unwrap_or_else(|e| e.into_inner());
                            lock.insert(node.clone(), ConnectionState::Disconnected);
                        }
                        {
                            let mut lock = peers.write().unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        {
                            let mut lock = senders.write().unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        {
                            let mut lock =
                                restarted_peers.write().unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        {
                            let mut lock = peer_epochs.write().unwrap_or_else(|e| e.into_inner());
                            lock.remove(&node);
                        }
                        peer.record_failure(&node);
                        peer.close_all(&node);
                        // close_all detaches the browser callbacks. In particular,
                        // grace expiry cannot rely on DataChannel.onclose to tell
                        // the host that an established peer was lost.
                        if peer.take_connection_announcement() {
                            let room = room_id.read().unwrap_or_else(|e| e.into_inner()).clone();
                            crate::app::emit_peer_disconnected(node.clone(), room);
                        } else {
                            schedule_isolation_recovery(
                                signaler.clone(),
                                states.clone(),
                                attempts.clone(),
                                isolation_recovery_epoch.clone(),
                                recovery_backoff.clone(),
                                external_links.clone(),
                            );
                        }
                        tracing::warn!("[Sweeper] Force cleaned session for {}", node.0);
                    }
                }
            }
        });
    }

    pub fn stop_session_sweeper(&self) {
        self.sweeper_started.store(false, Ordering::SeqCst);
        self.sweeper_generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_room_id(&self, room_id: String) {
        let mut lock = self.room_id.write().unwrap_or_else(|e| e.into_inner());
        *lock = room_id;
    }

    pub fn set_max_connections(&self, max: u32) {
        self.max_connections.store(max, Ordering::Relaxed);
    }

    pub fn set_connection_experiment(
        &self,
        timeout_ms: u32,
        defer_until_negotiated: bool,
        buffer_early_candidates: bool,
    ) {
        self.connection_timeout_ms
            .store(timeout_ms.max(1), Ordering::Relaxed);
        self.defer_connection_watchdog_until_negotiated
            .store(defer_until_negotiated, Ordering::Relaxed);
        self.buffer_early_ice_candidates
            .store(buffer_early_candidates, Ordering::Relaxed);
        tracing::info!(
            "WebRTC connection profile: timeout_ms={}, defer_until_negotiated={}, buffer_early_candidates={}",
            timeout_ms.max(1),
            defer_until_negotiated,
            buffer_early_candidates
        );
    }

    /// Sets the SPEC-13 payload size cap enforced by `Transport::send`.
    /// Called once from `build_session` with `config.limits.max_message_bytes`
    /// -- not live-reactive to a later `set_config()` mid-session, same as
    /// `set_max_connections`/`set_ice_servers`.
    pub fn set_storage_transfer(&self, transfer: mistlib_core::config::StorageTransferConfig) {
        *self.storage_transfer.write().unwrap() = transfer;
    }

    pub fn set_max_message_bytes(&self, max: u32) {
        self.max_message_bytes.store(max, Ordering::Relaxed);
    }

    /// Resolves the peer and the same configured/negotiated ceiling enforced
    /// by `send` together, so the send path does not race a second peer lookup
    /// merely to reuse the negotiated limit.
    fn resolve_peer_and_effective_limit(&self, node: &NodeId) -> (Option<Arc<Peer>>, u32) {
        let peer = {
            let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
            peers.get(node).cloned()
        };
        let config_limit = self.max_message_bytes.load(Ordering::Relaxed);
        let negotiated = peer
            .as_ref()
            .map(|peer| peer.negotiated_max_message_bytes.load(Ordering::Relaxed))
            .filter(|limit| *limit > 0);
        let limit = effective_message_limit(config_limit, negotiated);
        (peer, limit)
    }

    /// Sets the ICE (STUN/TURN) servers used by every peer connection created
    /// afterwards via `create_pc`. Called once from `build_session` with
    /// `config.webrtc.ice_servers`, mirroring `set_max_connections` above --
    /// neither is live-reactive to a later `set_config()` mid-session.
    pub fn set_ice_servers(&self, servers: Vec<IceServer>) {
        let mut lock = self.ice_servers.write().unwrap_or_else(|e| e.into_inner());
        *lock = servers;
    }
}

// --- ICE candidate handling ---
impl WasmWebRtcTransport {
    /// The local link now carries `node`: drop a WebRTC attempt to it.
    pub(crate) fn abandon_for_local_link(&self, node: &NodeId) {
        if self.get_connection_state(node) != ConnectionState::Disconnected {
            self.cleanup_peer_connection(node, true, IsolationRecovery::Skip);
        }
    }

    pub(crate) fn schedule_isolation_recovery(&self) {
        schedule_isolation_recovery(
            self.signaler.clone(),
            self.connection_states.clone(),
            self.connection_attempt_ids.clone(),
            self.isolation_recovery_epoch.clone(),
            self.recovery_backoff.clone(),
            self.external_links.clone(),
        );
    }

    fn apply_pending_candidates(&self, node: &NodeId, peer: &Peer) {
        let candidates = {
            let mut pending = self
                .pending_candidates
                .write()
                .unwrap_or_else(|e| e.into_inner());
            pending.take(node)
        };

        if let Some(candidates) = candidates {
            for cand_json in candidates {
                if let Err(err) = parse_and_add_candidate(node, peer, &cand_json) {
                    tracing::warn!(
                        "failed to apply pending ICE candidate for {}: {:?}",
                        node.0,
                        err
                    );
                }
            }
        }
    }

    fn buffer_candidate_if_allowed(&self, node: &NodeId, cand_json: String) {
        let buffer_early = self.buffer_early_ice_candidates.load(Ordering::Relaxed);
        let state = {
            let states = self
                .connection_states
                .read()
                .unwrap_or_else(|e| e.into_inner());
            states.get(node).copied()
        };

        if !should_buffer_candidate(state.as_ref(), buffer_early) {
            tracing::debug!(
                "dropping ICE candidate for {} (state={:?}, buffer_early={})",
                node.0,
                state,
                buffer_early
            );
            return;
        }

        let dropped_oldest = {
            let mut pending = self
                .pending_candidates
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let is_new_node = !pending.contains_node(node);
            if is_new_node && pending.node_count() >= MAX_PENDING_CANDIDATE_NODES {
                tracing::warn!(
                    "refusing early ICE candidate for {}: pending node cap {} reached",
                    node.0,
                    MAX_PENDING_CANDIDATE_NODES
                );
                return;
            }
            pending.push(node.clone(), cand_json)
        };

        tracing::debug!(
            "queued ICE candidate for {} (state={:?}, early={})",
            node.0,
            state,
            state.is_none()
        );
        if dropped_oldest {
            tracing::warn!(
                "pending ICE candidates for {} exceeded {}; dropped oldest",
                node.0,
                MAX_PENDING_CANDIDATES_PER_NODE
            );
        }
    }

    fn handle_candidate_payload(&self, node: &NodeId, cand_json: String) {
        let peer = {
            let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
            peers.get(node).cloned()
        };

        if let Some(peer) = peer {
            if peer.pc.remote_description().is_some() {
                if let Err(err) = parse_and_add_candidate(node, &peer, &cand_json) {
                    tracing::warn!("failed to add ICE candidate for {}: {:?}", node.0, err);
                }
                return;
            }
        }

        self.buffer_candidate_if_allowed(node, cand_json);
    }

    fn open_reliable_unordered(&self, remote: &NodeId, peer: &Arc<Peer>) {
        if !peer.unordered_capability.begin_open() {
            return;
        }
        let init = RtcDataChannelInit::new();
        init.set_ordered(false);
        init.set_negotiated(false);
        let created = (|| -> Result<web_sys::RtcDataChannel, JsValue> {
            let create = Reflect::get(peer.pc.as_ref(), &"createDataChannel".into())?
                .dyn_into::<js_sys::Function>()?;
            create
                .call2(
                    peer.pc.as_ref(),
                    &mistlib_core::transport::reliable_unordered::RELIABLE_UNORDERED_LABEL.into(),
                    init.as_ref(),
                )?
                .dyn_into()
        })();
        match created {
            Ok(dc) => {
                *peer.unordered_channel.write().unwrap() = Some(dc.clone());
                Peer::setup_dc_handlers(
                    dc,
                    DeliveryMethod::ReliableUnordered,
                    peer.clone(),
                    self.event_handler.clone(),
                    remote.clone(),
                    self.room_id.read().unwrap().clone(),
                    self.connection_states.clone(),
                    self.disconnected_since.clone(),
                    self.peers.clone(),
                    self.peer_senders.clone(),
                    self.pending_candidates.clone(),
                    self.max_message_bytes.load(Ordering::Relaxed),
                );
            }
            Err(error) => {
                peer.unordered_capability.disable();
                tracing::debug!(?error, "Storage bulk setup failed; using reliable");
            }
        }
    }

    async fn send_negotiation(
        &self,
        remote_id: &NodeId,
        signaling_type: SignalingType,
        sdp: String,
    ) {
        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        send_negotiation_reliably(
            self.signaler.clone(),
            self.local_node_id.clone(),
            remote_id.clone(),
            room_id,
            self.negotiation_delivery.clone(),
            signaling_type,
            sdp,
        )
        .await;
    }

    fn negotiation_payload(
        &self,
        remote_id: &NodeId,
        payload: String,
    ) -> (String, Option<u64>, bool) {
        let Ok(envelope) = serde_json::from_str::<NegotiationEnvelope>(&payload) else {
            return (payload, None, false);
        };
        let duplicate = self
            .negotiation_delivery
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_received(remote_id, envelope.id);
        (payload, Some(envelope.id), duplicate)
    }

    fn acknowledge_negotiation(&self, remote_id: NodeId, id: u64) {
        let delivery = self.negotiation_delivery.clone();
        delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remember_received(remote_id.clone(), id);
        let signaler = self.signaler.clone();
        let local_id = self.local_node_id.clone();
        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        wasm_bindgen_futures::spawn_local(async move {
            let Ok(payload) = serde_json::to_string(&NegotiationAck { id }) else {
                return;
            };
            if let Err(error) = signaler
                .send_signaling(
                    &remote_id,
                    MessageContent::Data(SignalingData {
                        sender_id: local_id,
                        receiver_id: remote_id.clone(),
                        room_id,
                        data: payload,
                        signaling_type: SignalingType::NegotiationAck,
                    }),
                )
                .await
            {
                tracing::warn!(
                    "Failed to send negotiation ACK to {} id={:016x}: {}",
                    remote_id.0,
                    id,
                    error
                );
            }
        });
    }

    fn handle_candidate_signal(&self, node: &NodeId, payload: String) {
        let Ok(envelope) = serde_json::from_str::<CandidateEnvelope>(&payload) else {
            // Compatibility with peers that still send the raw RTC candidate JSON.
            self.handle_candidate_payload(node, payload);
            return;
        };

        let status = self
            .candidate_delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remember_received(node.clone(), envelope.generation, envelope.sequence);
        if status.is_new {
            self.handle_candidate_payload(node, envelope.candidate);
        } else {
            tracing::debug!(
                "Ignoring duplicate ICE candidate from {} generation={} sequence={}",
                node.0,
                envelope.generation,
                envelope.sequence
            );
        }
        if status.schedule_ack {
            self.schedule_candidate_ack(node.clone(), envelope.generation);
        }
    }

    fn schedule_candidate_ack(&self, remote_id: NodeId, generation: u32) {
        let delivery = self.candidate_delivery.clone();
        let signaler = self.signaler.clone();
        let local_id = self.local_node_id.clone();
        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::TimeoutFuture::new(CANDIDATE_ACK_DEBOUNCE_MS).await;
            let ack = delivery
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .take_ack(&remote_id, generation);
            let Some(ack) = ack else {
                return;
            };
            let Ok(payload) = serde_json::to_string(&ack) else {
                return;
            };
            if let Err(error) = signaler
                .send_signaling(
                    &remote_id,
                    MessageContent::Data(SignalingData {
                        sender_id: local_id,
                        receiver_id: remote_id.clone(),
                        room_id,
                        data: payload,
                        signaling_type: SignalingType::CandidateAck,
                    }),
                )
                .await
            {
                tracing::warn!(
                    "Failed to send candidate ACK to {} generation={}: {}",
                    remote_id.0,
                    generation,
                    error
                );
            }
        });
    }

    fn create_pc(&self, remote_id: NodeId) -> Result<Arc<Peer>, JsValue> {
        let config = RtcConfiguration::new();
        let plans = {
            let servers = self.ice_servers.read().unwrap_or_else(|e| e.into_inner());
            build_ice_server_plans(&servers)
        };
        config.set_ice_servers(&ice_server_plans_to_js(&plans));

        let pc = RtcPeerConnection::new_with_configuration(&config)?;
        self.pair_backoff.lock().unwrap().started(&remote_id);
        let mut peer = Peer::new(pc);
        peer.recovery_backoff = self.recovery_backoff.clone();
        peer.pair_backoff = self.pair_backoff.clone();
        peer.signaler = Some(self.signaler.clone());
        let peer = Arc::new(peer);
        peer.configure_bulk_pacing(&self.storage_transfer.read().unwrap());
        peer.unordered_capability.set_local(
            self.signaler
                .peer_protocol(&remote_id)
                .permits(mistlib_core::protocol::RELIABLE_UNORDERED_V1),
        );
        let candidate_generation = self
            .next_candidate_generation
            .fetch_add(1, Ordering::Relaxed);

        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        peer.setup_handlers(
            remote_id.clone(),
            self.signaler.clone(),
            self.local_node_id.clone(),
            room_id,
            self.connection_states.clone(),
            self.disconnected_since.clone(),
            self.event_handler.clone(),
            self.peers.clone(),
            self.peer_senders.clone(),
            self.pending_candidates.clone(),
            self.candidate_delivery.clone(),
            self.negotiation_delivery.clone(),
            candidate_generation,
            self.max_message_bytes.load(Ordering::Relaxed),
        );

        let _ = self.attach_published_tracks_to_peer(&remote_id, &peer)?;

        Ok(peer)
    }
}

// --- Peer connection lifecycle ---
impl WasmWebRtcTransport {
    pub async fn request_peers(&self) -> mistlib_core::error::Result<()> {
        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.signaler
            .send_signaling(
                &NodeId("server".to_string()),
                MessageContent::Data(SignalingData {
                    sender_id: self.local_node_id.clone(),
                    receiver_id: NodeId("".to_string()),
                    room_id,
                    data: "".to_string(),
                    signaling_type: SignalingType::Request,
                }),
            )
            .await
    }

    fn cleanup_peer_connection(
        &self,
        node: &NodeId,
        close_pc: bool,
        isolation_recovery: IsolationRecovery,
    ) {
        tracing::info!(
            "cleanup_peer_connection: node={}, close_pc={}, isolation_recovery={:?}",
            node.0,
            close_pc,
            isolation_recovery
        );
        let removed_peer = {
            let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
            peers.remove(node)
        };

        if isolation_recovery == IsolationRecovery::Schedule {
            if let Some(peer) = &removed_peer {
                peer.record_failure(node);
            }
        }
        if removed_peer.is_some() {
            let room = self
                .room_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            crate::app::reset_storage_senders(&room, node);
        }

        if close_pc {
            if let Some(peer) = removed_peer {
                peer.close_all(node);
            }
        }

        {
            let mut senders = self.peer_senders.write().unwrap_or_else(|e| e.into_inner());
            senders.remove(node);
        }

        {
            let mut states = self
                .connection_states
                .write()
                .unwrap_or_else(|e| e.into_inner());
            states.insert(node.clone(), ConnectionState::Disconnected);
        }

        {
            let mut attempts = self
                .connection_attempt_ids
                .write()
                .unwrap_or_else(|e| e.into_inner());
            attempts.remove(node);
        }

        {
            let mut pending = self
                .pending_candidates
                .write()
                .unwrap_or_else(|e| e.into_inner());
            pending.remove(node);
        }

        {
            self.candidate_delivery
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove_node(node);
        }
        self.negotiation_delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove_node(node);

        // Matches every other per-peer map cleared above: usually already a
        // no-op here (both call sites that route through a restart --
        // `RequestAction::CleanupAndConnect` and `OfferAction::ReplacePeer`
        // -- already consumed this via `take_remote_restarted` before
        // reaching here), but this also runs from cleanup paths that have
        // nothing to do with a restart (`disconnect()`, failure rollbacks),
        // so a `Rejoin` that raced in without a follow-up Request/Offer
        // having been processed yet shouldn't outlive the peer it was about.
        {
            let mut restarted = self
                .restarted_peers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            restarted.remove(node);
        }

        // Same per-peer, restart-scoped bookkeeping as `restarted_peers`
        // above -- see `peer_epochs`' field doc.
        {
            let mut epochs = self.peer_epochs.write().unwrap_or_else(|e| e.into_inner());
            epochs.remove(node);
        }

        // Fix for the isolation-recovery livelock: only genuine teardowns
        // (no reconnect queued up right after this call) should arm
        // `schedule_isolation_recovery`. See `IsolationRecovery`'s doc for
        // why an unconditional call here is actively harmful -- do not
        // "simplify" this back to always scheduling.
        if isolation_recovery == IsolationRecovery::Schedule {
            self.schedule_isolation_recovery();
        }
    }

    /// Reads-and-clears the one-shot `restarted_peers` latch for `node` (see
    /// its field doc). Called from exactly the two places that act on a
    /// peer's next Request or Offer -- `request_action_for` and
    /// `handle_offer` -- so the flag is consumed precisely when it's used to
    /// decide that message's `RequestAction`/`OfferAction`, not left to
    /// linger for some later, unrelated read.
    fn take_remote_restarted(&self, node: &NodeId) -> Option<u64> {
        self.restarted_peers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(node)
    }

    /// Returns the `RequestAction` to take for a Request from `node`,
    /// together with the restart epoch consumed from `restarted_peers` (if
    /// any). The epoch is handed back rather than swallowed here so the
    /// caller can stamp `peer_epochs` once the resulting reconnect
    /// (`RequestAction::CleanupAndConnect` -> `connect()`) actually succeeds
    /// -- see `peer_epochs`' field doc.
    fn request_action_for(&self, node: &NodeId) -> (RequestAction, Option<u64>) {
        let state = {
            let states = self
                .connection_states
                .read()
                .unwrap_or_else(|e| e.into_inner());
            states.get(node).copied()
        };
        let peer = {
            let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
            peers.get(node).cloned()
        };
        // Dedupes the old inline `channels.read()...any(ready_state == Open)`
        // check that used to live here into `Peer::has_open_channel`, also
        // shared by the ICE-recovery state-repair decision (see
        // `Peer::setup_handlers`'s `oniceconnectionstatechange` handler).
        let has_open_data_channel = peer.as_ref().is_some_and(|peer| peer.has_open_channel());
        let has_attempt = {
            let attempts = self
                .connection_attempt_ids
                .read()
                .unwrap_or_else(|e| e.into_inner());
            attempts.contains_key(node)
        };
        // See `restarted_peers`' field doc: consumed here, not just read, so
        // this Request is the one-shot "next Request or Offer" that clears
        // the latch.
        let remote_restarted_epoch = self.take_remote_restarted(node);

        let action = request_action_for_snapshot(RequestState {
            state,
            peer_exists: peer.is_some(),
            has_open_data_channel,
            has_attempt,
            remote_restarted: remote_restarted_epoch.is_some(),
        });
        (action, remote_restarted_epoch)
    }

    fn reserve_connection_attempt(&self, node: &NodeId) -> u32 {
        let attempt_id = self
            .next_connection_attempt_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        {
            let mut attempts = self
                .connection_attempt_ids
                .write()
                .unwrap_or_else(|e| e.into_inner());
            attempts.insert(node.clone(), attempt_id);
        }
        attempt_id
    }

    fn spawn_initial_connection_watchdog(&self, node: NodeId, attempt_id: u32, peer: Arc<Peer>) {
        let phase = if self
            .defer_connection_watchdog_until_negotiated
            .load(Ordering::Relaxed)
        {
            ConnectionWatchdogPhase::Negotiation
        } else {
            ConnectionWatchdogPhase::Legacy
        };
        self.spawn_connection_watchdog(node, attempt_id, peer, phase);
    }

    fn spawn_connectivity_watchdog_if_needed(&self, node: &NodeId, peer: &Arc<Peer>) {
        if !self
            .defer_connection_watchdog_until_negotiated
            .load(Ordering::Relaxed)
        {
            return;
        }
        let still_connecting = {
            let states = self
                .connection_states
                .read()
                .unwrap_or_else(|e| e.into_inner());
            states.get(node) == Some(&ConnectionState::Connecting)
        };
        if !still_connecting {
            return;
        }
        let attempt_id = {
            let attempts = self
                .connection_attempt_ids
                .read()
                .unwrap_or_else(|e| e.into_inner());
            attempts.get(node).copied()
        };
        if let Some(attempt_id) = attempt_id {
            self.spawn_connection_watchdog(
                node.clone(),
                attempt_id,
                peer.clone(),
                ConnectionWatchdogPhase::Connectivity,
            );
        }
    }

    fn spawn_connection_watchdog(
        &self,
        node: NodeId,
        attempt_id: u32,
        peer: Arc<Peer>,
        phase: ConnectionWatchdogPhase,
    ) {
        let conn_states = self.connection_states.clone();
        let attempt_ids = self.connection_attempt_ids.clone();
        let peers = self.peers.clone();
        let senders = self.peer_senders.clone();
        let pending_candidates = self.pending_candidates.clone();
        let candidate_delivery = self.candidate_delivery.clone();
        let negotiation_delivery = self.negotiation_delivery.clone();
        let signaler = self.signaler.clone();
        let recovery_backoff = self.recovery_backoff.clone();
        let external_links = self.external_links.clone();
        let isolation_recovery_epoch = self.isolation_recovery_epoch.clone();
        let timeout_ms = self.connection_timeout_ms.load(Ordering::Relaxed);
        let room_id = self.room_id.clone();

        tracing::info!(
            "Connection watchdog armed: peer={}, attempt_id={}, phase={}, timeout_ms={}",
            node.0,
            attempt_id,
            phase.as_str(),
            timeout_ms
        );
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::TimeoutFuture::new(timeout_ms).await;
            let is_current_attempt = {
                let attempts = attempt_ids.read().unwrap_or_else(|e| e.into_inner());
                matches!(attempts.get(&node), Some(id) if *id == attempt_id)
            };
            let is_current_peer = {
                let peers = peers.read().unwrap_or_else(|e| e.into_inner());
                peers
                    .get(&node)
                    .is_some_and(|current| Arc::ptr_eq(current, &peer))
            };
            if !is_current_attempt || !is_current_peer {
                return;
            }

            let state = {
                let states = conn_states.read().unwrap_or_else(|e| e.into_inner());
                states
                    .get(&node)
                    .copied()
                    .unwrap_or(ConnectionState::Disconnected)
            };
            let ice_state = peer.pc.ice_connection_state();
            let ice_alive = matches!(
                ice_state,
                web_sys::RtcIceConnectionState::Connected
                    | web_sys::RtcIceConnectionState::Completed
            );
            let (channel_count, dc_alive, reliable_open) = {
                let channels = peer.channels.read().unwrap_or_else(|e| e.into_inner());
                (
                    channels.len(),
                    channels.values().any(|dc| {
                        matches!(
                            dc.ready_state(),
                            web_sys::RtcDataChannelState::Open
                                | web_sys::RtcDataChannelState::Connecting
                        )
                    }),
                    channels
                        .get(&DeliveryMethod::ReliableOrdered)
                        .is_some_and(|dc| dc.ready_state() == web_sys::RtcDataChannelState::Open),
                )
            };
            let remote_description_set = peer.pc.remote_description().is_some();

            let should_timeout = match phase {
                ConnectionWatchdogPhase::Legacy => {
                    state == ConnectionState::Connecting && (!ice_alive || !dc_alive)
                }
                ConnectionWatchdogPhase::Negotiation => {
                    state == ConnectionState::Connecting && !remote_description_set
                }
                ConnectionWatchdogPhase::Connectivity => {
                    state != ConnectionState::Connected || !reliable_open
                }
            };
            if !should_timeout {
                tracing::debug!(
                    "Connection watchdog satisfied: peer={}, attempt_id={}, phase={}, state={:?}, ice_state={:?}, reliable_open={}",
                    node.0,
                    attempt_id,
                    phase.as_str(),
                    state,
                    ice_state,
                    reliable_open
                );
                return;
            }

            {
                let mut peers_lock = peers.write().unwrap_or_else(|e| e.into_inner());
                peers_lock.remove(&node);
            }
            {
                let mut senders_lock = senders.write().unwrap_or_else(|e| e.into_inner());
                senders_lock.remove(&node);
            }
            {
                let mut states = conn_states.write().unwrap_or_else(|e| e.into_inner());
                states.insert(node.clone(), ConnectionState::Disconnected);
            }
            {
                let mut attempts = attempt_ids.write().unwrap_or_else(|e| e.into_inner());
                attempts.remove(&node);
            }
            {
                let mut pending = pending_candidates
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                pending.remove(&node);
            }
            candidate_delivery
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove_node(&node);
            negotiation_delivery
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove_node(&node);
            peer.record_failure(&node);
            let pc_state = peer.pc.connection_state();
            peer.close_all(&node);
            // A connectivity watchdog can race with liveness grace after the
            // DataChannel has opened. Its cleanup detaches onclose just like
            // the sweeper, so established peers still need a host notification.
            if peer.take_connection_announcement() {
                let room = room_id.read().unwrap_or_else(|e| e.into_inner()).clone();
                crate::app::emit_peer_disconnected(node.clone(), room);
            } else {
                schedule_isolation_recovery(
                    signaler,
                    conn_states,
                    attempt_ids,
                    isolation_recovery_epoch,
                    recovery_backoff,
                    external_links,
                );
            }
            tracing::warn!(
                "Connection timeout to {}. fail-fast cleanup (attempt_id={}, phase={}, timeout_ms={}, remote_description_set={}, ice_state={:?}, pc_state={:?}, channels={}, reliable_open={}).",
                node.0,
                attempt_id,
                phase.as_str(),
                timeout_ms,
                remote_description_set,
                ice_state,
                pc_state,
                channel_count,
                reliable_open
            );
        });
    }

    pub fn close_all_peer_connections(&self) {
        self.stop_session_sweeper();
        self.isolation_recovery_epoch
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |epoch| {
                Some((epoch | 1).wrapping_add(1))
            })
            .unwrap();

        let peers = {
            let mut lock = self.peers.write().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *lock)
        };

        let room = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        crate::app::reset_storage_room(&room);
        for (node, peer) in peers {
            peer.close_all(&node);
        }

        self.peer_senders
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.connection_states
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.connection_attempt_ids
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending_candidates
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.candidate_delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.negotiation_delivery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.restarted_peers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.peer_epochs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    async fn renegotiate_peer(
        &self,
        remote_id: &NodeId,
        peer: &Arc<Peer>,
    ) -> mistlib_core::error::Result<()> {
        let state_ok = {
            let lock = self
                .connection_states
                .read()
                .unwrap_or_else(|e| e.into_inner());
            matches!(
                lock.get(remote_id),
                Some(ConnectionState::Connecting) | Some(ConnectionState::Connected)
            )
        };
        if !state_ok {
            return Err(mistlib_core::error::MistError::Internal(format!(
                "Offer precondition failed: invalid connection state for {}",
                remote_id.0
            )));
        }

        // Serializes this whole create-offer-then-apply sequence against any
        // other renegotiation of this same peer -- another concurrent
        // `renegotiate_peer` call (e.g. two `publish_local_track` calls fired
        // back to back for a screen-share's video and audio tracks, neither
        // awaited before the next starts), an inbound `apply_offer_in_place`,
        // or an ICE restart. See `Peer::negotiating`'s doc comment for the
        // exact race this closes: without it, two racing offers can both
        // observe `Stable` and both call `createOffer`, but only one's
        // `setLocalDescription` lands first -- the other's now-stale offer
        // gets rejected by Chrome with `InvalidModificationError: SDP is
        // modified in a non-acceptable way`.
        let _negotiating = peer.negotiating.lock().await;

        if peer.pc.signaling_state() != RtcSignalingState::Stable {
            tracing::debug!(
                "Skipping renegotiation with {} because signaling state is not stable",
                remote_id.0
            );
            return Err(mistlib_core::error::MistError::Internal(format!(
                "Offer precondition failed: signaling state is not stable for {}",
                remote_id.0
            )));
        }

        let ice_state = peer.pc.ice_connection_state();
        if matches!(
            ice_state,
            RtcIceConnectionState::Failed
                | RtcIceConnectionState::Closed
                | RtcIceConnectionState::Disconnected
        ) {
            return Err(mistlib_core::error::MistError::Internal(format!(
                "Offer precondition failed: unstable ice state {:?} for {}",
                ice_state, remote_id.0
            )));
        }

        let offer = match JsFuture::from(peer.pc.create_offer()).await {
            Ok(offer) => offer,
            Err(e) => {
                let room_id = self
                    .room_id
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                rollback_to_stable_on_failure(peer, remote_id, &room_id).await;
                return Err(mistlib_core::error::MistError::Internal(format!("{:?}", e)));
            }
        };
        let sdp = Reflect::get(&offer, &JsValue::from_str("sdp"))
            .map_err(|_| {
                mistlib_core::error::MistError::Internal("No SDP field in offer".to_string())
            })?
            .as_string()
            .ok_or_else(|| {
                mistlib_core::error::MistError::Internal("SDP is not a string".to_string())
            })?;

        let sdp_init = RtcSessionDescriptionInit::new(RtcSdpType::Offer);
        sdp_init.set_sdp(&sdp);
        if let Err(e) = JsFuture::from(peer.pc.set_local_description(&sdp_init)).await {
            // A rejection here (Chrome's `InvalidModificationError: SDP is
            // modified in a non-acceptable way` is exactly what a lost race
            // against a concurrent renegotiation on this peer used to
            // produce before `Peer::negotiating` existed) can leave the
            // connection sitting in a non-`Stable` signaling state with no
            // local description that actually matches it. Roll back rather
            // than returning with the peer wedged: every future
            // `renegotiate_peer`/`apply_offer_in_place` call for this peer
            // would otherwise keep failing "signaling state is not stable"
            // forever, since nothing else ever clears that state back to
            // `Stable`.
            let room_id = self
                .room_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            rollback_to_stable_on_failure(peer, remote_id, &room_id).await;
            return Err(mistlib_core::error::MistError::Internal(format!("{:?}", e)));
        }

        self.send_negotiation(remote_id, SignalingType::Offer, peer.signaled_sdp(&sdp))
            .await;
        Ok(())
    }

    async fn handle_offer(
        &self,
        remote_id: NodeId,
        payload: String,
    ) -> mistlib_core::error::Result<bool> {
        let existing_peer = {
            let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
            peers.get(&remote_id).cloned()
        };
        let peer_exists = existing_peer.is_some();
        // See `restarted_peers`' field doc: consumed here, not just read, so
        // this Offer is the one-shot "next Request or Offer" that clears the
        // latch -- regardless of which `OfferAction` it ultimately maps to.
        // The epoch itself is kept (not just the bool) so it can be stamped
        // into `peer_epochs` below once the resulting peer is actually built
        // -- see `peer_epochs`' field doc.
        let mut remote_restarted_epoch = self.take_remote_restarted(&remote_id);
        let signaling_snapshot = existing_peer
            .as_ref()
            .map(|peer| match peer.pc.signaling_state() {
                RtcSignalingState::Stable => SignalingSnapshot::Stable,
                RtcSignalingState::HaveLocalOffer => SignalingSnapshot::HaveLocalOffer,
                _ => SignalingSnapshot::Other,
            })
            .unwrap_or(SignalingSnapshot::Other);

        let action = {
            let mut states = self
                .connection_states
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let state = states.get(&remote_id).copied();
            let active_connections = active_connection_count(states.values().copied());
            let max_connections = self.max_connections.load(Ordering::Relaxed) as usize;

            let action = offer_action_for_snapshot(
                peer_exists,
                remote_restarted_epoch.is_some(),
                state,
                active_connections,
                max_connections,
                signaling_snapshot,
            );
            if let OfferAction::Accept {
                newly_reserved: true,
            } = action
            {
                states.insert(remote_id.clone(), ConnectionState::Connecting);
            }
            action
        };

        // Retry this same offer once on a fresh PC only if the known transport
        // role error also prevented rollback. All ordinary failures propagate.
        let mut retained_candidates = None;
        let action = if matches!(
            action,
            OfferAction::YieldAndApply | OfferAction::ApplyInPlace
        ) {
            let peer = existing_peer
                .as_ref()
                .expect("in-place offer requires a peer");
            match self
                .apply_offer_in_place(remote_id.clone(), payload.clone(), peer.clone())
                .await?
            {
                OfferApplyOutcome::Applied => return Ok(true),
                OfferApplyOutcome::Rebuild => {
                    // An awaited browser operation may have overlapped a rejoin.
                    // Never tear down the replacement installed by that rejoin.
                    let is_current = self
                        .peers
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&remote_id)
                        .is_some_and(|current| Arc::ptr_eq(current, peer));
                    if !is_current {
                        return Ok(false);
                    }
                    remote_restarted_epoch = self
                        .peer_epochs
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&remote_id)
                        .copied();
                    // Preserve queued candidates for the offer we are retrying,
                    // unlike a detected remote-session restart.
                    retained_candidates = self
                        .pending_candidates
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .take(&remote_id);
                    tracing::warn!("Rebuilding peer {} after offer transport-role failure and unsuccessful rollback", remote_id.0);
                    OfferAction::ReplacePeer
                }
            }
        } else {
            action
        };

        let newly_reserved = match action {
            OfferAction::YieldAndApply | OfferAction::ApplyInPlace => {
                unreachable!("in-place offers handled above");
            }
            OfferAction::ReplacePeer => {
                // The old connection belongs to a previous remote session,
                // or could not recover from the specific transport-role error.
                // Both use the existing create-from-scratch path below.
                tracing::info!(
                    "Replacing peer connection for {} after restart or unrecoverable offer failure",
                    remote_id.0
                );
                // Same teardown `RequestAction::CleanupAndConnect` uses
                // (`cleanup_peer_connection`, `close_pc = true`): closes the
                // old `Peer` and removes it from `peers`/`peer_senders`/
                // `connection_attempt_ids`/`pending_candidates`, and resets
                // `connection_states` to `Disconnected`. `IsolationRecovery::Skip`
                // for the same reason as that call site: the create-from-scratch
                // path immediately below rebuilds the connection, so this is
                // not a genuine isolation -- see `IsolationRecovery`'s doc.
                self.cleanup_peer_connection(&remote_id, true, IsolationRecovery::Skip);
                // `cleanup_peer_connection` doesn't touch `disconnected_since`
                // (see its own call sites) -- clear it explicitly here so a
                // leftover ICE-disconnected grace entry from the dead
                // instance can't make the brand-new peer's own first
                // `Disconnected` transition look like a continuation of that
                // old grace (`Entry::Occupied` in `Peer::setup_handlers`)
                // instead of a fresh one, which would suppress its own
                // ICE-restart trigger.
                self.disconnected_since
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&remote_id);
                // Reservation accounting: this peer was already counted as
                // active (it had a `connection_states` entry, however stale)
                // before this replacement started, so this is not a *new*
                // reservation -- `newly_reserved = false` here mirrors
                // `Accept { newly_reserved: false }`'s semantics: on a later
                // `create_pc` failure below, `create_failure_rollback` leaves
                // the (now `Disconnected`, from the cleanup above)
                // `connection_states` entry alone instead of removing it,
                // rather than double-reserving a slot the dead peer already
                // held or releasing one this replacement still needs.
                false
            }
            OfferAction::IgnoreAtCapacity => {
                tracing::debug!(
                    "Ignoring offer from {} because max_connections is reached",
                    remote_id.0
                );
                return Ok(false);
            }
            OfferAction::DeferTransient => {
                // A transient signaling state on a *live* peer (e.g. the
                // polite side mid-glare, or our own answer to an earlier
                // offer still being applied) -- leave the connection alone
                // rather than discarding a healthy peer's DataChannels/tracks
                // over what is usually a momentary race. This offer goes
                // unanswered; the remote's retry (or the next renegotiation
                // once signaling settles back to Stable) recovers it.
                tracing::debug!(
                    "Deferring offer from {} because the existing peer's signaling state is transient",
                    remote_id.0
                );
                return Ok(false);
            }
            OfferAction::Accept { newly_reserved } => newly_reserved,
        };

        let peer = match self.create_pc(remote_id.clone()) {
            Ok(peer) => peer,
            Err(err) => {
                if create_failure_rollback(newly_reserved)
                    == OfferCreateFailureRollback::RemoveReservation
                {
                    let mut states = self
                        .connection_states
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    states.remove(&remote_id);
                }
                return Err(mistlib_core::error::MistError::Internal(format!(
                    "{:?}",
                    err
                )));
            }
        };

        if let Some(candidates) = retained_candidates {
            let mut pending = self
                .pending_candidates
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for candidate in candidates {
                pending.push(remote_id.clone(), candidate);
            }
        }

        let old_peer = {
            let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
            peers.insert(remote_id.clone(), peer.clone())
        };
        if let Some(old_peer) = old_peer {
            let room = self
                .room_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            crate::app::reset_storage_senders(&room, &remote_id);
            old_peer.close_all(&remote_id);
        }

        let attempt_id = self.reserve_connection_attempt(&remote_id);
        self.spawn_initial_connection_watchdog(remote_id.clone(), attempt_id, peer.clone());

        let result = async {
            // Guards against the same race `renegotiate_peer`/
            // `apply_offer_in_place` guard against: `peer` is already visible
            // in `self.peers` at this point (inserted just above), so a
            // `publish_local_track` call landing before this brand-new
            // peer's first answer completes could otherwise race this
            // sequence's `set_remote_description`/`create_answer`/
            // `set_local_description`. Uncontended in the overwhelmingly
            // common case (a fresh peer nothing else knows about yet).
            let _negotiating = peer.negotiating.lock().await;

            if peer.pc.signaling_state() != RtcSignalingState::Stable {
                return Err(mistlib_core::error::MistError::Internal(format!(
                    "Offer precondition failed: signaling is not stable for {}",
                    remote_id.0
                )));
            }

            let sdp = sdp_from_signaling_payload(&payload);
            let sdp_init = RtcSessionDescriptionInit::new(RtcSdpType::Offer);
            sdp_init.set_sdp(&sdp);
            JsFuture::from(peer.pc.set_remote_description(&sdp_init))
                .await
                .map_err(|e| mistlib_core::error::MistError::Internal(format!("{:?}", e)))?;
            peer.prune_remote_tracks();

            peer.unordered_capability.accept_remote(
                serde_json::from_str::<NegotiationEnvelope>(&payload)
                    .ok()
                    .and_then(|e| e.reliable_unordered),
            );
            let answer = JsFuture::from(peer.pc.create_answer())
                .await
                .map_err(|e| mistlib_core::error::MistError::Internal(format!("{:?}", e)))?;
            let answer_sdp = Reflect::get(&answer, &JsValue::from_str("sdp"))
                .map_err(|_| {
                    mistlib_core::error::MistError::Internal("No SDP field in answer".to_string())
                })?
                .as_string()
                .ok_or_else(|| {
                    mistlib_core::error::MistError::Internal("SDP is not a string".to_string())
                })?;

            let answer_init = RtcSessionDescriptionInit::new(RtcSdpType::Answer);
            answer_init.set_sdp(&answer_sdp);
            JsFuture::from(peer.pc.set_local_description(&answer_init))
                .await
                .map_err(|e| mistlib_core::error::MistError::Internal(format!("{:?}", e)))?;

            self.reapply_peer_track_encodings(&remote_id);
            self.apply_pending_candidates(&remote_id, &peer);

            self.send_negotiation(
                &remote_id,
                SignalingType::Answer,
                peer.signaled_sdp(&answer_sdp),
            )
            .await;
            self.spawn_connectivity_watchdog_if_needed(&remote_id, &peer);

            Ok(())
        }
        .await;

        if result.is_err() {
            // Genuine failure, nothing queued up to replace this peer --
            // ordinary teardown, unlike the `ReplacePeer` cleanup above.
            self.cleanup_peer_connection(&remote_id, true, IsolationRecovery::Schedule);
        } else {
            // The peer this offer built is now live -- if it was built in
            // response to a restart (`OfferAction::ReplacePeer`, or `Accept`
            // for a peer that restarted before we'd ever seen it), stamp the
            // epoch it was built for so a duplicate/late `Rejoin` carrying an
            // epoch we've already acted on doesn't tear it down again. See
            // `peer_epochs`' field doc.
            if let Some(epoch) = remote_restarted_epoch {
                self.peer_epochs
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(remote_id.clone(), epoch);
            }

            if self.has_published_tracks(&remote_id) {
                // New-peer hook, answer-side completion -- mirrors
                // `mistlib-native`'s `signaling::handle_offer`: `create_pc`
                // (called above) already attached every published track to
                // `peer`'s RTCPeerConnection before we answered, but per JSEP
                // the answer we just sent cannot introduce m= sections beyond
                // what the remote's offer contained -- and a brand-new peer's
                // first offer is data-channels-only. So the published tracks'
                // senders exist on the connection but are not yet negotiated,
                // and without this follow-up offer of our own the new peer
                // would never receive already-running tracks (e.g. a
                // screen-share started before they joined) whenever *they*
                // initiated the handshake. Best-effort by design, same as
                // native: a failure here must not undo the connection the
                // answer just established, so it defers to the
                // `needs_track_reconcile` recovery path instead of erroring.
                if let Err(err) = self.renegotiate_peer(&remote_id, &peer).await {
                    peer.needs_track_reconcile
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    tracing::warn!(
                        "Failed to renegotiate published tracks with new peer {} ({}); deferred to recovery",
                        remote_id.0,
                        err
                    );
                }
            }
        }

        result.map(|_| true)
    }

    /// Applies an inbound offer directly to an existing `RTCPeerConnection`
    /// instead of discarding it and starting over: `set_remote_description`
    /// -> `create_answer` -> `set_local_description` -> send the answer back
    /// over signaling. This is what makes renegotiation (a peer publishing a
    /// new track, or the remote doing an ICE restart) keep the existing
    /// DataChannels/tracks alive, matching `mistlib-native`'s `apply_offer`.
    /// Mirrors the answer half of `handle_offer`'s brand-new-connection path,
    /// but -- also matching native -- does not tear the peer down via
    /// `cleanup_peer_connection` on error; a failed renegotiation leaves the
    /// still-live connection (its DataChannels/tracks) as-is for the
    /// caller/next attempt to sort out. It does, however, take
    /// `Peer::negotiating` for the whole sequence (same as
    /// `renegotiate_peer`, to close the race between the two) and roll the
    /// *signaling* state back to `Stable` on failure. The specific transport-role
    /// error with unsuccessful rollback returns `Rebuild` to the caller instead.
    /// Normally this means a rejected answer
    /// doesn't leave the peer permanently stuck failing every later
    /// negotiation attempt's "signaling state is not stable" precondition.
    ///
    /// Entered from two `OfferAction`s: `ApplyInPlace` (peer is `Stable`, an
    /// ordinary renegotiation) and `YieldAndApply` (peer is `HaveLocalOffer`,
    /// perfect-negotiation glare against our own in-flight offer -- see that
    /// variant's doc). Both run the exact same `set_remote_description` call
    /// below; the difference is entirely in what Chrome does with it
    /// internally -- applied directly from `Stable`, or, from
    /// `HaveLocalOffer`, as a spec-mandated *implicit rollback* that discards
    /// our own local offer first. For the latter, `needs_track_reconcile` is
    /// set before proceeding so whatever that abandoned offer was carrying
    /// (a published track, an ICE restart) gets re-proposed by this
    /// function's existing success-path drain once we settle back to
    /// `Stable`, instead of silently disappearing.
    async fn apply_offer_in_place(
        &self,
        remote_id: NodeId,
        payload: String,
        peer: Arc<Peer>,
    ) -> mistlib_core::error::Result<OfferApplyOutcome> {
        let _negotiating = peer.negotiating.lock().await;

        // `handle_offer`'s `Stable`/`HaveLocalOffer` snapshot that routed
        // this call here was taken before this lock was acquired; re-check
        // now that we actually hold it, in case a concurrent renegotiation on
        // this same peer finished (or moved to some other state entirely) in
        // the meantime. `HaveLocalOffer` is accepted alongside `Stable`
        // specifically for the perfect-negotiation yield case
        // (`OfferAction::YieldAndApply`): the `set_remote_description` call
        // below performs Chrome's implicit rollback of our own in-flight
        // offer when called from that state.
        let signaling_state = peer.pc.signaling_state();
        if !matches!(
            signaling_state,
            RtcSignalingState::Stable | RtcSignalingState::HaveLocalOffer
        ) {
            return Err(mistlib_core::error::MistError::Internal(format!(
                "Offer precondition failed: signaling is not stable for {}",
                remote_id.0
            )));
        }
        if signaling_state == RtcSignalingState::HaveLocalOffer {
            // We're yielding: our own offer is about to be implicitly rolled
            // back and discarded by the `set_remote_description` call just
            // below. Whatever it was carrying must not simply vanish -- mark
            // it for re-proposal once signaling settles back to `Stable`.
            // The drain already at the end of this function's success path
            // (shared with the ordinary `ApplyInPlace` case) fires
            // unconditionally, so setting the flag here is sufficient; no
            // separate handling is needed downstream for the yield case.
            tracing::info!(
                "[Perfect negotiation] yielding: our offer to {} is being implicitly rolled back by their crossed offer",
                remote_id.0
            );
            peer.needs_track_reconcile
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        let sdp = sdp_from_signaling_payload(&payload);
        let sdp_init = RtcSessionDescriptionInit::new(RtcSdpType::Offer);
        sdp_init.set_sdp(&sdp);
        if let Err(e) = JsFuture::from(peer.pc.set_remote_description(&sdp_init)).await {
            let room_id = self
                .room_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let stable = rollback_to_stable_on_failure(&peer, &remote_id, &room_id).await;
            let error = format!("{:?}", e);
            if should_rebuild_after_offer_failure(&error, stable)
                && peer.pc.signaling_state() != RtcSignalingState::Closed
            {
                tracing::warn!(
                    "Offer failed for {} and rollback did not recover: {}",
                    remote_id.0,
                    error
                );
                return Ok(OfferApplyOutcome::Rebuild);
            }
            return Err(mistlib_core::error::MistError::Internal(error));
        }
        peer.prune_remote_tracks();

        peer.unordered_capability.accept_remote(
            serde_json::from_str::<NegotiationEnvelope>(&payload)
                .ok()
                .and_then(|e| e.reliable_unordered),
        );
        let answer = match JsFuture::from(peer.pc.create_answer()).await {
            Ok(answer) => answer,
            Err(e) => {
                let room_id = self
                    .room_id
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                rollback_to_stable_on_failure(&peer, &remote_id, &room_id).await;
                return Err(mistlib_core::error::MistError::Internal(format!("{:?}", e)));
            }
        };
        let answer_sdp = Reflect::get(&answer, &JsValue::from_str("sdp"))
            .map_err(|_| {
                mistlib_core::error::MistError::Internal("No SDP field in answer".to_string())
            })?
            .as_string()
            .ok_or_else(|| {
                mistlib_core::error::MistError::Internal("SDP is not a string".to_string())
            })?;

        let answer_init = RtcSessionDescriptionInit::new(RtcSdpType::Answer);
        answer_init.set_sdp(&answer_sdp);
        if let Err(e) = JsFuture::from(peer.pc.set_local_description(&answer_init)).await {
            let room_id = self
                .room_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            rollback_to_stable_on_failure(&peer, &remote_id, &room_id).await;
            return Err(mistlib_core::error::MistError::Internal(format!("{:?}", e)));
        }

        self.reapply_peer_track_encodings(&remote_id);
        self.apply_pending_candidates(&remote_id, &peer);

        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.send_negotiation(
            &remote_id,
            SignalingType::Answer,
            peer.signaled_sdp(&answer_sdp),
        )
        .await;

        // Signaling just settled back to Stable -- if a publish/unpublish
        // deferred its renegotiation on this peer (`needs_track_reconcile`),
        // this is a natural moment to run it: the primary trigger (the
        // ICE-Connected arm in `Peer::setup_handlers`) can itself get
        // deferred again if it fires while an inbound renegotiation is still
        // settling, and this inbound renegotiation completing may be the
        // last state-change event the peer produces. Spawned rather than
        // awaited because `reconcile_peer_tracks` -> `renegotiate_peer`
        // takes `Peer::negotiating`, which this function still holds.
        if peer
            .needs_track_reconcile
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let remote_id = remote_id.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let Some(transport) = crate::app::session_webrtc(&room_id) else {
                    return;
                };
                transport.reconcile_peer_tracks(&remote_id).await;
            });
        }

        Ok(OfferApplyOutcome::Applied)
    }
}

// Shared with transport stats sampling; ICE-originated grace is never cleared.
fn cancel_suspect_grace(
    node: &NodeId,
    connection_states: &RwLock<HashMap<NodeId, ConnectionState>>,
    disconnected_since: &RwLock<HashMap<NodeId, DisconnectGrace>>,
    pair_backoff: &std::sync::Mutex<mistlib_core::signaling::courtesy::PairBackoff>,
) -> bool {
    let is_suspect_origin = {
        let disconnected = disconnected_since.read().unwrap_or_else(|e| e.into_inner());
        matches!(
            disconnected.get(node),
            Some(DisconnectGrace {
                origin: GraceOrigin::LivenessSuspect,
                ..
            })
        )
    };
    if !is_suspect_origin {
        return false;
    }

    {
        let mut states = connection_states.write().unwrap_or_else(|e| e.into_inner());
        if !states.contains_key(node) {
            return false;
        }
        let isolated_before = !states.values().any(|s| *s == ConnectionState::Connected);
        pair_backoff.lock().unwrap().connection_established(
            node,
            isolated_before,
            web_time::Instant::now(),
            js_sys::Math::random(),
        );
        states.insert(node.clone(), ConnectionState::Connected);
    }
    disconnected_since
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(node);
    tracing::info!("[CS] cleared liveness-suspect grace, recovered: {}", node.0);
    true
}

// --- Liveness / reconnect grace ---
impl WasmWebRtcTransport {
    /// Entry point for `OverlayAction::SuspectDisconnected`: only transitions a
    /// currently-`Connected` peer into the grace flow, tagged as
    /// liveness-suspect-originated. A peer that isn't `Connected` (already
    /// reconnecting, disconnected, or unknown) is left untouched -- there's
    /// either already a grace period running (whatever its origin) or nothing
    /// to suspect in the first place.
    pub(crate) fn mark_suspect_disconnected(&self, node: &NodeId) -> bool {
        {
            let mut states = self
                .connection_states
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if states.get(node) != Some(&ConnectionState::Connected) {
                return false;
            }
            states.insert(node.clone(), ConnectionState::Reconnecting);
        }

        let started_now = {
            let mut disconnected = self
                .disconnected_since
                .write()
                .unwrap_or_else(|e| e.into_inner());
            match disconnected.entry(node.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(DisconnectGrace {
                        started_at: Instant::now(),
                        origin: GraceOrigin::LivenessSuspect,
                    });
                    true
                }
                std::collections::hash_map::Entry::Occupied(_) => false,
            }
        };
        tracing::warn!(
            "[CS] Suspect disconnected (grace started={}): {}",
            started_now,
            node.0
        );
        true
    }

    /// Entry point for `OverlayAction::ClearSuspect`: cancels the current grace
    /// period only if it was started by `mark_suspect_disconnected`. A grace
    /// period started by ICE `Disconnected` is left alone -- only ICE's own
    /// recovery signal is allowed to end that one.
    pub(crate) fn cancel_suspect_grace(&self, node: &NodeId) -> bool {
        cancel_suspect_grace(
            node,
            &self.connection_states,
            &self.disconnected_since,
            &self.pair_backoff,
        )
    }

    pub fn get_active_connection_states(&self) -> Vec<(NodeId, ConnectionState)> {
        let states = self
            .connection_states
            .read()
            .unwrap_or_else(|e| e.into_inner());
        states
            .iter()
            .filter(|(_, &s)| {
                matches!(
                    s,
                    ConnectionState::Connected
                        | ConnectionState::Connecting
                        | ConnectionState::Reconnecting
                )
            })
            .map(|(id, &s)| (id.clone(), s))
            .collect()
    }
}

/// Schedules a delayed check of whether we're isolated (no live/in-flight
/// connections to anyone) and, if so, rotates our own signaling identity via
/// `signaler.reset_session()` to try to recover. `connection_attempt_ids` is
/// threaded through here (not just `connection_states`) for the same reason
/// `is_isolated` requires it -- see that function's doc. Both maps are read
/// only after the delay elapses (never snapshotted before it), so the check
/// reflects what's actually true at fire time, including any reconnect that
/// started during the delay.
fn schedule_isolation_recovery(
    signaler: Arc<dyn Signaler>,
    connection_states: Arc<RwLock<HashMap<NodeId, ConnectionState>>>,
    connection_attempt_ids: Arc<RwLock<HashMap<NodeId, u32>>>,
    recovery_epoch: Arc<AtomicU32>,
    recovery_backoff: Arc<std::sync::Mutex<mistlib_core::signaling::courtesy::RecoveryBackoff>>,
    external_links: Arc<AtomicU32>,
) {
    let delay_ms = recovery_backoff
        .lock()
        .unwrap()
        .delay(js_sys::Math::random())
        .as_millis() as u32;
    let epoch = recovery_epoch.load(Ordering::SeqCst);
    if epoch % 2 == 1
        || recovery_epoch
            .compare_exchange(
                epoch,
                epoch.wrapping_add(1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
    {
        tracing::info!("[IsolationRecovery] action=skip reason=already_scheduled");
        return;
    }
    let expected_epoch = epoch.wrapping_add(1);
    tracing::info!("[IsolationRecovery] action=scheduled delay_ms={delay_ms}");
    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::TimeoutFuture::new(delay_ms).await;
        if recovery_epoch
            .compare_exchange(
                expected_epoch,
                expected_epoch.wrapping_add(1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            tracing::info!("[IsolationRecovery] action=skip reason=superseded");
            return;
        }
        let states: Vec<ConnectionState> = connection_states
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .copied()
            .collect();
        let in_flight_attempts = connection_attempt_ids
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let has_external_link = external_links.load(Ordering::SeqCst) > 0;
        if !has_external_link && is_isolated(states, in_flight_attempts) {
            recovery_backoff.lock().unwrap().fired();
            tracing::info!(
                "[IsolationRecovery] action=backoff_extend delay_ms={}",
                recovery_backoff.lock().unwrap().delay(0.5).as_millis()
            );
            tracing::info!("[IsolationRecovery] action=fire reason=isolation_recovery");
            if let Err(err) = signaler
                .reset_session_with_reason("isolation_recovery")
                .await
            {
                tracing::warn!("isolated signaling session reset failed: {:?}", err);
            }
        } else {
            tracing::info!("[IsolationRecovery] action=skip reason=active_peer");
        }
    });
}

/// Queues a waiter for `method`'s channel to drain back down to
/// `BUFFERED_AMOUNT_LOW_THRESHOLD`, bounded by `BUFFERED_AMOUNT_WAIT_TIMEOUT_MS`.
/// The actual `onbufferedamountlow` handler is registered once and
/// permanently in `Peer::setup_dc_handlers`, which drains `waiters` on every
/// fire -- this function only pushes its own one-shot sender onto that queue
/// and awaits it, rather than swapping in its own `set_onbufferedamountlow`
/// closure. That distinction is the fix for a real bug: two concurrent
/// Reliable sends waiting on the same channel would otherwise have the
/// second wait's `set_onbufferedamountlow` silently replace the first's,
/// leaving the first to sit out the full timeout even though the channel
/// drained in time.
///
/// Returns `true` if the drain fired in time, `false` on timeout or if the
/// peer closed while waiting (`Peer::close_all` clears `waiters`, which
/// surfaces here as the receiver's sender having been dropped). The caller
/// (`send`) re-checks that the channel is Open and has capacity after every
/// wake; a timeout alone never permits a congested write. Only touches
/// `waiters` through brief, synchronous lock scopes, so no `RwLock` borrow is
/// held across the `.await` below.
async fn wait_for_buffered_amount_low(
    node: &NodeId,
    waiters: &Arc<RwLock<HashMap<DeliveryMethod, Vec<tokio::sync::oneshot::Sender<()>>>>>,
    dc: &web_sys::RtcDataChannel,
    method: DeliveryMethod,
    timeout_ms: u32,
) -> bool {
    let started = web_time::Instant::now();
    let before = dc.buffered_amount();
    tracing::debug!(peer = %node.0, channel = %dc.label(), ?method, buffered_before = before, "WebRTC: bufferedAmount wait started");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    {
        let mut lock = waiters.write().unwrap_or_else(|e| e.into_inner());
        let queue = lock.entry(method).or_default();
        // Opportunistically prune waiters from earlier calls that already
        // timed out (and dropped their receiver) instead of letting them
        // accumulate until the next `onbufferedamountlow` fire drains them.
        queue.retain(|tx| !tx.is_closed());
        queue.push(tx);
    }

    // The channel can cross the low watermark between the caller's
    // bufferedAmount check and registering this waiter. In that case the
    // browser may already have emitted the only edge event we were waiting
    // for, so do not sleep until the timeout. The sender left in waiters is
    // closed when rx is dropped and is pruned by the next waiter/event.
    let (drained, reason) = if dc.buffered_amount() <= dc.buffered_amount_low_threshold() {
        (true, "already low")
    } else {
        let timeout = gloo_timers::future::TimeoutFuture::new(timeout_ms);
        match futures::future::select(rx, timeout).await {
            futures::future::Either::Left((Ok(()), _)) => (true, "low event"),
            futures::future::Either::Left((Err(_), _)) => (false, "peer closed"),
            futures::future::Either::Right(_) => (false, "timer"),
        }
    };
    tracing::debug!(peer = %node.0, channel = %dc.label(), ?method, buffered_before = before,
        buffered_after = dc.buffered_amount(), reason,
        elapsed_ms = started.elapsed().as_millis(), state = ?dc.ready_state(),
        "WebRTC: bufferedAmount wait ended");
    drained
}

/// Best-effort recovery for a failed renegotiation on `pc`: if the failure
/// left signaling state anywhere other than `Stable`, issues a `rollback` on
/// whichever side actually has a pending description, clearing it back to
/// `Stable`. Called from `renegotiate_peer` and `apply_offer_in_place` after
/// a `create_offer`/`create_answer`/`set_local_description`/
/// `set_remote_description` step fails while a caller (protected by
/// `Peer::negotiating`) is mid-negotiation.
///
/// Without this, a rejected `setLocalDescription`/`setRemoteDescription` --
/// e.g. Chrome's `InvalidModificationError: SDP is modified in a
/// non-acceptable way` -- can leave the connection sitting in
/// `HaveLocalOffer`/`HaveRemoteOffer` with no description actually applied to
/// match: every later negotiation attempt for this peer (a retried publish,
/// an unpublish, an ICE restart) would then keep failing the "signaling
/// state is not stable" precondition forever, since nothing else ever moves
/// it back to `Stable`.
///
/// Picks `set_local_description`/`set_remote_description` based on which
/// side is actually pending (`HaveLocalOffer`/`HaveLocalPranswer` vs.
/// `HaveRemoteOffer`/`HaveRemotePranswer`) since WebRTC's rollback is
/// direction-specific: rolling back *our* pending offer/pranswer is a local
/// rollback, rolling back the remote's is a remote one. Best-effort: the
/// rollback call itself can fail too (e.g. the connection is already
/// closing) -- that's logged and swallowed, since the original error is what
/// the caller should see and act on.
async fn rollback_to_stable_on_failure(
    peer: &Arc<Peer>,
    remote_id: &NodeId,
    room_id: &str,
) -> bool {
    let pc = &peer.pc;
    let signaling_state = pc.signaling_state();
    let rollback = RtcSessionDescriptionInit::new(RtcSdpType::Rollback);
    match signaling_state {
        RtcSignalingState::HaveLocalOffer | RtcSignalingState::HaveLocalPranswer => {
            if let Err(err) = JsFuture::from(pc.set_local_description(&rollback)).await {
                tracing::warn!(
                    "Rollback to stable (local) failed for {} after a negotiation error: {:?}",
                    remote_id.0,
                    err
                );
            }
        }
        RtcSignalingState::HaveRemoteOffer | RtcSignalingState::HaveRemotePranswer => {
            if let Err(err) = JsFuture::from(pc.set_remote_description(&rollback)).await {
                tracing::warn!(
                    "Rollback to stable (remote) failed for {} after a negotiation error: {:?}",
                    remote_id.0,
                    err
                );
            }
        }
        RtcSignalingState::Stable | RtcSignalingState::Closed => {}
        other => {
            tracing::warn!(
                "No rollback path for signaling state {:?} on {} after a negotiation error",
                other,
                remote_id.0
            );
        }
    }

    // A negotiation failure that lands back on `Stable` is, from
    // `Peer::needs_track_reconcile`'s perspective, exactly the kind of
    // settle-point the ICE-Connected/Answer/`apply_offer_in_place` drains
    // exist for -- but none of those three fire here: this isn't an ICE
    // transition, and it isn't an *applied* answer/offer (the whole point of
    // this function is that the description was rejected). Without this, a
    // publish/unpublish that deferred while some *other*, unrelated
    // negotiation was in flight on this peer -- and that other negotiation
    // then failed instead of succeeding -- would leave the flag `true` on a
    // peer that just settled back to `Stable` with nothing left to ever
    // check it again (ICE stays healthy throughout a pure signaling
    // rejection, so the edge-triggered ICE-Connected arm doesn't refire
    // either). Treat this rollback as a fourth drain point, same
    // spawn-not-await pattern as the other three: every caller here still
    // holds `Peer::negotiating` at this point, and `reconcile_peer_tracks` ->
    // `renegotiate_peer` needs to take that same lock.
    let stable = pc.signaling_state() == RtcSignalingState::Stable;
    if stable
        && peer
            .needs_track_reconcile
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        let remote_id = remote_id.clone();
        let room_id = room_id.to_string();
        wasm_bindgen_futures::spawn_local(async move {
            let Some(transport) = crate::app::session_webrtc(&room_id) else {
                return;
            };
            transport.reconcile_peer_tracks(&remote_id).await;
        });
    }
    stable
}

fn sdp_from_signaling_payload(payload: &str) -> String {
    if let Ok(envelope) = serde_json::from_str::<NegotiationEnvelope>(payload) {
        return envelope.sdp;
    }
    js_sys::JSON::parse(payload)
        .ok()
        .and_then(|value| Reflect::get(&value, &JsValue::from_str("sdp")).ok())
        .and_then(|value| value.as_string())
        .unwrap_or_else(|| payload.to_string())
}

fn parse_and_add_candidate(
    node: &NodeId,
    peer: &Peer,
    cand_json: &str,
) -> Result<js_sys::Promise, JsValue> {
    let cand_obj = js_sys::JSON::parse(cand_json)?;
    let candidate_str = Reflect::get(&cand_obj, &JsValue::from_str("candidate"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    let sdp_mid = Reflect::get(&cand_obj, &JsValue::from_str("sdpMid"))
        .ok()
        .and_then(|v| v.as_string());
    let sdp_m_line_index = Reflect::get(&cand_obj, &JsValue::from_str("sdpMLineIndex"))
        .ok()
        .and_then(|v| v.as_f64())
        .map(|v| v as u16);

    let cand_init = RtcIceCandidateInit::new(&candidate_str);
    if let Some(mid) = sdp_mid {
        cand_init.set_sdp_mid(Some(&mid));
    }
    if let Some(m_line_index) = sdp_m_line_index {
        cand_init.set_sdp_m_line_index(Some(m_line_index));
    }

    // `addIceCandidate` returns a Promise, not a synchronous Result: a
    // rejection (malformed candidate, closed connection, etc.) has to be
    // awaited to be observed at all. Spawn rather than `.await` here since
    // this function is called from synchronous call sites; the callers'
    // own `Err` handling above only covers the synchronous parse/construct
    // steps, so this is the only place a rejection surfaces.
    let promise = peer
        .pc
        .add_ice_candidate_with_opt_rtc_ice_candidate_init(Some(&cand_init));
    let node = node.clone();
    let candidate_type = candidate_str
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|parts| parts[0] == "typ")
        .map(|parts| parts[1])
        .unwrap_or("unknown")
        .to_string();
    let observed_promise = promise.clone();
    wasm_bindgen_futures::spawn_local(async move {
        match JsFuture::from(observed_promise).await {
            Ok(_) => tracing::debug!(
                "addIceCandidate succeeded for {} (type={})",
                node.0,
                candidate_type
            ),
            Err(err) => tracing::warn!(
                "addIceCandidate rejected for {} (type={}): {:?}",
                node.0,
                candidate_type,
                err
            ),
        }
    });

    Ok(promise)
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Transport for WasmWebRtcTransport {
    async fn start(
        &self,
        handler: Arc<dyn NetworkEventHandler>,
    ) -> mistlib_core::error::Result<()> {
        self.ensure_session_sweeper();

        {
            let mut lock = self.event_handler.lock().unwrap_or_else(|e| e.into_inner());
            *lock = Some(handler);
        }

        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        tracing::info!(
            "Starting WasmWebRtcTransport. Sending Request to server in room: {}",
            room_id
        );
        self.request_peers().await?;

        Ok(())
    }

    fn bulk_admission_budget(
        &self,
        node: &NodeId,
    ) -> Option<Arc<mistlib_core::transport::send::ByteBudget>> {
        self.peers.read().unwrap().get(node).and_then(|peer| {
            peer.pacing
                .read()
                .unwrap()
                .as_ref()
                .map(|p| p.budget.clone())
        })
    }

    fn send_generation(&self, node: &NodeId) -> Option<u64> {
        self.peers
            .read()
            .unwrap()
            .get(node)
            .map(|peer| peer.generation)
    }

    async fn send_wait(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> mistlib_core::error::Result<()> {
        let lane = mistlib_core::transport::send::SendClass::from_wire(&data).lane;
        self.send_in_lane(node, data, method, lane, true).await
    }

    async fn send_in_lane(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
        lane: mistlib_core::action::SendLane,
        written: bool,
    ) -> mistlib_core::error::Result<()> {
        use mistlib_core::transport::send::closed_send;
        let priority = self.storage_transfer.read().unwrap().control_priority;
        let (peer, limit) = self.resolve_peer_and_effective_limit(node);
        check_message_size(data.len(), limit)?;
        let peer = peer.ok_or_else(closed_send)?;
        let bulk_dc = if method == DeliveryMethod::ReliableUnordered
            && peer.unordered_capability.accepts_channel()
        {
            peer.unordered_channel
                .read()
                .unwrap()
                .clone()
                .filter(|dc| dc.ready_state() == web_sys::RtcDataChannelState::Open)
        } else {
            None
        };
        let method = lane_policy::physical_method(method, bulk_dc.is_some());
        let bulk = lane_policy::use_bulk_writer(priority, &data) || bulk_dc.is_some();
        if !bulk && !written {
            return self.send(node, data, method).await;
        }

        if let Some(dc) = bulk_dc {
            return mistlib_core::transport::send::with_reliable_fallback(
                async {
                    let _guard = peer.bulk_send_gate.lock().await;
                    peer.write_optional_unordered(node, &dc, &data).await
                },
                || async {
                    let _guard = peer.reliable_send_gate.lock().await;
                    let reliable = peer
                        .channels
                        .read()
                        .unwrap()
                        .get(&DeliveryMethod::ReliableOrdered)
                        .cloned()
                        .ok_or_else(closed_send)?;
                    peer.flush_send_queue_locked(node, &reliable).await?;
                    peer.write_data_channel(node, &reliable, &data, DeliveryMethod::ReliableOrdered)
                        .await
                },
            )
            .await;
        }

        let _guard = if bulk {
            peer.bulk_send_gate.lock().await
        } else {
            peer.reliable_send_gate.lock().await
        };
        let dc = peer
            .channels
            .read()
            .unwrap()
            .get(&method)
            .cloned()
            .ok_or_else(closed_send)?;
        if dc.ready_state() != web_sys::RtcDataChannelState::Open {
            return Err(closed_send());
        }
        // Written sends never enter the legacy enqueue-only deferred queue.
        if lane_policy::flush_reliable_queue(method, bulk) {
            peer.flush_send_queue_locked(node, &dc).await?;
        }
        let high = if bulk {
            BUFFERED_AMOUNT_HIGH_WATERMARK - 64 * 1024
        } else {
            BUFFERED_AMOUNT_HIGH_WATERMARK
        };
        let _ = lane;
        peer.write_data_channel_with_limit(node, &dc, &data, method, high)
            .await
    }

    async fn send(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> mistlib_core::error::Result<()> {
        if method == DeliveryMethod::ReliableUnordered {
            let lane = mistlib_core::transport::send::SendClass::from_wire(&data).lane;
            return Box::pin(self.send_in_lane(node, data, method, lane, false)).await;
        }
        // Resolve the peer once for both the negotiated limit and the later
        // queue/channel path. The size check still runs even when this is
        // `None`, preserving the pre-lookup rejection behavior from SPEC-13.
        let (peer, limit) = self.resolve_peer_and_effective_limit(node);
        let config_limit = self.max_message_bytes.load(Ordering::Relaxed);
        match check_message_size(data.len(), limit) {
            Err(err) => return Err(err),
            Ok(SizeCheck::NearLimit) => {
                if limit < config_limit {
                    tracing::warn!(
                        "Message to {} is {}B, at or above 80% of the effective per-peer SCTP message limit ({}B; configured max_message_bytes={}B)",
                        node.0,
                        data.len(),
                        limit,
                        config_limit
                    );
                } else {
                    tracing::warn!(
                        "Message to {} is {}B, at or above 80% of configured max_message_bytes ({}B)",
                        node.0,
                        data.len(),
                        limit
                    );
                }
            }
            Ok(SizeCheck::Ok) => {}
        }

        let Some(peer) = peer else {
            return Err(mistlib_core::error::MistError::Internal(
                "Not connected".to_string(),
            ));
        };
        // Serialize the decision as well as writes/flushes. Event-driven
        // flushes take this same FIFO gate, so a new frame cannot overtake
        // an older deferred frame, even while that flush waits for drain.
        let _reliable_send_guard = if method == DeliveryMethod::ReliableOrdered {
            Some(peer.reliable_send_gate.lock().await)
        } else {
            None
        };
        let dc = {
            let channels = peer.channels.read().unwrap_or_else(|e| e.into_inner());
            channels.get(&method).cloned().or_else(|| {
                if method == DeliveryMethod::UnreliableOrdered {
                    channels.get(&DeliveryMethod::Unreliable).cloned()
                } else {
                    None
                }
            })
        };
        let node_state = self.get_connection_state(node);
        let channel_open = dc
            .as_ref()
            .is_some_and(|dc| dc.ready_state() == web_sys::RtcDataChannelState::Open);
        let has_queued = method == DeliveryMethod::ReliableOrdered
            && !peer
                .send_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
        match send_action(method, true, node_state, channel_open, has_queued) {
            SendAction::Defer => {
                let dropped_oldest = peer
                    .send_queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(data);
                if dropped_oldest {
                    tracing::warn!(
                        "Reliable send queue for {} exceeded {} messages/{}B; dropped oldest queued message",
                        node.0, MAX_QUEUED_MESSAGES, MAX_QUEUED_BYTES
                    );
                }
                tracing::debug!(
                    "Deferring reliable send to {} (state={:?}, channel not open)",
                    node.0,
                    node_state
                );
                Ok(())
            }
            action @ (SendAction::Write | SendAction::FlushThenWrite) => {
                let dc = dc.ok_or_else(|| {
                    mistlib_core::error::MistError::Internal("Not connected".to_string())
                })?;
                if action == SendAction::FlushThenWrite {
                    peer.flush_send_queue_locked(node, &dc).await?;
                }
                peer.write_data_channel(node, &dc, &data, method).await
            }
            // A failed application send is not a connection transition.
            // The channel-close handler and sweeper own teardown; downgrading
            // Connected to Connecting here can hide this peer from cleanup.
            SendAction::Fail => Err(mistlib_core::error::MistError::Internal(
                "Not connected".to_string(),
            )),
        }
    }

    fn message_size_limit(&self, node: &NodeId) -> Option<u32> {
        Some(self.resolve_peer_and_effective_limit(node).1)
    }

    async fn broadcast(
        &self,
        data: Bytes,
        method: DeliveryMethod,
    ) -> mistlib_core::error::Result<()> {
        let nodes = self.get_connected_nodes();
        tracing::debug!("WasmWebRtcTransport: Broadcasting to {} nodes", nodes.len());
        for node in nodes {
            let _ = self.send(&node, data.clone(), method).await;
        }
        Ok(())
    }

    fn get_connection_state(&self, node: &NodeId) -> ConnectionState {
        self.connection_states
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(node)
            .cloned()
            .unwrap_or(ConnectionState::Disconnected)
    }

    async fn connect(&self, node: &NodeId) -> mistlib_core::error::Result<()> {
        self.connect_with_policy(node, false).await
    }

    async fn disconnect(&self, node: &NodeId) -> mistlib_core::error::Result<()> {
        self.cleanup_peer_connection(node, true, IsolationRecovery::Schedule);
        self.pair_backoff.lock().unwrap().connected(node);
        Ok(())
    }

    async fn suspect_disconnected(&self, node: &NodeId) -> mistlib_core::error::Result<()> {
        if !self.mark_suspect_disconnected(node) {
            tracing::debug!(
                "[CS] ignored suspect-disconnected for {} (not Connected, or already in grace)",
                node.0
            );
        }
        Ok(())
    }

    async fn clear_suspect(&self, node: &NodeId) -> mistlib_core::error::Result<()> {
        if !self.cancel_suspect_grace(node) {
            tracing::debug!(
                "[CS] ignored clear-suspect for {} (no liveness-suspect grace active)",
                node.0
            );
        }
        Ok(())
    }

    // RunningContext holds a dyn Transport. Its connected-only default
    // would hide pending attempts from the topology's connection budget.
    fn get_active_connection_states(&self) -> Vec<(NodeId, ConnectionState)> {
        WasmWebRtcTransport::get_active_connection_states(self)
    }

    fn get_connected_nodes(&self) -> Vec<NodeId> {
        // Diagnose re-entry before wasm's no_threads RwLock aborts. Keep the
        // normal read below in every build: never silently skip notifications.
        #[cfg(debug_assertions)]
        if matches!(
            self.connection_states.try_read(),
            Err(std::sync::TryLockError::WouldBlock)
        ) {
            tracing::error!(
                "get_connected_nodes re-entered while connection_states is write-locked"
            );
        }
        let states = self
            .connection_states
            .read()
            .unwrap_or_else(|e| e.into_inner());
        states
            .iter()
            .filter(|(_, &s)| s == ConnectionState::Connected)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl SignalingHandler for WasmWebRtcTransport {
    async fn handle_message(&self, msg: MessageContent) -> mistlib_core::error::Result<()> {
        let data = match msg {
            MessageContent::Data(d) => d,
            _ => return Ok(()),
        };

        let current_room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !data.room_id.is_empty() && data.room_id != current_room_id {
            tracing::warn!(
                "WasmWebRtcTransport: ignore signaling from different room_id {} (current={})",
                data.room_id,
                current_room_id
            );
            return Ok(());
        }

        match data.signaling_type {
            SignalingType::Offer => {
                tracing::info!("Received Offer from: {}", data.sender_id.0);
                let (payload, transaction_id, duplicate) =
                    self.negotiation_payload(&data.sender_id, data.data);
                if duplicate {
                    if let Some(id) = transaction_id {
                        self.acknowledge_negotiation(data.sender_id.clone(), id);
                    }
                    return Ok(());
                }
                let applied = self.handle_offer(data.sender_id.clone(), payload).await?;
                if applied {
                    if let Some(id) = transaction_id {
                        self.acknowledge_negotiation(data.sender_id.clone(), id);
                    }
                }
            }
            SignalingType::Answer => {
                tracing::info!("Received Answer from: {}", data.sender_id.0);
                let (answer_payload, transaction_id, duplicate) =
                    self.negotiation_payload(&data.sender_id, data.data);
                if duplicate {
                    if let Some(id) = transaction_id {
                        self.acknowledge_negotiation(data.sender_id.clone(), id);
                    }
                    return Ok(());
                }
                let mut answer_applied = false;
                let peer = {
                    let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
                    peers.get(&data.sender_id).cloned()
                };
                if let Some(peer) = peer {
                    // Keep the state check and application atomic with other
                    // negotiation steps, including the other signaling path.
                    let _negotiating = peer.negotiating.lock().await;
                    let sdp = sdp_from_signaling_payload(&answer_payload);
                    if peer.pc.signaling_state() == RtcSignalingState::Stable {
                        if let Some(applied) = peer.pc.remote_description() {
                            let (matches_applied, exact_duplicate) = peer
                                .applied_answer_sdp
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_deref()
                                .map(|original| {
                                    (
                                        answer_sdp::same_negotiation(original, &sdp),
                                        original == sdp,
                                    )
                                })
                                .unwrap_or_default();
                            if applied.type_() == RtcSdpType::Answer && matches_applied {
                                // Chrome includes already trickled candidates in
                                // remoteDescription. Feed only new additions via
                                // the normal candidate path, retaining m-line/MID.
                                let candidates = if exact_duplicate {
                                    Vec::new()
                                } else {
                                    answer_sdp::new_candidates(&applied.sdp(), &sdp)
                                };
                                for candidate in candidates {
                                    let payload = serde_json::json!({
                                        "candidate": candidate.candidate,
                                        "sdpMid": candidate.sdp_mid,
                                        "sdpMLineIndex": candidate.sdp_m_line_index,
                                    })
                                    .to_string();
                                    match parse_and_add_candidate(&data.sender_id, &peer, &payload) {
                                        Ok(promise) => {
                                            // Settle before releasing the negotiation lock,
                                            // so a concurrent resend sees this candidate.
                                            let _ = JsFuture::from(promise).await;
                                        }
                                        Err(err) => tracing::warn!("failed to parse re-delivered answer candidate for {}: {:?}", data.sender_id.0, err),
                                    }
                                }
                                if let Some(id) = transaction_id {
                                    self.acknowledge_negotiation(data.sender_id.clone(), id);
                                }
                                return Ok(());
                            }
                        }
                    }
                    if peer.pc.signaling_state() != RtcSignalingState::HaveLocalOffer {
                        return Err(mistlib_core::error::MistError::Internal(format!(
                            "Answer precondition failed: signaling_state={:?} for {}; no matching applied answer (excluding ICE candidate lines)",
                            peer.pc.signaling_state(),
                            data.sender_id.0
                        )));
                    }

                    // Stale-answer guard: a duplicate/late answer for a
                    // *previous* local offer can still arrive after we've
                    // already replaced that offer with a newer one (e.g. a
                    // publish/unpublish triggered a fresh renegotiation while
                    // an earlier offer's answer was still in flight). Its
                    // m-line count/order then no longer matches our current
                    // local offer, and handing it to
                    // `set_remote_description` gets it rejected by Chrome
                    // with "The order of m-lines in answer doesn't match
                    // order in offer" -- at which point the old code below
                    // would roll back to `Stable` on that failure, discarding
                    // our own still-valid in-flight offer. When the genuine
                    // answer to *that* offer then arrives, signaling is
                    // already `Stable` instead of `HaveLocalOffer`, so it's
                    // rejected too and the negotiation change (e.g. a track
                    // publish) is silently lost until some later recovery
                    // event happens to renegotiate. Comparing signatures
                    // up front catches this before it ever reaches
                    // `set_remote_description`, so the live offer's
                    // `HaveLocalOffer` state is left untouched for the
                    // genuine answer to apply to.
                    if let Some(local_desc) = peer.pc.local_description() {
                        let local_sig = mline_signature(&local_desc.sdp());
                        let answer_sig = mline_signature(&sdp);
                        if local_sig != answer_sig {
                            tracing::warn!(
                                "Ignoring stale answer from {} (m-line signature {:?} does not match local offer {:?})",
                                data.sender_id.0,
                                answer_sig,
                                local_sig
                            );
                            peer.needs_track_reconcile.store(true, Ordering::SeqCst);
                            return Ok(());
                        }
                    }

                    let sdp_init = RtcSessionDescriptionInit::new(RtcSdpType::Answer);
                    sdp_init.set_sdp(&sdp);
                    if let Err(e) = JsFuture::from(peer.pc.set_remote_description(&sdp_init)).await
                    {
                        // A malformed/rejected answer would otherwise leave
                        // this peer stuck at HaveLocalOffer forever (our own
                        // offer was already applied by `renegotiate_peer`/
                        // `trigger_ice_restart`) -- roll back to Stable, same
                        // as `renegotiate_peer`/`apply_offer_in_place` already
                        // do on their own failure paths, so this peer isn't
                        // wedged rejecting every later negotiation attempt.
                        rollback_to_stable_on_failure(&peer, &data.sender_id, &current_room_id)
                            .await;
                        return Err(mistlib_core::error::MistError::Internal(format!("{:?}", e)));
                    }
                    peer.prune_remote_tracks();
                    self.reapply_peer_track_encodings(&data.sender_id);
                    *peer
                        .applied_answer_sdp
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(sdp);
                    peer.unordered_capability.accept_remote(
                        serde_json::from_str::<NegotiationEnvelope>(&answer_payload)
                            .ok()
                            .and_then(|e| e.reliable_unordered),
                    );
                    self.open_reliable_unordered(&data.sender_id, &peer);
                    answer_applied = true;
                    self.apply_pending_candidates(&data.sender_id, &peer);
                    self.spawn_connectivity_watchdog_if_needed(&data.sender_id, &peer);

                    // Offerer-side settle-point: applying the remote's answer
                    // just returned signaling to `Stable`, completing the
                    // offer round-trip `renegotiate_peer`/`trigger_ice_restart`
                    // started. Drain `needs_track_reconcile` here, same as
                    // `apply_offer_in_place` does on the answerer side, so
                    // the invariant is "every successful negotiation
                    // settlement consumes the flag". Without this drain, a
                    // publish/unpublish deferred *while our offer was in
                    // flight* (its renegotiation rejected with "signaling
                    // state is not stable") could wait forever: the
                    // ICE-Connected trigger is edge-triggered and may have
                    // already fired before the flag was set (a publish racing
                    // a peer bounce -- exactly the screen-switch-during-
                    // reconnect case), and a healthy remote may never send
                    // another offer of its own. Spawned rather than awaited
                    // so `handle_message` isn't blocked on a fresh offer
                    // round-trip (`reconcile_peer_tracks` ->
                    // `renegotiate_peer` takes `Peer::negotiating` and does
                    // its own signaling I/O).
                    if peer
                        .needs_track_reconcile
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                    {
                        let remote_id = data.sender_id.clone();
                        let room_id = current_room_id.clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            let Some(transport) = crate::app::session_webrtc(&room_id) else {
                                return;
                            };
                            transport.reconcile_peer_tracks(&remote_id).await;
                        });
                    }
                }
                if answer_applied {
                    if let Some(id) = transaction_id {
                        self.acknowledge_negotiation(data.sender_id.clone(), id);
                    }
                }
            }
            SignalingType::Candidate => {
                tracing::info!("Received Candidate from: {}", data.sender_id.0);
                self.handle_candidate_signal(&data.sender_id, data.data);
            }
            SignalingType::Candidates => {
                tracing::info!("Received Candidates from: {}", data.sender_id.0);
                if let Ok(candidates) = serde_json::from_str::<Vec<String>>(&data.data) {
                    for candidate in candidates {
                        self.handle_candidate_signal(&data.sender_id, candidate);
                    }
                }
            }
            SignalingType::CandidateAck => match serde_json::from_str::<CandidateAck>(&data.data) {
                Ok(ack) => {
                    let removed = self
                        .candidate_delivery
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .acknowledge(&data.sender_id, &ack);
                    tracing::debug!(
                        "Received candidate ACK from {} generation={} mask={:#018x} removed={}",
                        data.sender_id.0,
                        ack.generation,
                        ack.mask,
                        removed
                    );
                }
                Err(error) => {
                    tracing::warn!("Invalid candidate ACK from {}: {}", data.sender_id.0, error)
                }
            },
            SignalingType::NegotiationAck => {
                match serde_json::from_str::<NegotiationAck>(&data.data) {
                    Ok(ack) => {
                        let removed = self
                            .negotiation_delivery
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .acknowledge(&data.sender_id, ack.id);
                        tracing::debug!(
                            "Received negotiation ACK from {} id={:016x} removed={}",
                            data.sender_id.0,
                            ack.id,
                            removed
                        );
                    }
                    Err(error) => tracing::warn!(
                        "Invalid negotiation ACK from {}: {}",
                        data.sender_id.0,
                        error
                    ),
                }
            }
            // ICE+QUIC is native-only; a browser never announces `iq1`, so
            // well-behaved peers never send these here. Ignore stray ones.
            SignalingType::IceQuicOffer | SignalingType::IceQuicAnswer => {
                tracing::debug!(
                    "Ignoring native-only {:?} from {}",
                    data.signaling_type,
                    data.sender_id.0
                );
            }
            SignalingType::Request => {
                tracing::info!("Received Request from: {}", data.sender_id.0);
                if self.local_node_id != data.sender_id && self.local_node_id.0 < data.sender_id.0 {
                    // Keep the same shape as native: do not tear down healthy or
                    // actively-watched sessions on Request; stale remnants are
                    // cleaned before reconnecting.
                    let (action, restarted_epoch) = self.request_action_for(&data.sender_id);
                    match action {
                        RequestAction::Ignore => {
                            tracing::info!(
                                "Ignoring Request from {} because an active session already exists",
                                data.sender_id.0
                            );
                            return Ok(());
                        }
                        RequestAction::CleanupAndConnect => {
                            tracing::info!(
                                "Resetting stale peer state before reconnect: {}",
                                data.sender_id.0
                            );
                            // Skip: `connect()` runs immediately below, so this
                            // is not a genuine isolation -- see
                            // `IsolationRecovery`'s doc.
                            self.cleanup_peer_connection(
                                &data.sender_id,
                                true,
                                IsolationRecovery::Skip,
                            );
                        }
                        RequestAction::Connect => {}
                    }

                    tracing::info!("Initiating connect to: {}", data.sender_id.0);
                    let connected = self
                        .connect_with_policy(&data.sender_id, true)
                        .await
                        .is_ok();
                    // If this reconnect was restart-driven, stamp the epoch
                    // it was built for once the connection actually succeeds
                    // -- see `peer_epochs`' field doc.
                    if connected {
                        if let Some(epoch) = restarted_epoch {
                            self.peer_epochs
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(data.sender_id.clone(), epoch);
                        }
                    }
                }
            }
            SignalingType::Rejoin => {
                // Locally synthesized by the signaling layer, never sent over
                // the wire (`SignalingType::is_local_only`): it detected that
                // `data.sender_id`'s signaling identity rebound to a fresh
                // session (browser reload, process restart) and injects this
                // immediately ahead of that peer's real Offer/Request on this
                // same ordered stream. Carries no SDP -- `data.data` is the
                // restarted peer's new `joined_at` epoch (decimal unix
                // millis, "0" if unknown) instead, since `SignalingData` has
                // too many construction sites to add a dedicated field for
                // it.
                let epoch = data.data.parse::<u64>().unwrap_or(0);

                // Epoch-idempotency guard, checked before any teardown: a
                // duplicate or reordered-late `Rejoin` can carry an epoch we
                // have already rebuilt for (see `peer_epochs`' field doc for
                // why `restarted_peers` alone isn't enough to catch this). If
                // a peer is currently held for this sender AND we recorded it
                // as built for an epoch >= this one, tearing it down would
                // destroy a connection that is already the newest session --
                // exactly the kind of self-inflicted teardown that composed
                // with `schedule_isolation_recovery` into the livelock this
                // whole restart mechanism is here to avoid (see
                // `IsolationRecovery`'s doc). `epoch == 0` means unknown (the
                // legacy/unparseable case) -- that can never prove the
                // current peer is newer, so it must NOT skip the teardown.
                if epoch != 0 {
                    let peer_exists = {
                        let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
                        peers.contains_key(&data.sender_id)
                    };
                    if peer_exists {
                        let known_epoch = self
                            .peer_epochs
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&data.sender_id)
                            .copied();
                        if let Some(known_epoch) = known_epoch {
                            if known_epoch >= epoch {
                                tracing::info!(
                                    "Ignoring Rejoin from {} (epoch={}): current peer already built for session epoch {}",
                                    data.sender_id.0,
                                    epoch,
                                    known_epoch
                                );
                                return Ok(());
                            }
                        }
                    }
                }

                tracing::info!(
                    "Received Rejoin from {} (epoch={}); tearing down stale peer state",
                    data.sender_id.0,
                    epoch
                );

                // Tear down the stale peer synchronously (no `.await` in
                // `cleanup_peer_connection`) so the real Offer/Request right
                // behind this on the same ordered stream sees a clean slate.
                // The common cleanup deliberately clears every old per-peer
                // epoch/latch, so the new restart latch must be recorded
                // AFTER it returns rather than immediately erased by it.
                self.cleanup_peer_connection(&data.sender_id, true, IsolationRecovery::Skip);

                // Keep the restart until the next real Offer/Request consumes
                // it via `take_remote_restarted`. This forces replacement even
                // if browser/relay timing makes stale connection state appear
                // active again between the synthetic Rejoin and that message.
                {
                    let mut restarted = self
                        .restarted_peers
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    restarted
                        .entry(data.sender_id.clone())
                        .and_modify(|existing| *existing = (*existing).max(epoch))
                        .or_insert(epoch);
                }

                // No SDP to apply and no connection to initiate here -- the
                // peer's actual Offer/Request, arriving next, does that.
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod courtesy_failure_tests {
    use super::*;
    use wasm_bindgen_test::wasm_bindgen_test;
    use web_time::Duration;

    #[wasm_bindgen_test]
    fn grace_recovery_resets_other_pairs_only_when_isolated() {
        let first = NodeId("first".into());
        let other = NodeId("other".into());
        let failed = NodeId("failed".into());
        let states = RwLock::new(HashMap::from([(
            first.clone(),
            ConnectionState::Reconnecting,
        )]));
        let grace = RwLock::new(HashMap::from([(
            first.clone(),
            DisconnectGrace {
                started_at: Instant::now(),
                origin: GraceOrigin::LivenessSuspect,
            },
        )]));
        let policy = Mutex::new(mistlib_core::signaling::courtesy::PairBackoff::default());
        let now = Instant::now();
        for _ in 0..8 {
            policy.lock().unwrap().failed(&failed, now, 0.5);
        }
        assert!(cancel_suspect_grace(&first, &states, &grace, &policy));
        assert!(policy.lock().unwrap().remaining(&failed, now) <= Duration::from_secs(2));
        policy.lock().unwrap().failed(&failed, now, 0.5);
        let before = policy.lock().unwrap().remaining(&failed, now);
        assert_eq!(before, Duration::from_secs(3));
        states
            .write()
            .unwrap()
            .insert(other.clone(), ConnectionState::Reconnecting);
        grace.write().unwrap().insert(
            other.clone(),
            DisconnectGrace {
                started_at: Instant::now(),
                origin: GraceOrigin::LivenessSuspect,
            },
        );
        assert!(cancel_suspect_grace(&other, &states, &grace, &policy));
        assert!(!cancel_suspect_grace(&first, &states, &grace, &policy));
        assert_eq!(policy.lock().unwrap().remaining(&failed, now), before);
    }

    #[wasm_bindgen_test]
    fn pc_generation_counts_failure_once_and_intentional_close_suppresses_it() {
        let node = NodeId("peer".into());
        let mut peer = Peer::new(RtcPeerConnection::new().unwrap());
        let policy = Arc::new(Mutex::new(
            mistlib_core::signaling::courtesy::PairBackoff::default(),
        ));
        peer.pair_backoff = policy.clone();
        peer.record_failure(&node); // ICE Failed
        peer.record_failure(&node); // cleanup/DC onclose for the same PC
        let remaining = policy.lock().unwrap().remaining(&node, Instant::now());
        assert!(remaining <= std::time::Duration::from_millis(3600));
        assert!(remaining >= std::time::Duration::from_secs(2));
        peer.close_all(&node);
        peer.record_failure(&node);
        let intentional = Peer::new(RtcPeerConnection::new().unwrap());
        intentional.close_all(&node); // takeover/replacement/explicit disconnect
        intentional.record_failure(&node);
        assert!(intentional.pair_backoff.lock().unwrap().nodes().is_empty());
    }
}

impl WasmWebRtcTransport {
    async fn connect_with_policy(
        &self,
        node: &NodeId,
        response: bool,
    ) -> mistlib_core::error::Result<()> {
        if !self.signaler.peer_protocol(node).can_connect() {
            return Ok(());
        }
        if !self.pair_backoff.lock().unwrap().can_initiate(
            node,
            web_time::Instant::now(),
            self.signaler.has_overlay_route(node),
            response,
        ) {
            tracing::debug!("[PairBackoff] action=wait node={node} reason=admission");
            return Ok(());
        }
        tracing::info!("Connecting to peer: {}", node.0);

        {
            let states = self
                .connection_states
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(state) = states.get(node) {
                if matches!(
                    *state,
                    ConnectionState::Connecting
                        | ConnectionState::Connected
                        | ConnectionState::Reconnecting
                ) {
                    return Ok(());
                }
            }

            let max = self.max_connections.load(Ordering::Relaxed) as usize;
            let current = states
                .values()
                .filter(|&&s| {
                    matches!(
                        s,
                        ConnectionState::Connected
                            | ConnectionState::Connecting
                            | ConnectionState::Reconnecting
                    )
                })
                .count();
            if current >= max {
                return Ok(());
            }
        }

        {
            let mut states = self
                .connection_states
                .write()
                .unwrap_or_else(|e| e.into_inner());
            states.insert(node.clone(), ConnectionState::Connecting);
        }

        let attempt_id = self
            .next_connection_attempt_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        {
            let mut attempts = self
                .connection_attempt_ids
                .write()
                .unwrap_or_else(|e| e.into_inner());
            attempts.insert(node.clone(), attempt_id);
        }

        let peer = self.create_pc(node.clone()).map_err(|e| {
            // Without this the peer would count as connecting forever in a
            // browser that cannot create peer connections.
            self.cleanup_peer_connection(node, true, IsolationRecovery::Skip);
            mistlib_core::error::MistError::Internal(format!("{:?}", e))
        })?;

        peer.unordered_capability.set_initial_offerer();
        let dc_init = RtcDataChannelInit::new();
        dc_init.set_ordered(true);
        let reliable = peer
            .pc
            .create_data_channel_with_data_channel_dict("reliable", &dc_init);
        {
            let mut channels = peer.channels.write().unwrap_or_else(|e| e.into_inner());
            channels.insert(DeliveryMethod::ReliableOrdered, reliable.clone());
        }
        let unreliable_ordered_init = RtcDataChannelInit::new();
        unreliable_ordered_init.set_ordered(true);
        unreliable_ordered_init.set_max_retransmits(0);
        let unreliable_ordered = peer.pc.create_data_channel_with_data_channel_dict(
            "unreliable-ordered",
            &unreliable_ordered_init,
        );
        {
            let mut channels = peer.channels.write().unwrap_or_else(|e| e.into_inner());
            channels.insert(
                DeliveryMethod::UnreliableOrdered,
                unreliable_ordered.clone(),
            );
        }

        let unreliable_init = RtcDataChannelInit::new();
        unreliable_init.set_ordered(false);
        unreliable_init.set_max_retransmits(0);
        let unreliable = peer
            .pc
            .create_data_channel_with_data_channel_dict("unreliable", &unreliable_init);
        {
            let mut channels = peer.channels.write().unwrap_or_else(|e| e.into_inner());
            channels.insert(DeliveryMethod::Unreliable, unreliable.clone());
        }
        let room_id = self
            .room_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        Peer::setup_dc_handlers(
            reliable,
            DeliveryMethod::ReliableOrdered,
            peer.clone(),
            self.event_handler.clone(),
            node.clone(),
            room_id.clone(),
            self.connection_states.clone(),
            self.disconnected_since.clone(),
            self.peers.clone(),
            self.peer_senders.clone(),
            self.pending_candidates.clone(),
            self.max_message_bytes.load(Ordering::Relaxed),
        );

        Peer::setup_dc_handlers(
            unreliable_ordered,
            DeliveryMethod::UnreliableOrdered,
            peer.clone(),
            self.event_handler.clone(),
            node.clone(),
            room_id.clone(),
            self.connection_states.clone(),
            self.disconnected_since.clone(),
            self.peers.clone(),
            self.peer_senders.clone(),
            self.pending_candidates.clone(),
            self.max_message_bytes.load(Ordering::Relaxed),
        );

        Peer::setup_dc_handlers(
            unreliable,
            DeliveryMethod::Unreliable,
            peer.clone(),
            self.event_handler.clone(),
            node.clone(),
            room_id,
            self.connection_states.clone(),
            self.disconnected_since.clone(),
            self.peers.clone(),
            self.peer_senders.clone(),
            self.pending_candidates.clone(),
            self.max_message_bytes.load(Ordering::Relaxed),
        );

        // Close any peer this displaces, same as `handle_offer` does at its
        // own `peers.insert` -- without this, an orphaned old
        // `RTCPeerConnection` is simply dropped from the map while its
        // handlers (installed via `Peer::setup_handlers`, which uses
        // `Closure::forget()` and so is never actually detached just because
        // the `Arc<Peer>` is no longer referenced here) are still live. If
        // that old connection's `oniceconnectionstatechange` fires later
        // (e.g. it was already failing when this `connect()` call started),
        // its handler does `peers.remove(&remote_id)` unconditionally -- which
        // would silently delete the *new*, working connection just inserted
        // below, not the dead one that fired the event.
        let old_peer = {
            let mut peers = self.peers.write().unwrap_or_else(|e| e.into_inner());
            peers.insert(node.clone(), peer.clone())
        };
        if let Some(old_peer) = old_peer {
            let room = self
                .room_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            crate::app::reset_storage_senders(&room, node);
            old_peer.close_all(node);
        }

        self.spawn_initial_connection_watchdog(node.clone(), attempt_id, peer.clone());

        if let Err(e) = self.renegotiate_peer(node, &peer).await {
            self.cleanup_peer_connection(node, true, IsolationRecovery::Schedule);
            return Err(e);
        }

        Ok(())
    }
}
