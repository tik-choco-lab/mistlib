//! Continuation of an unbroken legacy `ReliableOrdered` stream across room sessions.
//!
//! # Problem
//!
//! A room session owns its `OverlayRouter` and with it the per-source
//! `ReorderBuffer`. Leaving and re-joining in the same process rebuilds both, so
//! the fresh buffer expects seq 1 from every source. Published legacy builds
//! (no `mistproto` announcement) never reset their per-destination outgoing
//! counter when a session with a peer ends, so such a sender keeps counting
//! (seq 33, 34, ...) and the fresh buffer holds everything until
//! `REORDER_GAP_TIMEOUT`.
//!
//! # Why a continuation is safe
//!
//! When a session is torn down we record, per legacy source whose stream was
//! *contiguous* (nothing buffered-but-undelivered), the next seq we expect and
//! the sender's signaling identity. In the next session of the same room and the
//! same local `NodeId` the cursor is applied only on the first sequenced frame of
//! that source, and only if ALL of these hold:
//!
//! * the record is younger than [`CONTINUATION_TTL`];
//! * the source's *current* signaling pubkey equals the recorded one. A legacy
//!   process that restarted gets a new signaling identity and restarts at seq 1,
//!   so the same identity means the legacy counter was not reset;
//! * the source is still legacy (a `mistproto` peer restarts its stream itself);
//! * `seq == next_expected` exactly.
//!
//! With an unbroken counter, `seq == next_expected` is the immediate successor of
//! the last frame delivered to the previous session: no number is skipped. If the
//! sender transmitted anything while we were away, the first seq is larger and we
//! fall back to the ordinary fresh baseline (seq 1, same gap timeout). Delayed
//! pre-disconnect frames have `seq < next_expected` and are dropped as late
//! duplicates exactly as inside an unbroken stream: they were already delivered.
//! `msg_id` duplicate suppression is independent and unchanged.
//!
//! The record is consumed by the first sequenced frame whether or not it applied.

use crate::types::NodeId;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use web_time::{Duration, Instant};

/// Upper bound on recorded continuations. Matches `REORDER_MAX_SOURCES`: a
/// session can track at most that many sources, so one session's export never
/// exceeds it; the oldest record is evicted first when the store is full.
pub const CONTINUATION_MAX_ENTRIES: usize = 1024;
/// How long a record stays usable. A leave/re-join cycle takes seconds; ten
/// minutes covers slow re-joins while keeping small the chance that the sender's
/// counter was reset by something we cannot observe (e.g. its own LRU eviction).
pub const CONTINUATION_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Continuation {
    pub signaling_pubkey: String,
    pub next_expected: u64,
    pub recorded_at: Instant,
}

type Key = (String, NodeId, NodeId);

/// Keyed by (room, local node, source). The local node id is part of the key
/// because a legacy sender's counter is per destination: under a different local
/// id the sender starts a fresh stream at 1.
pub struct ContinuationStore {
    entries: HashMap<Key, Continuation>,
    max_entries: usize,
    ttl: Duration,
}

impl ContinuationStore {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            ttl,
        }
    }

    pub fn record(
        &mut self,
        room: &str,
        local: &NodeId,
        source: &NodeId,
        signaling_pubkey: String,
        next_expected: u64,
        now: Instant,
    ) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, c| now.saturating_duration_since(c.recorded_at) < ttl);
        let key = (room.to_owned(), local.clone(), source.clone());
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, c)| c.recorded_at)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            key,
            Continuation {
                signaling_pubkey,
                next_expected,
                recorded_at: now,
            },
        );
    }

    /// Removes and returns the record; `None` when absent or expired.
    pub fn take(
        &mut self,
        room: &str,
        local: &NodeId,
        source: &NodeId,
        now: Instant,
    ) -> Option<Continuation> {
        let key = (room.to_owned(), local.clone(), source.clone());
        let record = self.entries.remove(&key)?;
        (now.saturating_duration_since(record.recorded_at) < self.ttl).then_some(record)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

static STORE: LazyLock<Mutex<ContinuationStore>> = LazyLock::new(|| {
    Mutex::new(ContinuationStore::new(
        CONTINUATION_MAX_ENTRIES,
        CONTINUATION_TTL,
    ))
});

pub(super) fn record_global(
    room: &str,
    local: &NodeId,
    source: &NodeId,
    signaling_pubkey: String,
    next_expected: u64,
) {
    STORE.lock().expect("continuation store poisoned").record(
        room,
        local,
        source,
        signaling_pubkey,
        next_expected,
        Instant::now(),
    );
}

pub(super) fn take_global(room: &str, local: &NodeId, source: &NodeId) -> Option<Continuation> {
    STORE
        .lock()
        .expect("continuation store poisoned")
        .take(room, local, source, Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: &str) -> NodeId {
        NodeId(id.into())
    }

    #[test]
    fn take_consumes_and_respects_ttl() {
        let mut store = ContinuationStore::new(8, Duration::from_secs(10));
        let t0 = Instant::now();
        store.record("r", &n("me"), &n("a"), "pk".into(), 33, t0);
        let hit = store
            .take("r", &n("me"), &n("a"), t0 + Duration::from_secs(9))
            .expect("fresh record");
        assert_eq!(
            (hit.next_expected, hit.signaling_pubkey.as_str()),
            (33, "pk")
        );
        assert!(store.take("r", &n("me"), &n("a"), t0).is_none(), "consumed");

        store.record("r", &n("me"), &n("a"), "pk".into(), 33, t0);
        assert!(store
            .take("r", &n("me"), &n("a"), t0 + Duration::from_secs(10))
            .is_none());
        assert!(store.is_empty(), "an expired record is still removed");
    }

    #[test]
    fn store_is_bounded_and_evicts_oldest() {
        let mut store = ContinuationStore::new(2, Duration::from_secs(100));
        let t0 = Instant::now();
        store.record("r", &n("me"), &n("a"), "pa".into(), 2, t0);
        store.record(
            "r",
            &n("me"),
            &n("b"),
            "pb".into(),
            2,
            t0 + Duration::from_secs(1),
        );
        store.record(
            "r",
            &n("me"),
            &n("c"),
            "pc".into(),
            2,
            t0 + Duration::from_secs(2),
        );
        assert_eq!(store.len(), 2);
        let now = t0 + Duration::from_secs(3);
        assert!(store.take("r", &n("me"), &n("a"), now).is_none());
        assert!(store.take("r", &n("me"), &n("b"), now).is_some());
        assert!(store.take("r", &n("me"), &n("c"), now).is_some());
    }

    #[test]
    fn key_includes_room_and_local_id() {
        let mut store = ContinuationStore::new(8, Duration::from_secs(100));
        let t0 = Instant::now();
        store.record("r", &n("me"), &n("a"), "pk".into(), 5, t0);
        assert!(store.take("other", &n("me"), &n("a"), t0).is_none());
        assert!(store.take("r", &n("me2"), &n("a"), t0).is_none());
        assert!(store.take("r", &n("me"), &n("a"), t0).is_some());
    }
}
