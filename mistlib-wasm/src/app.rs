mod events;
mod identity;
mod media;
mod state;
#[cfg(test)]
pub(crate) mod tests;

use crate::layers::wasm_l0::WasmL0;
use crate::transport::direct_links::DirectLinks;
use crate::transport::peer_relay::RelayedTransport;
use crate::transport::webrtc::WasmWebRtcTransport;
use bytes::Bytes;
use mistlib_core::config::Config;
use mistlib_core::engine::{EngineState, MistEngine, RunningContext};
use mistlib_core::layers::L0Engine;
use mistlib_core::signaling::MessageContent;
use mistlib_core::stats::{EngineStats, NodeStats};
use mistlib_core::transport::peer_route::{peer_routes, PeerRoute};
use mistlib_core::transport::Transport;
use mistlib_core::types::DeliveryMethod;
use mistlib_core::types::NodeId;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use wasm_bindgen::JsValue;

pub(crate) use events::WasmEngineEventHandler;
pub use events::{
    emit_peer_connected, emit_peer_disconnected, emit_relay_connected, emit_relay_disconnected,
    emit_room_join_failed, emit_room_joined, emit_room_left, register_event_callback,
};
pub(crate) use events::{
    handle_direct_peer_disconnected, reset_storage_room, reset_storage_senders,
};
pub use identity::{clear_node_identity, node_id_for_public_key, set_node_identity};
pub use media::{
    emit_media_track_event, get_local_track, publish_local_track, register_local_track,
    register_media_event_callback, remove_local_track, set_local_track_audience,
    set_local_track_enabled, set_local_track_encoding, unpublish_local_track,
};
pub(crate) use state::*;

/// A full per-room stack: its own signaler connection, WebRTC transport and
/// core `MistEngine` (overlay/DNVE3), keyed by room_id in `SESSIONS`. See the
/// multi-room contract in `mistlib-wasm/src/layers/wasm_l0.rs` for how these
/// are built (`build_session`) and torn down (`teardown_session`).
pub(crate) struct Session {
    pub engine: Arc<MistEngine>,
    pub webrtc: Arc<WasmWebRtcTransport>,
    /// SPEC-26; `None` when `peerRelay.use` is off or there are no peer keys.
    pub relayed: Option<Arc<crate::transport::peer_relay::RelayedTransport>>,
    #[allow(dead_code)]
    // kept alive for parity with the pre-multi-room singleton; not yet read back.
    pub l1_transport: Arc<crate::layers::wasm_l1::WasmL1Transport>,
}

pub(crate) fn all_session_engines() -> Vec<Arc<MistEngine>> {
    SESSIONS.with(|s| {
        s.borrow()
            .iter_in_join_order()
            .map(|(_, sess)| sess.engine.clone())
            .collect()
    })
}

pub(crate) fn first_session_engine() -> Option<Arc<MistEngine>> {
    SESSIONS.with(|s| s.borrow().first().map(|(_, sess)| sess.engine.clone()))
}

pub(crate) fn session_engine(room_id: &str) -> Option<Arc<MistEngine>> {
    SESSIONS.with(|s| s.borrow().get(room_id).map(|sess| sess.engine.clone()))
}

/// Returns the engine's `RunningContext` if it is currently running.
pub(crate) fn running_ctx(engine: &Arc<MistEngine>) -> Option<Arc<RunningContext>> {
    let state = engine.state.lock().unwrap();
    if let EngineState::Running(ctx) = &*state {
        Some(ctx.clone())
    } else {
        None
    }
}

pub(crate) fn session_running_ctx(room_id: &str) -> Option<Arc<RunningContext>> {
    session_engine(room_id).and_then(|e| running_ctx(&e))
}

/// Snapshots the `Transport` (overlay transport) of every running session,
/// e.g. so the storage resolver can fan a WANT/QUERY broadcast out across
/// every joined room instead of a single captured transport.
pub(crate) fn all_session_transports() -> Vec<Arc<dyn Transport>> {
    all_session_engines()
        .iter()
        .filter_map(running_ctx)
        .map(|ctx| ctx.transport.clone())
        .collect()
}

pub(crate) fn all_storage_session_transports() -> Vec<(String, Arc<dyn Transport>)> {
    SESSIONS.with(|sessions| {
        sessions
            .borrow()
            .iter_in_join_order()
            .filter_map(|(room, session)| {
                running_ctx(&session.engine).map(|ctx| (room.to_string(), ctx.transport.clone()))
            })
            .collect()
    })
}

type SessionLinks = (
    String,
    Arc<WasmWebRtcTransport>,
    Option<Arc<RelayedTransport>>,
);

fn all_session_links() -> Vec<SessionLinks> {
    SESSIONS.with(|s| {
        s.borrow()
            .iter_in_join_order()
            .map(|(room, sess)| (room.to_string(), sess.webrtc.clone(), sess.relayed.clone()))
            .collect()
    })
}

/// How each peer of one room is reached, for diagnostics. Without the relay
/// transport a session has no local link either.
fn session_peer_routes(
    room: &str,
    webrtc: Arc<WasmWebRtcTransport>,
    relayed: Option<&RelayedTransport>,
) -> Vec<PeerRoute> {
    match relayed {
        Some(relayed) => {
            let circuits = relayed.relay().routes();
            peer_routes(room, circuits, relayed.links().direct_links())
        }
        None => {
            let links = DirectLinks {
                webrtc,
                local: None,
            };
            peer_routes(room, Vec::new(), links.direct_links())
        }
    }
}

pub(crate) fn all_session_webrtc_transports() -> Vec<Arc<WasmWebRtcTransport>> {
    SESSIONS.with(|s| {
        s.borrow()
            .iter_in_join_order()
            .map(|(_, sess)| sess.webrtc.clone())
            .collect()
    })
}

/// Whether `engine`'s session already knows a route to `target` (directly in
/// its node store, or via its overlay routing table), used to pick which
/// session's transport a unicast `send_message` should go out on.
fn session_knows_target(engine: &Arc<MistEngine>, target: &NodeId) -> bool {
    if engine.node_store.lock().unwrap().nodes.contains_key(target) {
        return true;
    }
    running_ctx(engine)
        .and_then(|ctx| ctx.overlay.clone())
        .is_some_and(|ov| {
            ov.routing_table
                .lock()
                .unwrap()
                .get_next_hop(target)
                .is_some()
        })
}

pub use mistlib_core::events::*;
pub use mistlib_core::types::{
    DELIVERY_RELIABLE, DELIVERY_RELIABLE_UNORDERED, DELIVERY_UNRELIABLE,
    DELIVERY_UNRELIABLE_ORDERED,
};

/// Overlay `message_type` for the app-level position-sync broadcast sent by
/// `update_position()`. Distinct from `mistlib_core::overlay::OVERLAY_MSG_*`
/// (0-5, internal DNVE3 control), from the legacy JSON `sync_pos` type (100,
/// still special-cased in `mistlib_core::engine::network` for backward compat
/// but no longer emitted by this crate), and from the unrelated
/// `MEDIA_EVENT_*` JS-callback event-type tags above (a different namespace).
/// Payload is a bare bincode-serialized `Vector3` (12 bytes); `app::events`
/// is the only reader and assumes nothing else uses this message type.
pub(crate) const MSG_TYPE_POSITION_SYNC_BIN: u32 = 200;

static TRACING_INIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
thread_local! {
    static LOG_LEVEL: std::cell::Cell<tracing::Level> = const { std::cell::Cell::new(tracing::Level::INFO) };
}

/// Set the browser logger's level before the first init/init_with_config.
/// Returns false for an unknown level or once logging has been initialized.
pub fn set_log_level(level: &str) -> bool {
    if TRACING_INIT.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    let Ok(level) = level.parse::<tracing::Level>() else {
        return false;
    };
    LOG_LEVEL.with(|configured| configured.set(level));
    true
}

fn init_runtime_once() {
    console_error_panic_hook::set_once();

    if !TRACING_INIT.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let config = tracing_wasm::WASMLayerConfigBuilder::new()
            .set_max_level(LOG_LEVEL.with(|level| level.get()))
            .build();
        tracing_wasm::set_as_global_default_with_config(config);
    }
}

fn config_from_json(data: &str) -> Option<Config> {
    let mut config = if let Ok(config) = serde_json::from_str::<Config>(data) {
        config
    } else {
        let mut config = base_config();
        if let Err(err) = config.update_from_json(data) {
            tracing::error!("config_from_json: update_from_json rejected input: {}", err);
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

pub fn init(id: String, url: String) {
    init_runtime_once();

    tracing::info!("Initializing Mist Engine WASM bindings for {}", id);
    let l0 = WasmL0::new();
    l0.initialize(NodeId(id), url);
}

pub fn init_with_config(id: String, data: String) -> bool {
    init_runtime_once();

    let Some(config) = config_from_json(&data) else {
        tracing::warn!("init_with_config ignored invalid config JSON");
        return false;
    };
    let signaling_url = config.signaling_url.clone();

    tracing::info!("Initializing Mist Engine WASM bindings for {}", id);
    let l0 = WasmL0::new();
    l0.set_config(config);
    l0.initialize(NodeId(id), signaling_url);
    true
}

/// Position-syncs `engine`'s session: updates its own node store entry and,
/// if running with connected peers, broadcasts the new position through its
/// overlay. Shared by `update_position` (all sessions) and
/// `update_position_in_room` (one session).
fn apply_update_position(engine: &Arc<MistEngine>, self_id: &NodeId, x: f32, y: f32, z: f32) {
    {
        let mut store = engine.node_store.lock().unwrap();
        store.nodes.insert(
            self_id.clone(),
            mistlib_core::overlay::node_store::NodeInfo {
                id: self_id.clone(),
                position: mistlib_core::overlay::dnve3::Vector3::new(x, y, z),
            },
        );
        store
            .last_updated
            .insert(self_id.clone(), web_time::Instant::now());
    }

    let Some(ctx) = running_ctx(engine) else {
        return;
    };
    if ctx.overlay.is_none() {
        return;
    }
    let connected_nodes = ctx.transport.get_connected_nodes();
    if connected_nodes.is_empty() {
        return;
    }

    let hop_count = engine.config.lock().unwrap().limits.hop_count;

    use mistlib_core::overlay::dnve3::Vector3;
    use mistlib_core::overlay::{OverlayEnvelope, OverlayMessage};

    let Ok(payload) = bincode::serialize(&Vector3::new(x, y, z)) else {
        return;
    };
    let envelope = OverlayEnvelope::new(
        self_id.clone(),
        NodeId::broadcast(),
        hop_count,
        MessageContent::Overlay(OverlayMessage {
            message_type: MSG_TYPE_POSITION_SYNC_BIN,
            payload,
        }),
    );

    let Ok(data) = mistlib_core::overlay::wire::serialize(&envelope) else {
        return;
    };
    for target in connected_nodes {
        use mistlib_core::overlay::ActionHandler;
        engine.handle_action(mistlib_core::action::OverlayAction::SendMessage {
            to: target,
            data: Bytes::from(data.clone()),
            method: DeliveryMethod::Unreliable,
            lane: mistlib_core::action::SendLane::Control,
        });
    }
}

pub fn update_position(x: f32, y: f32, z: f32) {
    let self_id = self_id();
    for engine in all_session_engines() {
        if engine.nd().is_none() {
            apply_update_position(&engine, &self_id, x, y, z);
        }
    }
}

pub fn update_position_in_room(room_id: String, x: f32, y: f32, z: f32) -> Result<(), JsValue> {
    let Some(engine) = session_engine(&room_id) else {
        return Err(JsValue::from_str(&format!("Room not joined: {}", room_id)));
    };
    if engine.nd().is_some() {
        return Err(JsValue::from_str(
            "use update_position_nd_in_room for an ND room",
        ));
    }
    apply_update_position(&engine, &self_id(), x, y, z);
    Ok(())
}

pub fn update_position_nd_in_room(room_id: &str, coordinates: &[f32]) -> Result<(), JsValue> {
    let engine = session_engine(room_id).ok_or_else(|| JsValue::from_str("room not joined"))?;
    let nd = engine
        .nd()
        .ok_or_else(|| JsValue::from_str("room has no active ND session"))?;
    nd.update_position(coordinates)
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

/// Merges a `NodeStore::get_connected_nodes_json`/`get_all_nodes_json` array
/// into `merged`, keyed by `id` so the same peer seen from multiple sessions
/// is only counted once (multi-room contract: union deduped by NodeId).
fn merge_json_array_by_id(merged: &mut HashMap<String, serde_json::Value>, json: &str) {
    if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) {
        for item in items {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                merged.insert(id.to_string(), item);
            }
        }
    }
}

fn neighbors_json_for(engine: &Arc<MistEngine>) -> String {
    let connected_nodes = running_ctx(engine)
        .map(|ctx| ctx.transport.get_connected_nodes())
        .unwrap_or_default();
    let connected_set: std::collections::HashSet<_> = connected_nodes.into_iter().collect();
    if let Some(nd) = engine.nd() {
        return nd.nodes_json(&connected_set, false);
    }
    let Ok(store) = engine.node_store.try_lock() else {
        return "[]".to_string();
    };
    store.get_connected_nodes_json(&connected_set)
}

fn all_nodes_json_for(engine: &Arc<MistEngine>) -> String {
    let connected_nodes = running_ctx(engine)
        .map(|ctx| ctx.transport.get_connected_nodes())
        .unwrap_or_default();
    let connected_set: std::collections::HashSet<_> = connected_nodes.into_iter().collect();
    if let Some(nd) = engine.nd() {
        return nd.nodes_json(&connected_set, true);
    }
    let Ok(store) = engine.node_store.try_lock() else {
        return "[]".to_string();
    };
    store.get_all_nodes_json(&connected_set)
}

pub fn get_neighbors() -> String {
    let mut merged = HashMap::new();
    // The roomless union has a single XYZ schema and deduplicates by ID.
    for engine in all_session_engines()
        .into_iter()
        .filter(|e| e.nd().is_none())
    {
        merge_json_array_by_id(&mut merged, &neighbors_json_for(&engine));
    }
    serde_json::to_string(&merged.into_values().collect::<Vec<_>>())
        .unwrap_or_else(|_| "[]".to_string())
}

pub fn get_all_nodes() -> String {
    let mut merged = HashMap::new();
    for engine in all_session_engines()
        .into_iter()
        .filter(|e| e.nd().is_none())
    {
        merge_json_array_by_id(&mut merged, &all_nodes_json_for(&engine));
    }
    serde_json::to_string(&merged.into_values().collect::<Vec<_>>())
        .unwrap_or_else(|_| "[]".to_string())
}

pub fn get_neighbors_in_room(room_id: String) -> Result<String, JsValue> {
    let Some(engine) = session_engine(&room_id) else {
        return Err(JsValue::from_str(&format!("Room not joined: {}", room_id)));
    };
    Ok(neighbors_json_for(&engine))
}

pub fn get_all_nodes_in_room(room_id: String) -> Result<String, JsValue> {
    let Some(engine) = session_engine(&room_id) else {
        return Err(JsValue::from_str(&format!("Room not joined: {}", room_id)));
    };
    Ok(all_nodes_json_for(&engine))
}

pub fn join_room(room_id: String) {
    let l0 = WasmL0::new();
    l0.join_room(room_id);
}

/// Awaitable counterpart to `join_room`: resolves (or rejects) once the room
/// is actually usable, instead of returning before the session has finished
/// building.
///
/// Deliberately a plain (non-`async`) fn returning `js_sys::Promise`, rather
/// than `pub async fn` (which is what this used to be): `reserve_join` -- the
/// pending mark / cancel-clear / waiter registration / already-active event,
/// see its doc comment -- runs synchronously here, before the `Promise` is
/// even constructed, so a `leave_room_id`/`leave_room` called in the same JS
/// tick right after this observes its effects instead of racing a deferred
/// future. Only the network-bound tail (`run_join`) happens inside the
/// `Promise`. See `layers::wasm_l0::reserve_join` for the full reasoning.
pub fn join_room_async(room_id: String) -> js_sys::Promise {
    let reservation = crate::layers::wasm_l0::reserve_join(&room_id);
    wasm_bindgen_futures::future_to_promise(async move {
        crate::layers::wasm_l0::run_join(room_id, reservation)
            .await
            .map(|_| JsValue::UNDEFINED)
    })
}

/// Whether `room_id` currently has an active session (i.e. `join_room`'s
/// build has finished and `EVENT_ROOM_JOINED` has already fired for it).
pub fn is_room_joined(room_id: String) -> bool {
    session_exists(&room_id)
}

pub fn leave_room() {
    let l0 = WasmL0::new();
    l0.leave_room();
}

pub fn leave_room_id(room_id: String) -> Result<(), JsValue> {
    crate::layers::wasm_l0::leave_room_id(&room_id)
}

/// Awaitable room leave used when the caller intends to rebuild the same
/// room/node identity. The reservation runs synchronously; the returned
/// promise resolves after the old signaling and transport cleanup finishes.
pub fn leave_room_id_async(room_id: String) -> js_sys::Promise {
    let reservation = crate::layers::wasm_l0::reserve_leave(&room_id);
    wasm_bindgen_futures::future_to_promise(async move {
        crate::layers::wasm_l0::run_leave(room_id, reservation)
            .await
            .map(|_| JsValue::UNDEFINED)
    })
}

pub fn set_config(data: String) -> bool {
    let Some(config) = config_from_json(&data) else {
        return false;
    };

    let l0 = WasmL0::new();
    l0.set_config(config);
    true
}

fn delivery_from(method: u32) -> DeliveryMethod {
    DeliveryMethod::from_u32(method)
}

/// Send original app bytes through the session transport. When an overlay is
/// active, its router frames and commits into the same per-peer queue used by
/// storage/control sends. Encoding here and sending raw would bypass that queue.
async fn send_via_ctx(
    ctx: &Arc<RunningContext>,
    target: &NodeId,
    bytes: Bytes,
    delivery: DeliveryMethod,
) {
    if target.is_broadcast() {
        let _ = ctx.transport.broadcast(bytes, delivery).await;
    } else {
        let _ = ctx.transport.send(target, bytes, delivery).await;
    }
}

/// One pending `send_via_ctx` call, captured synchronously at
/// `send_message`/`send_message_in_room` call time -- see `enqueue_send`.
struct QueuedSend {
    ctx: Arc<RunningContext>,
    target: NodeId,
    bytes: Bytes,
    delivery: DeliveryMethod,
}

thread_local! {
    // FIFO of sends queued by `enqueue_send`, drained strictly one at a time
    // by the drainer task `enqueue_send` spawns -- see its doc comment for
    // why this exists instead of each caller awaiting `send_via_ctx` in its
    // own independently `spawn_local`-ed task.
    static SEND_QUEUE: RefCell<VecDeque<QueuedSend>> = RefCell::new(VecDeque::new());
    // Whether a drainer task is currently alive for SEND_QUEUE, so
    // `enqueue_send` never spawns more than one.
    static SEND_DRAINER_RUNNING: Cell<bool> = Cell::new(false);
}

/// Capture app sends in JS call order and retain the chosen session until
/// admission. `send_via_ctx` commits through the overlay's per-peer queue;
/// its worker serializes transport writes and backpressure waits with sends
/// originating in storage and control tasks too.
fn enqueue_send(ctx: Arc<RunningContext>, target: NodeId, bytes: Bytes, delivery: DeliveryMethod) {
    SEND_QUEUE.with(|q| {
        q.borrow_mut().push_back(QueuedSend {
            ctx,
            target,
            bytes,
            delivery,
        })
    });

    // Only the call that finds the drainer not already running spawns one;
    // an already-running drainer will pick up this entry on its next loop
    // iteration once it's done with whatever it's currently sending.
    if SEND_DRAINER_RUNNING.with(|r| r.replace(true)) {
        return;
    }

    wasm_bindgen_futures::spawn_local(async move {
        loop {
            let Some(job) = SEND_QUEUE.with(|q| q.borrow_mut().pop_front()) else {
                SEND_DRAINER_RUNNING.with(|r| r.set(false));
                return;
            };
            send_via_ctx(&job.ctx, &job.target, job.bytes, job.delivery).await;
        }
    });
}

pub fn send_message(target_id: String, data: &[u8], method: u32) {
    let bytes = Bytes::from(data.to_vec());
    // An empty target_id is the broadcast NodeId (NodeId::BROADCAST == "").
    let target = NodeId(target_id);
    let delivery = delivery_from(method);

    if target.is_broadcast() {
        for engine in all_session_engines() {
            if let Some(ctx) = running_ctx(&engine) {
                enqueue_send(ctx, target.clone(), bytes.clone(), delivery);
            }
        }
        return;
    }

    // Unicast: route via the first session (join order) whose
    // node_store/routing knows the target peer; fall back to the first
    // joined session.
    let engines = all_session_engines();
    let chosen = engines
        .iter()
        .find(|e| session_knows_target(e, &target))
        .cloned()
        .or_else(first_session_engine);
    let Some(engine) = chosen else { return };
    let Some(ctx) = running_ctx(&engine) else {
        return;
    };
    enqueue_send(ctx, target, bytes, delivery);
}

pub fn send_message_in_room(
    room_id: String,
    target_id: String,
    data: &[u8],
    method: u32,
) -> Result<(), JsValue> {
    let Some(engine) = session_engine(&room_id) else {
        return Err(JsValue::from_str(&format!("Room not joined: {}", room_id)));
    };

    let target = NodeId(target_id);
    let delivery = delivery_from(method);

    if let Some(ctx) = running_ctx(&engine) {
        enqueue_send(ctx, target, Bytes::from(data.to_vec()), delivery);
    }
    Ok(())
}

pub fn get_config() -> String {
    base_config().to_json_string()
}

/// `EngineStats` plus the fields only the JSON carries. Built from the struct so
/// that `WasmL0::get_stats` can always read it back.
pub fn get_stats() -> String {
    let snapshot = mistlib_core::stats::STATS.snapshot_and_reset();
    let rtt_millis: std::collections::HashMap<String, f32> = snapshot
        .rtt_millis
        .iter()
        .map(|(k, v)| (k.0.clone(), *v))
        .collect();

    let mut incompatible = Vec::new();
    let (mut diag_peers, mut diag_connection_states, mut diag_pending_candidates) = (0, 0, 0);
    // One row per room and WebRTC peer, with its `transport` diagnostics.
    let (nodes, transports): (Vec<_>, Vec<_>) = SESSIONS.with(|sessions| {
        sessions
            .borrow()
            .iter_in_join_order()
            .flat_map(|(room, session)| {
                if let Some(protocols) = session.webrtc.signaler.protocols() {
                    incompatible.extend(protocols.incompatible_peers(room));
                }
                let queues = session.engine.bulk_queue_stats();
                let webrtc = &session.webrtc;
                let peers = webrtc.peers.read().unwrap();
                diag_peers += peers.len();
                diag_connection_states += webrtc.connection_states.read().unwrap().len();
                diag_pending_candidates += webrtc.pending_candidates.read().unwrap().node_count();
                peers
                    .iter()
                    .map(|(id, peer)| {
                        let mut transport = peer.storage_transport_stats();
                        if let Some((bytes, budget)) = queues.get(&id.0) {
                            transport["bulkQueuedBytes"] = serde_json::json!(bytes);
                            transport["effectiveBulkBudgetBytes"] = serde_json::json!(budget);
                        }
                        // A local link or relay in use counts as connected.
                        let state = match &session.relayed {
                            Some(relayed) => relayed.get_connection_state(id),
                            None => webrtc.get_connection_state(id),
                        };
                        let node = NodeStats {
                            id: id.0.clone(),
                            connection_state: state.to_string(),
                            sctp_stats: None,
                        };
                        (node, transport)
                    })
                    .collect::<Vec<_>>()
            })
            .unzip()
    });
    let mut peer_relay = mistlib_core::transport::peer_relay::PeerRelayStats::default();
    let mut local_links = Vec::new();
    let mut routes = Vec::new();
    for (room, webrtc, relayed) in all_session_links() {
        routes.extend(session_peer_routes(&room, webrtc, relayed.as_deref()));
        let Some(relayed) = relayed else { continue };
        if let Some(local) = &relayed.links().local {
            local_links.extend(
                local
                    .node()
                    .map(|node| serde_json::json!({"room": local.room_id(), "id": node.0})),
            );
        }
        peer_relay.merge(relayed.relay().stats());
    }
    let stats = EngineStats {
        message_count: snapshot.message_count,
        send_bits: snapshot.send_bits,
        receive_bits: snapshot.receive_bits,
        rtt_millis,
        // Browsers do not report resident memory; see `memoryAvailable` below.
        memory_mb: 0.0,
        world_send_bits: snapshot.world_send_bits,
        world_receive_bits: snapshot.world_receive_bits,
        world_message_count: snapshot.world_message_count,
        relay_send_bits: snapshot.relay_send_bits,
        relay_receive_bits: snapshot.relay_receive_bits,
        relay_message_count: snapshot.relay_message_count,
        dropped_receive_events: snapshot.dropped_receive_events,
        dropped_ffi_events: snapshot.dropped_ffi_events,
        nodes,
        diag_peers,
        diag_connection_states,
        diag_pending_candidates,
    };
    let mut value = match serde_json::to_value(&stats) {
        Ok(value) => value,
        Err(error) => {
            tracing::error!(%error, "stats not serialized");
            return "{}".to_string();
        }
    };
    if let Some(nodes) = value["nodes"].as_array_mut() {
        for (node, transport) in nodes.iter_mut().zip(transports) {
            node["transport"] = transport;
        }
    }
    value["memoryAvailable"] = false.into();
    value["peerRelay"] = serde_json::json!(peer_relay);
    value["localLinks"] = local_links.into();
    value["peerRoutes"] = serde_json::json!(routes);
    value["protocol"] = serde_json::json!(mistlib_core::protocol::diagnostics(&[], incompatible));
    value["storage"] =
        serde_json::json!(mistlib_core::storage::telemetry::STORAGE_COUNTERS.snapshot());
    value.to_string()
}
