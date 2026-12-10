use crate::engine::{SessionCtx, ENGINE};
use crate::events::{dispatch_event, EVENT_ROOM_JOINED, EVENT_ROOM_JOIN_FAILED, EVENT_ROOM_LEFT};
use mistlib_core::signaling::Signaler;
use mistlib_core::types::NodeId;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};

use super::init::build_session_context;

// Reservation happens before returning to the host, including while startup
// awaits signaling. The bool records an intervening leave. A subsequent join
// clears it and piggybacks on the same build, as on wasm.
#[derive(Default)]
struct PendingJoins(HashMap<String, bool>);

impl PendingJoins {
    fn reserve(&mut self, room_id: &str) -> bool {
        if let Some(cancelled) = self.0.get_mut(room_id) {
            *cancelled = false;
            false
        } else {
            self.0.insert(room_id.to_string(), false);
            true
        }
    }

    fn cancel(&mut self, room_id: &str) -> bool {
        if let Some(cancelled) = self.0.get_mut(room_id) {
            *cancelled = true;
            true
        } else {
            false
        }
    }
}

// Lock order: JOINS -> ENGINE.sessions. Never held across an await or teardown.
static JOINS: LazyLock<Mutex<PendingJoins>> = LazyLock::new(|| Mutex::new(PendingJoins::default()));

fn room_event(code: u32, room_id: &str, payload: &[u8]) {
    dispatch_event(code, room_id, &NodeId(String::new()), payload);
}

pub(super) fn join_room(room_id: String) {
    if !ENGINE.initialized.load(Ordering::Relaxed) {
        room_event(
            EVENT_ROOM_JOIN_FAILED,
            &room_id,
            b"init() has not been called yet",
        );
        return;
    }

    {
        let mut joins = JOINS.lock().unwrap();
        if !joins.0.contains_key(&room_id) {
            if let Some(ctx) = ENGINE.get_session_sync(&room_id) {
                // Report readiness before any await so a leave cannot overtake it.
                room_event(EVENT_ROOM_JOINED, &room_id, &[]);
                ENGINE.runtime.spawn(async move { reannounce(&ctx).await });
                return;
            }
        }
        if !joins.reserve(&room_id) {
            return;
        }
    }
    ENGINE.runtime.spawn(run_join(room_id));
}

async fn run_join(room_id: String) {
    loop {
        let local_id = ENGINE.self_id.lock().unwrap().clone();
        let ctx = build_session_context(room_id.clone(), local_id.clone()).await;
        ENGINE.insert_session(room_id.clone(), ctx.clone()).await;
        let result = ENGINE.start_session(&ctx).await;
        if complete_join(ctx, &local_id, result).await == JoinOutcome::Done {
            return;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum JoinOutcome {
    Done,
    /// The node id changed while the session was being built, and the room
    /// was joined again since. The stale session was removed and the
    /// reservation kept, so the caller rebuilds under the current id.
    Rebuild,
}

async fn complete_join(
    ctx: Arc<SessionCtx>,
    built_for: &NodeId,
    result: crate::error::Result<
        tokio::sync::mpsc::UnboundedReceiver<mistlib_core::transport::NetworkEvent>,
    >,
) -> JoinOutcome {
    let room_id = ctx.room_id.clone();
    let failure = {
        let mut joins = JOINS.lock().unwrap();
        let cancelled = joins.0[&room_id];
        let stale = *ENGINE.self_id.lock().unwrap() != *built_for;
        match result {
            _ if stale && !cancelled => None,
            Ok(network_rx) if !cancelled => {
                joins.0.remove(&room_id);
                ENGINE.spawn_background_loops(ctx.clone());
                room_event(EVENT_ROOM_JOINED, &room_id, &[]);
                ENGINE.runtime.spawn(async move {
                    ENGINE.process_network_events(network_rx, ctx).await;
                });
                return JoinOutcome::Done;
            }
            Ok(_) => Some("join cancelled by leave".to_string()),
            Err(err) => Some(err.to_string()),
        }
    };
    // A failed/cancelled/stale startup never became usable: clean it up. A
    // failure reports JOIN_FAILED, with no ROOM_LEFT (the same rule as wasm's
    // build path).
    ENGINE.remove_session(&room_id).await;
    teardown(&ctx).await;
    let Some(failure) = failure else {
        return JoinOutcome::Rebuild;
    };
    let mut joins = JOINS.lock().unwrap();
    joins.0.remove(&room_id);
    room_event(EVENT_ROOM_JOIN_FAILED, &room_id, failure.as_bytes());
    JoinOutcome::Done
}

async fn reannounce(ctx: &SessionCtx) {
    if let Some(wt) = ctx.link_selector.as_ref() {
        if let Err(err) = wt.announce_to_room().await {
            tracing::warn!(
                "join_room: re-announce failed for {}: {:?}",
                ctx.room_id,
                err
            );
        }
    }
}

pub(super) fn leave_room() {
    let active = {
        let mut joins = JOINS.lock().unwrap();
        for cancelled in joins.0.values_mut() {
            *cancelled = true;
        }
        let mut sessions = ENGINE.sessions.write().unwrap();
        let (pending, active) = std::mem::take(&mut *sessions)
            .into_iter()
            .partition::<Vec<_>, _>(|(room, _)| joins.0.contains_key(room));
        *sessions = pending;
        active
    };
    finish_leave(active);
}

pub(super) fn leave_room_id(room_id: String) {
    let active = {
        let mut joins = JOINS.lock().unwrap();
        if joins.cancel(&room_id) {
            return;
        }
        let mut sessions = ENGINE.sessions.write().unwrap();
        sessions
            .iter()
            .position(|(id, _)| id == &room_id)
            .map(|index| vec![sessions.remove(index)])
            .unwrap_or_default()
    };
    finish_leave(active);
}

fn finish_leave(active: Vec<(String, Arc<SessionCtx>)>) {
    let cleanup = async move {
        for (room_id, ctx) in active {
            teardown(&ctx).await;
            room_event(EVENT_ROOM_LEFT, &room_id, &[]);
        }
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        ENGINE.runtime.spawn(cleanup);
    } else {
        ENGINE.runtime.block_on(cleanup);
    }
}

async fn teardown(ctx: &SessionCtx) {
    // Stops this session's background loops, network event pump, and
    // signaling loop -- and only this session's; every other active room's
    // cancel token is untouched.
    ctx.cancel.cancel();

    if let Some(wt) = ctx.link_selector.as_ref() {
        wt.close_all_peer_connections().await;
        wt.stop_session_sweeper();
    } else {
        crate::storage::WANT_REGISTRY.room_reset(&ctx.room_id);
    }
    if let Some(signaler) = ctx.bootstrap_signaler.as_ref() {
        if let Err(err) = signaler.close().await {
            tracing::warn!(
                "leave_room: bootstrap signaling close failed for {}: {:?}",
                ctx.room_id,
                err
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const EVENT_TEST_ROOM: &str = "event-parity-room";
    type RecordedEvent = (u32, bool, Vec<u8>);
    static EVENT_SENDER: std::sync::Mutex<Option<mpsc::Sender<RecordedEvent>>> =
        std::sync::Mutex::new(None);

    unsafe extern "C" fn record_room_event(
        code: u32,
        room_ptr: *const u8,
        room_len: usize,
        _from_ptr: *const u8,
        from_len: usize,
        data_ptr: *const u8,
        data_len: usize,
    ) {
        // The dispatcher keeps the room and payload buffers valid for this call.
        let room = unsafe { std::slice::from_raw_parts(room_ptr, room_len) };
        if room != EVENT_TEST_ROOM.as_bytes() {
            return;
        }
        if let Ok(sender) = EVENT_SENDER.lock() {
            if let Some(sender) = sender.as_ref() {
                let data = unsafe { std::slice::from_raw_parts(data_ptr, data_len) };
                let _ = sender.send((code, from_len == 0, data.to_vec()));
            }
        }
    }

    #[test]
    fn pending_join_cancellation_and_rejoin_are_room_scoped() {
        let mut pending = PendingJoins::default();
        assert!(pending.reserve("a"));
        assert!(pending.reserve("b"));
        assert!(pending.cancel("a"));
        assert!(pending.0["a"]);
        assert!(!pending.0["b"]);
        assert!(!pending.reserve("a"));
        assert!(!pending.0["a"]);
        assert!(!pending.cancel("missing"));
    }
    #[test]
    fn room_callbacks_report_readiness_failure_cancellation_and_actual_leave() {
        use crate::engine::tests::session_registry::{fake_session, REGISTRY_TEST_LOCK};
        use crate::events::tests::TEST_LOCK;
        use std::time::Duration;
        let _callbacks = TEST_LOCK.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        *EVENT_SENDER.lock().unwrap() = Some(tx);
        ENGINE.global_callback_v2.set(Some(record_room_event));
        ENGINE.runtime.block_on(async {
            let _registry = REGISTRY_TEST_LOCK.lock().await;
            let room = EVENT_TEST_ROOM;
            let prepare = || async {
                JOINS.lock().unwrap().reserve(room);
                let ctx = fake_session(room);
                assert!(ENGINE.insert_session(room.to_string(), ctx.clone()).await);
                ctx
            };
            let receive_room_event = || loop {
                let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                if matches!(
                    event.0,
                    EVENT_ROOM_JOINED | EVENT_ROOM_JOIN_FAILED | EVENT_ROOM_LEFT
                ) {
                    assert!(event.1);
                    return (event.0, event.2);
                }
            };
            // Other tests may have queued a leave event before releasing the registry.
            room_event(EVENT_ROOM_LEFT, "other-room", &[]);
            let me = ENGINE.self_id.lock().unwrap().clone();
            let ctx = prepare().await;
            complete_join(
                ctx,
                &me,
                Err(crate::error::MistError::Network("startup failed".into())),
            )
            .await;
            let failure = receive_room_event();
            assert_eq!(failure.0, EVENT_ROOM_JOIN_FAILED);
            assert!(String::from_utf8(failure.1)
                .unwrap()
                .contains("startup failed"));
            assert!(!ENGINE.has_session(room).await);

            let ctx = prepare().await;
            leave_room_id(room.to_string());
            let (_, network_rx) = tokio::sync::mpsc::unbounded_channel();
            complete_join(ctx, &me, Ok(network_rx)).await;
            assert_eq!(
                receive_room_event(),
                (EVENT_ROOM_JOIN_FAILED, b"join cancelled by leave".to_vec())
            );
            assert!(!ENGINE.has_session(room).await);

            let ctx = prepare().await;
            let (_, network_rx) = tokio::sync::mpsc::unbounded_channel();
            complete_join(ctx, &me, Ok(network_rx)).await;
            assert_eq!(receive_room_event(), (EVENT_ROOM_JOINED, vec![]));
            // Re-announcing an active room reports readiness again.
            let was_initialized = ENGINE.initialized.swap(true, Ordering::Relaxed);
            join_room(room.to_string());
            ENGINE.initialized.store(was_initialized, Ordering::Relaxed);
            assert_eq!(receive_room_event(), (EVENT_ROOM_JOINED, vec![]));
            leave_room_id(room.to_string());
            assert_eq!(receive_room_event(), (EVENT_ROOM_LEFT, vec![]));
            assert!(!ENGINE.has_session(room).await);
            leave_room_id(room.to_string());
            // Queue a barrier so missing-room leave cannot hide an extra event.
            room_event(crate::events::EVENT_OVERLAY, room, b"barrier");
            loop {
                let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(!matches!(
                    event.0,
                    EVENT_ROOM_JOINED | EVENT_ROOM_JOIN_FAILED | EVENT_ROOM_LEFT
                ));
                if event.2 == b"barrier" {
                    break;
                }
            }
        });
        ENGINE.global_callback_v2.set(None);
        *EVENT_SENDER.lock().unwrap() = None;
    }

    /// Collects room lifecycle events for `room` from the Rust event hook.
    fn room_event_receiver(room: &'static str) -> std::sync::mpsc::Receiver<(u32, Vec<u8>)> {
        let (tx, rx) = std::sync::mpsc::channel();
        *ENGINE.rust_event_callback.lock().unwrap() = Some(Arc::new(move |code, _, data| {
            if matches!(
                code,
                EVENT_ROOM_JOINED | EVENT_ROOM_JOIN_FAILED | EVENT_ROOM_LEFT
            ) || data == room.as_bytes()
            {
                let _ = tx.send((code, data));
            }
        }));
        rx
    }

    /// Waits for a barrier queued behind earlier events and returns the room
    /// lifecycle events that preceded it.
    fn events_before_barrier(
        rx: &std::sync::mpsc::Receiver<(u32, Vec<u8>)>,
        room: &'static str,
    ) -> Vec<(u32, Vec<u8>)> {
        room_event(crate::events::EVENT_OVERLAY, room, room.as_bytes());
        let mut seen = Vec::new();
        loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            if event.0 == crate::events::EVENT_OVERLAY {
                return seen;
            }
            seen.push(event);
        }
    }

    #[test]
    fn stale_pending_join_rebuilds_under_the_current_node_id() {
        use crate::engine::tests::session_registry::{fake_session, REGISTRY_TEST_LOCK};
        use crate::events::tests::TEST_LOCK;
        let _callbacks = TEST_LOCK.lock().unwrap();
        ENGINE.runtime.block_on(async {
            let _registry = REGISTRY_TEST_LOCK.lock().await;
            let room = "stale-identity-room";
            let rx = room_event_receiver(room);
            events_before_barrier(&rx, room);
            let original_id = ENGINE.self_id.lock().unwrap().clone();
            let old_id = NodeId("previous-play-session".into());
            *ENGINE.self_id.lock().unwrap() = NodeId("next-play-session".into());

            // The build started under the previous id, and the room was
            // joined again after re-initialization (reservation not cancelled).
            JOINS.lock().unwrap().reserve(room);
            let ctx = fake_session(room);
            assert!(ENGINE.insert_session(room.to_string(), ctx.clone()).await);
            let (_, network_rx) = tokio::sync::mpsc::unbounded_channel();
            assert_eq!(
                complete_join(ctx, &old_id, Ok(network_rx)).await,
                JoinOutcome::Rebuild
            );
            assert!(!ENGINE.has_session(room).await);
            assert!(JOINS.lock().unwrap().0.contains_key(room));
            assert_eq!(events_before_barrier(&rx, room), vec![]);

            // If the room was left instead, the stale build is reported failed.
            JOINS.lock().unwrap().cancel(room);
            let ctx = fake_session(room);
            assert!(ENGINE.insert_session(room.to_string(), ctx.clone()).await);
            let (_, network_rx) = tokio::sync::mpsc::unbounded_channel();
            assert_eq!(
                complete_join(ctx, &old_id, Ok(network_rx)).await,
                JoinOutcome::Done
            );
            assert!(!ENGINE.has_session(room).await);
            assert!(!JOINS.lock().unwrap().0.contains_key(room));
            assert_eq!(
                events_before_barrier(&rx, room),
                vec![(EVENT_ROOM_JOIN_FAILED, b"join cancelled by leave".to_vec())]
            );

            *ENGINE.self_id.lock().unwrap() = original_id;
            *ENGINE.rust_event_callback.lock().unwrap() = None;
        });
    }

    #[test]
    fn reinitializing_with_a_new_node_id_leaves_rooms_of_the_previous_id() {
        use crate::engine::tests::session_registry::{fake_session, REGISTRY_TEST_LOCK};
        use crate::events::tests::TEST_LOCK;
        let _callbacks = TEST_LOCK.lock().unwrap();
        ENGINE.runtime.block_on(async {
            let _registry = REGISTRY_TEST_LOCK.lock().await;
            let room = "reinit-identity-room";
            let rx = room_event_receiver(room);
            events_before_barrier(&rx, room);
            let original_id = ENGINE.self_id.lock().unwrap().clone();
            let was_initialized = ENGINE.initialized.swap(true, Ordering::Relaxed);
            let url = ENGINE.config.lock().unwrap().signaling_url.clone();
            // Like the FFI, call from a thread outside the engine runtime.
            let initialize = |id: NodeId, url: String| {
                std::thread::spawn(move || super::super::init::initialize(id, url))
                    .join()
                    .unwrap()
            };
            let first = NodeId("first-play-session".into());
            initialize(first.clone(), url.clone());
            assert_eq!(events_before_barrier(&rx, room), vec![]);
            assert!(
                ENGINE
                    .insert_session(room.to_string(), fake_session(room))
                    .await
            );

            // Same id: the room stays joined.
            initialize(first, url.clone());
            assert!(ENGINE.has_session(room).await);
            assert_eq!(events_before_barrier(&rx, room), vec![]);

            // New id: rooms announced under the previous id are left.
            initialize(NodeId("second-play-session".into()), url);
            assert_eq!(
                events_before_barrier(&rx, room),
                vec![(EVENT_ROOM_LEFT, vec![])]
            );
            assert!(!ENGINE.has_session(room).await);

            *ENGINE.self_id.lock().unwrap() = original_id;
            ENGINE.initialized.store(was_initialized, Ordering::Relaxed);
            *ENGINE.rust_event_callback.lock().unwrap() = None;
        });
    }
}
