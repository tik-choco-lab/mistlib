use crate::engine::{SessionCtx, ENGINE};
use crate::events::{dispatch_event, EVENT_ROOM_JOINED, EVENT_ROOM_JOIN_FAILED, EVENT_ROOM_LEFT};
use mistlib_core::signaling::reconnect::ReconnectBackoff;
use mistlib_core::signaling::Signaler;
use mistlib_core::types::NodeId;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::init::build_session_context;

// Reservation happens before returning to the host, including while startup
// awaits signaling. `cancelled` records an intervening leave. A subsequent join
// clears it and piggybacks on the same build, as on wasm.
//
// A startup that fails (typically: no relay is up yet) reports JOIN_FAILED once
// and keeps the reservation, so the room is retried in the background until it
// is joined or left. `awaited` is set while the host is still owed an outcome.
struct PendingJoin {
    cancelled: bool,
    awaited: bool,
    /// Set while waiting for the next background retry; ends that wait.
    wake: Option<CancellationToken>,
}

#[derive(Default)]
struct PendingJoins(HashMap<String, PendingJoin>, AutoJoinedRooms);

const MAX_AUTO_JOINED_ROOMS: usize = 16;

#[derive(Default)]
struct AutoJoinedRooms(HashMap<String, RoomUse>);

#[derive(Default)]
struct RoomUse {
    auto_joined: bool,
    users: usize,
    idle_since: Option<Instant>,
}

impl AutoJoinedRooms {
    fn begin(&mut self, room: &str, auto_join: bool) -> bool {
        if auto_join
            && self.0.values().filter(|entry| entry.auto_joined).count() >= MAX_AUTO_JOINED_ROOMS
        {
            return false;
        }
        let entry = self.0.entry(room.to_owned()).or_default();
        entry.auto_joined |= auto_join;
        entry.users += 1;
        entry.idle_since = None;
        true
    }

    fn end(&mut self, room: &str, now: Instant) {
        let entry = self.0.get_mut(room).unwrap();
        entry.users -= 1;
        if entry.users == 0 {
            if entry.auto_joined {
                entry.idle_since = Some(now);
            } else {
                self.0.remove(room);
            }
        }
    }

    fn release(&mut self, room: &str) {
        if let Some(entry) = self.0.get_mut(room) {
            entry.auto_joined = false;
            if entry.users == 0 {
                self.0.remove(room);
            }
        }
    }

    fn release_all(&mut self) {
        self.0.retain(|_, entry| {
            entry.auto_joined = false;
            entry.users != 0
        });
    }

    fn expired(&self, now: Instant, idle: Duration) -> Vec<String> {
        self.0
            .iter()
            .filter(|(_, entry)| {
                entry.auto_joined && entry.idle_since.is_some_and(|since| now - since >= idle)
            })
            .map(|(room, _)| room.clone())
            .collect()
    }
}

pub(crate) struct LocalRoomUse(String);

impl Drop for LocalRoomUse {
    fn drop(&mut self) {
        JOINS.lock().unwrap().1.end(&self.0, Instant::now());
    }
}

/// Reserve a local-link user and join if the room is not ready.
pub(crate) fn begin_local_room(
    room: &str,
    join_rooms: bool,
    cancel: &CancellationToken,
) -> Option<LocalRoomUse> {
    let mut joins = JOINS.lock().unwrap();
    if cancel.is_cancelled() {
        return None;
    }
    let pending = joins.0.get(room);
    let auto_join = pending.is_none() && ENGINE.get_session_sync(room).is_none();
    let needs_join = auto_join || pending.is_some();
    if pending.is_some_and(|join| join.cancelled)
        || (needs_join && (!join_rooms || !ENGINE.initialized.load(Ordering::Relaxed)))
        || !joins.1.begin(room, auto_join)
    {
        return None;
    }
    if needs_join {
        start_join(&mut joins, room.to_owned());
    }
    Some(LocalRoomUse(room.to_owned()))
}

pub(crate) fn leave_idle_local_rooms(idle: Duration) {
    let active = {
        let mut joins = JOINS.lock().unwrap();
        joins
            .1
            .expired(Instant::now(), idle)
            .into_iter()
            .filter_map(|room| remove_room(&mut joins, room))
            .collect()
    };
    finish_leave(active);
}

impl PendingJoins {
    fn reserve(&mut self, room_id: &str) -> bool {
        if let Some(join) = self.0.get_mut(room_id) {
            join.cancelled = false;
            join.awaited = true;
            join.wake();
            false
        } else {
            self.0.insert(
                room_id.to_string(),
                PendingJoin {
                    cancelled: false,
                    awaited: true,
                    wake: None,
                },
            );
            true
        }
    }

    fn cancel(&mut self, room_id: &str) -> bool {
        if let Some(join) = self.0.get_mut(room_id) {
            join.cancel();
            true
        } else {
            false
        }
    }
}

impl PendingJoin {
    fn cancel(&mut self) {
        self.cancelled = true;
        self.wake();
    }

    fn wake(&mut self) {
        if let Some(wake) = self.wake.take() {
            wake.cancel();
        }
    }
}

// Lock order: JOINS -> ENGINE.sessions. Never held across an await or teardown.
static JOINS: LazyLock<Mutex<PendingJoins>> = LazyLock::new(|| Mutex::new(PendingJoins::default()));

/// A session may already be registered while signaling is still starting.
/// Resolve under the same locks as leave to avoid accepting a cancelled join.
pub(crate) fn joined_session(room_id: &str) -> Option<Arc<SessionCtx>> {
    let joins = JOINS.lock().unwrap();
    if joins.0.contains_key(room_id) {
        return None;
    }
    ENGINE.get_session_sync(room_id)
}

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

    let mut joins = JOINS.lock().unwrap();
    joins.1.release(&room_id);
    if !joins.0.contains_key(&room_id) {
        if let Some(ctx) = ENGINE.get_session_sync(&room_id) {
            // Report readiness before any await so a leave cannot overtake it.
            room_event(EVENT_ROOM_JOINED, &room_id, &[]);
            ENGINE.runtime.spawn(async move { reannounce(&ctx).await });
            return;
        }
    }
    start_join(&mut joins, room_id);
}

fn start_join(joins: &mut PendingJoins, room_id: String) {
    if joins.reserve(&room_id) {
        ENGINE.runtime.spawn(run_join(room_id));
    }
}

async fn run_join(room_id: String) {
    let mut backoff = ReconnectBackoff::new();
    loop {
        let background = !JOINS.lock().unwrap().0[&room_id].awaited;
        let local_id = ENGINE.self_id.lock().unwrap().clone();
        let ctx = match build_session_context(room_id.clone(), local_id.clone()).await {
            Ok(ctx) => ctx,
            Err(error) => {
                // Invalid geometry or local identity cannot be repaired by
                // retrying the relay. Nothing was inserted into the registry.
                let mut joins = JOINS.lock().unwrap();
                if *ENGINE.self_id.lock().unwrap() != local_id && !joins.0[&room_id].cancelled {
                    continue;
                }
                if let Some(join) = joins.0.remove(&room_id) {
                    if join.awaited {
                        let reason = if join.cancelled {
                            CANCELLED.to_owned()
                        } else {
                            error.to_string()
                        };
                        room_event(EVENT_ROOM_JOIN_FAILED, &room_id, reason.as_bytes());
                    }
                }
                return;
            }
        };
        ENGINE.insert_session(room_id.clone(), ctx.clone()).await;
        let result = ENGINE.start_session(&ctx, background).await;
        match complete_join(ctx, &local_id, background, result).await {
            JoinOutcome::Done => return,
            JoinOutcome::Rebuild => {}
            JoinOutcome::Retry => match wait_to_retry(&room_id, backoff.next_delay()).await {
                RetryWait::Left => return,
                RetryWait::Requested => backoff = ReconnectBackoff::new(),
                RetryWait::Elapsed => {}
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RetryWait {
    Elapsed,
    /// The host joined the room again: try now and report the outcome.
    Requested,
    /// The room was left: its reservation is gone.
    Left,
}

async fn wait_to_retry(room_id: &str, delay: Duration) -> RetryWait {
    let wake = CancellationToken::new();
    if let Some(wait) = retry_state(room_id, Some(wake.clone())) {
        return wait;
    }
    tracing::info!("join_room: startup failed; retrying in {delay:?}");
    tokio::select! {
        _ = wake.cancelled() => {}
        _ = tokio::time::sleep(delay) => {}
    }
    retry_state(room_id, None).unwrap_or(RetryWait::Elapsed)
}

/// Applies a leave or join that arrived since the last failure. Without one,
/// installs `wake` and returns `None`.
fn retry_state(room_id: &str, wake: Option<CancellationToken>) -> Option<RetryWait> {
    let mut joins = JOINS.lock().unwrap();
    let join = joins.0.get_mut(room_id).expect("the retry owns the room");
    if join.cancelled {
        // A leave after a reported failure has nothing more to report, unless
        // the room was joined again in between.
        let awaited = join.awaited;
        joins.0.remove(room_id);
        if awaited {
            room_event(EVENT_ROOM_JOIN_FAILED, room_id, CANCELLED.as_bytes());
        }
        return Some(RetryWait::Left);
    }
    if join.awaited {
        join.wake = None;
        return Some(RetryWait::Requested);
    }
    join.wake = wake;
    None
}

#[derive(Debug, PartialEq, Eq)]
enum JoinOutcome {
    Done,
    /// The node id changed while the session was being built, and the room
    /// was joined again since. The stale session was removed and the
    /// reservation kept, so the caller rebuilds under the current id. Also
    /// used when the host joined again during a failed background retry.
    Rebuild,
    /// Startup failed and the failure was reported; the reservation is kept so
    /// the caller retries in the background.
    Retry,
}

const CANCELLED: &str = "join cancelled by leave";

/// Whether a later attempt with the same configuration may succeed.
fn is_retryable(err: &crate::error::MistError) -> bool {
    use crate::error::MistError;
    !matches!(
        err,
        MistError::Config(_) | MistError::Core(mistlib_core::error::MistError::Config(_))
    )
}

async fn complete_join(
    ctx: Arc<SessionCtx>,
    built_for: &NodeId,
    background: bool,
    result: crate::error::Result<
        tokio::sync::mpsc::UnboundedReceiver<mistlib_core::engine::QueuedNetworkEvent>,
    >,
) -> JoinOutcome {
    let room_id = ctx.room_id.clone();
    // `None` rebuilds; otherwise the reason and whether a retry may help.
    let failure = {
        let mut joins = JOINS.lock().unwrap();
        let cancelled = joins.0[&room_id].cancelled;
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
            Ok(_) => Some((CANCELLED.to_string(), false)),
            Err(err) => Some((err.to_string(), is_retryable(&err))),
        }
    };
    // A failed/cancelled/stale startup never became usable: clean it up. An
    // awaited failure reports JOIN_FAILED, with no ROOM_LEFT (the same rule as
    // wasm's build path).
    ENGINE.remove_session(&room_id).await;
    teardown(&ctx).await;
    let Some((reason, retryable)) = failure else {
        return JoinOutcome::Rebuild;
    };
    let mut joins = JOINS.lock().unwrap();
    let join = joins.0.get_mut(&room_id).expect("the join owns the room");
    if join.awaited && !join.cancelled && (background || reason == CANCELLED) {
        // Joined again after this attempt had been reported or cancelled: the
        // host is owed the outcome of a new attempt, not of this one.
        return JoinOutcome::Rebuild;
    }
    if std::mem::take(&mut join.awaited) {
        room_event(EVENT_ROOM_JOIN_FAILED, &room_id, reason.as_bytes());
    }
    if retryable && !join.cancelled {
        return JoinOutcome::Retry;
    }
    joins.0.remove(&room_id);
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
        for join in joins.0.values_mut() {
            join.cancel();
        }
        joins.1.release_all();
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
    let removed = remove_room(&mut JOINS.lock().unwrap(), room_id);
    finish_leave(removed.into_iter().collect());
}

fn remove_room(joins: &mut PendingJoins, room_id: String) -> Option<(String, Arc<SessionCtx>)> {
    joins.1.release(&room_id);
    if joins.cancel(&room_id) {
        return None;
    }
    let mut sessions = ENGINE.sessions.write().unwrap();
    let index = sessions.iter().position(|(id, _)| id == &room_id)?;
    Some(sessions.remove(index))
}

fn finish_leave(active: Vec<(String, Arc<SessionCtx>)>) {
    if active.is_empty() {
        return;
    }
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

    // This session's router (and its reorder buffer) is discarded with it. Keep
    // the cursors of unbroken legacy streams for the room's next session, before
    // the signaler close can drop the identity table they are validated against.
    ctx.record_stream_continuations();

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
mod local_room_tests {
    use super::*;

    #[test]
    fn auto_join_idle_counts_all_users_and_honors_host_ownership() {
        let mut rooms = AutoJoinedRooms::default();
        let now = Instant::now();
        let idle = Duration::from_secs(2);
        for id in 0..MAX_AUTO_JOINED_ROOMS {
            assert!(rooms.begin(&id.to_string(), true));
        }
        assert!(!rooms.begin("overflow", true));
        assert!(rooms.begin("0", false));
        rooms.end("0", now);
        assert!(rooms.expired(now + idle, idle).is_empty());

        rooms.end("0", now);
        assert!(rooms.expired(now + idle / 2, idle).is_empty());
        assert_eq!(rooms.expired(now + idle, idle), ["0"]);
        assert!(rooms.begin("0", false));
        assert!(rooms.expired(now + idle, idle).is_empty());

        rooms.release("0");
        rooms.end("0", now + idle);
        assert!(rooms.expired(now + idle * 2, idle).is_empty());
        assert!(rooms.begin("overflow", true));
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
        assert!(pending.0["a"].cancelled);
        assert!(!pending.0["b"].cancelled);
        assert!(!pending.reserve("a"));
        assert!(!pending.0["a"].cancelled);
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
                false,
                Err(crate::error::MistError::Config("startup failed".into())),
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
            complete_join(ctx, &me, false, Ok(network_rx)).await;
            assert_eq!(
                receive_room_event(),
                (EVENT_ROOM_JOIN_FAILED, b"join cancelled by leave".to_vec())
            );
            assert!(!ENGINE.has_session(room).await);

            let ctx = prepare().await;
            let (_, network_rx) = tokio::sync::mpsc::unbounded_channel();
            complete_join(ctx, &me, false, Ok(network_rx)).await;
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
                complete_join(ctx, &old_id, false, Ok(network_rx)).await,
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
                complete_join(ctx, &old_id, false, Ok(network_rx)).await,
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

    fn receive(rx: &std::sync::mpsc::Receiver<(u32, Vec<u8>)>, limit: Duration) -> u32 {
        rx.recv_timeout(limit).expect("room event").0
    }

    /// A loopback relay that accepts WebSocket connections and reads them.
    async fn serve_relay(port: u16) -> tokio::task::JoinHandle<()> {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        })
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn relay_config(port: u16) -> mistlib_core::config::Config {
        let mut config = ENGINE.config.lock().unwrap().clone();
        config.signaling.mode = mistlib_core::config::SignalingMode::Nostr;
        config.signaling.nostr = Some(mistlib_core::config::NostrSignalingConfig {
            relays: vec![format!("ws://127.0.0.1:{port}")],
            relay_list_url: None,
            discovery_kind: 25049,
            message_kind: 25050,
            ttl_seconds: 60,
            max_clock_skew_seconds: 300,
            invite_salt: "late-relay-test".into(),
            invite_code: "dev-invite-001".into(),
        });
        config
    }

    /// Runs `test` with the engine configured for one loopback relay port and
    /// restores the engine afterwards.
    fn with_relay_port<F, Fut>(room: &'static str, test: F)
    where
        F: FnOnce(u16, std::sync::mpsc::Receiver<(u32, Vec<u8>)>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        use crate::engine::tests::session_registry::REGISTRY_TEST_LOCK;
        use crate::events::tests::TEST_LOCK;
        let _callbacks = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ENGINE.runtime.block_on(async {
            let _registry = REGISTRY_TEST_LOCK.lock().await;
            let rx = room_event_receiver(room);
            events_before_barrier(&rx, room);
            let port = free_port();
            let config = relay_config(port);
            let original = std::mem::replace(&mut *ENGINE.config.lock().unwrap(), config);
            let was_initialized = ENGINE.initialized.swap(true, Ordering::Relaxed);
            test(port, rx).await;
            ENGINE.initialized.store(was_initialized, Ordering::Relaxed);
            *ENGINE.config.lock().unwrap() = original;
            *ENGINE.rust_event_callback.lock().unwrap() = None;
        });
    }

    /// The measured failure: a node that starts before its only relay. The
    /// failure is reported once, then the room is joined without host action.
    #[test]
    fn join_recovers_when_the_relay_starts_after_the_initial_attempts() {
        let room = "late-relay-room";
        with_relay_port(room, |port, rx| async move {
            join_room(room.to_string());
            assert_eq!(
                receive(&rx, Duration::from_secs(20)),
                EVENT_ROOM_JOIN_FAILED
            );
            assert!(!ENGINE.has_session(room).await);
            // Further background failures are not reported.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(events_before_barrier(&rx, room), vec![]);

            let relay = serve_relay(port).await;
            assert_eq!(receive(&rx, Duration::from_secs(20)), EVENT_ROOM_JOINED);
            assert!(ENGINE.has_session(room).await);
            assert!(!JOINS.lock().unwrap().0.contains_key(room));

            leave_room_id(room.to_string());
            assert_eq!(receive(&rx, Duration::from_secs(5)), EVENT_ROOM_LEFT);
            relay.abort();
        });
    }

    #[test]
    fn leave_after_a_reported_failure_stops_the_background_retry() {
        let room = "late-relay-leave-room";
        with_relay_port(room, |port, rx| async move {
            join_room(room.to_string());
            assert_eq!(
                receive(&rx, Duration::from_secs(20)),
                EVENT_ROOM_JOIN_FAILED
            );
            leave_room_id(room.to_string());
            tokio::time::timeout(Duration::from_secs(12), async {
                while JOINS.lock().unwrap().0.contains_key(room) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("leave must end the retry");
            let relay = serve_relay(port).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(!ENGINE.has_session(room).await);
            // The failure was the outcome of that join; leave adds no event.
            assert_eq!(events_before_barrier(&rx, room), vec![]);
            relay.abort();
        });
    }

    #[test]
    fn joining_again_during_the_background_retry_reports_a_new_outcome() {
        let room = "late-relay-rejoin-room";
        with_relay_port(room, |port, rx| async move {
            join_room(room.to_string());
            for _ in 0..2 {
                assert_eq!(
                    receive(&rx, Duration::from_secs(20)),
                    EVENT_ROOM_JOIN_FAILED
                );
                // Hosts written for the old contract leave and join again.
                leave_room_id(room.to_string());
                join_room(room.to_string());
            }
            let relay = serve_relay(port).await;
            // At most one more failure, if the relay missed the burst.
            while receive(&rx, Duration::from_secs(20)) != EVENT_ROOM_JOINED {}
            leave_room_id(room.to_string());
            assert_eq!(receive(&rx, Duration::from_secs(5)), EVENT_ROOM_LEFT);
            relay.abort();
        });
    }

    /// The C API: the host's callback signs, and a node ID and a key that do not
    /// belong together fail the join for good.
    #[test]
    fn node_identity_set_over_ffi_must_match_the_local_node_id() {
        use crate::ffi::{node_id_for_public_key, set_node_identity};
        use ed25519_dalek::{Signer, SigningKey};
        fn key() -> SigningKey {
            SigningKey::from_bytes(&[1; 32])
        }
        unsafe extern "C" fn sign(message: *const u8, len: usize, signature: *mut u8) -> bool {
            let message = unsafe { std::slice::from_raw_parts(message, len) };
            let signed = key().sign(message).to_bytes();
            unsafe { signature.copy_from_nonoverlapping(signed.as_ptr(), signed.len()) };
            true
        }
        let _callbacks = crate::events::tests::TEST_LOCK.lock().unwrap();
        let public_key = key().verifying_key().to_bytes();
        let mut id = [0; 64];
        let write_id = |key: &[u8], id: &mut [u8]| unsafe {
            node_id_for_public_key(key.as_ptr(), key.len(), id.as_mut_ptr(), id.len())
        };
        assert_eq!(write_id(&public_key[1..], &mut id), 0);
        assert_eq!(write_id(&public_key, &mut []), 34);
        assert_eq!(write_id(&public_key, &mut id), 34);
        let bound = NodeId(String::from_utf8(id[..34].to_vec()).unwrap());
        let plain = NodeId("plain".into());
        let build = |id: &NodeId| {
            let built = build_session_context("ffi-identity-room".into(), id.clone());
            let result = ENGINE.runtime.block_on(built);
            result.map(drop).map_err(crate::error::MistError::Core)
        };

        assert!(!is_retryable(&build(&bound).unwrap_err()));
        assert!(!unsafe { set_node_identity([0; 32].as_ptr(), 32, Some(sign)) });
        assert!(unsafe { set_node_identity(public_key.as_ptr(), 32, Some(sign)) });
        assert!(!is_retryable(&build(&plain).unwrap_err()));
        assert!(build(&bound).is_ok());
        let identity = ENGINE.node_identity.lock().unwrap().clone().unwrap();
        let proof = ENGINE.runtime.block_on(identity.prove(b"statement"));
        assert!(proof.unwrap().proves(&bound, b"statement"));

        assert!(unsafe { set_node_identity(std::ptr::null(), 0, None) });
        assert!(ENGINE.runtime.block_on(identity.prove(b"later")).is_err());
        assert!(build(&plain).is_ok());
    }

    #[test]
    fn configuration_errors_are_not_retried() {
        use crate::error::MistError;
        let core = |err| MistError::Core(err);
        assert!(!is_retryable(&MistError::Config("bad".into())));
        assert!(!is_retryable(&core(
            mistlib_core::error::MistError::Config("bad".into())
        )));
        assert!(is_retryable(&MistError::Network("refused".into())));
        assert!(is_retryable(&core(
            mistlib_core::error::MistError::Signaling("relay dropped".into())
        )));
    }

    /// A node may retry for days, so a failed attempt must free its session.
    #[test]
    fn failed_startup_does_not_leak_its_session() {
        let room = "late-relay-leak-room";
        with_relay_port(room, |port, _rx| async move {
            for mode in [
                mistlib_core::config::SignalingMode::Nostr,
                mistlib_core::config::SignalingMode::WebSocket,
            ] {
                {
                    let mut config = ENGINE.config.lock().unwrap();
                    config.signaling.mode = mode;
                    config.signaling_url = format!("ws://127.0.0.1:{port}");
                }
                let me = ENGINE.self_id.lock().unwrap().clone();
                let ctx = build_session_context(room.to_string(), me).await.unwrap();
                assert!(ENGINE.start_session(&ctx, true).await.is_err());
                teardown(&ctx).await;
                let selector = Arc::downgrade(ctx.link_selector.as_ref().unwrap());
                let signaler = Arc::downgrade(ctx.bootstrap_signaler.as_ref().unwrap());
                let overlay = Arc::downgrade(ctx.overlay.as_ref().unwrap());
                drop(ctx);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while selector.strong_count() + signaler.strong_count() + overlay.strong_count()
                        > 0
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "leaked: selector={} signaler={} overlay={}",
                        selector.strong_count(),
                        signaler.strong_count(),
                        overlay.strong_count()
                    )
                });
            }
        });
    }
}
