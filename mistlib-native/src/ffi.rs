use crate::engine::{EventCallback, EventCallbackV2, EventCallbackV3, LogCallback};
use crate::host_callback::HostCallback;
use mistlib_core::node_identity::{node_id_for_public_key as derive_node_id, SIGNATURE_LEN};
use mistlib_core::types::NodeId;

pub const DELIVERY_RELIABLE: u32 = crate::app::DELIVERY_RELIABLE;
pub const DELIVERY_UNRELIABLE_ORDERED: u32 = crate::app::DELIVERY_UNRELIABLE_ORDERED;
pub const DELIVERY_UNRELIABLE: u32 = crate::app::DELIVERY_UNRELIABLE;
pub const DELIVERY_RELIABLE_UNORDERED: u32 = crate::app::DELIVERY_RELIABLE_UNORDERED;

unsafe fn copy_build_string(value: &str, buffer: *mut u8, buffer_len: usize) -> u32 {
    let bytes = value.as_bytes();
    if bytes.len() > buffer_len {
        return bytes.len() as u32;
    }

    // SAFETY: the caller guarantees that buffer is valid for buffer_len bytes,
    // and the length check above proves the copy fits.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
    }
    bytes.len() as u32
}

#[no_mangle]
/// Writes the MistLib package version embedded in this native library.
///
/// Returns the required byte length without copying when `buffer` is too
/// small, allowing callers to query the size with a zero-length buffer.
///
/// # Safety
/// `buffer` must be valid for `buffer_len` bytes.
pub unsafe extern "C" fn get_version(buffer: *mut u8, buffer_len: usize) -> u32 {
    unsafe { copy_build_string(crate::build_info::get_version(), buffer, buffer_len) }
}

#[no_mangle]
/// Writes JSON describing the exact MistLib native build that was loaded.
///
/// Returns the required byte length without copying when `buffer` is too
/// small, allowing callers to query the size with a zero-length buffer.
///
/// # Safety
/// `buffer` must be valid for `buffer_len` bytes.
pub unsafe extern "C" fn get_build_info(buffer: *mut u8, buffer_len: usize) -> u32 {
    let info = crate::build_info::get_build_info();
    unsafe { copy_build_string(&info, buffer, buffer_len) }
}

#[no_mangle]
/// # Safety
/// `room_ptr` must be valid for `room_len` bytes.
pub unsafe extern "C" fn join_room(room_ptr: *const u8, room_len: usize) {
    let room_raw = unsafe { std::slice::from_raw_parts(room_ptr, room_len) };
    let room_id = String::from_utf8_lossy(room_raw).to_string();
    crate::app::join_room(room_id);
}

/// Signs `message` (ptr, len) with the host's Ed25519 key and writes the 64-byte
/// signature to the last argument. Returns `false` if it could not sign.
pub type NodeSignCallback = unsafe extern "C" fn(*const u8, usize, *mut u8) -> bool;

static NODE_SIGN_CALLBACK: HostCallback<NodeSignCallback> = HostCallback::new();

fn sign_with_host(message: &[u8]) -> Option<[u8; SIGNATURE_LEN]> {
    let mut signature = [0; SIGNATURE_LEN];
    let mut signed = false;
    // SAFETY: both buffers outlive the call and have the documented lengths.
    NODE_SIGN_CALLBACK.call(|cb| {
        signed = unsafe { cb(message.as_ptr(), message.len(), signature.as_mut_ptr()) };
    });
    signed.then_some(signature)
}

#[no_mangle]
/// Writes the node ID (UTF-8) that is bound to a 32-byte Ed25519 public key.
///
/// Returns its byte length (34) without copying when `buffer` is too small, or 0
/// if `key_len` is not 32.
///
/// # Safety
/// `key_ptr` must be valid for `key_len` bytes and `buffer` for `buffer_len` bytes.
pub unsafe extern "C" fn node_id_for_public_key(
    key_ptr: *const u8,
    key_len: usize,
    buffer: *mut u8,
    buffer_len: usize,
) -> u32 {
    let key = unsafe { std::slice::from_raw_parts(key_ptr, key_len) };
    let Ok(key) = key.try_into() else {
        return 0;
    };
    unsafe { copy_build_string(&derive_node_id(key).0, buffer, buffer_len) }
}

#[no_mangle]
/// Sets the Ed25519 key behind a node ID from `node_id_for_public_key`. Call it
/// before joining a room under that ID; it applies to rooms joined afterwards.
///
/// `sign` must sign the exact bytes it is given. It runs on library threads,
/// possibly several at once, and should return quickly. Returns `false`, and
/// changes nothing, if the public key is not usable.
///
/// Passing NULL for `sign` forgets the key and returns `true`. Leave the rooms
/// that use it first: they can no longer connect to new peers. When this call
/// returns, the previous callback is not running and will not be called again.
///
/// # Safety
/// `key_ptr` must be valid for `key_len` bytes unless `sign` is NULL.
pub unsafe extern "C" fn set_node_identity(
    key_ptr: *const u8,
    key_len: usize,
    sign: Option<NodeSignCallback>,
) -> bool {
    if sign.is_none() {
        crate::app::clear_node_identity();
    } else {
        let key = unsafe { std::slice::from_raw_parts(key_ptr, key_len) };
        if let Err(err) = crate::app::set_node_identity(key, sign_with_host) {
            tracing::error!("set_node_identity failed: {err}");
            return false;
        }
    }
    NODE_SIGN_CALLBACK.set(sign);
    true
}

#[no_mangle]
/// Registers the log callback. Passing NULL unregisters it.
///
/// When this call returns, the previous callback is not running and will not
/// be called again, so the host may free it (for example before a Unity
/// domain reload). A callback that re-registers from inside its own
/// invocation does not wait for itself.
pub extern "C" fn register_log_callback(cb: Option<LogCallback>) {
    match cb {
        Some(cb) => crate::app::register_log_callback(cb),
        None => crate::app::clear_log_callback(),
    }
}

#[no_mangle]
/// Registers the event callback. Passing NULL unregisters it, with the same
/// guarantee as `register_log_callback`.
pub extern "C" fn register_event_callback(cb: Option<EventCallback>) {
    match cb {
        Some(cb) => crate::app::register_event_callback(cb),
        None => crate::app::clear_event_callback(),
    }
}

#[no_mangle]
/// v2: same events as `register_event_callback`, tagged with the room_id
/// they occurred in (SPEC-15). If both v1 and v2 are registered, both fire.
/// Passing NULL unregisters it, with the same guarantee as
/// `register_log_callback`.
pub extern "C" fn register_event_callback_v2(cb: Option<EventCallbackV2>) {
    match cb {
        Some(cb) => crate::app::register_event_callback_v2(cb),
        None => crate::app::clear_event_callback_v2(),
    }
}

#[no_mangle]
/// v3: same events as `register_event_callback_v2`, with two more arguments
/// after `from`:
///
/// - `via` (ptr, len): for messages (`EVENT_RAW`, `EVENT_OVERLAY`), the
///   neighbour that handed the message over. Empty for every other event.
/// - `sender_auth`: `1` if `from` is verified: a key-bound ID (see
///   `set_node_identity`) that sent the message directly. Treat every other
///   value as unverified.
///
/// `from` is what the sender wrote. Use it for addressing, not to authorize
/// anything, even when it equals `via`. All registered versions fire. Passing
/// NULL unregisters it, with the same guarantee as `register_log_callback`.
pub extern "C" fn register_event_callback_v3(cb: Option<EventCallbackV3>) {
    match cb {
        Some(cb) => crate::app::register_event_callback_v3(cb),
        None => crate::app::clear_event_callback_v3(),
    }
}

#[no_mangle]
/// # Safety
/// `id_ptr` must be valid for `id_len` bytes and `url_ptr` must be valid for `url_len` bytes.
pub unsafe extern "C" fn init(
    id_ptr: *const u8,
    id_len: usize,
    url_ptr: *const u8,
    url_len: usize,
) {
    let id_raw = unsafe { std::slice::from_raw_parts(id_ptr, id_len) };
    let local_id = String::from_utf8_lossy(id_raw).to_string();

    let url_raw = unsafe { std::slice::from_raw_parts(url_ptr, url_len) };
    let signaling_url = String::from_utf8_lossy(url_raw).to_string();

    crate::app::init(local_id, signaling_url);
}

#[no_mangle]
/// # Safety
/// `id_ptr` must be valid for `id_len` bytes and `config_ptr` must be valid for `config_len` bytes.
pub unsafe extern "C" fn init_with_config(
    id_ptr: *const u8,
    id_len: usize,
    config_ptr: *const u8,
    config_len: usize,
) -> bool {
    let id_raw = unsafe { std::slice::from_raw_parts(id_ptr, id_len) };
    let local_id = String::from_utf8_lossy(id_raw).to_string();

    let config_raw = unsafe { std::slice::from_raw_parts(config_ptr, config_len) };

    crate::app::init_with_config(local_id, config_raw)
}

/// Leaves every active room.
#[no_mangle]
pub extern "C" fn leave_all_rooms() {
    crate::app::leave_all_rooms();
}

/// Deprecated since 0.7.0: use `leave_all_rooms()`.
/// This legacy C symbol still takes no arguments and leaves every room.
/// A per-room `leave_room(room_ptr, room_len)` is planned for a later release.
#[no_mangle]
pub extern "C" fn leave_room() {
    leave_all_rooms();
}

/// Deprecated name since 0.7.0; retained for native ABI compatibility.
/// Use this per-room symbol until a later release introduces `leave_room(room_ptr, room_len)`.
/// Leaves only `room_id`'s session, leaving every other active room
/// untouched. Not-joined is a no-op.
///
/// # Safety
/// `room_ptr` must be valid for `room_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn leave_room_id(room_ptr: *const u8, room_len: usize) {
    let room_raw = unsafe { std::slice::from_raw_parts(room_ptr, room_len) };
    let room_id = String::from_utf8_lossy(room_raw).to_string();
    crate::app::leave_room_id(room_id);
}

#[no_mangle]
pub extern "C" fn update_position(x: f32, y: f32, z: f32) {
    crate::app::update_position(x, y, z);
}

#[no_mangle]
/// Room-scoped `update_position`: only `room_id`'s session sees it.
///
/// # Safety
/// `room_ptr` must be valid for `room_len` bytes.
pub unsafe extern "C" fn update_position_in_room(
    room_ptr: *const u8,
    room_len: usize,
    x: f32,
    y: f32,
    z: f32,
) {
    let room_raw = unsafe { std::slice::from_raw_parts(room_ptr, room_len) };
    let room_id = String::from_utf8_lossy(room_raw).to_string();
    crate::app::update_position_in_room(room_id, x, y, z);
}

/// Update one joined ND room. Returns false without replacing the previous
/// position for a missing/legacy room or an invalid coordinate array.
///
/// # Safety
/// Non-null pointers must be readable for `room_len` UTF-8 bytes and
/// `count` aligned f32 elements respectively for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn update_position_nd_in_room(
    room_ptr: *const u8,
    room_len: usize,
    coordinates: *const f32,
    count: usize,
) -> bool {
    if room_ptr.is_null()
        || room_len == 0
        || room_len > isize::MAX as usize
        || coordinates.is_null()
        || !coordinates.is_aligned()
        || count == 0
        || count > mistlib_core::overlay::nd::max_dimensions(u32::MAX) as usize
    {
        return false;
    }
    let Ok(room) = std::str::from_utf8(unsafe { std::slice::from_raw_parts(room_ptr, room_len) })
    else {
        return false;
    };
    let coordinates = unsafe { std::slice::from_raw_parts(coordinates, count) };
    crate::app::update_position_nd_in_room(room, coordinates)
}

#[no_mangle]
/// # Safety
/// `node_ptr` must be valid for `node_len` bytes.
pub unsafe extern "C" fn on_connected(node_ptr: *const u8, node_len: usize) {
    let node_raw = unsafe { std::slice::from_raw_parts(node_ptr, node_len) };
    let node_id = NodeId(String::from_utf8_lossy(node_raw).to_string());
    crate::app::on_connected(node_id);
}

#[no_mangle]
/// # Safety
/// `node_ptr` must be valid for `node_len` bytes.
pub unsafe extern "C" fn on_disconnected(node_ptr: *const u8, node_len: usize) {
    let node_raw = unsafe { std::slice::from_raw_parts(node_ptr, node_len) };
    let node_id = NodeId(String::from_utf8_lossy(node_raw).to_string());
    crate::app::on_disconnected(node_id);
}

#[no_mangle]
/// # Safety
/// `data` must be valid for `len` bytes.
pub unsafe extern "C" fn set_config(data: *const u8, len: usize) {
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    crate::app::set_config(slice);
}

#[no_mangle]
/// # Safety
/// `target_ptr` must be valid for `target_len` bytes and `data_ptr` must be valid for `data_len` bytes.
pub unsafe extern "C" fn send_message(
    target_ptr: *const u8,
    target_len: usize,
    data_ptr: *const u8,
    data_len: usize,
    method: u32,
) {
    let target_raw = unsafe { std::slice::from_raw_parts(target_ptr, target_len) };
    let target_id = String::from_utf8_lossy(target_raw).to_string();

    let data_raw = unsafe { std::slice::from_raw_parts(data_ptr, data_len) };

    crate::app::send_message(target_id, data_raw, method);
}

#[no_mangle]
/// Room-scoped `send_message`: errors (logged, not delivered) if `room_id`
/// isn't currently joined, instead of falling back to another room.
///
/// # Safety
/// `room_ptr`, `target_ptr`, and `data_ptr` must be valid for their
/// respective `*_len` byte counts.
pub unsafe extern "C" fn send_message_in_room(
    room_ptr: *const u8,
    room_len: usize,
    target_ptr: *const u8,
    target_len: usize,
    data_ptr: *const u8,
    data_len: usize,
    method: u32,
) {
    let room_raw = unsafe { std::slice::from_raw_parts(room_ptr, room_len) };
    let room_id = String::from_utf8_lossy(room_raw).to_string();

    let target_raw = unsafe { std::slice::from_raw_parts(target_ptr, target_len) };
    let target_id = String::from_utf8_lossy(target_raw).to_string();

    let data_raw = unsafe { std::slice::from_raw_parts(data_ptr, data_len) };

    crate::app::send_message_in_room(room_id, target_id, data_raw, method);
}

#[no_mangle]
/// Limits a local media track of `room_id`'s session to a set of peers.
/// `nodes_ptr` is a JSON array of node id strings (`["a","b"]`; `[]` = nobody);
/// a null pointer restores the default of every peer. A published track is
/// detached from peers that left the audience and attached to peers that
/// joined it; peers connecting later are checked against it. The track must
/// already be registered or published through the Rust API.
///
/// Returns 0 on success; 1 if the room isn't joined, the track is unknown or
/// `nodes_ptr` is not a JSON array of strings (logged, nothing changes).
///
/// # Safety
/// `room_ptr`, `track_ptr` must be valid for their `*_len` bytes; `nodes_ptr`
/// must be null or valid for `nodes_len` bytes.
pub unsafe extern "C" fn set_local_track_audience_in_room(
    room_ptr: *const u8,
    room_len: usize,
    track_ptr: *const u8,
    track_len: usize,
    nodes_ptr: *const u8,
    nodes_len: usize,
) -> u32 {
    let room_raw = unsafe { std::slice::from_raw_parts(room_ptr, room_len) };
    let room_id = String::from_utf8_lossy(room_raw).to_string();
    let track_raw = unsafe { std::slice::from_raw_parts(track_ptr, track_len) };
    let track_id = String::from_utf8_lossy(track_raw).to_string();
    let nodes = if nodes_ptr.is_null() {
        None
    } else {
        let raw = unsafe { std::slice::from_raw_parts(nodes_ptr, nodes_len) };
        match parse_node_id_array(raw) {
            Some(nodes) => Some(nodes),
            None => {
                tracing::warn!(
                    "set_local_track_audience_in_room: nodes is not a JSON string array"
                );
                return 1;
            }
        }
    };
    match crate::app::set_local_track_audience_blocking(&room_id, &track_id, nodes) {
        Ok(()) => 0,
        Err(err) => {
            tracing::warn!("set_local_track_audience_in_room dropped: {err}");
            1
        }
    }
}

/// `["a","b"]` -> node ids; anything but an array of strings -> `None`.
fn parse_node_id_array(raw: &[u8]) -> Option<Vec<NodeId>> {
    let ids: Vec<String> = serde_json::from_slice(raw).ok()?;
    Some(ids.into_iter().map(NodeId).collect())
}

#[no_mangle]
/// # Safety
/// `buffer` must be valid for `buffer_len` bytes.
pub unsafe extern "C" fn get_stats(buffer: *mut u8, buffer_len: usize) -> u32 {
    let json_str = crate::app::get_stats();

    let bytes = json_str.as_bytes();
    if bytes.len() > buffer_len {
        return 0;
    }

    // SAFETY: buffer is valid for buffer_len bytes; we checked bytes.len() <= buffer_len above.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
    }
    bytes.len() as u32
}

#[no_mangle]
/// Stores `data` in the P2P storage and writes the resulting CID (UTF-8) into `cid_buffer`.
///
/// Returns the CID byte length on success, or 0 on failure (storage uninitialized,
/// add error, or `cid_buffer` too small).
///
/// # Safety
/// `name_ptr` must be valid for `name_len` bytes, `data_ptr` for `data_len` bytes,
/// and `cid_buffer` for `cid_buffer_len` bytes.
pub unsafe extern "C" fn storage_add(
    name_ptr: *const u8,
    name_len: usize,
    data_ptr: *const u8,
    data_len: usize,
    cid_buffer: *mut u8,
    cid_buffer_len: usize,
) -> u32 {
    let name_raw = unsafe { std::slice::from_raw_parts(name_ptr, name_len) };
    let name = String::from_utf8_lossy(name_raw).to_string();

    let data = unsafe { std::slice::from_raw_parts(data_ptr, data_len) };

    let cid = match crate::app::storage_add(&name, data) {
        Ok(cid) => cid,
        Err(_) => return 0,
    };

    let bytes = cid.as_bytes();
    if bytes.len() > cid_buffer_len {
        return 0;
    }

    // SAFETY: cid_buffer is valid for cid_buffer_len bytes; we checked the length above.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), cid_buffer, bytes.len());
    }
    bytes.len() as u32
}

#[no_mangle]
/// Explicit-position variant of `storage_add` (SPEC-16): stores `data` in the
/// P2P storage tagged with world position `(x, y, z)` instead of relying on
/// auto-tagging from the caller's last `update_position`, and writes the
/// resulting CID (UTF-8) into `cid_buffer`.
///
/// Returns the CID byte length on success, or 0 on failure (storage
/// uninitialized, add error, or `cid_buffer` too small).
///
/// # Safety
/// `name_ptr` must be valid for `name_len` bytes, `data_ptr` for `data_len` bytes,
/// and `cid_buffer` for `cid_buffer_len` bytes.
pub unsafe extern "C" fn storage_add_at(
    name_ptr: *const u8,
    name_len: usize,
    data_ptr: *const u8,
    data_len: usize,
    x: f32,
    y: f32,
    z: f32,
    cid_buffer: *mut u8,
    cid_buffer_len: usize,
) -> u32 {
    let name_raw = unsafe { std::slice::from_raw_parts(name_ptr, name_len) };
    let name = String::from_utf8_lossy(name_raw).to_string();

    let data = unsafe { std::slice::from_raw_parts(data_ptr, data_len) };

    let position = Some(mistlib_core::types::Vector3::new(x, y, z));
    let cid = match crate::app::storage_add_at(&name, data, position) {
        Ok(cid) => cid,
        Err(_) => return 0,
    };

    let bytes = cid.as_bytes();
    if bytes.len() > cid_buffer_len {
        return 0;
    }

    // SAFETY: cid_buffer is valid for cid_buffer_len bytes; we checked the length above.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), cid_buffer, bytes.len());
    }
    bytes.len() as u32
}

#[no_mangle]
/// Retrieves the data for `cid` and writes it into `buffer`.
///
/// Returns the number of bytes written on success. If `buffer` is too small the
/// data is not copied and the required length is returned, so callers can query
/// the size by passing a zero-length buffer first. Returns 0 on failure
/// (storage uninitialized or get error).
///
/// # Safety
/// `cid_ptr` must be valid for `cid_len` bytes and `buffer` for `buffer_len` bytes.
pub unsafe extern "C" fn storage_get(
    cid_ptr: *const u8,
    cid_len: usize,
    buffer: *mut u8,
    buffer_len: usize,
) -> u32 {
    let cid_raw = unsafe { std::slice::from_raw_parts(cid_ptr, cid_len) };
    let cid = String::from_utf8_lossy(cid_raw).to_string();

    let data = match crate::app::storage_get(&cid) {
        Ok(data) => data,
        Err(error) => {
            tracing::warn!(%cid, %error, "storage_get failed");
            return 0;
        }
    };

    if data.len() > buffer_len {
        // Buffer too small: report the required length without copying.
        return data.len() as u32;
    }

    // SAFETY: buffer is valid for buffer_len bytes; we checked data.len() <= buffer_len above.
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len());
    }
    data.len() as u32
}

#[no_mangle]
/// # Safety
/// `buffer` must be valid for `buffer_len` bytes.
pub unsafe extern "C" fn get_config(buffer: *mut u8, buffer_len: usize) -> u32 {
    let json_str = crate::app::get_config();

    let bytes = json_str.as_bytes();
    if bytes.len() > buffer_len {
        return 0;
    }

    // SAFETY: buffer is valid for buffer_len bytes; we checked bytes.len() <= buffer_len above.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
    }
    bytes.len() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nd_export_rejects_invalid_buffers_before_session_lookup() {
        let update: unsafe extern "C" fn(*const u8, usize, *const f32, usize) -> bool =
            update_position_nd_in_room;
        let name = b"nd-ffi";
        let axes = [0.0_f32; 4];
        let args = (name.as_ptr(), name.len(), axes.as_ptr(), axes.len());
        let (id, len, ptr, count) = args;
        // SAFETY: all non-null valid buffers are live here. Invalid lengths
        // and alignment must be rejected before creating either Rust slice.
        unsafe {
            assert!(!update(std::ptr::null(), len, ptr, count));
            assert!(!update(id, 0, ptr, count));
            assert!(!update(id, usize::MAX, ptr, count));
            assert!(!update([0xff].as_ptr(), 1, ptr, count));
            assert!(!update(id, len, std::ptr::null(), count));
            assert!(!update(id, len, ptr, 0));
            assert!(!update(id, len, ptr, usize::MAX));
            assert!(!update(id, len, ptr.byte_add(1), 1));
        }
    }

    #[test]
    fn leave_exports_preserve_native_abi_and_scope() {
        use crate::engine::tests::session_registry::{fake_session, REGISTRY_TEST_LOCK};
        use crate::engine::ENGINE;
        // No ambient Tokio runtime: native leave calls synchronously finish teardown.
        let _guard = ENGINE.runtime.block_on(REGISTRY_TEST_LOCK.lock());
        let all: extern "C" fn() = leave_all_rooms;
        let legacy_all: extern "C" fn() = leave_room;
        let legacy_one: unsafe extern "C" fn(*const u8, usize) = leave_room_id;
        for leave in [all, legacy_all] {
            ENGINE.runtime.block_on(async {
                ENGINE.remove_all_sessions().await;
                ENGINE.insert_session("a".into(), fake_session("a")).await;
                ENGINE.insert_session("b".into(), fake_session("b")).await;
            });
            unsafe { legacy_one(b"a".as_ptr(), 1) };
            ENGINE.runtime.block_on(async {
                assert!(!ENGINE.has_session("a").await);
                assert!(ENGINE.has_session("b").await);
                ENGINE.insert_session("a".into(), fake_session("a")).await;
            });
            leave();
            assert!(ENGINE
                .runtime
                .block_on(ENGINE.sessions_snapshot())
                .is_empty());
        }
    }

    #[test]
    fn node_id_array_accepts_only_string_arrays() {
        let ids = parse_node_id_array(br#"["a","b"]"#).unwrap();
        assert_eq!(ids, vec![NodeId("a".into()), NodeId("b".into())]);
        assert_eq!(parse_node_id_array(b"[]").unwrap(), vec![]);
        assert!(parse_node_id_array(b"[1]").is_none());
        assert!(parse_node_id_array(br#"{"a":1}"#).is_none());
        assert!(parse_node_id_array(b"").is_none());
    }

    #[test]
    fn track_audience_export_reports_failures() {
        let (room, track) = (b"room", b"track");
        let call = |nodes: *const u8, len: usize| unsafe {
            set_local_track_audience_in_room(
                room.as_ptr(),
                room.len(),
                track.as_ptr(),
                track.len(),
                nodes,
                len,
            )
        };
        // malformed audience is rejected before the room is even looked up
        assert_eq!(call(b"nope".as_ptr(), 4), 1);
        // a null audience (everyone) on a room that isn't joined fails too
        assert_eq!(call(std::ptr::null(), 0), 1);
    }
}

#[cfg(test)]
mod delivery_mapping_tests {
    use super::*;
    #[test]
    fn ffi_delivery_codes_preserve_legacy_and_add_reliable_unordered() {
        use mistlib_core::types::DeliveryMethod;
        for (code, method) in [
            (DELIVERY_RELIABLE, DeliveryMethod::ReliableOrdered),
            (
                DELIVERY_UNRELIABLE_ORDERED,
                DeliveryMethod::UnreliableOrdered,
            ),
            (DELIVERY_UNRELIABLE, DeliveryMethod::Unreliable),
            (
                DELIVERY_RELIABLE_UNORDERED,
                DeliveryMethod::ReliableUnordered,
            ),
        ] {
            assert_eq!(DeliveryMethod::from_u32(code), method);
            assert_eq!(method as u32, code);
        }
        assert_eq!(DELIVERY_RELIABLE_UNORDERED, 3);
        assert_eq!(
            DeliveryMethod::from_u32(u32::MAX),
            DeliveryMethod::Unreliable
        );
    }
}
