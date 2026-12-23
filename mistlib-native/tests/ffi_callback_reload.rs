//! Replays what the Unity Editor does with the native callbacks across Play
//! Mode sessions: each session registers callbacks from a new managed domain,
//! and the domain (with its callbacks) is freed once it unregisters them.

use mistlib::ffi::{register_event_callback, register_event_callback_v2};
use mistlib::{dispatch_event, register_raw_handler, EVENT_RAW};
use mistlib_core::types::NodeId;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

const PEER: &str = "ffi-callback-reload-peer";

/// Set while the current "domain" may be called; cleared when it is freed.
static DOMAIN_ALIVE: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static CALLS_AFTER_FREE: AtomicUsize = AtomicUsize::new(0);
static FIRST_CALL: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

unsafe extern "C" fn on_event_v2(
    _: u32,
    _: *const u8,
    _: usize,
    from_ptr: *const u8,
    from_len: usize,
    _: *const u8,
    _: usize,
) {
    let from = unsafe { std::slice::from_raw_parts(from_ptr, from_len) };
    if from != PEER.as_bytes() {
        return;
    }
    if let Some(started) = FIRST_CALL.lock().unwrap().take() {
        let _ = started.send(());
    }
    // Widen the window in which an unsafe unregister would return early.
    std::thread::sleep(Duration::from_millis(5));
    if DOMAIN_ALIVE.load(Ordering::SeqCst) {
        CALLS.fetch_add(1, Ordering::SeqCst);
    } else {
        CALLS_AFTER_FREE.fetch_add(1, Ordering::SeqCst);
    }
}

unsafe extern "C" fn on_event_v1(_: u32, _: *const u8, _: usize, _: *const u8, _: usize) {}

fn send(payload: &[u8]) {
    dispatch_event(EVENT_RAW, "reload-room", &NodeId(PEER.into()), payload);
}

#[test]
fn unregistered_callbacks_are_never_called_after_the_domain_is_freed() {
    let (barrier_tx, barrier_rx) = mpsc::channel();
    register_raw_handler(move |_, from, data| {
        if from == PEER && data == b"barrier" {
            let _ = barrier_tx.send(());
        }
    });

    for _session in 0..3 {
        CALLS.store(0, Ordering::SeqCst);
        DOMAIN_ALIVE.store(true, Ordering::SeqCst);
        let (started_tx, started_rx) = mpsc::channel();
        *FIRST_CALL.lock().unwrap() = Some(started_tx);
        register_event_callback(Some(on_event_v1));
        register_event_callback_v2(Some(on_event_v2));
        for _ in 0..20 {
            send(b"message");
        }
        // Wait for dispatch to start even when the host is busy, then leave
        // Play Mode while events are still queued and the callback is running.
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("callback did not start");
        register_event_callback_v2(None);
        register_event_callback(None);
        DOMAIN_ALIVE.store(false, Ordering::SeqCst);

        // Events emitted between domains (late room/peer events) are dropped.
        send(b"between sessions");
        send(b"barrier");
        barrier_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("dispatch thread stalled");
        assert!(CALLS.load(Ordering::SeqCst) > 0, "callback never ran");
        assert_eq!(CALLS_AFTER_FREE.load(Ordering::SeqCst), 0);
    }
    mistlib::clear_raw_handler();
}
