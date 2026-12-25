use crate::engine::{SessionCtx, ENGINE};
use mistlib_core::types::NodeId;
use std::collections::{hash_map::Entry, HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

type DirectEventQueues = HashMap<(String, NodeId), VecDeque<bool>>;
static DIRECT_EVENTS: LazyLock<Mutex<DirectEventQueues>> = LazyLock::new(Mutex::default);

fn queue_direct_event(room: String, node: NodeId, connected: bool) {
    let key = (room, node);
    match DIRECT_EVENTS.lock().unwrap().entry(key.clone()) {
        Entry::Occupied(mut queue) => {
            queue.get_mut().push_back(connected);
            return;
        }
        Entry::Vacant(queue) => {
            queue.insert(VecDeque::from([connected]));
        }
    }
    ENGINE.runtime.spawn(async move {
        loop {
            // A transport takeover must deliver the old down event before the new up.
            let connected = {
                let mut queues = DIRECT_EVENTS.lock().unwrap();
                match queues.get_mut(&key).and_then(VecDeque::pop_front) {
                    Some(connected) => connected,
                    None => {
                        queues.remove(&key);
                        return;
                    }
                }
            };
            let (room, node) = &key;
            let ctx = ENGINE.get_session(room).await;
            if connected {
                if let Some(ctx) = ctx {
                    let announce = peer_relay(Some(&ctx))
                        .is_none_or(|relay| relay.note_direct_connected(node));
                    mark_connected(&ctx, node.clone(), announce).await;
                }
            } else if peer_relay(ctx.as_ref())
                .is_some_and(|relay| !relay.note_direct_disconnected(node))
            {
                crate::storage::WANT_REGISTRY.sender_reset(node, room);
            } else {
                mark_disconnected(ctx.as_ref(), room, node).await;
                request_immediate_rebalance(ctx);
            }
        }
    });
}

pub type EventCallback = unsafe extern "C" fn(u32, *const u8, usize, *const u8, usize);
/// Same shape as `EventCallback`, with a room_id (ptr, len) pair inserted
/// immediately after `message_type` -- following the crate's existing
/// ptr+len string convention rather than a null-terminated `c_char*` (see
/// SPEC-15).
pub type EventCallbackV2 =
    unsafe extern "C" fn(u32, *const u8, usize, *const u8, usize, *const u8, usize);
/// `EventCallbackV2` plus what is known about the sender: a `via` (ptr, len)
/// pair after `from`, then a `SENDER_*` value. See [`HostEvent`].
pub type EventCallbackV3 = unsafe extern "C" fn(
    u32,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    u32,
    *const u8,
    usize,
);
pub type RustEventCallback = Arc<dyn Fn(u32, String, Vec<u8>) + Send + Sync + 'static>;
pub type RustHostEventCallback = Arc<dyn Fn(&HostEvent) + Send + Sync + 'static>;

pub use mistlib_core::events::*;

/// An application event with everything the library knows about its origin.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HostEvent {
    pub event_type: u32,
    pub room_id: String,
    /// The node the event is about. For `EVENT_RAW` and `EVENT_OVERLAY` this is
    /// the sender as written in the frame: use it for addressing, never as
    /// proof of who sent the message.
    pub from: NodeId,
    /// For `EVENT_RAW` and `EVENT_OVERLAY`, the neighbour that handed the
    /// message over: the sender itself or a node that forwarded it. Empty for
    /// every other event.
    pub via: NodeId,
    /// `SENDER_AUTHENTICATED` if `from` is verified (see [`sender_auth`]),
    /// otherwise `SENDER_UNVERIFIED`. `from == via` alone does not verify it.
    pub sender_auth: u32,
    pub data: Vec<u8>,
}

pub fn dispatch_event(message_type: u32, room_id: &str, from: &NodeId, data: &[u8]) {
    dispatch_message_event(message_type, room_id, from, &NodeId(String::new()), data);
}

/// [`dispatch_event`] for a message handed over by the neighbour `via`.
pub(crate) fn dispatch_message_event(
    message_type: u32,
    room_id: &str,
    from: &NodeId,
    via: &NodeId,
    data: &[u8],
) {
    if ENGINE
        .event_dispatch_tx
        .send(HostEvent {
            event_type: message_type,
            room_id: room_id.to_string(),
            from: from.clone(),
            via: via.clone(),
            sender_auth: sender_auth(from, via),
            data: data.to_vec(),
        })
        .is_err()
    {
        tracing::debug!("dropping FFI event for {from}: dispatch thread stopped");
        mistlib_core::stats::STATS.add_dropped_ffi_event();
    }
}

async fn mark_connected(ctx: &Arc<SessionCtx>, node_id: NodeId, announce: bool) {
    ctx.ensure_node_registered(&node_id);
    if let Some(overlay) = ctx.overlay.as_ref() {
        let mut rt = overlay.routing_table.lock().unwrap();
        rt.on_connected(node_id.clone());
    }
    if announce {
        dispatch_event(EVENT_PEER_CONNECTED, &ctx.room_id, &node_id, b"joined");
    }
}

/// Marks `node_id` connected within a specific room's session. This is the
/// path used by `WebRtcTransport`'s own ICE/data-channel handlers (see
/// `transports/webrtc/peer.rs`), which always know their own room.
pub fn on_connected_internal(room_id: String, node_id: NodeId) {
    queue_direct_event(room_id, node_id, true);
}

fn peer_relay(
    ctx: Option<&Arc<SessionCtx>>,
) -> Option<&mistlib_core::transport::peer_relay::PeerRelay> {
    ctx?.link_selector.as_ref()?.peer_relay()
}

/// The peer relay reached `node_id` without a direct link (SPEC-26).
pub(crate) fn on_relay_connected(room_id: String, node_id: NodeId) {
    ENGINE.runtime.spawn(async move {
        if let Some(ctx) = ENGINE.get_session(&room_id).await {
            mark_connected(&ctx, node_id, true).await;
        }
    });
}

/// The relayed peer is gone and has no direct link either.
pub(crate) fn on_relay_disconnected(room_id: String, node_id: NodeId) {
    ENGINE.runtime.spawn(async move {
        let ctx = ENGINE.get_session(&room_id).await;
        mark_disconnected(ctx.as_ref(), &room_id, &node_id).await;
        request_immediate_rebalance(ctx);
    });
}

/// Roomless variant for the host-facing FFI `on_connected` export, which has
/// no room of its own to scope to: applies to the first-joined session
/// (SPEC-15 rule 5's "fallback" convention).
pub fn on_connected_primary(node_id: NodeId) {
    ENGINE.runtime.spawn(async move {
        if let Some(ctx) = ENGINE.primary_session().await {
            mark_connected(&ctx, node_id, true).await;
        } else {
            tracing::debug!("on_connected: no active session, dropping notification");
        }
    });
}

async fn mark_disconnected(ctx: Option<&Arc<SessionCtx>>, room_id: &str, node_id: &NodeId) {
    reset_storage_senders(ctx, room_id, node_id);
    if let Some(signaler) = ctx.and_then(|ctx| ctx.bootstrap_signaler.as_ref()) {
        mistlib_core::signaling::Signaler::note_peer_disconnected(signaler.as_ref(), node_id).await;
    }
    mistlib_core::stats::STATS.remove_rtt(node_id);
    dispatch_event(EVENT_PEER_DISCONNECTED, room_id, node_id, b"left");
}

// Invalidate routes before waking resolvers, including WANTs to routed senders
// whose next hop was lost. Do not keep the routing lock while notifying storage.
fn reset_storage_senders(ctx: Option<&Arc<SessionCtx>>, room_id: &str, node_id: &NodeId) {
    let mut affected = vec![node_id.clone()];
    if let Some(ctx) = ctx {
        if let Some(overlay) = ctx.overlay.as_ref() {
            let senders = crate::storage::WANT_REGISTRY.outstanding_senders();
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
        crate::storage::WANT_REGISTRY.sender_reset(&sender, room_id);
    }
}

/// Full transport teardown also covers routed providers after session removal.
pub(crate) fn reset_storage_room(room_id: &str) {
    if let Some(ctx) = ENGINE.get_session_sync(room_id) {
        if let Some(overlay) = ctx.overlay.as_ref() {
            *overlay.routing_table.lock().unwrap() = Default::default();
        }
    }
    crate::storage::WANT_REGISTRY.room_reset(room_id);
}

/// Replacement and room teardown detach old callbacks, so they must explicitly
/// wake storage even when they do not emit a host disconnect event.
pub(crate) async fn reset_storage_after_teardown(room_id: &str, node_id: &NodeId) {
    let ctx = ENGINE.get_session(room_id).await;
    reset_storage_senders(ctx.as_ref(), room_id, node_id);
}

/// Session-scoped counterpart to `on_connected_internal` (see there for why
/// the WebRTC-internal path always knows its room_id).
pub fn on_disconnected_internal(room_id: String, node_id: NodeId) {
    queue_direct_event(room_id, node_id, false);
}

/// Roomless counterpart to `on_connected_primary`.
pub fn on_disconnected_primary(node_id: NodeId) {
    ENGINE.runtime.spawn(async move {
        let ctx = ENGINE.primary_session().await;
        if ctx.is_none() {
            tracing::debug!("on_disconnected: no active session, dropping notification");
        }
        let room_id = ctx.as_ref().map(|c| c.room_id.clone()).unwrap_or_default();
        mark_disconnected(ctx.as_ref(), &room_id, &node_id).await;
        request_immediate_rebalance(ctx);
    });
}

fn request_immediate_rebalance(ctx: Option<Arc<SessionCtx>>) {
    let Some(ctx) = ctx else { return };
    let Some(overlay) = ctx.overlay.as_ref() else {
        return;
    };
    let Some(wt) = ctx.link_selector.as_ref() else {
        return;
    };
    let states = wt.get_active_connection_states();
    let config = ENGINE.config.lock().unwrap().clone();
    for action in overlay.notify_peer_disconnected(&config, &states) {
        ENGINE.handle_action_for(ctx.clone(), action);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Condvar, LazyLock, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct CallbackState {
        seen: Vec<(u32, String, Vec<u8>)>,
        block_next: bool,
    }

    pub(crate) static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    static CALLBACK_STATE: LazyLock<(Mutex<CallbackState>, Condvar)> =
        LazyLock::new(|| (Mutex::new(CallbackState::default()), Condvar::new()));

    type RustCallbackSeen = Vec<(u32, String, Vec<u8>)>;
    static RUST_CALLBACK_STATE: LazyLock<(Mutex<RustCallbackSeen>, Condvar)> =
        LazyLock::new(|| (Mutex::new(Vec::new()), Condvar::new()));
    const FFI_TEST_PEER_PREFIX: &str = "ffi-callback-order-";
    const RUST_TEST_PEER: &str = "rust-callback-test-peer";

    #[test]
    fn transport_disconnect_notifies_storage_even_without_a_session_or_host_callback() {
        let _guard = TEST_LOCK.lock().unwrap();
        let node = NodeId("w13-disconnected-provider".into());
        let registry = &crate::storage::WANT_REGISTRY;
        let scoped = registry.register_attempt("w13-disconnect-event", node.clone());
        registry.track_path(scoped.id, "w13-missing-room");
        let mut want = scoped.data;
        let mut resets = scoped.resets;
        on_disconnected_internal("w13-missing-room".into(), node);
        ENGINE.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), resets.changed())
                .await
                .unwrap()
                .unwrap();
        });
        assert_eq!(*resets.borrow(), 1);
        // A disconnect wakes the resolver; it must not cancel its WANT.
        assert!(matches!(
            want.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(want);
        registry.cancel_closed();
        assert!(resets.has_changed().is_err());
    }

    #[test]
    fn disconnect_invalidates_routes_and_notifies_affected_storage_senders() {
        let registry = &crate::storage::WANT_REGISTRY;
        let relay = NodeId("w13-relay".into());
        let routed = NodeId("w13-routed-provider".into());
        let other = NodeId("w13-other-provider".into());
        let registration = registry.register_attempt("w13-route-reset", routed.clone());
        registry.track_path(registration.id, "w13-route-room");
        let want = registration.data;
        let other_registration = registry.register_attempt("w13-other-reset", other.clone());
        registry.track_path(other_registration.id, "w13-route-room");
        let other_want = other_registration.data;
        let resets = registration.resets;
        let other_resets = other_registration.resets;
        let mut ctx = crate::engine::tests::session_registry::fake_session("w13-route-room");
        let overlay = Arc::new(mistlib_core::overlay::OverlayRouter::new(
            &mistlib_core::config::Config::default(),
            ctx.node_store.clone(),
            NodeId("local".into()),
        ));
        Arc::get_mut(&mut ctx).unwrap().overlay = Some(overlay.clone());
        {
            let mut rt = overlay.routing_table.lock().unwrap();
            rt.on_connected(relay.clone());
            rt.add_route(routed.clone(), relay.clone());
        }
        reset_storage_senders(Some(&ctx), &ctx.room_id, &relay);
        assert!(overlay
            .routing_table
            .lock()
            .unwrap()
            .get_next_hop(&routed)
            .is_none());
        assert_eq!(*resets.borrow(), 1);
        assert!(!other_resets.has_changed().unwrap());
        drop((want, other_want));
        registry.cancel_closed();
    }

    #[test]
    fn secondary_disconnect_preserves_main_room_storage_assembly() {
        let registry = &crate::storage::WANT_REGISTRY;
        let provider = NodeId("w15-shared-provider".into());
        let cid = "w15-cross-room";
        let mut main = registry.register_attempt(cid, provider.clone());
        let mut secondary = registry.register_attempt(cid, provider.clone());
        registry.track_path(main.id, "w15-main");
        registry.track_path(secondary.id, "w15-secondary");
        registry.fulfill_chunk_in("w15-main", cid, &provider, 0, 2, b"main-".to_vec());
        registry.fulfill_chunk_in("w15-secondary", cid, &provider, 0, 3, b"old".to_vec());
        reset_storage_senders(None, "w15-secondary", &provider);
        assert!(!main.resets.has_changed().unwrap());
        assert_eq!(*secondary.resets.borrow(), 1);
        registry.fulfill_chunk_in("w15-main", cid, &provider, 1, 2, b"block".to_vec());
        assert_eq!(main.data.try_recv().unwrap(), b"main-block");
        registry.fulfill_chunk_in("w15-secondary", cid, &provider, 0, 1, b"replay".to_vec());
        assert_eq!(secondary.data.try_recv().unwrap(), b"replay");
        registry.cancel_closed();
    }

    unsafe extern "C" fn blocking_test_callback(
        message_type: u32,
        from_ptr: *const u8,
        from_len: usize,
        data_ptr: *const u8,
        data_len: usize,
    ) {
        let from =
            String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(from_ptr, from_len) });
        if !from.starts_with(FFI_TEST_PEER_PREFIX) {
            return;
        }
        let data = unsafe { std::slice::from_raw_parts(data_ptr, data_len) }.to_vec();

        let should_block = {
            let (lock, _) = &*CALLBACK_STATE;
            let Ok(mut state) = lock.lock() else {
                return;
            };
            let should_block = state.block_next;
            state.block_next = false;
            should_block
        };

        if should_block {
            std::thread::sleep(Duration::from_millis(100));
        }

        let (lock, cvar) = &*CALLBACK_STATE;
        if let Ok(mut state) = lock.lock() {
            state.seen.push((message_type, from.into_owned(), data));
            cvar.notify_all();
        }
    }

    #[test]
    fn dispatch_event_invokes_rust_callback_without_ffi() {
        let _guard = TEST_LOCK.lock().unwrap();
        {
            let (lock, _) = &*RUST_CALLBACK_STATE;
            lock.lock().unwrap().clear();
        }
        ENGINE.global_callback.set(None);
        *ENGINE.rust_event_callback.lock().unwrap() = Some(Arc::new(|message_type, from, data| {
            if from != RUST_TEST_PEER {
                return;
            }
            let (lock, cvar) = &*RUST_CALLBACK_STATE;
            let mut seen = lock.lock().unwrap();
            seen.push((message_type, from, data));
            cvar.notify_all();
        }));

        dispatch_event(
            EVENT_RAW,
            "test-room",
            &NodeId(RUST_TEST_PEER.to_string()),
            b"hello",
        );

        let (lock, cvar) = &*RUST_CALLBACK_STATE;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut seen = lock.lock().unwrap();
        while seen.is_empty() {
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting for Rust event callback");
            let wait = deadline.saturating_duration_since(now);
            let (next_seen, _) = cvar.wait_timeout(seen, wait).unwrap();
            seen = next_seen;
        }

        assert_eq!(seen[0].0, EVENT_RAW);
        assert_eq!(seen[0].1, RUST_TEST_PEER);
        assert_eq!(seen[0].2, b"hello");

        *ENGINE.rust_event_callback.lock().unwrap() = None;
    }

    #[test]
    fn dispatch_event_queues_while_callback_is_blocked_and_preserves_order() {
        let _guard = TEST_LOCK.lock().unwrap();
        *ENGINE.rust_event_callback.lock().unwrap() = None;
        {
            let (lock, _) = &*CALLBACK_STATE;
            let mut state = lock.lock().unwrap();
            state.seen.clear();
            state.block_next = true;
        }
        ENGINE.global_callback.set(Some(blocking_test_callback));

        for index in 0..5u32 {
            let from = NodeId(format!("{FFI_TEST_PEER_PREFIX}{index}"));
            let payload = format!("payload-{index}");
            dispatch_event(EVENT_RAW + index, "test-room", &from, payload.as_bytes());
        }

        let (lock, cvar) = &*CALLBACK_STATE;
        let (mut state, _) = cvar
            .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |state| {
                state.seen.len() < 5
            })
            .unwrap();
        let seen = std::mem::take(&mut state.seen);
        drop(state);
        ENGINE.global_callback.set(None);

        assert_eq!(seen.len(), 5, "expected five queued FFI events");
        for (index, (code, from, data)) in seen.iter().enumerate() {
            assert_eq!(*code, EVENT_RAW + index as u32);
            assert_eq!(*from, format!("{FFI_TEST_PEER_PREFIX}{index}"));
            assert_eq!(data, format!("payload-{index}").as_bytes());
        }
    }
}
