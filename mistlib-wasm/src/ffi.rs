mod track_encoding;

use self::track_encoding::validate_track_encoding;
use wasm_bindgen::prelude::*;
use web_sys::MediaStreamTrack;

/// Configure console logging before the first init. Levels: error, warn,
/// info, debug, trace. Returns false for invalid levels or after initialization.
#[wasm_bindgen]
pub fn set_log_level(level: &str) -> bool {
    crate::app::set_log_level(level)
}

pub use mistlib_core::events::*;

pub const DELIVERY_RELIABLE: u32 = crate::app::DELIVERY_RELIABLE;
pub const DELIVERY_UNRELIABLE_ORDERED: u32 = crate::app::DELIVERY_UNRELIABLE_ORDERED;
pub const DELIVERY_UNRELIABLE: u32 = crate::app::DELIVERY_UNRELIABLE;
pub const DELIVERY_RELIABLE_UNORDERED: u32 = crate::app::DELIVERY_RELIABLE_UNORDERED;

// wasm-bindgen requires literal discriminants. Expand both JS enums from the
// core tables so there is no second numbering to maintain in this engine.
macro_rules! define_app_events {
    ($($name:ident, $constant:ident, $variant:ident, $code:literal;)*) => {
        /// Application callback codes (shared with native).
        #[wasm_bindgen]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum MistEvent { $($variant = $code,)* }
    };
}
macro_rules! define_media_events {
    ($($name:ident, $constant:ident, $variant:ident, $code:literal;)*) => {
        /// Media callback codes, in a separate callback from application events.
        #[wasm_bindgen]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum MistMediaEvent { $($variant = $code,)* }
    };
}
mistlib_core::application_event_codes!(define_app_events);
mistlib_core::media_event_codes!(define_media_events);

/// Delivery guarantee for `send_message`, mapping onto the underlying WebRTC
/// data channel configuration.
#[wasm_bindgen]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Arrives, and in order.
    Reliable = 0,
    /// May be dropped, but never arrives out of order.
    UnreliableOrdered = 1,
    /// May be dropped or reordered. Lowest latency.
    Unreliable = 2,
    /// Fully reliable, with no ordering guarantee. Uses reliable ordered on older peers.
    ReliableUnordered = 3,
}

// A mismatch here means JS and Rust disagree about an application callback code, which
// would surface as silently misrouted events rather than as a build failure.
const _: () = {
    assert!(MistEvent::Raw as u32 == EVENT_RAW);
    assert!(MistEvent::Overlay as u32 == EVENT_OVERLAY);
    assert!(MistEvent::Neighbors as u32 == EVENT_NEIGHBORS);
    assert!(MistEvent::AoiEntered as u32 == EVENT_AOI_ENTERED);
    assert!(MistEvent::AoiLeft as u32 == EVENT_AOI_LEFT);
    assert!(MistEvent::PeerConnected as u32 == EVENT_PEER_CONNECTED);
    assert!(MistEvent::PeerDisconnected as u32 == EVENT_PEER_DISCONNECTED);
    assert!(MistEvent::AoiNodes as u32 == EVENT_AOI_NODES);
    assert!(MistEvent::NodePositionUpdated as u32 == EVENT_NODE_POSITION_UPDATED);
    assert!(MistEvent::AllConnectionsLost as u32 == EVENT_ALL_CONNECTIONS_LOST);
    assert!(MistEvent::RoomJoined as u32 == EVENT_ROOM_JOINED);
    assert!(MistEvent::RoomJoinFailed as u32 == EVENT_ROOM_JOIN_FAILED);
    assert!(MistEvent::RoomLeft as u32 == EVENT_ROOM_LEFT);
    assert!(MistEvent::NdPositionUpdated as u32 == EVENT_ND_POSITION_UPDATED);
    assert!(MistMediaEvent::TrackAdded as u32 == MEDIA_EVENT_TRACK_ADDED);
    assert!(MistMediaEvent::TrackRemoved as u32 == MEDIA_EVENT_TRACK_REMOVED);
    assert!(Delivery::Reliable as u32 == DELIVERY_RELIABLE);
    assert!(Delivery::UnreliableOrdered as u32 == DELIVERY_UNRELIABLE_ORDERED);
    assert!(Delivery::Unreliable as u32 == DELIVERY_UNRELIABLE);
    assert!(Delivery::ReliableUnordered as u32 == DELIVERY_RELIABLE_UNORDERED);
};

/// Returns the MistLib package version embedded in this WASM binary.
#[wasm_bindgen]
pub fn get_version() -> String {
    crate::build_info::get_version().to_owned()
}

/// Returns JSON describing the exact MistLib build loaded by the browser.
#[wasm_bindgen]
pub fn get_build_info() -> String {
    crate::build_info::get_build_info()
}

/// Calls `callback(event, fromId, payload, roomId, via, senderAuth)`.
///
/// For messages (`MistEvent.Raw`, `MistEvent.Overlay`), `fromId` is what the
/// sender wrote: use it for addressing, not to authorize anything. `via` is the
/// neighbour that handed the message over, and is empty for other events.
/// `senderAuth` is `1` if `fromId` is verified: a key-bound ID (see
/// `set_node_identity`) that sent the message directly. Treat every other value
/// as unverified.
#[wasm_bindgen]
pub fn register_event_callback(callback: &js_sys::Function) {
    crate::app::register_event_callback(callback);
}

#[wasm_bindgen]
pub fn register_media_event_callback(callback: &js_sys::Function) {
    crate::app::register_media_event_callback(callback);
}

/// The node ID that is bound to a 32-byte Ed25519 public key. Pass it to `init`
/// after calling `set_node_identity` with the same key.
#[wasm_bindgen]
pub fn node_id_for_public_key(
    #[wasm_bindgen(js_name = publicKey)] public_key: &[u8],
) -> Result<String, JsValue> {
    crate::app::node_id_for_public_key(public_key)
}

/// Sets the key behind a node ID from `node_id_for_public_key`, and returns
/// that ID. `sign(message: Uint8Array)` returns the 64-byte Ed25519 signature of
/// the exact bytes, as a `Uint8Array` or `ArrayBuffer` or a `Promise` of one, so a
/// non-extractable WebCrypto key works. Applies to rooms joined afterwards.
#[wasm_bindgen]
pub fn set_node_identity(
    #[wasm_bindgen(js_name = publicKey)] public_key: &[u8],
    sign: &js_sys::Function,
) -> Result<String, JsValue> {
    crate::app::set_node_identity(public_key, sign)
}

/// Forgets the key set by `set_node_identity`, for rooms joined afterwards.
#[wasm_bindgen]
pub fn clear_node_identity() {
    crate::app::clear_node_identity();
}

#[wasm_bindgen]
pub fn init(id: String, url: String) {
    crate::app::init(id, url);
}

#[wasm_bindgen]
pub fn init_with_config(id: String, config: String) -> bool {
    crate::app::init_with_config(id, config)
}

#[wasm_bindgen]
pub fn update_position(x: f32, y: f32, z: f32) {
    crate::app::update_position(x, y, z);
}

#[wasm_bindgen]
pub fn update_position_in_room(room_id: String, x: f32, y: f32, z: f32) -> Result<(), JsValue> {
    crate::app::update_position_in_room(room_id, x, y, z)
}

/// Set all axes in one explicitly configured ND room. The input is copied.
#[wasm_bindgen]
pub fn update_position_nd_in_room(room_id: &str, coordinates: &[f32]) -> Result<(), JsValue> {
    crate::app::update_position_nd_in_room(room_id, coordinates)
}

#[wasm_bindgen]
pub fn get_neighbors() -> String {
    crate::app::get_neighbors()
}

#[wasm_bindgen]
pub fn get_neighbors_in_room(room_id: String) -> Result<String, JsValue> {
    crate::app::get_neighbors_in_room(room_id)
}

#[wasm_bindgen]
pub fn get_all_nodes() -> String {
    crate::app::get_all_nodes()
}

#[wasm_bindgen]
pub fn get_all_nodes_in_room(room_id: String) -> Result<String, JsValue> {
    crate::app::get_all_nodes_in_room(room_id)
}

#[wasm_bindgen]
pub fn join_room(room_id: String) {
    crate::app::join_room(room_id);
}

#[wasm_bindgen]
pub fn join_room_async(room_id: String) -> js_sys::Promise {
    crate::app::join_room_async(room_id)
}

#[wasm_bindgen]
pub fn is_room_joined(room_id: String) -> bool {
    crate::app::is_room_joined(room_id)
}

/// Leaves the specified room. Missing/undefined is a deprecated leave-all call.
#[wasm_bindgen]
pub fn leave_room(room_id: Option<String>) -> Result<(), JsValue> {
    match room_id {
        Some(room_id) => crate::app::leave_room_id(room_id),
        None => {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                web_sys::console::warn_1(&JsValue::from_str(
                    "leave_room() without a room ID is deprecated; use leave_all_rooms()",
                ));
            });
            leave_all_rooms();
            Ok(())
        }
    }
}

/// Leaves every active room and cancels every pending join.
#[wasm_bindgen]
pub fn leave_all_rooms() {
    crate::app::leave_room();
}

/// @deprecated Since 0.7.0: use `leave_room(room_id)`.
#[wasm_bindgen]
pub fn leave_room_id(room_id: String) -> Result<(), JsValue> {
    leave_room(Some(room_id))
}

/// Leaves one room and waits for signaling/transport cleanup before resolving.
#[wasm_bindgen]
pub fn leave_room_async(room_id: String) -> js_sys::Promise {
    crate::app::leave_room_id_async(room_id)
}

/// @deprecated Since 0.7.0: use `leave_room_async(room_id)`.
#[wasm_bindgen]
pub fn leave_room_id_async(room_id: String) -> js_sys::Promise {
    leave_room_async(room_id)
}

#[wasm_bindgen]
pub fn set_config(data: String) -> bool {
    crate::app::set_config(data)
}

#[wasm_bindgen]
pub fn send_message(target_id: String, data: &[u8], method: u32) {
    crate::app::send_message(target_id, data, method);
}

#[wasm_bindgen]
pub fn send_message_in_room(
    room_id: String,
    target_id: String,
    data: &[u8],
    method: u32,
) -> Result<(), JsValue> {
    crate::app::send_message_in_room(room_id, target_id, data, method)
}

#[wasm_bindgen]
pub fn get_config() -> String {
    crate::app::get_config()
}

#[wasm_bindgen]
pub fn get_stats() -> String {
    crate::app::get_stats()
}

#[wasm_bindgen]
pub fn register_local_track(track_id: String, track: MediaStreamTrack) -> Result<(), JsValue> {
    crate::app::register_local_track(track_id, track)
}

#[wasm_bindgen]
pub fn get_local_track(track_id: String) -> Result<Option<MediaStreamTrack>, JsValue> {
    crate::app::get_local_track(track_id)
}

#[wasm_bindgen]
pub fn set_local_track_audience(
    track_id: String,
    #[wasm_bindgen(unchecked_param_type = "string[] | null | undefined")] node_ids: JsValue,
) -> Result<(), JsValue> {
    let nodes = if node_ids.is_null() || node_ids.is_undefined() {
        None
    } else {
        if !js_sys::Array::is_array(&node_ids) {
            return Err(JsValue::from_str(
                "Track audience must be an array of strings or null/undefined",
            ));
        }
        let mut nodes = Vec::new();
        for value in js_sys::Array::from(&node_ids).iter() {
            let id = value
                .as_string()
                .ok_or_else(|| JsValue::from_str("Track audience entries must be strings"))?;
            nodes.push(mistlib_core::types::NodeId(id));
        }
        Some(nodes)
    };
    crate::app::set_local_track_audience(track_id, nodes)
}

/// Set RTP encoding limits for a registered local track across joined rooms.
/// Omitted limits are cleared. An omitted degradation preference is left as is.
#[wasm_bindgen]
pub fn set_local_track_encoding(
    track_id: String,
    max_bitrate_bps: Option<u32>,
    max_framerate: Option<f64>,
    degradation_preference: Option<String>,
) -> Result<(), JsValue> {
    validate_track_encoding(
        max_bitrate_bps,
        max_framerate,
        degradation_preference.as_deref(),
    )
    .map_err(JsValue::from_str)?;
    crate::app::set_local_track_encoding(
        track_id,
        max_bitrate_bps,
        max_framerate,
        degradation_preference,
    )
}

#[wasm_bindgen]
pub fn publish_local_track(track_id: String) -> Result<(), JsValue> {
    crate::app::publish_local_track(track_id)
}

#[wasm_bindgen]
pub fn unpublish_local_track(track_id: String) -> Result<(), JsValue> {
    crate::app::unpublish_local_track(track_id)
}

#[wasm_bindgen]
pub fn remove_local_track(track_id: String) -> Result<(), JsValue> {
    crate::app::remove_local_track(track_id)
}

#[wasm_bindgen]
pub fn set_local_track_enabled(track_id: String, enabled: bool) -> Result<(), JsValue> {
    crate::app::set_local_track_enabled(track_id, enabled)
}
