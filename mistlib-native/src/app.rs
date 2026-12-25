use bytes::Bytes;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::mpsc;
use tracing_subscriber::{prelude::*, EnvFilter};

use crate::engine::*;
use mistlib_core::action::OverlayAction;
use mistlib_core::config::Config;
use mistlib_core::layers::L0Engine;
use mistlib_core::node_identity::{NodeIdentity, NodeSigner, SIGNATURE_LEN};
use mistlib_core::signaling::Signaler;
use mistlib_core::transport::Transport;
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

pub use mistlib_core::types::{
    DELIVERY_RELIABLE, DELIVERY_RELIABLE_UNORDERED, DELIVERY_UNRELIABLE,
    DELIVERY_UNRELIABLE_ORDERED,
};

#[derive(Clone)]
struct SendRequest {
    /// `None` = roomless (auto-routed per SPEC-15 rule 5/broadcast to all
    /// sessions); `Some(room_id)` = scoped to exactly that room's session.
    room: Option<String>,
    target_node: NodeId,
    bytes: Bytes,
    delivery: DeliveryMethod,
}

#[derive(Clone, Copy)]
struct PositionUpdate {
    x: f32,
    y: f32,
    z: f32,
}

static SEND_QUEUE: LazyLock<Mutex<Option<mpsc::Sender<SendRequest>>>> =
    LazyLock::new(|| Mutex::new(None));

static STATS_CACHE: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new("{}".to_string()));
static STATS_WORKER_STARTED: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));
/// Roomless `update_position`: applies to every active session (SPEC-15 rule 6).
static POSITION_CACHE: LazyLock<Mutex<Option<PositionUpdate>>> = LazyLock::new(|| Mutex::new(None));
/// `update_position_in_room`: only the named room's session. Both caches are
/// drained by the same `position_worker` on the same interval.
static POSITION_CACHE_BY_ROOM: LazyLock<Mutex<HashMap<String, PositionUpdate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static POSITION_WORKER_STARTED: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

pub static INIT_LOG: LazyLock<()> = LazyLock::new(|| {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("off"));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(ExternalLogLayer)
        .try_init();
});

pub fn join_room(room_id: String) {
    ENGINE.l0.join_room(room_id);
}

pub fn init_and_join(id: String, signaling_url: String, room_id: String) {
    init(id, signaling_url);
    join_room(room_id);
}

struct FnSigner<F>(F);

#[async_trait::async_trait]
impl<F> NodeSigner for FnSigner<F>
where
    F: Fn(&[u8]) -> Option<[u8; SIGNATURE_LEN]> + Send + Sync,
{
    async fn sign(&self, message: &[u8]) -> mistlib_core::Result<[u8; SIGNATURE_LEN]> {
        (self.0)(message).ok_or_else(|| {
            mistlib_core::MistError::Signaling("the node signer returned no signature".into())
        })
    }
}

/// Sets the Ed25519 key behind a node ID from
/// [`node_id_for_public_key`](mistlib_core::node_identity::node_id_for_public_key),
/// and returns that ID. `sign` returns the signature of the exact bytes; it runs
/// on library threads, possibly several at once, and should return quickly.
/// Applies to rooms joined afterwards.
pub fn set_node_identity<F>(public_key: &[u8], sign: F) -> mistlib_core::Result<NodeId>
where
    F: Fn(&[u8]) -> Option<[u8; SIGNATURE_LEN]> + Send + Sync + 'static,
{
    let identity = NodeIdentity::new(public_key, Arc::new(FnSigner(sign)))?;
    let node_id = identity.node_id();
    *ENGINE.node_identity.lock().unwrap() = Some(Arc::new(identity));
    Ok(node_id)
}

/// Forgets the key set by [`set_node_identity`], for rooms joined afterwards.
pub fn clear_node_identity() {
    *ENGINE.node_identity.lock().unwrap() = None;
}

/// Replaces the log callback. When this returns, the previous callback is no
/// longer running on another thread and will not be called again, so the host
/// may free it. See [`clear_log_callback`].
pub fn register_log_callback(cb: LogCallback) {
    ENGINE.log_callback.set(Some(cb));
}

/// Unregisters the log callback, with the guarantee of [`register_log_callback`].
pub fn clear_log_callback() {
    ENGINE.log_callback.set(None);
}

/// Replaces the event callback. When this returns, the previous callback is
/// no longer running on another thread and will not be called again, so the
/// host may free it. See [`clear_event_callback`].
pub fn register_event_callback(cb: EventCallback) {
    ENGINE.global_callback.set(Some(cb));
}

/// Unregisters the event callback, with the guarantee of [`register_event_callback`].
pub fn clear_event_callback() {
    ENGINE.global_callback.set(None);
}

/// v2 callback: same events as `register_event_callback`, tagged with the
/// room_id they occurred in. Both fire if both are registered (SPEC-15 rule 7).
/// Replacement has the same guarantee as `register_event_callback`.
pub fn register_event_callback_v2(cb: EventCallbackV2) {
    ENGINE.global_callback_v2.set(Some(cb));
}

/// Unregisters the v2 event callback, with the guarantee of [`register_event_callback`].
pub fn clear_event_callback_v2() {
    ENGINE.global_callback_v2.set(None);
}

/// v3 callback: same events as `register_event_callback_v2`, plus the
/// neighbour each message came through and whether its sender is verified (see
/// [`HostEvent`]). All registered versions fire. Replacement has the same
/// guarantee as `register_event_callback`.
pub fn register_event_callback_v3(cb: EventCallbackV3) {
    ENGINE.global_callback_v3.set(Some(cb));
}

/// Unregisters the v3 event callback, with the guarantee of [`register_event_callback`].
pub fn clear_event_callback_v3() {
    ENGINE.global_callback_v3.set(None);
}

/// Rust counterpart of [`register_event_callback_v3`]. Independent of
/// [`register_raw_handler`]; both fire if both are registered.
pub fn register_host_event_handler<F>(handler: F)
where
    F: Fn(&HostEvent) + Send + Sync + 'static,
{
    *ENGINE.rust_host_event_callback.lock().unwrap() = Some(Arc::new(handler));
}

pub fn clear_host_event_handler() {
    *ENGINE.rust_host_event_callback.lock().unwrap() = None;
}

/// The `String` is the claimed sender. Use [`register_host_event_handler`] to
/// also learn the room, the neighbour and whether the sender is verified.
pub fn register_raw_handler<F>(handler: F)
where
    F: Fn(u32, String, Vec<u8>) + Send + Sync + 'static,
{
    let mut callback = ENGINE.rust_event_callback.lock().unwrap();
    *callback = Some(Arc::new(handler));
}

pub fn clear_raw_handler() {
    let mut callback = ENGINE.rust_event_callback.lock().unwrap();
    *callback = None;
}

/// Register a receiver for remote WebRTC media tracks (audio/video) arriving
/// from peers, across all rooms. Session transports created afterward (each
/// `join_room*` makes one) inherit the handler at construction; sessions
/// already running are wired immediately -- but only their peers connected
/// *after* this call get the per-peer `on_track` hookup, so register before
/// the peers expected to carry media appear.
///
/// Like the other sync app functions this blocks on the engine runtime and
/// must not be called from a tokio worker thread.
pub fn register_media_track_handler(
    tx: mpsc::UnboundedSender<crate::transports::webrtc::MediaTrackEvent>,
) -> crate::error::Result<()> {
    ENGINE
        .runtime
        .block_on(register_media_track_handler_async(tx))
}

/// Async variant of [`register_media_track_handler`]; safe to await anywhere.
pub async fn register_media_track_handler_async(
    tx: mpsc::UnboundedSender<crate::transports::webrtc::MediaTrackEvent>,
) -> crate::error::Result<()> {
    *crate::transports::webrtc::GLOBAL_MEDIA_TX.lock().unwrap() = Some(tx.clone());
    for (_, ctx) in ENGINE.sessions_snapshot().await {
        if let Some(transport) = ctx.link_selector.as_ref() {
            transport.set_media_track_handler(tx.clone());
        }
    }
    Ok(())
}

/// Publishes a local media track into `room_id`'s room: every peer already
/// connected there gets it attached (with renegotiation), and every peer
/// that joins the room afterward gets it automatically -- no further action
/// needed as new peers arrive. This is the cascade/SFU building block: a
/// native app (e.g. mistl) that received a track from one peer -- such as a
/// VRChat screen share relayed over tc-chat -- can re-publish it here so
/// every other peer in the room receives it too, without each of them
/// needing a direct connection back to the original source. Mirrors
/// `mistlib-wasm`'s `publish_local_track` app-level API
/// (`mistlib-wasm/src/app/media.rs`), scoped to a single room instead of
/// fanning out over every joined room (native sessions are already
/// independent `WebRtcTransport`s per room, so there is no roomless-track
/// concept to preserve here).
///
/// Errors if `room_id` isn't currently joined, or if its session has no
/// WebRTC transport (e.g. a signaling-only session).
pub async fn publish_local_track(
    room_id: &str,
    track: Arc<TrackLocalStaticRTP>,
) -> crate::error::Result<()> {
    let transport = resolve_room_webrtc_transport(room_id).await?;
    transport.publish_local_track(track).await
}

/// Reverses [`publish_local_track`] for `room_id`. See its docs for the
/// cascade/SFU use case this pair of functions supports.
pub async fn unpublish_local_track(
    room_id: &str,
    track: Arc<TrackLocalStaticRTP>,
) -> crate::error::Result<()> {
    let transport = resolve_room_webrtc_transport(room_id).await?;
    transport.unpublish_local_track(track).await
}

/// Registers (or replaces) a local track in `room_id` without publishing it,
/// so its audience can be set before the first [`publish_local_track`].
pub async fn register_local_track(
    room_id: &str,
    track: Arc<TrackLocalStaticRTP>,
) -> crate::error::Result<()> {
    let transport = resolve_room_webrtc_transport(room_id).await?;
    transport.register_local_track(track).await
}

/// Limits a registered or published track to the peers in `nodes` (`None` =
/// every peer, the default; `Some([])` = nobody). Peers that leave the
/// audience lose the track (their remote side sees it removed), peers that
/// join it get it, and peers connecting later are checked against it. Errors
/// for an unknown track id or a room that isn't joined.
pub async fn set_local_track_audience(
    room_id: &str,
    track_id: &str,
    nodes: Option<Vec<NodeId>>,
) -> crate::error::Result<()> {
    let transport = resolve_room_webrtc_transport(room_id).await?;
    transport.set_local_track_audience(track_id, nodes).await
}

/// Blocking form of [`set_local_track_audience`] for the C ABI; like the other
/// sync app functions it must not be called from a tokio worker thread.
pub fn set_local_track_audience_blocking(
    room_id: &str,
    track_id: &str,
    nodes: Option<Vec<NodeId>>,
) -> crate::error::Result<()> {
    ENGINE
        .runtime
        .block_on(set_local_track_audience(room_id, track_id, nodes))
}

/// Writes one RTP packet of the published local track `track_id` in
/// `room_id` to every peer in its audience: WebRTC peers through the track
/// (same as `track.write_rtp`), and peers carried by the ICE+QUIC link
/// (`webrtc.iceQuic`) as QUIC DATAGRAMs. Use this instead of writing to the
/// `TrackLocalStaticRTP` directly so ICE+QUIC peers receive media too.
pub async fn write_local_rtp(
    room_id: &str,
    track_id: &str,
    packet: &webrtc::rtp::packet::Packet,
) -> crate::error::Result<()> {
    let transport = resolve_room_webrtc_transport(room_id).await?;
    transport.write_local_rtp(track_id, packet).await
}

/// Receives RTP packets from peers carried by the ICE+QUIC link (one
/// [`crate::MediaPacketEvent`] per packet). WebRTC peers keep delivering
/// tracks through [`register_media_track_handler`].
pub fn register_media_packet_handler(
    tx: mpsc::UnboundedSender<crate::transports::MediaPacketEvent>,
) {
    *crate::transports::media_packet::GLOBAL_MEDIA_PACKET_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(tx);
}

/// Requests a keyframe for an active remote video track. A legacy iq1 peer returns an error.
pub async fn request_keyframe(
    room_id: &str,
    remote_node_id: &NodeId,
    track_id: &str,
) -> crate::Result<()> {
    resolve_room_webrtc_transport(room_id)
        .await?
        .request_keyframe(remote_node_id, track_id)
        .await
}

/// Blocking form of [`request_keyframe`] for callers outside a Tokio runtime.
pub fn request_keyframe_blocking(
    room_id: &str,
    remote_node_id: &NodeId,
    track_id: &str,
) -> crate::Result<()> {
    ENGINE
        .runtime
        .block_on(request_keyframe(room_id, remote_node_id, track_id))
}

/// Receives keyframe requests for published tracks across all rooms.
/// Registering enables mistlib's RTCP reader on each published WebRTC video sender;
/// do not independently read RTCP from those senders. Requests coalesce per
/// room/peer/track for 250 ms; full queues drop events (counted in stats).
pub fn register_media_feedback_handler(tx: mpsc::Sender<crate::MediaFeedbackEvent>) {
    crate::transports::media_packet::FEEDBACK.send_replace(Some(tx));
}

/// Receives ends of remote iq1 publications across all rooms. A full queue
/// drops events (counted in stats); apps should also use an inactivity timeout.
/// Packet and end channels are not mutually ordered; see [`crate::MediaPacketEvent`].
pub fn register_media_track_ended_handler(tx: mpsc::Sender<crate::MediaTrackEnded>) {
    *crate::transports::media_packet::ENDED.lock().unwrap() = Some(tx);
}

/// Unpublishes and forgets `track_id` in `room_id`; its audience is cleared.
pub async fn remove_local_track(room_id: &str, track_id: &str) -> crate::error::Result<()> {
    let transport = resolve_room_webrtc_transport(room_id).await?;
    transport.remove_local_track(track_id).await
}

async fn resolve_room_webrtc_transport(
    room_id: &str,
) -> crate::error::Result<Arc<crate::transports::LinkSelector>> {
    let ctx = ENGINE.get_session(room_id).await.ok_or_else(|| {
        crate::error::MistError::Internal(format!("room '{room_id}' is not joined"))
    })?;
    ctx.link_selector.clone().ok_or_else(|| {
        crate::error::MistError::Internal(format!("room '{room_id}' has no WebRTC transport"))
    })
}

pub fn init(id: String, signaling_url: String) {
    *INIT_LOG;
    tracing::info!("mistlib::init called");

    let local_id = NodeId(id);
    ENGINE.l0.initialize(local_id, signaling_url);
    ensure_send_worker();
    ensure_stats_worker();
}

fn config_from_json(data: &str) -> Option<Config> {
    let mut config = if let Ok(config) = serde_json::from_str::<Config>(data) {
        config
    } else {
        let mut config = ENGINE.l0.get_config();
        if let Err(err) = config.update_from_json(data) {
            tracing::error!("config_from_json: update_from_json failed: {err}");
            return None;
        }
        config
    };

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(data) {
        if let Some(url) = value.get("signalingUrl").and_then(|v| v.as_str()) {
            config.signaling_url = url.to_string();
        }
    }

    config.validate_nd_rooms().ok()?;
    config.local_link.validate().ok()?;
    config.validate_signaling().then_some(config)
}

pub fn init_with_config(id: String, data: &[u8]) -> bool {
    *INIT_LOG;
    tracing::info!("mistlib::init_with_config called");

    let Ok(json_str) = std::str::from_utf8(data) else {
        tracing::warn!("init_with_config ignored non-UTF-8 config JSON");
        return false;
    };
    let Some(config) = config_from_json(json_str) else {
        tracing::warn!("init_with_config ignored invalid config JSON");
        return false;
    };
    let signaling_url = config.signaling_url.clone();

    crate::config::warn_ice_url_problems(&config.webrtc.ice_servers);
    crate::config::warn_missing_qmux(config.webrtc.qmux);
    ENGINE.l0.set_config(config);
    ENGINE.l0.initialize(NodeId(id), signaling_url);
    crate::transports::local_link::apply_config(&ENGINE.config.lock().unwrap());
    ensure_send_worker();
    ensure_stats_worker();
    true
}

pub fn leave_all_rooms() {
    ENGINE.l0.leave_room();
}

/// Deprecated name since 0.7.0: use `leave_all_rooms`.
pub fn leave_room() {
    leave_all_rooms();
}

/// Leaves only `room_id`, leaving every other active room untouched.
pub fn leave_room_id(room_id: String) {
    ENGINE.l0.leave_room_id(room_id);
}

pub fn shutdown() {
    crate::transports::local_link::stop();
    leave_all_rooms();
}

pub fn update_position(x: f32, y: f32, z: f32) {
    {
        let mut cache = POSITION_CACHE.lock().unwrap();
        *cache = Some(PositionUpdate { x, y, z });
    }

    ensure_position_worker();
}

/// Room-scoped `update_position`: only `room_id`'s session sees it.
pub fn update_position_in_room(room_id: String, x: f32, y: f32, z: f32) {
    if ENGINE
        .get_session_sync(&room_id)
        .is_some_and(|ctx| ctx.nd().is_some())
    {
        return;
    }
    {
        let mut cache = POSITION_CACHE_BY_ROOM.lock().unwrap();
        cache.insert(room_id, PositionUpdate { x, y, z });
    }

    ensure_position_worker();
}

/// Validate and coalesce on the session itself so a leave/rejoin cannot
/// deliver a pending array to another room or another generation.
pub fn update_position_nd_in_room(room_id: &str, coordinates: &[f32]) -> bool {
    crate::layers::native_l0::joined_session(room_id).is_some_and(|ctx| {
        !ctx.cancel.is_cancelled()
            && ctx
                .nd()
                .is_some_and(|nd| nd.update_position(coordinates).is_ok())
    })
}

pub fn on_connected(node_id: NodeId) {
    crate::events::on_connected_primary(node_id);
}

pub fn on_disconnected(node_id: NodeId) {
    crate::events::on_disconnected_primary(node_id);
}

pub fn set_config(data: &[u8]) {
    if let Ok(json_str) = std::str::from_utf8(data) {
        if let Some(config) = config_from_json(json_str) {
            // A partial update keeps the other settings; do not repeat their warnings.
            let current = ENGINE.l0.get_config().webrtc;
            if config.webrtc.ice_servers != current.ice_servers {
                crate::config::warn_ice_url_problems(&config.webrtc.ice_servers);
            }
            crate::config::warn_missing_qmux(config.webrtc.qmux && !current.qmux);
            ENGINE.l0.set_config(config);
            crate::transports::local_link::apply_config(&ENGINE.config.lock().unwrap());
        }
    }
}

pub fn send_message(target_id: String, data: &[u8], method: u32) {
    if let Err(err) = try_send_message(target_id, data, method) {
        tracing::warn!("send_message dropped: {}", err);
    }
}

pub fn try_send_message(target_id: String, data: &[u8], method: u32) -> crate::error::Result<()> {
    enqueue_send(None, target_id, data, method)
}

/// Room-scoped `send_message`: errors (rather than silently falling back) if
/// `room_id` isn't currently joined, since -- unlike the roomless variant --
/// there's no reasonable auto-route to fall back to.
pub fn send_message_in_room(room_id: String, target_id: String, data: &[u8], method: u32) {
    if let Err(err) = try_send_message_in_room(room_id, target_id, data, method) {
        tracing::warn!("send_message_in_room dropped: {}", err);
    }
}

pub fn try_send_message_in_room(
    room_id: String,
    target_id: String,
    data: &[u8],
    method: u32,
) -> crate::error::Result<()> {
    enqueue_send(Some(room_id), target_id, data, method)
}

fn enqueue_send(
    room: Option<String>,
    target_id: String,
    data: &[u8],
    method: u32,
) -> crate::error::Result<()> {
    let Some(sender) = SEND_QUEUE.lock().unwrap().clone() else {
        return Err(crate::error::MistError::Internal(
            "send worker is not initialized".to_string(),
        ));
    };

    sender
        .try_send(SendRequest {
            room,
            target_node: NodeId(target_id),
            bytes: Bytes::copy_from_slice(data),
            delivery: delivery_method(method),
        })
        .map_err(|err| crate::error::MistError::Internal(err.to_string()))
}

pub async fn send_message_direct(
    target_id: String,
    data: Vec<u8>,
    method: u32,
) -> crate::error::Result<()> {
    let target_node = NodeId(target_id);
    let Some(ctx) = ENGINE.resolve_unicast_session(&target_node).await else {
        return Err(crate::error::MistError::Internal(
            "no active session".to_string(),
        ));
    };
    let Some(overlay) = ctx.overlay.as_ref() else {
        return Err(crate::error::MistError::Internal(
            "overlay router is not available".to_string(),
        ));
    };
    let Some(transport) = ctx.link_selector.as_ref() else {
        return Err(crate::error::MistError::Internal(
            "WebRTC transport is not available".to_string(),
        ));
    };

    if !target_node.is_broadcast() {
        let next_hop = overlay
            .routing_table
            .lock()
            .unwrap()
            .get_next_hop(&target_node)
            .unwrap_or_else(|| target_node.clone());
        // Reserve capacity first, then stamp and enqueue under the router lock.
        return Ok(
            transport.try_enqueue_send_with(&next_hop, |validate, commit| {
                overlay.dispatch_data(
                    &target_node,
                    Bytes::from(data),
                    delivery_method(method),
                    validate,
                    |action| {
                        let OverlayAction::SendMessage { data, method, .. } = action else {
                            unreachable!("dispatch_data always produces a send action");
                        };
                        commit(data, method)
                    },
                )
            })?,
        );
    }
    let action = overlay.wrap_data(&target_node, Bytes::from(data), delivery_method(method));
    let OverlayAction::SendMessage {
        to, data, method, ..
    } = action
    else {
        return Err(crate::error::MistError::Internal(
            "overlay did not produce a send action".to_string(),
        ));
    };

    if to.is_broadcast() {
        transport.broadcast(data, method).await?;
    } else {
        transport.send(&to, data, method).await?;
    }
    Ok(())
}

/// Await peer queue capacity and completion of the local DataChannel write.
/// Uses the same roomless session selection as the existing direct send.
pub async fn send_message_direct_wait(
    target_id: String,
    data: Vec<u8>,
    method: u32,
) -> crate::error::Result<()> {
    send_message_direct_wait_for(None, target_id, data, method).await
}

/// Room-scoped awaitable unicast. Never falls back to another room.
pub async fn send_message_direct_wait_in_room(
    room_id: String,
    target_id: String,
    data: Vec<u8>,
    method: u32,
) -> crate::error::Result<()> {
    send_message_direct_wait_for(Some(room_id), target_id, data, method).await
}

async fn send_message_direct_wait_for(
    room_id: Option<String>,
    target_id: String,
    data: Vec<u8>,
    method: u32,
) -> crate::error::Result<()> {
    let target = NodeId(target_id);
    if target.is_broadcast() {
        return Err(crate::error::MistError::Internal(
            "awaitable send requires a unicast target".to_string(),
        ));
    }
    let ctx = match room_id {
        Some(room_id) => ENGINE.get_session(&room_id).await,
        None => ENGINE.resolve_unicast_session(&target).await,
    }
    .ok_or_else(|| crate::error::MistError::Internal("no active session".to_string()))?;
    let overlay = ctx.overlay.as_ref().ok_or_else(|| {
        crate::error::MistError::Internal("overlay router is not available".to_string())
    })?;
    let transport = ctx.link_selector.as_ref().ok_or_else(|| {
        crate::error::MistError::Internal("WebRTC transport is not available".to_string())
    })?;
    // Snapshot the next hop before waiting. The reserved queue stays bound to this
    // connection even if routing changes while capacity is unavailable. The
    // commit sends through that permit inside the router's sequence lock.
    let next_hop = overlay
        .routing_table
        .lock()
        .unwrap()
        .get_next_hop(&target)
        .unwrap_or_else(|| target.clone());
    transport
        .send_wait_with(&next_hop, |validate, commit| {
            overlay.dispatch_data(
                &target,
                Bytes::from(data),
                delivery_method(method),
                validate,
                |action| {
                    let OverlayAction::SendMessage { data, method, .. } = action else {
                        unreachable!("dispatch_data always produces a send action");
                    };
                    commit(data, method)
                },
            )
        })
        .await?;
    Ok(())
}

fn ensure_send_worker() {
    let mut queue_lock = SEND_QUEUE.lock().unwrap();
    if queue_lock.is_some() {
        return;
    }

    let (tx, rx) = mpsc::channel::<SendRequest>(8192);
    *queue_lock = Some(tx);

    ENGINE.runtime.spawn(async move {
        send_worker(rx).await;
    });
}

fn ensure_stats_worker() {
    let mut started = STATS_WORKER_STARTED.lock().unwrap();
    if *started {
        return;
    }
    *started = true;

    ENGINE.runtime.spawn(async move {
        stats_worker().await;
    });
}

fn ensure_position_worker() {
    let mut started = POSITION_WORKER_STARTED.lock().unwrap();
    if *started {
        return;
    }
    *started = true;

    ENGINE.runtime.spawn(async move {
        position_worker().await;
    });
}

fn delivery_method(method: u32) -> DeliveryMethod {
    DeliveryMethod::from_u32(method)
}

/// Union of connected nodes across every active session, deduplicated. A
/// node connected in more than one room only appears once.
pub fn get_connected_nodes() -> Vec<String> {
    ENGINE.runtime.block_on(get_connected_nodes_async())
}

pub async fn get_connected_nodes_async() -> Vec<String> {
    let mut nodes = std::collections::HashSet::new();
    for (_, ctx) in ENGINE.sessions_snapshot().await {
        let session_nodes = ctx
            .link_selector
            .as_ref()
            .map(|transport| transport.get_connected_nodes())
            .unwrap_or_else(|| ctx.transport.get_connected_nodes());
        nodes.extend(session_nodes.into_iter().map(|node| node.0));
    }
    nodes.into_iter().collect()
}

/// Room-scoped counterpart of `get_connected_nodes`: instead of a
/// cross-session union, returns each active session's own room id paired
/// with its connected peers and their per-room connection state. A node
/// connected in more than one room appears once under each room; every
/// active session appears even if it currently has no peers. Added so
/// consumers (mistl's topology view) can show which peer is connected in
/// which room.
pub fn get_room_connections() -> Vec<(String, Vec<(String, String)>)> {
    ENGINE.runtime.block_on(get_room_connections_async())
}

pub async fn get_room_connections_async() -> Vec<(String, Vec<(String, String)>)> {
    let mut rooms = Vec::new();
    for (room_id, ctx) in ENGINE.sessions_snapshot().await {
        let session_nodes = ctx
            .link_selector
            .as_ref()
            .map(|transport| transport.get_connected_nodes())
            .unwrap_or_else(|| ctx.transport.get_connected_nodes());
        let peers = session_nodes
            .into_iter()
            .map(|node| {
                let state = ctx
                    .link_selector
                    .as_ref()
                    .map(|transport| transport.get_connection_state(&node))
                    .unwrap_or_else(|| ctx.transport.get_connection_state(&node));
                (node.0, state.to_string())
            })
            .collect();
        rooms.push((room_id, peers));
    }
    rooms
}

pub fn get_connection_state(node_id: &str) -> String {
    get_connection_state_value(node_id).to_string()
}

pub async fn get_connection_state_async(node_id: &str) -> String {
    get_connection_state_value_async(node_id).await.to_string()
}

pub fn get_connection_state_value(node_id: &str) -> ConnectionState {
    ENGINE
        .runtime
        .block_on(get_connection_state_value_async(node_id))
}

/// The most-connected state seen for `node_id` across every active session
/// (join order): the first non-`Disconnected` state wins, else `Disconnected`.
pub async fn get_connection_state_value_async(node_id: &str) -> ConnectionState {
    let node = NodeId(node_id.to_string());
    for (_, ctx) in ENGINE.sessions_snapshot().await {
        let state = ctx
            .link_selector
            .as_ref()
            .map(|transport| transport.get_connection_state(&node))
            .unwrap_or_else(|| ctx.transport.get_connection_state(&node));
        if state != ConnectionState::Disconnected {
            return state;
        }
    }
    ConnectionState::Disconnected
}

async fn send_worker(mut rx: mpsc::Receiver<SendRequest>) {
    while let Some(req) = rx.recv().await {
        match req.room {
            Some(room_id) => send_in_room(&room_id, req.target_node, req.bytes, req.delivery).await,
            None => send_roomless(req.target_node, req.bytes, req.delivery).await,
        }
    }
}

async fn send_in_room(room_id: &str, target: NodeId, bytes: Bytes, delivery: DeliveryMethod) {
    let Some(ctx) = ENGINE.get_session(room_id).await else {
        tracing::warn!("send_message_in_room dropped: room '{room_id}' is not joined");
        return;
    };
    let Some(l1) = ctx.l1_transport.as_ref() else {
        return;
    };
    if target.0.is_empty() {
        if let Err(err) = l1.broadcast(bytes, delivery).await {
            tracing::warn!("send_message_in_room broadcast dropped in room '{room_id}': {err}");
        }
    } else if let Err(err) = l1.send_message(&target, bytes, delivery).await {
        tracing::warn!(
            "send_message_in_room dropped in room '{room_id}' to {}: {err}",
            target.0
        );
    }
}

async fn send_roomless(target: NodeId, bytes: Bytes, delivery: DeliveryMethod) {
    if target.0.is_empty() {
        for (room_id, ctx) in ENGINE.sessions_snapshot().await {
            if let Some(l1) = ctx.l1_transport.as_ref() {
                if let Err(err) = l1.broadcast(bytes.clone(), delivery).await {
                    tracing::warn!("send_message broadcast dropped in room '{room_id}': {err}");
                }
            }
        }
        return;
    }

    let Some(ctx) = ENGINE.resolve_unicast_session(&target).await else {
        return;
    };
    if let Some(l1) = ctx.l1_transport.as_ref() {
        if let Err(err) = l1.send_message(&target, bytes, delivery).await {
            tracing::warn!("send_message dropped to {}: {err}", target.0);
        }
    }
}

async fn stats_worker() {
    // Prime the cache immediately so the first caller doesn't see stale data.
    update_stats_cache().await;

    let mut interval = tokio::time::interval(web_time::Duration::from_secs(1));
    loop {
        interval.tick().await;
        update_stats_cache().await;
    }
}

async fn position_worker() {
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));

    loop {
        interval.tick().await;

        let roomless_update = POSITION_CACHE.lock().unwrap().take();
        let per_room_updates: Vec<(String, PositionUpdate)> = {
            let mut cache = POSITION_CACHE_BY_ROOM.lock().unwrap();
            cache.drain().collect()
        };

        if roomless_update.is_none() && per_room_updates.is_empty() {
            continue;
        }

        let sessions = ENGINE.sessions_snapshot().await;

        if let Some(update) = roomless_update {
            for (_, ctx) in &sessions {
                if ctx.nd().is_some() {
                    continue;
                }
                if let Some(l1) = ctx.l1_transport.as_ref() {
                    l1.update_position(update.x, update.y, update.z);
                }
            }
        }

        for (room_id, update) in per_room_updates {
            if let Some((_, ctx)) = sessions.iter().find(|(id, _)| *id == room_id) {
                if ctx.nd().is_some() {
                    continue;
                }
                if let Some(l1) = ctx.l1_transport.as_ref() {
                    l1.update_position(update.x, update.y, update.z);
                }
            }
        }
    }
}

async fn update_stats_cache() {
    let stats_json = ENGINE.get_stats_json().await;
    let mut cache = STATS_CACHE.lock().unwrap();
    *cache = stats_json;
}

pub fn get_stats() -> String {
    let cached = STATS_CACHE.lock().unwrap().clone();
    let mut stats: serde_json::Value =
        serde_json::from_str(&cached).unwrap_or_else(|_| serde_json::json!({}));
    use crate::transports::selector;
    let sessions = ENGINE.sessions.read().unwrap().clone();
    let mut incompatible = Vec::new();
    for (room, ctx) in &sessions {
        if let Some(peers) = ctx.bootstrap_signaler.as_ref().and_then(|s| s.protocols()) {
            incompatible.extend(peers.incompatible_peers(room));
        }
    }
    // The process-wide transport switch is set when the first session is built.
    let transports = if sessions.is_empty() {
        let enabled = ENGINE.config.lock().unwrap().webrtc.ice_quic;
        selector::transports_for(enabled && !selector::legacy_media_only())
    } else {
        selector::announced_transports()
    };
    stats["protocol"] = mistlib_core::protocol::diagnostics(transports, incompatible);
    stats["storage"] =
        serde_json::to_value(mistlib_core::storage::telemetry::STORAGE_COUNTERS.snapshot())
            .unwrap();
    stats.to_string()
}

pub fn get_config() -> String {
    ENGINE.l0.get_config().to_json_string()
}

pub fn storage_add(name: &str, data: &[u8]) -> mistlib_core::error::Result<String> {
    ENGINE.runtime.block_on(ENGINE.l0.storage_add(name, data))
}

/// Explicit-position variant of `storage_add` (SPEC-16).
pub fn storage_add_at(
    name: &str,
    data: &[u8],
    position: Option<mistlib_core::types::Vector3>,
) -> mistlib_core::error::Result<String> {
    ENGINE
        .runtime
        .block_on(ENGINE.l0.storage_add_at(name, data, position))
}

pub fn storage_get(cid: &str) -> mistlib_core::error::Result<Vec<u8>> {
    ENGINE.runtime.block_on(ENGINE.l0.storage_get(cid))
}
