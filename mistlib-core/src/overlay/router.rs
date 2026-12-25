use self::dedupe::{OverlaySeenCache, OVERLAY_SEEN_MAX_ENTRIES, OVERLAY_SEEN_TTL};
use self::reorder::ReorderBuffer;
use crate::config::Config;
use crate::overlay::message::ReceivedMessage;
use crate::overlay::node_store::NodeStore;
use crate::overlay::routing_table::RoutingTable;
use crate::overlay::TopologyStrategy;
use crate::signaling::MessageContent;
use crate::types::{ConnectionState, NodeId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

mod continuation;
mod dedupe;
mod envelope;
mod reorder;
mod send;
mod strategies;

pub use envelope::HandleEnvelopeResult;

/// Maximum number of per-destination sequence counters kept before the least
/// recently used one is evicted. An evicted destination restarts at seq 1;
/// the receiver's reorder buffer treats seq 1 as a sender re-baseline.
const SEQ_COUNTER_MAX_DESTINATIONS: usize = 1024;

struct SeqCounter {
    value: u64,
    last_used: web_time::Instant,
    /// This stream was restarted (link teardown or peer restart) and no
    /// sequenced message from the peer has arrived since. A peer seq 1 seen
    /// in this state is the peer's side of the same restart, not a new one,
    /// so it must not restart our stream again (otherwise two peers that both
    /// restart keep resetting each other and every message becomes seq 1).
    restarted: bool,
}

pub struct OverlayRouter {
    pub node_store: Arc<Mutex<NodeStore>>,
    pub routing_table: Arc<Mutex<RoutingTable>>,
    pub strategies: Vec<Arc<dyn TopologyStrategy>>,
    pub local_node_id: NodeId,
    pub hop_count: u32,
    pub transfer: crate::config::StorageTransferConfig,
    nd: Option<Arc<crate::overlay::nd::NdStrategy>>,
    seen_envelopes: Mutex<OverlaySeenCache>,
    /// Per-destination monotonic sequence counters (sender side).
    seq_counters: Mutex<HashMap<NodeId, SeqCounter>>,
    /// Per-source reorder buffer (receiver side).
    reorder_buffer: Mutex<ReorderBuffer<ReceivedMessage>>,
    /// Room this router serves; scopes cross-session stream continuations
    /// (`continuation.rs`). `None` disables them.
    room_id: Option<String>,
}

/// Looks up a peer's `(signaling pubkey, is_legacy)`; see `PeerProtocols::identity`.
pub type IdentityLookup<'a> = &'a dyn Fn(&NodeId) -> Option<(String, bool)>;

impl OverlayRouter {
    pub fn new(config: &Config, node_store: Arc<Mutex<NodeStore>>, local_node_id: NodeId) -> Self {
        let routing_table = Arc::new(Mutex::new(RoutingTable::new()));

        Self {
            node_store,
            routing_table,
            strategies: Vec::new(),
            local_node_id,
            hop_count: config.limits.hop_count,
            transfer: config.storage.transfer.clone(),
            nd: None,
            seen_envelopes: Mutex::new(OverlaySeenCache::new(
                OVERLAY_SEEN_TTL,
                OVERLAY_SEEN_MAX_ENTRIES,
            )),
            seq_counters: Mutex::new(HashMap::new()),
            reorder_buffer: Mutex::new(ReorderBuffer::default()),
            room_id: None,
        }
    }

    /// Names the room this router serves, enabling stream continuations across
    /// room sessions. Call before the router is shared.
    pub fn set_room_id(&mut self, room_id: String) {
        self.room_id = Some(room_id);
    }

    /// Contiguous inbound cursors `(source, next_expected)`; sources with
    /// buffered-but-undelivered frames are excluded.
    pub fn export_inbound_cursors(&self) -> Vec<(NodeId, u64)> {
        self.reorder_buffer
            .lock()
            .expect("reorder_buffer lock poisoned")
            .contiguous_cursors()
    }

    /// Call when this room session is torn down (before its signaling identity
    /// table is cleared): records a continuation for every contiguous source that
    /// is a legacy peer with a known signaling identity. Peers that announce
    /// `mistproto` restart their stream themselves and are never recorded.
    pub fn record_continuations(&self, identity: IdentityLookup<'_>) {
        let Some(room) = self.room_id.as_deref() else {
            return;
        };
        for (source, next_expected) in self.export_inbound_cursors() {
            match identity(&source) {
                Some((pubkey, true)) => {
                    tracing::debug!(
                        "[Reorder] recorded legacy stream cursor from {} at seq {}",
                        source,
                        next_expected
                    );
                    continuation::record_global(
                        room,
                        &self.local_node_id,
                        &source,
                        pubkey,
                        next_expected,
                    );
                }
                Some((_, false)) => {}
                None => tracing::debug!(
                    "[Reorder] no cursor recorded for {}: no signaling binding",
                    source
                ),
            }
        }
    }

    /// Constructs the session topology used by both native and WASM. Only an
    /// explicit room entry selects ND, including for a three-axis ND room.
    pub fn for_room(
        config: &Config,
        node_store: Arc<Mutex<NodeStore>>,
        local_node_id: NodeId,
        room_id: &str,
    ) -> crate::Result<Self> {
        let mut router = Self::new(config, node_store.clone(), local_node_id.clone());
        // Both hosts enter here. Always scope the legacy cursor to this room,
        // including when its first new stream invalidates an old XYZ cursor.
        router.set_room_id(room_id.to_owned());
        if let Some(room) = config.nd_rooms.get(room_id) {
            config.validate_nd_rooms()?;
            let nd = Arc::new(crate::overlay::nd::NdStrategy::new(
                config,
                room_id,
                room,
                local_node_id,
            )?);
            router.add_strategy(nd.clone());
            router.nd = Some(nd);
        } else {
            router.add_strategy(Arc::new(
                crate::overlay::dnve3::strategy::DNVE3Strategy::new(
                    config,
                    node_store,
                    local_node_id,
                    router.routing_table.clone(),
                ),
            ));
        }
        Ok(router)
    }

    pub fn nd(&self) -> Option<&Arc<crate::overlay::nd::NdStrategy>> {
        self.nd.as_ref()
    }

    /// Hold the sequence lock through building and committing a frame, then
    /// consume its per-destination number (starting at 1) only on success.
    /// Bounded: the least recently used counter is evicted past the cap, so a
    /// long-running node under destination churn cannot grow this map forever.
    pub(crate) fn with_next_seq<T>(
        &self,
        to: &NodeId,
        build: impl FnOnce(u64) -> crate::error::Result<T>,
    ) -> crate::error::Result<T> {
        let now = web_time::Instant::now();
        let mut counters = self
            .seq_counters
            .lock()
            .expect("seq_counters lock poisoned");
        let seq = counters.get(to).map_or(1, |counter| counter.value + 1);
        let result = build(seq)?;
        if counters.len() >= SEQ_COUNTER_MAX_DESTINATIONS && !counters.contains_key(to) {
            if let Some(oldest) = counters
                .iter()
                .min_by_key(|(_, c)| c.last_used)
                .map(|(id, _)| id.clone())
            {
                counters.remove(&oldest);
            }
        }
        let counter = counters.entry(to.clone()).or_insert(SeqCounter {
            value: 0,
            last_used: now,
            restarted: false,
        });
        counter.value = seq;
        counter.last_used = now;
        Ok(result)
    }

    /// Feeds a delivered message through the per-source reorder buffer, returning
    /// the messages now deliverable in order. `seq == 0` bypasses buffering.
    pub fn reorder_inbound(
        &self,
        from: &NodeId,
        seq: u64,
        content: MessageContent,
    ) -> Vec<MessageContent> {
        // Without a neighbour to report, the source stands in for it.
        let message = ReceivedMessage {
            via: from.clone(),
            content,
        };
        self.reorder_inbound_impl(from, seq, message, None)
            .into_iter()
            .map(|message| message.content)
            .collect()
    }

    /// Like [`Self::reorder_inbound`], but on the first sequenced frame of a
    /// source with no state it may continue an unbroken legacy stream recorded by
    /// the previous session of this room (see `continuation.rs` for the safety
    /// argument). Any condition not met falls back to `reorder_inbound`'s
    /// behaviour exactly. Each released message keeps the neighbour it arrived
    /// from, which need not be the one whose frame released it.
    pub fn reorder_inbound_with_identity(
        &self,
        from: &NodeId,
        seq: u64,
        message: ReceivedMessage,
        identity: IdentityLookup<'_>,
    ) -> Vec<ReceivedMessage> {
        self.reorder_inbound_impl(from, seq, message, Some(identity))
    }

    fn reorder_inbound_impl(
        &self,
        from: &NodeId,
        seq: u64,
        message: ReceivedMessage,
        identity: Option<IdentityLookup<'_>>,
    ) -> Vec<ReceivedMessage> {
        let (restarted, delivered) = {
            let mut buffer = self
                .reorder_buffer
                .lock()
                .expect("reorder_buffer lock poisoned");
            if seq > 0 && !buffer.has_source(from) {
                if let (Some(room), Some(identity)) = (self.room_id.as_deref(), identity) {
                    // Consumed by this first sequenced frame whether or not it applies.
                    if let Some(record) = continuation::take_global(room, &self.local_node_id, from)
                    {
                        let mismatch = match identity(from) {
                            _ if seq != record.next_expected => Some("first seq differs"),
                            None => Some("no signaling binding yet"),
                            Some((_, false)) => Some("peer is no longer legacy"),
                            Some((pubkey, true)) if pubkey != record.signaling_pubkey => {
                                Some("signaling identity changed")
                            }
                            Some(_) => None,
                        };
                        match mismatch {
                            None if buffer.seed_cursor(from, record.next_expected) => {
                                tracing::info!(
                                    "[Reorder] continuing unbroken legacy stream from {} at seq {}",
                                    from,
                                    seq
                                );
                            }
                            None => {}
                            Some(reason) => tracing::debug!(
                                "[Reorder] not continuing stream from {} (seq {}, recorded {}): {}",
                                from,
                                seq,
                                record.next_expected,
                                reason
                            ),
                        }
                    }
                }
            }
            (
                buffer.is_sender_restart(from, seq),
                buffer.accept(from, seq, message),
            )
        };
        if seq == 0 {
            return delivered;
        }
        let mut counters = self
            .seq_counters
            .lock()
            .expect("seq_counters lock poisoned");
        if let Some(counter) = counters.get_mut(from) {
            if restarted && !counter.restarted {
                // The peer restarted under the same `NodeId` (its counter is
                // back at 1). Our counter toward it still belongs to the dead
                // session, so our next message would be seq N+1 into its fresh
                // reorder buffer (expecting 1) and be held until the gap
                // timeout. Start a new stream; the receiver treats seq 1 as a
                // sender re-baseline.
                counter.value = 0;
                counter.restarted = true;
                tracing::info!(
                    "[Reorder] peer {} restarted its sequence stream; reset outgoing counter",
                    from
                );
            } else {
                // Either ordinary traffic, or the peer's seq 1 answering a
                // restart we already made: our current stream stands.
                counter.restarted = false;
            }
        }
        delivered
    }

    /// Flushes any per-source reorder gaps that have been open past the gap
    /// timeout without new traffic to trigger `reorder_inbound`'s lazy flush
    /// (e.g. the sender went idle after a relay/direct route switch).
    /// Intended to be polled from an engine's periodic background tick so a
    /// stalled gap cannot wait forever for a message that will never arrive.
    /// Returns `(source, messages)` pairs, messages in seq order.
    pub fn flush_expired_inbound(&self) -> Vec<(NodeId, Vec<ReceivedMessage>)> {
        self.reorder_buffer
            .lock()
            .expect("reorder_buffer lock poisoned")
            .flush_expired(web_time::Instant::now())
    }

    /// Test-only: replaces the reorder buffer with one using the given gap
    /// timeout. Production code always uses `REORDER_GAP_TIMEOUT` (8s, see
    /// reorder.rs); tests that need to exercise the gap-timeout flush path
    /// use this to inject a short timeout instead of sleeping for 8+ seconds.
    #[cfg(test)]
    pub(crate) fn set_reorder_gap_timeout_for_test(&self, gap_timeout: web_time::Duration) {
        *self
            .reorder_buffer
            .lock()
            .expect("reorder_buffer lock poisoned") = ReorderBuffer::new(
            self::reorder::REORDER_MAX_PER_SOURCE,
            self::reorder::REORDER_MAX_SOURCES,
            gap_timeout,
        );
    }

    /// Synchronises the routing table's direct connected set with a transport snapshot.
    pub fn sync_connection_states(
        &self,
        connected_node_states: &[(NodeId, ConnectionState)],
    ) -> HashSet<NodeId> {
        let connected = connected_node_states
            .iter()
            .filter(|(_, state)| *state == ConnectionState::Connected)
            .map(|(id, _)| id.clone())
            .collect::<HashSet<_>>();
        let dropped = self.sync_routing_table(&connected);
        // A peer in its reconnect grace (`Reconnecting`, e.g. an ICE restart)
        // is the same session resuming: keep its stream so messages still in
        // flight keep their order. Any other way of losing the link -- the
        // session was torn down (including the transport's teardown on
        // `SignalingType::Rejoin` when the peer restarted under the same
        // `NodeId`) -- ends the stream.
        let ended = dropped.into_iter().filter(|id| {
            !connected_node_states
                .iter()
                .any(|(n, state)| n == id && *state == ConnectionState::Reconnecting)
        });
        self.reset_outgoing_streams(ended);
        connected
    }

    /// Like [`Self::sync_connection_states`] for callers that only know the
    /// connected set: every lost direct link ends the outgoing stream.
    pub fn sync_connected_nodes(&self, connected: &HashSet<NodeId>) {
        let dropped = self.sync_routing_table(connected);
        self.reset_outgoing_streams(dropped);
    }

    /// Applies the connected set to the routing table and returns the nodes
    /// whose direct link was lost since the previous snapshot.
    fn sync_routing_table(&self, connected: &HashSet<NodeId>) -> Vec<NodeId> {
        let mut rt = self
            .routing_table
            .lock()
            .expect("routing_table lock poisoned");
        let previous = rt.connected_nodes.clone();
        for id in connected {
            rt.on_connected(id.clone());
        }
        let dropped: Vec<NodeId> = previous
            .into_iter()
            .filter(|id| !connected.contains(id))
            .collect();
        for id in &dropped {
            rt.on_disconnected(id);
        }
        dropped
    }

    /// Restarts our per-destination sequence stream toward `ids` at seq 1.
    ///
    /// When a peer restarts under the same `NodeId` and this node speaks
    /// first, seq N+1 would land in the peer's fresh reorder buffer, which
    /// expects seq 1, and be held until the gap timeout. Seq 1 is always accepted: the
    /// receiver treats it as a sender re-baseline, the same path as LRU
    /// counter eviction. Called after the routing-table lock is released so
    /// the two locks never nest.
    fn reset_outgoing_streams(&self, ids: impl IntoIterator<Item = NodeId>) {
        let mut counters = self
            .seq_counters
            .lock()
            .expect("seq_counters lock poisoned");
        for id in ids {
            if let Some(counter) = counters.get_mut(&id) {
                counter.value = 0;
                counter.restarted = true;
                tracing::debug!(
                    "[Reorder] direct link to {} ended; reset outgoing counter",
                    id
                );
            }
        }
    }

    /// The host transport tore down the direct session with `id` (disconnect
    /// event, or replacement by a new connection from a restarted peer) and
    /// already removed it from the routing table itself.
    ///
    /// The periodic [`Self::sync_connection_states`] only resets streams it
    /// sees drop between two snapshots. A teardown applied directly to the
    /// routing table, or a disconnect and reconnect within one tick, is never
    /// seen there. The peer's new session then gets seq N+1, or switches to
    /// seq 1 mid-stream when the peer's own seq 1 arrives. Both leave messages
    /// in its fresh reorder buffer until the gap timeout, and the second one
    /// delivers them out of order. Ending the stream here, before the host
    /// learns of the disconnect, makes the next session start at seq 1.
    ///
    /// Must not be called while holding the routing-table lock.
    pub fn end_outgoing_stream(&self, id: &NodeId) {
        // The same node can rejoin between ticks without an empty snapshot.
        if let Some(nd) = self.nd() {
            nd.forget_peer(id);
        }
        self.reset_outgoing_streams([id.clone()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn router() -> OverlayRouter {
        OverlayRouter::new(
            &Config::new_default(),
            Arc::new(Mutex::new(NodeStore::new())),
            NodeId("local".to_string()),
        )
    }

    #[test]
    fn sync_connection_states_keeps_only_connected_nodes() {
        let router = router();
        let connected = router.sync_connection_states(&[
            (NodeId("connected".to_string()), ConnectionState::Connected),
            (
                NodeId("connecting".to_string()),
                ConnectionState::Connecting,
            ),
            (
                NodeId("disconnected".to_string()),
                ConnectionState::Disconnected,
            ),
        ]);

        assert!(connected.contains(&NodeId("connected".to_string())));
        assert!(!connected.contains(&NodeId("connecting".to_string())));

        let rt = router.routing_table.lock().unwrap();
        assert!(rt
            .connected_nodes
            .contains(&NodeId("connected".to_string())));
        assert!(!rt
            .connected_nodes
            .contains(&NodeId("connecting".to_string())));
    }

    #[test]
    fn sync_connection_states_removes_routes_via_disconnected_nodes() {
        let router = router();
        let relay = NodeId("relay".to_string());
        let target = NodeId("target".to_string());
        router.sync_connection_states(&[(relay.clone(), ConnectionState::Connected)]);
        router
            .routing_table
            .lock()
            .unwrap()
            .add_route(target.clone(), relay.clone());

        router.sync_connection_states(&[]);

        assert_eq!(
            router.routing_table.lock().unwrap().get_next_hop(&target),
            None
        );
    }

    fn envelope(
        from: &str,
        to: NodeId,
        msg_id: u64,
        hop_count: u32,
    ) -> crate::overlay::OverlayEnvelope {
        crate::overlay::OverlayEnvelope {
            from: NodeId(from.to_string()),
            to,
            msg_id,
            seq: 0,
            hop_count,
            content: crate::signaling::MessageContent::Raw(bytes::Bytes::from_static(b"payload")),
        }
    }

    fn next_ordered_seq(router: &OverlayRouter, to: &NodeId) -> crate::overlay::OverlayEnvelope {
        let crate::action::OverlayAction::SendMessage { data, .. } = router.wrap_data(
            to,
            bytes::Bytes::from_static(b"payload"),
            crate::types::DeliveryMethod::ReliableOrdered,
        ) else {
            panic!("wrap_data must produce SendMessage");
        };
        crate::overlay::wire::deserialize(&data).expect("decode envelope")
    }

    fn raw_request() -> crate::signaling::MessageContent {
        crate::signaling::MessageContent::Raw(bytes::Bytes::from_static(b"req"))
    }

    /// A peer that restarts under the same `NodeId` (a short-lived CLI reusing a
    /// fixed node id) restarts its per-destination counter at 1 while this
    /// node's counter toward it keeps counting. Without a reset, the first
    /// response is seq N+1 into the restarted peer's fresh reorder buffer
    /// (expecting 1), which holds it until the gap timeout -- longer than a
    /// short-lived caller waits -- so every request times out.
    #[test]
    fn restarted_peer_seq_one_resets_our_counter_toward_it() {
        let server = router();
        let peer = NodeId("restarting-cli".to_string());

        // First run: the peer sends request seq 1, we answer; both advance.
        assert_eq!(server.reorder_inbound(&peer, 1, raw_request()).len(), 1);
        for expected in 1..=3 {
            assert_eq!(next_ordered_seq(&server, &peer).seq, expected);
        }

        // The peer process restarts: its counter is back at 1.
        assert_eq!(server.reorder_inbound(&peer, 1, raw_request()).len(), 1);

        // Our reply must now start a fresh stream, deliverable immediately by
        // the restarted peer's fresh reorder state.
        let reply = next_ordered_seq(&server, &peer);
        assert_eq!(reply.seq, 1, "counter toward a restarted peer must reset");
        let restarted_peer = router();
        assert_eq!(
            restarted_peer
                .reorder_inbound(&reply.from, reply.seq, reply.content)
                .len(),
            1,
            "first reply to a restarted peer must not be held in its reorder buffer"
        );
    }

    /// The restarted peer may not speak first (e.g. this node pushes to it as
    /// soon as it reconnects). Losing the direct link to it must restart our
    /// stream at seq 1 so its fresh reorder buffer delivers immediately.
    #[test]
    fn lost_direct_link_resets_our_counter_toward_that_peer() {
        let server = router();
        let peer = NodeId("restarting-peer".to_string());
        let other = NodeId("still-connected".to_string());
        server.sync_connected_nodes(&HashSet::from([peer.clone(), other.clone()]));
        for expected in 1..=3 {
            assert_eq!(next_ordered_seq(&server, &peer).seq, expected);
        }
        assert_eq!(next_ordered_seq(&server, &other).seq, 1);

        // The stale connection to `peer` is torn down; `other` stays up.
        server.sync_connected_nodes(&HashSet::from([other.clone()]));

        let first = next_ordered_seq(&server, &peer);
        assert_eq!(first.seq, 1, "counter toward a dropped peer must reset");
        let restarted_peer = router();
        assert_eq!(
            restarted_peer
                .reorder_inbound(&first.from, first.seq, first.content)
                .len(),
            1,
            "first message to a restarted peer must not be held in its reorder buffer"
        );
        assert_eq!(
            next_ordered_seq(&server, &other).seq,
            2,
            "peers that stay connected keep their stream"
        );
    }

    /// A reconnect grace (ICE restart) is the same session resuming; resetting
    /// there could let seq 1 overtake older messages still in flight.
    #[test]
    fn reconnect_grace_keeps_our_counter_but_teardown_resets_it() {
        let server = router();
        let peer = NodeId("blipping-peer".to_string());
        server.sync_connection_states(&[(peer.clone(), ConnectionState::Connected)]);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 1);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 2);

        server.sync_connection_states(&[(peer.clone(), ConnectionState::Reconnecting)]);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 3);

        server.sync_connection_states(&[(peer.clone(), ConnectionState::Connected)]);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 4);

        // Torn down (e.g. on Rejoin), then a fresh session starts connecting.
        server.sync_connection_states(&[(peer.clone(), ConnectionState::Connecting)]);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 1);
    }

    fn named_router(id: &str) -> OverlayRouter {
        OverlayRouter::new(
            &Config::new_default(),
            Arc::new(Mutex::new(NodeStore::new())),
            NodeId(id.to_string()),
        )
    }

    /// Sends one ordered message `from -> to` and returns (seq, delivered count).
    fn exchange(from: &OverlayRouter, to: &OverlayRouter) -> (u64, usize) {
        let env = next_ordered_seq(from, &to.local_node_id);
        let delivered = to.reorder_inbound(&env.from, env.seq, env.content).len();
        (env.seq, delivered)
    }

    /// Both sides see the link torn down (no process restart) and both reset
    /// their stream. Each side's seq 1 then looks like a restart to the other;
    /// that must not reset the other side again, or a request/response pair
    /// keeps resetting each other and every message stays seq 1 forever.
    #[test]
    fn mutual_link_reset_converges_instead_of_ping_ponging() {
        let a = named_router("a");
        let b = named_router("b");
        a.sync_connected_nodes(&HashSet::from([b.local_node_id.clone()]));
        b.sync_connected_nodes(&HashSet::from([a.local_node_id.clone()]));
        for _ in 0..3 {
            assert_eq!(exchange(&a, &b).1, 1);
            assert_eq!(exchange(&b, &a).1, 1);
        }

        a.sync_connected_nodes(&HashSet::new());
        b.sync_connected_nodes(&HashSet::new());

        assert_eq!(exchange(&a, &b), (1, 1));
        assert_eq!(exchange(&b, &a), (1, 1));
        for expected in 2..=4 {
            assert_eq!(exchange(&a, &b), (expected, 1));
            assert_eq!(exchange(&b, &a), (expected, 1));
        }
    }

    /// The peer restarted and this node noticed the teardown, so it speaks
    /// first with seq 1. The restarted peer's own first seq 1 is the other half
    /// of that restart and must not reset this node's new stream again.
    #[test]
    fn restarted_peer_answering_our_new_stream_converges() {
        let server = named_router("server");
        let old_peer = named_router("peer");
        server.sync_connected_nodes(&HashSet::from([old_peer.local_node_id.clone()]));
        for _ in 0..3 {
            exchange(&old_peer, &server);
            exchange(&server, &old_peer);
        }

        server.sync_connected_nodes(&HashSet::new());
        let peer = named_router("peer");

        assert_eq!(exchange(&server, &peer), (1, 1));
        assert_eq!(exchange(&peer, &server), (1, 1));
        for expected in 2..=4 {
            assert_eq!(exchange(&server, &peer), (expected, 1));
            assert_eq!(exchange(&peer, &server), (expected, 1));
        }
    }

    /// Only one side noticed the teardown (the other missed a quick
    /// teardown/reconnect between two snapshots). Both directions still settle
    /// on a single new stream each.
    /// The host tears the link down itself (disconnect event or peer
    /// replacement), so the periodic sync sees no drop; the peer comes back
    /// with fresh state (rejoined room or restarted process) and both sides
    /// start sending at once. Every message must be deliverable on arrival,
    /// in order: no seq N+1 into the fresh buffer, and no switch to seq 1
    /// mid-stream when the peer's seq 1 arrives.
    #[test]
    fn host_teardown_then_concurrent_sends_to_fresh_peer_stay_in_order() {
        let a = named_router("a");
        let b = named_router("b");
        a.sync_connected_nodes(&HashSet::from([b.local_node_id.clone()]));
        for _ in 0..3 {
            assert_eq!(exchange(&a, &b).1, 1);
            assert_eq!(exchange(&b, &a).1, 1);
        }

        // The host applies the teardown to the routing table directly.
        a.routing_table
            .lock()
            .unwrap()
            .on_disconnected(&b.local_node_id);
        a.end_outgoing_stream(&b.local_node_id);
        let b = named_router("b");
        // Reconnected before the next periodic snapshot: no drop seen there.
        a.sync_connected_nodes(&HashSet::from([b.local_node_id.clone()]));

        assert_eq!(exchange(&a, &b), (1, 1));
        assert_eq!(exchange(&b, &a), (1, 1));
        for expected in 2..=4 {
            assert_eq!(exchange(&a, &b), (expected, 1));
            assert_eq!(exchange(&b, &a), (expected, 1));
        }
    }

    #[test]
    fn one_sided_link_reset_converges() {
        let a = named_router("a");
        let b = named_router("b");
        a.sync_connected_nodes(&HashSet::from([b.local_node_id.clone()]));
        for _ in 0..3 {
            exchange(&a, &b);
            exchange(&b, &a);
        }

        a.sync_connected_nodes(&HashSet::new());

        assert_eq!(exchange(&a, &b), (1, 1));
        assert_eq!(exchange(&b, &a), (1, 1));
        for expected in 2..=4 {
            assert_eq!(exchange(&a, &b), (expected, 1));
            assert_eq!(exchange(&b, &a), (expected, 1));
        }
    }

    /// A peer that restarts twice under the same `NodeId` resets our stream
    /// each time, once it has spoken since our previous reset.
    #[test]
    fn repeated_peer_restarts_each_reset_our_counter() {
        let server = named_router("server");
        for _run in 0..3 {
            let peer = named_router("cli");
            assert_eq!(exchange(&peer, &server), (1, 1));
            assert_eq!(exchange(&server, &peer), (1, 1));
            assert_eq!(exchange(&server, &peer), (2, 1));
            assert_eq!(exchange(&peer, &server), (2, 1));
        }
    }

    #[test]
    fn first_seq_one_from_new_source_does_not_reset_our_counter() {
        let server = router();
        let peer = NodeId("fresh-peer".to_string());
        assert_eq!(next_ordered_seq(&server, &peer).seq, 1);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 2);
        // A first-ever seq 1 from this source (we never received from it) is
        // not evidence of a restart; our existing outgoing stream continues.
        assert_eq!(server.reorder_inbound(&peer, 1, raw_request()).len(), 1);
        assert_eq!(next_ordered_seq(&server, &peer).seq, 3);
    }

    #[test]
    fn inbound_relayed_data_clears_only_the_link_peer_once_even_if_duplicate() {
        use crate::action::OverlayAction;
        use crate::stats::{ping, STATS};
        let router = router();
        let link = NodeId("router-activity-link".into());
        let source = NodeId("router-activity-source".into());
        let frame = envelope(&source.0, router.local_node_id.clone(), 77, 1);
        // Prime duplicate suppression before either peer becomes suspect.
        assert!(
            router
                .handle_envelope(frame.clone(), link.clone())
                .should_deliver
        );
        for _ in 0..=3 {
            ping::tick_actions(&router.local_node_id, 1, &[link.clone(), source.clone()], 3);
        }
        STATS.set_rtt(link.clone(), 42.0);
        let result = router.handle_envelope(frame.clone(), link.clone());
        assert!(!result.should_deliver);
        assert!(
            matches!(result.actions.as_slice(), [OverlayAction::ClearSuspect { to }] if *to == link)
        );
        assert_eq!(STATS.ping_consecutive_misses(&link), 0);
        assert_eq!(STATS.ping_consecutive_misses(&source), 3);
        assert_eq!(STATS.rtt_millis.lock().unwrap().get(&link), Some(&42.0));
        assert!(router
            .handle_envelope(frame, link.clone())
            .actions
            .is_empty());
        STATS.remove_node(&link);
        STATS.remove_node(&source);
    }

    #[test]
    fn sealed_destination_is_never_multi_hopped_in_plaintext() {
        use crate::action::OverlayAction;
        use crate::types::DeliveryMethod;
        let router = router();
        let (hop, dest) = (NodeId("hop".into()), NodeId("sealed-dest".into()));
        let sealed = crate::overlay::routing_table::SealedPeers::default();
        router
            .routing_table
            .lock()
            .unwrap()
            .set_sealed_peers(sealed.clone());
        router.sync_connection_states(&[(hop.clone(), ConnectionState::Connected)]);
        router.learn_route(&dest, &hop);
        sealed.write().unwrap().insert(dest.clone());
        let next_hop = |action: OverlayAction| match action {
            OverlayAction::SendMessage { to, .. } => to,
            other => panic!("unexpected {other:?}"),
        };
        let local = router.wrap_data(
            &dest,
            bytes::Bytes::from_static(b"x"),
            DeliveryMethod::ReliableOrdered,
        );
        assert_eq!(next_hop(local), dest);
        // A learned route cannot reappear while sealed, nor be used afterwards.
        router.learn_route(&dest, &hop);
        let forwarded =
            router.handle_envelope(envelope("origin", dest.clone(), 991, 2), hop.clone());
        let sends: Vec<_> = forwarded
            .actions
            .into_iter()
            .filter(|a| matches!(a, OverlayAction::SendMessage { .. }))
            .map(next_hop)
            .collect();
        assert_eq!(sends, vec![dest.clone()]);
        crate::stats::STATS.remove_node(&hop);
    }

    #[test]
    fn handle_envelope_drops_duplicate_msg_id() {
        let router = router();
        let peer = NodeId("peer-a".to_string());
        let other = NodeId("peer-b".to_string());
        router.sync_connection_states(&[
            (peer.clone(), ConnectionState::Connected),
            (other.clone(), ConnectionState::Connected),
        ]);
        let envelope = envelope("peer-a", NodeId::broadcast(), 42, 2);

        let first = router.handle_envelope(envelope.clone(), peer.clone());
        assert!(first.should_deliver);
        assert_eq!(first.actions.len(), 1);

        let second = router.handle_envelope(envelope, other);
        assert!(!second.should_deliver);
        assert!(second.actions.is_empty());
    }

    /// An id of 0 skips duplicate suppression, so relaying it would let one
    /// frame circulate and multiply until its hop count runs out.
    #[test]
    fn handle_envelope_zero_msg_id_is_only_accepted_without_hops() {
        let router = router();
        let peer = NodeId("peer-a".to_string());
        router.sync_connection_states(&[
            (peer.clone(), ConnectionState::Connected),
            (NodeId("peer-b".to_string()), ConnectionState::Connected),
        ]);

        for hops in [1, 2, u32::MAX] {
            let relayed = envelope("peer-a", NodeId::broadcast(), 0, hops);
            let result = router.handle_envelope(relayed, peer.clone());
            assert!(!result.should_deliver);
            assert!(result.actions.is_empty());
        }
        let hop_local = envelope("peer-a", NodeId::broadcast(), 0, 0);
        let result = router.handle_envelope(hop_local, peer);
        assert!(result.should_deliver);
        assert!(result.actions.is_empty());
    }

    #[test]
    fn received_hop_count_is_capped() {
        use super::envelope::MAX_RECEIVED_HOP_COUNT;
        let peer = NodeId("peer-a".to_string());
        let mut config = Config::new_default();
        for (local, received, forwarded) in [
            (2, 5, 4), // a node configured with more hops is still relayed for
            (2, u32::MAX, MAX_RECEIVED_HOP_COUNT - 1),
            (20, u32::MAX, 19),
        ] {
            config.limits.hop_count = local;
            let router = OverlayRouter::new(
                &config,
                Arc::new(Mutex::new(NodeStore::new())),
                NodeId("local".to_string()),
            );
            router.sync_connection_states(&[
                (peer.clone(), ConnectionState::Connected),
                (NodeId("peer-b".to_string()), ConnectionState::Connected),
            ]);
            let result = router.handle_envelope(
                envelope("peer-a", NodeId::broadcast(), 7, received),
                peer.clone(),
            );
            let [crate::action::OverlayAction::SendMessage { data, .. }] = &result.actions[..]
            else {
                panic!("expected one forward, got {:?}", result.actions);
            };
            let sent: crate::overlay::OverlayEnvelope =
                crate::overlay::wire::deserialize(data).unwrap();
            assert_eq!(sent.hop_count, forwarded);
        }
    }

    /// `x` is an authenticated neighbour that claims to be `peer-a`.
    #[test]
    fn signaling_and_control_must_come_from_the_neighbour_they_name() {
        use crate::overlay::message::*;
        use crate::signaling::{MessageContent, SignalingData, SignalingType};
        let router = router();
        let (a, x) = (NodeId("peer-a".to_string()), NodeId("x".to_string()));
        let local = NodeId("local".to_string());
        router.sync_connection_states(&[
            (a.clone(), ConnectionState::Connected),
            (x.clone(), ConnectionState::Connected),
        ]);
        let signal = |from: &str, sender: &str, to: &NodeId, signaling_type| {
            let mut e = envelope(from, to.clone(), rand::random::<u64>() | 1, 2);
            e.content = MessageContent::Data(SignalingData {
                sender_id: NodeId(sender.to_string()),
                receiver_id: to.clone(),
                room_id: "room".to_string(),
                data: String::new(),
                signaling_type,
            });
            e
        };
        let accepted = |e, hop: &NodeId| router.handle_envelope(e, hop.clone()).should_deliver;

        for to in [&local, &NodeId::broadcast()] {
            for (from, sender) in [("peer-a", "peer-a"), ("x", "peer-a"), ("peer-a", "x")] {
                assert!(!accepted(
                    signal(from, sender, to, SignalingType::Offer),
                    &x
                ));
            }
        }
        assert!(accepted(
            signal("peer-a", "peer-a", &local, SignalingType::Offer),
            &a
        ));
        // `Rejoin` never comes from the wire, whoever sends it and wherever it goes.
        assert!(!accepted(
            signal("peer-a", "peer-a", &local, SignalingType::Rejoin),
            &a
        ));
        let far = NodeId("far".to_string());
        let relayed = signal("peer-a", "peer-a", &far, SignalingType::Rejoin);
        assert!(router
            .handle_envelope(relayed, a.clone())
            .actions
            .is_empty());
        // Other signaling is still relayed for older nodes.
        let relayed = signal("peer-a", "peer-a", &far, SignalingType::Offer);
        assert_eq!(router.handle_envelope(relayed, a.clone()).actions.len(), 1);

        for message_type in [
            OVERLAY_MSG_HEARTBEAT,
            OVERLAY_MSG_REQUEST_NODE_LIST,
            OVERLAY_MSG_NODE_LIST,
            OVERLAY_MSG_PING,
            OVERLAY_MSG_PONG,
            OVERLAY_MSG_POSITION,
        ] {
            let control = || {
                let mut e = envelope("peer-a", local.clone(), rand::random::<u64>() | 1, 2);
                e.content = MessageContent::Overlay(OverlayMessage {
                    message_type,
                    payload: Vec::new(),
                });
                e
            };
            assert!(!accepted(control(), &x), "type {message_type}");
            assert!(accepted(control(), &a), "type {message_type}");
        }
        // Application messages may still arrive through a relay.
        assert!(accepted(envelope("peer-a", local.clone(), 99, 2), &x));
    }

    #[test]
    fn handle_envelope_drops_local_echo() {
        let router = router();
        let envelope = envelope("local", NodeId::broadcast(), 99, 2);

        let result = router.handle_envelope(envelope, NodeId("peer-a".to_string()));

        assert!(!result.should_deliver);
        assert!(result.actions.is_empty());
    }

    #[test]
    fn broadcast_direct_and_relayed_duplicate_delivers_once() {
        let router_b = router();
        let a = NodeId("node-a".to_string());
        let c = NodeId("node-c".to_string());
        router_b.sync_connection_states(&[
            (a.clone(), ConnectionState::Connected),
            (c.clone(), ConnectionState::Connected),
        ]);
        let direct = envelope("node-a", NodeId::broadcast(), 7, 2);
        let mut relayed = direct.clone();
        relayed.hop_count = 1;

        let direct_result = router_b.handle_envelope(direct, a.clone());
        let relayed_result = router_b.handle_envelope(relayed, c);

        assert!(direct_result.should_deliver);
        assert_eq!(
            direct_result.actions.len(),
            1,
            "B should forward direct A broadcast to C"
        );
        assert!(!relayed_result.should_deliver);
        assert!(relayed_result.actions.is_empty());
    }

    #[test]
    fn rejected_frame_preserves_sequence_and_outgoing_state_at_varint_boundary() {
        use crate::action::OverlayAction;
        use crate::error::MistError;
        use crate::overlay::OverlayEnvelope;
        use crate::types::DeliveryMethod;
        use bytes::Bytes;
        let router = router();
        let target = NodeId("target".into());
        router.seq_counters.lock().unwrap().insert(
            target.clone(),
            SeqCounter {
                value: 250,
                last_used: web_time::Instant::now(),
                restarted: false,
            },
        );
        let rejected = router.wrap_data_checked(
            &target,
            Bytes::new(),
            DeliveryMethod::ReliableOrdered,
            |size| Err(MistError::MessageTooLarge { size, limit: 0 }),
        );
        assert!(matches!(rejected, Err(MistError::MessageTooLarge { .. })));
        assert_eq!(router.seq_counters.lock().unwrap()[&target].value, 250);
        assert_eq!(router.seen_envelopes.lock().unwrap().len(), 0);
        let mut checked_size = 0;
        let action = router
            .wrap_data_checked(
                &target,
                Bytes::new(),
                DeliveryMethod::ReliableOrdered,
                |size| {
                    checked_size = size;
                    Ok(())
                },
            )
            .unwrap();
        let OverlayAction::SendMessage { data, .. } = action else {
            panic!("send action")
        };
        assert_eq!(data.len(), checked_size);
        let envelope: OverlayEnvelope = crate::overlay::wire::deserialize(&data).unwrap();
        assert_eq!(envelope.seq, 251);
        assert_eq!(router.seen_envelopes.lock().unwrap().len(), 1);
    }

    #[test]
    fn failed_commit_preserves_sequence_and_outgoing_state() {
        use crate::error::MistError;
        use crate::types::DeliveryMethod;
        use bytes::Bytes;

        let router = router();
        let target = NodeId("target".into());
        let dispatch = |commit| {
            router.dispatch_data(
                &target,
                Bytes::new(),
                DeliveryMethod::ReliableOrdered,
                |_| Ok(()),
                commit,
            )
        };
        let reject: fn(crate::action::OverlayAction) -> crate::error::Result<u64> = |action| {
            assert_eq!(seq_of(action), 1);
            Err(MistError::Internal("queue full".into()))
        };
        assert!(dispatch(reject).is_err());
        assert!(!router.seq_counters.lock().unwrap().contains_key(&target));
        assert_eq!(router.seen_envelopes.lock().unwrap().len(), 0);
        let accept: fn(crate::action::OverlayAction) -> crate::error::Result<u64> =
            |action| Ok(seq_of(action));
        assert_eq!(dispatch(accept).unwrap(), 1);
        assert_eq!(router.seen_envelopes.lock().unwrap().len(), 1);
        // Failure must also leave an existing counter unchanged.
        assert!(router
            .dispatch_data(
                &target,
                Bytes::new(),
                DeliveryMethod::ReliableOrdered,
                |_| Ok(()),
                |action| {
                    assert_eq!(seq_of(action), 2);
                    Err::<(), _>(MistError::Internal("queue closed".into()))
                },
            )
            .is_err());
        assert_eq!(router.seen_envelopes.lock().unwrap().len(), 1);
        assert_eq!(dispatch(accept).unwrap(), 2);
    }

    #[test]
    fn outgoing_envelopes_use_nonzero_msg_id_and_are_remembered() {
        let router = router();
        let action = router.wrap_data(
            &NodeId::broadcast(),
            bytes::Bytes::from_static(b"payload"),
            crate::types::DeliveryMethod::ReliableOrdered,
        );
        let crate::action::OverlayAction::SendMessage { data, .. } = action else {
            panic!("wrap_data should produce SendMessage");
        };
        let env: crate::overlay::OverlayEnvelope =
            crate::overlay::wire::deserialize(&data).unwrap();

        assert_ne!(env.msg_id, 0);
        let echo = router.handle_envelope(env, NodeId("peer-a".to_string()));
        assert!(!echo.should_deliver);
        assert!(echo.actions.is_empty());
    }

    fn seq_of(action: crate::action::OverlayAction) -> u64 {
        let crate::action::OverlayAction::SendMessage { data, .. } = action else {
            panic!("wrap_data should produce SendMessage");
        };
        let env: crate::overlay::OverlayEnvelope =
            crate::overlay::wire::deserialize(&data).unwrap();
        env.seq
    }

    #[test]
    fn reliable_unicast_gets_monotonic_per_destination_seq() {
        let router = router();
        let dest = NodeId("dest".to_string());
        let payload = bytes::Bytes::from_static(b"payload");
        let m = crate::types::DeliveryMethod::ReliableOrdered;

        assert_eq!(seq_of(router.wrap_data(&dest, payload.clone(), m)), 1);
        assert_eq!(seq_of(router.wrap_data(&dest, payload.clone(), m)), 2);
        // Independent counter per destination.
        let other = NodeId("other".to_string());
        assert_eq!(seq_of(router.wrap_data(&other, payload, m)), 1);
    }

    #[test]
    fn broadcast_and_unreliable_carry_no_seq() {
        let router = router();
        let dest = NodeId("dest".to_string());
        let payload = bytes::Bytes::from_static(b"payload");

        // Broadcast destination: never sequenced.
        assert_eq!(
            seq_of(router.wrap_data(
                &NodeId::broadcast(),
                payload.clone(),
                crate::types::DeliveryMethod::ReliableOrdered
            )),
            0
        );
        // Non-reliable methods: never sequenced.
        assert_eq!(
            seq_of(router.wrap_data(&dest, payload, crate::types::DeliveryMethod::Unreliable)),
            0
        );
    }

    #[test]
    fn reorder_inbound_orders_per_source_and_bypasses_zero_seq() {
        let router = router();
        let src = NodeId("src".to_string());
        let raw =
            |t: &[u8]| crate::signaling::MessageContent::Raw(bytes::Bytes::copy_from_slice(t));

        // seq 2 buffered, seq 1 unblocks both.
        assert!(router.reorder_inbound(&src, 2, raw(b"m2")).is_empty());
        assert_eq!(router.reorder_inbound(&src, 1, raw(b"m1")).len(), 2);
        // seq 0 bypasses.
        assert_eq!(router.reorder_inbound(&src, 0, raw(b"ctrl")).len(), 1);
    }

    // --- Characterization tests -------------------------------------------
    //
    // These record the CURRENT behavior of the ReliableOrdered gap-timeout
    // path end-to-end, through the same public API mistlib-native's
    // engine::network.rs receive path calls (`reorder_inbound`) and that
    // wrap_data's sender-side seq assignment feeds. This is NOT a
    // specification of desired behavior: a gap that outlives
    // REORDER_GAP_TIMEOUT is silently skipped (no error surfaced to the
    // caller, see `SourceState::flush` in reorder.rs) and the eventually-late
    // message is then silently dropped (`seq < state.next_expected`). For a
    // byte-stream consumer layered on top (e.g. a tunneled TCP/SSH session)
    // this corrupts the stream with a permanent hole. Likewise, an
    // application-level retry that re-wraps the same payload gets a fresh
    // seq/msg_id and can be delivered twice. See REORDER_RELIABILITY_NOTES.md
    // for the options considered to change this. If this behavior is ever
    // intentionally changed, these tests are expected to be updated or
    // deleted, not treated as a regression.

    fn char_chunk(tag: u8) -> Vec<u8> {
        // A distinct, recognizable 8-byte slice of a hypothetical byte stream.
        vec![tag; 8]
    }

    fn char_raw(payload: &[u8]) -> crate::signaling::MessageContent {
        crate::signaling::MessageContent::Raw(bytes::Bytes::copy_from_slice(payload))
    }

    fn char_stream_bytes(delivered: &[crate::signaling::MessageContent]) -> Vec<u8> {
        // Reassembles the byte stream exactly like a naive consumer would:
        // write each payload out in arrival order, nothing else.
        delivered
            .iter()
            .flat_map(|c| match c {
                crate::signaling::MessageContent::Raw(b) => b.to_vec(),
                _ => panic!("unexpected content"),
            })
            .collect()
    }

    #[test]
    fn characterization_delayed_chunk_makes_reassembled_stream_corrupt_and_is_dropped_forever() {
        let router = router();
        // Inject a short gap timeout so this test doesn't have to sleep past
        // the production REORDER_GAP_TIMEOUT (8s, reorder.rs). The behavior
        // exercised is identical -- only the wall-clock threshold differs.
        router.set_reorder_gap_timeout_for_test(web_time::Duration::from_millis(50));
        let src = NodeId("peer-sender".to_string());

        // The sender-side byte stream: 6 chunks, seq 1..=6.
        let original: Vec<u8> = (1..=6u8).flat_map(char_chunk).collect();
        let mut delivered: Vec<crate::signaling::MessageContent> = Vec::new();

        // seq 1 arrives, delivers immediately.
        delivered.extend(router.reorder_inbound(&src, 1, char_raw(&char_chunk(1))));

        // seq 2 is delayed in flight (e.g. a route switch). seq 3..=5 arrive
        // normally and are buffered waiting for the gap to fill.
        for s in 3..=5u8 {
            delivered.extend(router.reorder_inbound(&src, s as u64, char_raw(&char_chunk(s))));
        }
        assert_eq!(
            char_stream_bytes(&delivered),
            char_chunk(1),
            "3..5 are held back while the gap at seq 2 is fresh"
        );

        // The gap stays open past the injected gap timeout (50ms above). The
        // public API has no clock-injection hook (accept_at is private to
        // the reorder module), so this uses a real sleep; the timeout was
        // shortened via `set_reorder_gap_timeout_for_test` specifically so
        // this sleep can stay short instead of waiting out the production
        // 8s REORDER_GAP_TIMEOUT.
        std::thread::sleep(std::time::Duration::from_millis(80));

        // Next arrival (seq 6) lazily flushes the gap: 3,4,5,6 are delivered
        // WITHOUT seq 2.
        delivered.extend(router.reorder_inbound(&src, 6, char_raw(&char_chunk(6))));

        let received = char_stream_bytes(&delivered);
        let expected_so_far: Vec<u8> = [1u8, 3, 4, 5, 6]
            .iter()
            .flat_map(|&t| char_chunk(t))
            .collect();
        assert_eq!(
            received, expected_so_far,
            "stream is delivered with an 8-byte hole where chunk 2 belongs"
        );
        assert_ne!(
            received, original,
            "the reassembled byte stream no longer matches what the sender wrote"
        );

        // Now the delayed chunk 2 finally arrives. It is dropped
        // unconditionally: seq < next_expected.
        let late = router.reorder_inbound(&src, 2, char_raw(&char_chunk(2)));
        assert!(
            late.is_empty(),
            "the late chunk is dropped forever -- the 8-byte hole is permanent"
        );
    }

    #[test]
    fn characterization_app_level_retry_gets_fresh_seq_and_msg_id_so_receiver_delivers_it_twice() {
        // --- sender side: same payload wrapped twice (send + retry) ---
        let sender = router();
        let dest = NodeId("local-receiver".to_string());
        let payload = char_chunk(9);

        let mut envelopes = Vec::new();
        for _ in 0..2 {
            let action = sender.wrap_data(
                &dest,
                bytes::Bytes::copy_from_slice(&payload),
                crate::types::DeliveryMethod::ReliableOrdered,
            );
            let crate::action::OverlayAction::SendMessage { data, .. } = action else {
                panic!("wrap_data must produce SendMessage");
            };
            let env: crate::overlay::OverlayEnvelope =
                crate::overlay::wire::deserialize(&data).expect("decode envelope");
            envelopes.push(env);
        }

        assert_ne!(
            envelopes[0].seq, envelopes[1].seq,
            "retry gets a fresh seq (next_seq increments per call)"
        );
        assert_ne!(
            envelopes[0].msg_id, envelopes[1].msg_id,
            "retry gets a fresh msg_id, so (from, msg_id) dedup cannot catch it"
        );

        // --- receiver side: both copies arrive; both are delivered ---
        let receiver = router();
        let mut delivered = Vec::new();
        for env in &envelopes {
            delivered.extend(receiver.reorder_inbound(&env.from, env.seq, env.content.clone()));
        }
        assert_eq!(
            char_stream_bytes(&delivered),
            [char_chunk(9), char_chunk(9)].concat(),
            "the same 8 bytes are written into the stream twice"
        );
    }
}

#[cfg(test)]
mod continuation_tests {
    //! Socket-free tests of the legacy stream continuation across room sessions
    //! (`continuation.rs`). The store is process-wide, so every test uses its own
    //! room id.
    use super::*;
    use crate::protocol::{Announcement, PeerProtocols};
    use bytes::Bytes;

    fn session(room: &str) -> OverlayRouter {
        OverlayRouter::for_room(
            &Config::new_default(),
            Arc::new(Mutex::new(NodeStore::new())),
            NodeId("local".to_string()),
            room,
        )
        .unwrap()
    }

    fn peer() -> NodeId {
        NodeId("legacy-a".to_string())
    }

    fn raw() -> MessageContent {
        MessageContent::Raw(Bytes::from_static(b"x"))
    }

    fn protocols(pubkey: &str) -> PeerProtocols {
        let protocols = PeerProtocols::default();
        protocols.bind(&peer(), pubkey);
        protocols
    }

    fn feed(router: &OverlayRouter, p: &PeerProtocols, seq: u64) -> usize {
        router
            .reorder_inbound_with_identity(
                &peer(),
                seq,
                ReceivedMessage {
                    via: peer(),
                    content: raw(),
                },
                &|n| p.identity(n),
            )
            .len()
    }

    /// A finished session that delivered seq 1..=32 from the legacy peer.
    fn finished_session(room: &str, p: &PeerProtocols) {
        let old = session(room);
        for seq in 1..=32 {
            assert_eq!(feed(&old, p, seq), 1);
        }
        old.record_continuations(&|n| p.identity(n));
    }

    #[test]
    fn changing_to_nd_does_not_resume_an_old_xyz_stream() {
        let room = "cont-xyz-to-nd";
        let old = protocols("pk");
        finished_session(room, &old);

        // Both hosts use this constructor. Reuse all IDs and change only the room profile.
        let mut config = Config::default();
        config.nd_rooms.insert(
            room.to_owned(),
            crate::config::NdRoomConfig {
                dimensions: 3,
                aoi_range: 5.0,
                unit: "m".into(),
            },
        );
        let router =
            OverlayRouter::for_room(&config, Default::default(), NodeId("local".into()), room)
                .unwrap();
        let nd = PeerProtocols::new(Some(router.nd().unwrap().protocol_features()));
        nd.bind(&peer(), "pk");
        // A missing announcement in ND never authorizes legacy continuation.
        assert_eq!(nd.identity(&peer()), None);
        assert_eq!(feed(&router, &nd, 33), 0);
        let local = nd.announcement(&[]);
        assert!(nd.observe("pk", &local, &[local.tag()]));
        assert_eq!(nd.identity(&peer()), Some(("pk".into(), false)));
        assert_eq!(feed(&router, &nd, 1), 1);
        router.record_continuations(&|node| nd.identity(node));

        // The first sequenced frame consumed the old record without applying it.
        assert_eq!(feed(&session(room), &old, 33), 0);
    }

    #[test]
    fn applied_when_first_seq_is_the_recorded_cursor() {
        let p = protocols("pk");
        finished_session("cont-applied", &p);
        let new = session("cont-applied");
        assert_eq!(feed(&new, &p, 33), 1, "delivered immediately");
        assert_eq!(feed(&new, &p, 34), 1);
        assert_eq!(feed(&new, &p, 35), 1);
    }

    #[test]
    fn not_applied_when_the_sender_sent_while_we_were_away() {
        let p = protocols("pk");
        finished_session("cont-skipped", &p);
        let new = session("cont-skipped");
        assert_eq!(
            feed(&new, &p, 34),
            0,
            "held until the gap fills or times out"
        );
        assert!(new.flush_expired_inbound().is_empty(), "no early flush");
    }

    #[test]
    fn not_applied_when_the_signaling_identity_changed() {
        let old = protocols("pk-old");
        finished_session("cont-pubkey", &old);
        let new = session("cont-pubkey");
        assert_eq!(feed(&new, &protocols("pk-new"), 33), 0);
    }

    #[test]
    fn not_recorded_for_peers_announcing_mistproto() {
        let p = protocols("pk");
        let local = Announcement::local(&[]);
        assert!(p.observe("pk", &local, &[local.tag()]));
        assert_eq!(p.identity(&peer()), Some(("pk".to_string(), false)));
        finished_session("cont-mistproto", &p);
        // Nothing was recorded, so even a legacy-looking lookup cannot continue.
        let new = session("cont-mistproto");
        assert_eq!(feed(&new, &protocols("pk"), 33), 0);
    }

    #[test]
    fn not_applied_when_the_peer_is_no_longer_legacy() {
        let legacy = protocols("pk");
        finished_session("cont-upgraded", &legacy);
        let upgraded = protocols("pk");
        let local = Announcement::local(&[]);
        assert!(upgraded.observe("pk", &local, &[local.tag()]));
        let new = session("cont-upgraded");
        assert_eq!(feed(&new, &upgraded, 33), 0);
    }

    #[test]
    fn first_seq_one_is_a_fresh_baseline_and_consumes_the_record() {
        let p = protocols("pk");
        finished_session("cont-seq1", &p);
        let new = session("cont-seq1");
        assert_eq!(feed(&new, &p, 1), 1);
        assert_eq!(feed(&new, &p, 2), 1);
        // The record is gone: a later session without a new recording starts fresh.
        let later = session("cont-seq1");
        assert_eq!(feed(&later, &p, 33), 0);
    }

    #[test]
    fn late_pre_disconnect_frames_are_dropped() {
        let p = protocols("pk");
        finished_session("cont-late", &p);
        let new = session("cont-late");
        assert_eq!(feed(&new, &p, 33), 1);
        assert_eq!(feed(&new, &p, 20), 0, "already delivered before the leave");
        assert_eq!(feed(&new, &p, 34), 1);
    }

    #[test]
    fn duplicate_cursor_frame_is_delivered_once() {
        let p = protocols("pk");
        finished_session("cont-dup", &p);
        let new = session("cont-dup");
        assert_eq!(feed(&new, &p, 33), 1);
        assert_eq!(feed(&new, &p, 33), 0);
    }

    #[test]
    fn not_recorded_while_frames_are_buffered() {
        let p = protocols("pk");
        let old = session("cont-buffered");
        for seq in 1..=5 {
            assert_eq!(feed(&old, &p, seq), 1);
        }
        assert_eq!(feed(&old, &p, 7), 0, "gap at 6: seq 7 is buffered");
        assert!(old.export_inbound_cursors().is_empty());
        old.record_continuations(&|n| p.identity(n));
        let new = session("cont-buffered");
        assert_eq!(feed(&new, &p, 6), 0);
    }

    #[test]
    fn consumed_by_a_non_matching_first_frame() {
        let p = protocols("pk");
        finished_session("cont-consumed", &p);
        let second = session("cont-consumed");
        assert_eq!(feed(&second, &p, 99), 0, "not the cursor: held");
        let third = session("cont-consumed");
        assert_eq!(feed(&third, &p, 33), 0, "record was consumed by the 99");
    }

    #[test]
    fn plain_reorder_inbound_never_continues() {
        let p = protocols("pk");
        finished_session("cont-plain", &p);
        let new = session("cont-plain");
        assert!(new.reorder_inbound(&peer(), 33, raw()).is_empty());
    }

    #[test]
    fn unknown_identity_records_nothing() {
        let p = protocols("pk");
        let old = session("cont-unknown");
        for seq in 1..=3 {
            feed(&old, &p, seq);
        }
        old.record_continuations(&|_| None);
        let new = session("cont-unknown");
        assert_eq!(feed(&new, &p, 4), 0);
    }
}
