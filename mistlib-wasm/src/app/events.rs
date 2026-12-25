use super::{
    EVENT_CALLBACK, EVENT_PEER_CONNECTED, EVENT_PEER_DISCONNECTED, EVENT_ROOM_JOINED,
    EVENT_ROOM_JOIN_FAILED, EVENT_ROOM_LEFT,
};
use mistlib_core::engine::{EngineEvent, EngineEventHandler};
use mistlib_core::events::sender_auth;
use mistlib_core::storage::protocol::StorageFrame;
use mistlib_core::types::NodeId;

mod storage_frame;
use storage_frame::classify_raw_message;
use wasm_bindgen::prelude::*;

/// One per session (see `layers::wasm_l0::build_session`), closing over that
/// session's `room_id` so both the JS event callback and storage-control
/// replies know which room a message arrived on (multi-room contract point
/// 9: dispatch appends room_id as a 4th argument).
pub(crate) struct WasmEngineEventHandler {
    room_id: String,
}

impl WasmEngineEventHandler {
    pub(crate) fn new(room_id: String) -> Self {
        Self { room_id }
    }
}

impl EngineEventHandler for WasmEngineEventHandler {
    fn on_event(&self, event: EngineEvent) {
        self.deliver(event, "");
    }

    fn on_message(&self, event: EngineEvent, via: &NodeId) {
        self.deliver(event, &via.0);
    }
}

impl WasmEngineEventHandler {
    fn deliver(&self, event: EngineEvent, via: &str) {
        if let Some(frame) = classify_raw_message(&event) {
            if let EngineEvent::RawMessage(from, _) = &event {
                handle_storage_control_message(&self.room_id, from, frame);
            }
            return;
        }

        let callback = EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
        if let Some(f) = callback {
            let room_id = self.room_id.clone();
            let via = via.to_string();
            let (event_type, from_id, payload_vec) = event.into_application_event();
            wasm_bindgen_futures::spawn_local(async move {
                dispatch_message_event(&f, event_type, &from_id.0, &payload_vec, &room_id, &via);
            });
        }
    }
}

fn dispatch_event(
    f: &js_sys::Function,
    event_type: u32,
    from_id: &str,
    payload: &[u8],
    room_id: &str,
) {
    dispatch_message_event(f, event_type, from_id, payload, room_id, "");
}

/// Invokes the registered JS event callback via `Function::apply` with a
/// 6-element args array (event_type, from_id, payload, room_id, via,
/// sender_auth). Existing JS callbacks with fewer parameters simply ignore the
/// extra arguments, so this stays backward compatible (multi-room contract
/// point 9). `via` is empty unless the event is a message.
fn dispatch_message_event(
    f: &js_sys::Function,
    event_type: u32,
    from_id: &str,
    payload: &[u8],
    room_id: &str,
    via: &str,
) {
    let args = js_sys::Array::new();
    args.push(&JsValue::from_f64(event_type as f64));
    args.push(&JsValue::from_str(from_id));
    args.push(&js_sys::Uint8Array::from(payload).into());
    args.push(&JsValue::from_str(room_id));
    args.push(&JsValue::from_str(via));
    let auth = sender_auth(&NodeId(from_id.to_string()), &NodeId(via.to_string()));
    args.push(&JsValue::from_f64(auth as f64));
    let _ = f.apply(&JsValue::NULL, &args);
}

fn handle_storage_control_message(room_id: &str, from: &NodeId, frame: StorageFrame<'_>) {
    match frame {
        StorageFrame::Want { cid } => {
            crate::storage::handle_want(room_id.to_string(), from.clone(), cid.to_string());
        }
        StorageFrame::Have { cid, data } => {
            crate::storage::WANT_REGISTRY.with(|r| r.fulfill_in(room_id, cid, from, data.to_vec()));
        }
        StorageFrame::Query { cid } => {
            crate::storage::handle_query(room_id.to_string(), from.clone(), cid.to_string());
        }
        StorageFrame::HaveStatus { cid } => {
            crate::storage::handle_have_status(from.clone(), cid.to_string());
        }
        StorageFrame::HaveChunk {
            cid,
            chunk_index,
            chunk_total,
            data,
        } => {
            crate::storage::WANT_REGISTRY.with(|r| {
                r.fulfill_chunk_in(room_id, cid, from, chunk_index, chunk_total, data.to_vec());
            });
        }
    }
}

pub fn emit_peer_connected(node_id: NodeId, room_id: String) {
    // Already connected to the application through the peer relay?
    if crate::app::session_relayed(&room_id)
        .is_some_and(|relayed| !relayed.note_direct_connected(&node_id))
    {
        return;
    }
    emit_relay_connected(node_id, room_id);
}

/// Also used directly by the peer relay, for peers without a direct link.
pub fn emit_relay_connected(node_id: NodeId, room_id: String) {
    let callback = EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
    if let Some(f) = callback {
        wasm_bindgen_futures::spawn_local(async move {
            dispatch_event(&f, EVENT_PEER_CONNECTED, &node_id.0, b"joined", &room_id);
        });
    }
}

pub fn emit_peer_disconnected(node_id: NodeId, room_id: String) {
    handle_direct_peer_disconnected(node_id, room_id, true);
}

/// Keep transport, storage, and routing cleanup independent of whether the
/// application received a matching peer-connected event.
pub(crate) fn handle_direct_peer_disconnected(node_id: NodeId, room_id: String, notify_host: bool) {
    if crate::app::session_relayed(&room_id)
        .is_some_and(|relayed| !relayed.note_direct_disconnected(&node_id))
    {
        // Still connected through the peer relay; only storage frames in
        // flight on the direct link may be lost.
        crate::storage::WANT_REGISTRY.with(|registry| registry.sender_reset(&node_id, &room_id));
        return;
    }
    handle_peer_disconnected(node_id, room_id, notify_host);
}

/// Also used directly by the peer relay once a relayed peer is gone.
pub fn emit_relay_disconnected(node_id: NodeId, room_id: String) {
    handle_peer_disconnected(node_id, room_id, true);
}

fn handle_peer_disconnected(node_id: NodeId, room_id: String, notify_host: bool) {
    reset_storage_senders(&room_id, &node_id);
    // Per-session (multi-room contract point 9): only the affected room's
    // transport/engine react, not every joined room's.
    if let Some(webrtc) = crate::app::session_webrtc(&room_id) {
        webrtc.schedule_isolation_recovery();
        let signaler = webrtc.signaler.clone();
        let node = node_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            signaler.note_peer_disconnected(&node).await;
        });
    }
    // Trigger an immediate re-selection instead of waiting for the next
    // periodic balancer tick (up to ~2.4s), so recovery from a confirmed
    // disconnect isn't gated by tick cadence. The transport's own reconnect
    // handling (request_peers/connect) still governs the actual retry.
    if let Some(engine) = crate::app::session_engine(&room_id) {
        engine.notify_peer_disconnected();
    }
    if !notify_host {
        return;
    }
    let callback = EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
    if let Some(f) = callback {
        wasm_bindgen_futures::spawn_local(async move {
            dispatch_event(&f, EVENT_PEER_DISCONNECTED, &node_id.0, b"left", &room_id);
        });
    }
}

/// Called for teardown and replacement, including paths that detach browser
/// callbacks. Remove stale routes before resolvers check reachability.
pub(crate) fn reset_storage_senders(room_id: &str, node_id: &NodeId) {
    crate::storage::WANT_REGISTRY.with(|registry| {
        let mut affected = vec![node_id.clone()];
        if let Some(ctx) = crate::app::session_running_ctx(room_id) {
            if let Some(overlay) = ctx.overlay.as_ref() {
                let senders = registry.outstanding_senders();
                {
                    let mut rt = overlay.routing_table.lock().unwrap();
                    affected.extend(senders.into_iter().filter(|sender| {
                        sender != node_id && rt.get_next_hop(sender).as_ref() == Some(node_id)
                    }));
                    rt.on_disconnected(node_id);
                }
                // The periodic routing sync cannot see this drop any more.
                overlay.end_outgoing_stream(node_id);
            }
        }
        for sender in affected {
            registry.sender_reset(&sender, room_id);
        }
    });
}

pub(crate) fn reset_storage_room(room_id: &str) {
    if let Some(ctx) = crate::app::session_running_ctx(room_id) {
        if let Some(overlay) = ctx.overlay.as_ref() {
            *overlay.routing_table.lock().unwrap() = Default::default();
        }
    }
    crate::storage::WANT_REGISTRY.with(|registry| registry.room_reset(room_id));
}

/// Fires once a `join_room`/`join_room_async` call for `room_id` has left
/// the room in a usable state -- either because a brand new session was just
/// inserted, or because the room was already active and this call was just
/// an idempotent re-announce. This is deliberate: event-gated callers must
/// get a signal on re-join too, so `EVENT_ROOM_JOINED` may fire more than
/// once per room over the lifetime of a page, once per join call that finds
/// the room usable.
///
/// Dispatch to the JS callback is always `spawn_local`-deferred (see
/// `dispatch_event` below), so there is a window between the moment this is
/// called and the moment JS actually observes it. An intervening
/// `leave_room`/`leave_room_id` can land inside that window and queue
/// `EVENT_ROOM_LEFT` right behind it -- but never ahead of it, since both
/// events for the same room_id are dispatched via the same single-threaded
/// `spawn_local` queue, so callback delivery stays FIFO. If a caller needs
/// the *current* readiness synchronously rather than waiting on eventual
/// callback delivery, `is_room_joined` (backed by `session_exists`, which is
/// updated synchronously, not deferred) is the source of truth.
pub fn emit_room_joined(room_id: String) {
    let callback = EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
    if let Some(f) = callback {
        wasm_bindgen_futures::spawn_local(async move {
            dispatch_event(&f, EVENT_ROOM_JOINED, "", &[], &room_id);
        });
    }
}

/// Fires when a `join_room`/`join_room_async` call for `room_id` fails to
/// produce a usable session -- either `build_session` itself errored, or an
/// intervening `leave_room`/`leave_room_id` cancelled the build before it
/// could be inserted. `reason` is a human-readable string, sent as UTF-8
/// bytes in the event payload.
pub fn emit_room_join_failed(room_id: String, reason: String) {
    let callback = EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
    if let Some(f) = callback {
        wasm_bindgen_futures::spawn_local(async move {
            dispatch_event(&f, EVENT_ROOM_JOIN_FAILED, "", reason.as_bytes(), &room_id);
        });
    }
}

/// Fires after `room_id`'s session has actually been torn down, whether via
/// `leave_room_id` (one room) or `leave_room` (every joined room). Not fired
/// for a leave that only cancelled a still-in-flight join (that build
/// finishes and emits `EVENT_ROOM_JOIN_FAILED` instead, since no session was
/// ever inserted).
pub fn emit_room_left(room_id: String) {
    let callback = EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
    if let Some(f) = callback {
        wasm_bindgen_futures::spawn_local(async move {
            dispatch_event(&f, EVENT_ROOM_LEFT, "", &[], &room_id);
        });
    }
}

pub fn register_event_callback(callback: &js_sys::Function) {
    EVENT_CALLBACK.with(|cb| {
        *cb.borrow_mut() = Some(callback.clone());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::wasm_bindgen_test;

    #[wasm_bindgen_test]
    fn secondary_disconnect_preserves_main_room_storage_assembly() {
        let provider = NodeId("w15-shared-provider".into());
        crate::storage::WANT_REGISTRY.with(|registry| {
            let mut main = registry.register_attempt("w15-cross-room", provider.clone());
            let mut secondary = registry.register_attempt("w15-cross-room", provider.clone());
            registry.track_path(main.id, "w15-main");
            registry.track_path(secondary.id, "w15-secondary");
            registry.fulfill_chunk_in(
                "w15-main",
                "w15-cross-room",
                &provider,
                0,
                2,
                b"main-".to_vec(),
            );
            registry.fulfill_chunk_in(
                "w15-secondary",
                "w15-cross-room",
                &provider,
                0,
                3,
                b"old".to_vec(),
            );
            emit_peer_disconnected(provider.clone(), "w15-secondary".into());
            assert!(!main.resets.has_changed().unwrap());
            assert_eq!(*secondary.resets.borrow(), 1);
            registry.fulfill_chunk_in(
                "w15-main",
                "w15-cross-room",
                &provider,
                1,
                2,
                b"block".to_vec(),
            );
            assert_eq!(main.data.try_recv().unwrap(), b"main-block");
            registry.fulfill_chunk_in(
                "w15-secondary",
                "w15-cross-room",
                &provider,
                0,
                1,
                b"replay".to_vec(),
            );
            assert_eq!(secondary.data.try_recv().unwrap(), b"replay");
            registry.cancel_closed();
        });
    }

    #[wasm_bindgen_test]
    fn disconnect_notifies_storage_without_a_host_callback() {
        let node = NodeId("w13-disconnected-provider".into());
        crate::storage::WANT_REGISTRY.with(|registry| {
            let registration = registry.register_attempt("w13-disconnect-event", node.clone());
            registry.track_path(registration.id, "w13-missing-room");
            let mut want = registration.data;
            let resets = registration.resets;
            emit_peer_disconnected(node, "w13-missing-room".into());
            assert!(resets.has_changed().unwrap());
            assert_eq!(*resets.borrow(), 1);
            assert!(matches!(
                want.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            drop(want);
            registry.cancel_closed();
        });
    }
}
