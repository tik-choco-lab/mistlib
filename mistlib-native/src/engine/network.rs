use std::sync::Arc;

use mistlib_core::engine::QueuedNetworkEvent;
use mistlib_core::overlay::ReceivedMessage;
use mistlib_core::signaling::MessageContent;
use mistlib_core::storage::protocol::{classify_storage_frame, StorageFrame};
use mistlib_core::types::NodeId;
use tokio::sync::mpsc;

use super::SessionCtx;

#[cfg(test)]
mod storage_tests;

impl super::MistEngine {
    /// Pumps `ctx`'s network events until the session is torn down
    /// (`ctx.cancel`) or its transport's event channel closes. Unlike the
    /// single-session original, this no longer re-reads shared engine state
    /// per event: `ctx` *is* the running session for the lifetime of this loop.
    pub(crate) async fn process_network_events(
        &self,
        mut rx: mpsc::UnboundedReceiver<QueuedNetworkEvent>,
        ctx: Arc<SessionCtx>,
    ) {
        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => break,
                event = rx.recv() => {
                    let Some((event, arrival)) = event else { break };
                    let Some(ov) = ctx.overlay.as_ref() else { continue };

                    let from_origin = event.from.clone();
                    match mistlib_core::overlay::wire::deserialize::<mistlib_core::overlay::OverlayEnvelope>(
                        &event.data,
                    ) {
                        Ok(envelope) if envelope.is_nd_control() => {
                            for action in ov.handle_received_envelope(envelope, from_origin, arrival).actions {
                                self.handle_action_for(ctx.clone(), action);
                            }
                        }
                        Ok(envelope) => {
                            self.handle_overlay_envelope(envelope, from_origin, &ctx, ov).await;
                        }
                        Err(e) => {
                            tracing::trace!("process_network_events: bincode deserialize failed ({e}), trying storage protocol");
                            // Non-envelope frames are only ever storage protocol;
                            // anything else here is undecodable and never reaches the app.
                            self.handle_storage_message(&event.data, from_origin, &ctx);
                        }
                    }
                }
            }
        }
    }

    async fn handle_overlay_envelope(
        &self,
        envelope: mistlib_core::overlay::OverlayEnvelope,
        from_origin: NodeId,
        ctx: &Arc<SessionCtx>,
        ov: &Arc<mistlib_core::overlay::OverlayRouter>,
    ) {
        ctx.touch_node(&from_origin);
        if ov.admits(&envelope, &from_origin) {
            ov.learn_route(&envelope.from, &from_origin);
            ctx.touch_node(&envelope.from);
        }

        let envelope_from = envelope.from.clone();
        let to_self = envelope.to == *self.self_id.lock().unwrap() || envelope.to.0.is_empty();
        let message = ReceivedMessage {
            via: from_origin.clone(),
            content: envelope.content.clone(),
        };
        let seq = envelope.seq;

        let result = ov.handle_envelope(envelope, from_origin);
        for action in result.actions {
            if let mistlib_core::action::OverlayAction::SendMessage {
                to, data, method, ..
            } = action
            {
                if let Some(wt) = &ctx.link_selector {
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => return,
                        result = wt.enqueue_received_send(&to, data, method) => {
                            if let Err(err) = result {
                                tracing::warn!("Failed to forward overlay action: {err}");
                            }
                        }
                    }
                }
            } else {
                self.handle_action_for(ctx.clone(), action);
            }
        }

        if to_self && result.should_deliver {
            // Restore end-to-end order per source before dispatching (mirrors
            // mistlib-core's engine, mistlib-core/src/engine/network.rs).
            // Keyed and delivered under `envelope_from` (the original overlay
            // sender), not `from_origin` (the immediate transport hop): a
            // relay<->direct route switch changes `from_origin` but not
            // `envelope_from`, and restoring order across exactly that kind
            // of switch is the point of the reorder buffer. `seq == 0`
            // (broadcast/control/legacy) bypasses buffering and delivers
            // immediately, same as the no-overlay path below.
            let identity = |node: &NodeId| ctx.peer_identity(node);
            let _delivery = ctx.lock_inbound_delivery();
            for ordered in ov.reorder_inbound_with_identity(&envelope_from, seq, message, &identity)
            {
                self.dispatch_local_message(ordered, envelope_from.clone(), ctx);
            }
        }
    }

    /// Delivers per-source reorder-buffer gaps that timed out without new
    /// traffic arriving to trigger `reorder_inbound`'s lazy flush above (e.g.
    /// the sender went idle after a relay/direct route switch). Called from
    /// this session's periodic background tick (`background.rs`) so a
    /// stalled gap isn't held forever waiting for a message that will never
    /// arrive.
    pub(super) fn flush_expired_reorder(&self, ctx: &Arc<SessionCtx>) {
        let Some(ov) = ctx.overlay.as_ref() else {
            return;
        };
        let _delivery = ctx.lock_inbound_delivery();
        for (from, messages) in ov.flush_expired_inbound() {
            for message in messages {
                self.dispatch_local_message(message, from.clone(), ctx);
            }
        }
    }

    pub(super) fn dispatch_local_message(
        &self,
        message: ReceivedMessage,
        from: NodeId,
        ctx: &Arc<SessionCtx>,
    ) {
        let ReceivedMessage { via, content } = message;
        match content {
            MessageContent::Raw(payload) => {
                if !self.handle_storage_message(&payload, from.clone(), ctx) {
                    crate::events::dispatch_message_event(
                        super::EVENT_RAW,
                        &ctx.room_id,
                        &from,
                        &via,
                        &payload,
                    );
                }
            }
            MessageContent::Overlay(overlay_msg) => {
                if overlay_msg.is_internal_control()
                    || (matches!(overlay_msg.message_type, 100 | 200) && ctx.nd().is_some())
                {
                    return;
                }
                crate::events::dispatch_message_event(
                    super::EVENT_OVERLAY,
                    &ctx.room_id,
                    &from,
                    &via,
                    &overlay_msg.payload,
                );
            }
            MessageContent::Data(signaling_data) => {
                if let Some(selector) = ctx.link_selector.as_ref() {
                    selector.observe_signaling(&signaling_data);
                }
                ctx.ensure_node_registered(&signaling_data.sender_id);
                if let Some(dispatcher) = &ctx.p2p_signaling_dispatcher {
                    dispatcher.dispatch(self.runtime.handle(), signaling_data);
                } else {
                    tracing::debug!(
                        "NativeEngine: p2p signaling relay not configured, dropping message"
                    );
                }
            }
        }
    }

    /// Handles the storage control protocol (WANT/QUERY/HAVE/...). `ctx` is
    /// the session the message arrived on, threaded through to
    /// `storage::handle_want`/`handle_query` so their HAVE/HAVE_STATUS
    /// replies go back out via the same session's transport (SPEC-15 rule 8).
    fn handle_storage_message(
        &self,
        data: &[u8],
        from_origin: NodeId,
        ctx: &Arc<SessionCtx>,
    ) -> bool {
        let Some(frame) = classify_storage_frame(data) else {
            return false;
        };
        match frame {
            StorageFrame::Want { cid } => {
                crate::storage::enqueue_want(ctx.clone(), from_origin, cid.to_string());
            }
            StorageFrame::Query { cid } => {
                let cid = cid.to_string();
                let ctx = ctx.clone();
                self.runtime.handle().spawn(async move {
                    crate::storage::handle_query(ctx, from_origin, cid).await;
                });
            }
            StorageFrame::HaveStatus { cid } => {
                crate::storage::WANT_REGISTRY.register_peer_in(&ctx.room_id, cid, from_origin);
            }
            StorageFrame::Have { cid, data } => {
                crate::storage::WANT_REGISTRY.fulfill_slice_in(
                    &ctx.room_id,
                    cid,
                    &from_origin,
                    data,
                );
            }
            StorageFrame::HaveChunk {
                cid,
                chunk_index,
                chunk_total,
                data,
            } => {
                crate::storage::WANT_REGISTRY.fulfill_chunk_slice_in(
                    &ctx.room_id,
                    cid,
                    &from_origin,
                    chunk_index,
                    chunk_total,
                    data,
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use mistlib_core::config::Config;
    use mistlib_core::error::Result as CoreResult;
    use mistlib_core::overlay::node_store::NodeStore;
    use mistlib_core::overlay::{OverlayEnvelope, OverlayRouter};
    use mistlib_core::signaling::{SignalingData, SignalingHandler, SignalingType};
    use mistlib_core::transport::{NetworkEvent, NetworkEventHandler, Transport};
    use mistlib_core::types::{ConnectionState, DeliveryMethod};
    use std::collections::HashSet;
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    struct NoopTransport;
    #[async_trait]
    impl Transport for NoopTransport {
        async fn start(&self, _handler: Arc<dyn NetworkEventHandler>) -> CoreResult<()> {
            Ok(())
        }
        async fn send(
            &self,
            _node: &NodeId,
            _data: Bytes,
            _method: DeliveryMethod,
        ) -> CoreResult<()> {
            Ok(())
        }
        async fn broadcast(&self, _data: Bytes, _method: DeliveryMethod) -> CoreResult<()> {
            Ok(())
        }
        fn get_connection_state(&self, _node: &NodeId) -> ConnectionState {
            ConnectionState::Disconnected
        }
        async fn connect(&self, _node: &NodeId) -> CoreResult<()> {
            Ok(())
        }
        async fn disconnect(&self, _node: &NodeId) -> CoreResult<()> {
            Ok(())
        }
        fn get_connected_nodes(&self) -> Vec<NodeId> {
            vec![]
        }
    }

    struct NoopSignalingHandler;
    #[async_trait]
    impl SignalingHandler for NoopSignalingHandler {
        async fn handle_message(&self, _msg: MessageContent) -> CoreResult<()> {
            Ok(())
        }
    }

    /// Records the `data` field of every `MessageContent::Data` it is handed,
    /// in the order `dispatch_local_message` delivers them, plus a
    /// condvar so tests can block until N deliveries have arrived instead of
    /// polling/sleeping.
    #[derive(Default)]
    struct RecordingSignalingHandler {
        state: StdMutex<Vec<String>>,
        cvar: Condvar,
    }

    #[async_trait]
    impl SignalingHandler for RecordingSignalingHandler {
        async fn handle_message(&self, msg: MessageContent) -> CoreResult<()> {
            if let MessageContent::Data(data) = msg {
                // Make the old one-spawn-per-message implementation fail
                // deterministically: m2 would complete while m1 was sleeping.
                // The ordered dispatcher must not start m2 until m1 completes.
                if data.data == "m1" {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let mut seen = self.state.lock().unwrap();
                seen.push(data.data);
                self.cvar.notify_all();
            }
            Ok(())
        }
    }

    impl RecordingSignalingHandler {
        /// Blocks until at least `n` messages have been recorded, then
        /// returns everything recorded so far (in delivery order).
        fn wait_for(&self, n: usize) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut seen = self.state.lock().unwrap();
            while seen.len() < n {
                let now = Instant::now();
                assert!(
                    now < deadline,
                    "timed out waiting for {n} recorded messages"
                );
                let (next, timeout) = self
                    .cvar
                    .wait_timeout(seen, deadline.saturating_duration_since(now))
                    .unwrap();
                seen = next;
                assert!(
                    !(timeout.timed_out() && seen.len() < n),
                    "timed out waiting for {n} recorded messages"
                );
            }
            seen.clone()
        }
    }

    /// Builds a fake session with the given overlay router and returns both
    /// the ctx and the concrete recording handler installed as its
    /// `p2p_signaling_dispatcher`, so tests can assert on delivery order without
    /// any trait downcasting.
    fn fake_ctx_with_handler(
        overlay: Arc<OverlayRouter>,
    ) -> (Arc<SessionCtx>, Arc<RecordingSignalingHandler>) {
        let handler = Arc::new(RecordingSignalingHandler::default());
        (fake_ctx(overlay, handler.clone()), handler)
    }

    fn fake_ctx(
        overlay: Arc<OverlayRouter>,
        handler: Arc<dyn SignalingHandler>,
    ) -> Arc<SessionCtx> {
        Arc::new(SessionCtx {
            room_id: "room-a".to_string(),
            transport: Arc::new(NoopTransport),
            link_selector: None,
            ws_signaling_handler: Arc::new(NoopSignalingHandler),
            p2p_signaling_dispatcher: Some(Arc::new(super::super::P2pSignalingDispatcher::new(
                handler,
            ))),
            signaling_dispatch: None,
            bootstrap_signaler: None,
            l1_transport: None,
            l1_notifier: None,
            overlay: Some(overlay),
            node_store: Arc::new(StdMutex::new(NodeStore::new())),
            aoi_nodes: Arc::new(StdMutex::new(HashSet::new())),
            connection_loss: Default::default(),
            inbound_delivery: Default::default(),
            cancel: CancellationToken::new(),
        })
    }

    /// A room member must not be able to cut or replace someone else's link:
    /// `peer-x` sends signaling in the name of `peer-a` to `peer-b`, over a
    /// live WebRTC connection between `peer-a` and `peer-b`.
    #[test]
    fn forged_overlay_signaling_does_not_touch_a_live_connection() {
        use crate::transports::webrtc::tests::disconnect::{make_connected_pair, wait_for_state};

        let engine = super::super::MistEngine::new();
        engine.runtime.block_on(async {
            let (ta, tb, id_a, id_b) = make_connected_pair();
            ta.connect(&id_b).await.unwrap();
            assert!(wait_for_state(&ta, &id_b, ConnectionState::Connected, 10_000).await);
            assert!(wait_for_state(&tb, &id_a, ConnectionState::Connected, 10_000).await);

            *engine.self_id.lock().unwrap() = id_b.clone();
            let ov = Arc::new(OverlayRouter::new(
                &Config::new_default(),
                Arc::new(StdMutex::new(NodeStore::new())),
                id_b.clone(),
            ));
            let ctx = fake_ctx(ov.clone(), tb.clone());
            let attacker = NodeId("peer-x".to_string());
            ov.sync_connection_states(&[(attacker.clone(), ConnectionState::Connected)]);
            let signal = |from: &NodeId, sender: &NodeId, signaling_type| {
                OverlayEnvelope::new(
                    from.clone(),
                    id_b.clone(),
                    2,
                    MessageContent::Data(SignalingData {
                        sender_id: sender.clone(),
                        receiver_id: id_b.clone(),
                        // The pair's room; any other id would be ignored later on.
                        room_id: String::new(),
                        data: String::new(),
                        signaling_type,
                    }),
                )
            };
            for signaling_type in [
                SignalingType::Rejoin,
                SignalingType::Request,
                SignalingType::Offer,
            ] {
                for (from, sender) in [(&id_a, &id_a), (&attacker, &id_a), (&id_a, &attacker)] {
                    let forged = signal(from, sender, signaling_type.clone());
                    engine
                        .handle_overlay_envelope(forged, attacker.clone(), &ctx, &ov)
                        .await;
                }
                // Watch closely: a cut link could be back before a single check.
                for _ in 0..100 {
                    assert_eq!(
                        tb.get_connection_state(&id_a),
                        ConnectionState::Connected,
                        "forged {signaling_type:?} cut the link"
                    );
                    tokio::time::sleep(Duration::from_millis(3)).await;
                }
            }
            // Not even the peer itself may send the local-only `Rejoin`.
            let rejoin = signal(&id_a, &id_a, SignalingType::Rejoin);
            engine
                .handle_overlay_envelope(rejoin, id_a.clone(), &ctx, &ov)
                .await;

            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(tb.get_connection_state(&id_a), ConnectionState::Connected);
            assert_eq!(ta.get_connection_state(&id_b), ConnectionState::Connected);
            // The forged sender must not have become a route either.
            assert_eq!(ov.routing_table.lock().unwrap().get_next_hop(&id_a), None);
        });
    }

    fn router() -> Arc<OverlayRouter> {
        Arc::new(OverlayRouter::new(
            &Config::new_default(),
            Arc::new(StdMutex::new(NodeStore::new())),
            NodeId("local".to_string()),
        ))
    }

    #[test]
    fn storage_frames_are_handled_without_raw_events_on_both_receive_paths() {
        use mistlib_core::storage::cid::{compute_cid, MULTICODEC_RAW};
        use mistlib_core::storage::protocol::{build_have_chunk_message, build_have_message};

        // dispatch_event uses the process-wide engine; serialize callback changes
        // with the existing event dispatch tests.
        let _guard = crate::events::tests::TEST_LOCK.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        *super::super::ENGINE.rust_event_callback.lock().unwrap() =
            Some(Arc::new(move |kind, from, data| {
                if from == "storage-dispatch-test-peer" {
                    tx.send((kind, data)).unwrap();
                }
            }));

        let engine = super::super::MistEngine::new();
        let (ctx, _) = fake_ctx_with_handler(router());
        let from = NodeId("storage-dispatch-test-peer".into());
        let data = b"storage payload";
        let cid = compute_cid(data, MULTICODEC_RAW);
        let application = b"\x01hello";

        for fallback in [false, true] {
            let registration = crate::storage::WANT_REGISTRY.register_attempt(&cid, from.clone());
            crate::storage::WANT_REGISTRY.track_path(registration.id, &ctx.room_id);
            let mut want = registration.data;
            let frames = [
                build_have_message(&cid, data),
                build_have_chunk_message(&cid, 0, 1, data),
                application.to_vec(),
            ];
            if fallback {
                let (tx, network_rx) = mpsc::unbounded_channel();
                // Undecodable non-storage frames on this path never reach the app.
                for frame in frames {
                    assert!(
                        mistlib_core::overlay::wire::deserialize::<OverlayEnvelope>(&frame)
                            .is_err()
                    );
                    tx.send((
                        NetworkEvent {
                            from: from.clone(),
                            data: frame.into(),
                        },
                        None,
                    ))
                    .unwrap();
                }
                drop(tx);
                engine
                    .runtime
                    .block_on(engine.process_network_events(network_rx, ctx.clone()));
                // Barrier: an app frame through the envelope path is the only event.
                engine.dispatch_local_message(
                    ReceivedMessage {
                        via: from.clone(),
                        content: MessageContent::Raw(application.to_vec().into()),
                    },
                    from.clone(),
                    &ctx,
                );
            } else {
                for frame in frames {
                    engine.dispatch_local_message(
                        ReceivedMessage {
                            via: from.clone(),
                            content: MessageContent::Raw(frame.into()),
                        },
                        from.clone(),
                        &ctx,
                    );
                }
            }
            assert_eq!(want.try_recv().unwrap(), data);
            // The app event is a FIFO barrier: any leaked storage event would
            // already be ahead of it in the dispatch queue.
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                (super::super::EVENT_RAW, application.to_vec())
            );
            assert!(rx.try_recv().is_err());
        }

        *super::super::ENGINE.rust_event_callback.lock().unwrap() = None;
    }

    /// Builds a unicast `ReliableOrdered` envelope from `peer-a` to `local`
    /// carrying a tagged `MessageContent::Data`, with a distinct `msg_id` per
    /// call (the dedup cache keys on `(from, msg_id)`, so reusing one would
    /// make the second envelope look like a duplicate and get dropped before
    /// ever reaching the reorder buffer).
    fn envelope(seq: u64, msg_id: u64, tag: &str) -> OverlayEnvelope {
        OverlayEnvelope {
            from: NodeId("peer-a".to_string()),
            to: NodeId("local".to_string()),
            msg_id,
            seq,
            hop_count: 1,
            content: MessageContent::Data(SignalingData {
                sender_id: NodeId("peer-a".to_string()),
                receiver_id: NodeId("local".to_string()),
                room_id: "room-a".to_string(),
                data: tag.to_string(),
                signaling_type: SignalingType::Offer,
            }),
        }
    }

    // Plain `#[test]` + `engine.runtime.block_on(...)` (the crate's own
    // convention for driving async engine code from a sync caller, e.g.
    // `ENGINE.runtime.block_on(...)` in app.rs/room.rs) rather than
    // `#[tokio::test]`: each test builds its own `MistEngine`, which owns a
    // real nested `tokio::runtime::Runtime`; dropping that at the end of an
    // `async fn` driven by a *different* ambient runtime is the classic
    // "Cannot drop a runtime in an asynchronous context" panic. Driving it
    // with its own `block_on` from a sync test avoids that entirely.
    #[test]
    fn out_of_order_unicast_reaches_local_dispatch_in_order() {
        let engine = super::super::MistEngine::new();
        let ov = router();
        let (ctx, handler) = fake_ctx_with_handler(ov.clone());
        let from_origin = NodeId("peer-a".to_string());

        engine.runtime.block_on(async {
            // seq 2 arrives first: it must be buffered, not delivered yet.
            engine
                .handle_overlay_envelope(envelope(2, 2, "m2"), from_origin.clone(), &ctx, &ov)
                .await;
            // seq 1 arrives second: it unblocks both, in order (1, 2).
            engine
                .handle_overlay_envelope(envelope(1, 1, "m1"), from_origin, &ctx, &ov)
                .await;
        });

        assert_eq!(handler.wait_for(2), vec!["m1", "m2"]);
    }

    #[test]
    fn zero_seq_message_passes_through_unbuffered() {
        let engine = super::super::MistEngine::new();
        let ov = router();
        let (ctx, handler) = fake_ctx_with_handler(ov.clone());
        let from_origin = NodeId("peer-a".to_string());

        engine.runtime.block_on(engine.handle_overlay_envelope(
            envelope(0, 1, "ctrl"),
            from_origin,
            &ctx,
            &ov,
        ));

        assert_eq!(handler.wait_for(1), vec!["ctrl"]);
    }

    #[test]
    fn broadcast_message_passes_through_unbuffered() {
        let engine = super::super::MistEngine::new();
        let ov = router();
        let (ctx, handler) = fake_ctx_with_handler(ov.clone());
        let from_origin = NodeId("peer-a".to_string());

        let mut env = envelope(0, 1, "bcast");
        env.to = NodeId(String::new());
        engine
            .runtime
            .block_on(engine.handle_overlay_envelope(env, from_origin, &ctx, &ov));

        assert_eq!(handler.wait_for(1), vec!["bcast"]);
    }

    type V3Event = (u32, String, String, String, u32, Vec<u8>);
    static V3_EVENTS: StdMutex<Vec<V3Event>> = StdMutex::new(Vec::new());
    const V3_ROOM: &str = "room-a";
    const V3_SENDER: &str = "v3-claimed-sender";

    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn record_v3(
        event_type: u32,
        room_ptr: *const u8,
        room_len: usize,
        from_ptr: *const u8,
        from_len: usize,
        via_ptr: *const u8,
        via_len: usize,
        sender_auth: u32,
        data_ptr: *const u8,
        data_len: usize,
    ) {
        let bytes = |ptr, len| unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        let text = |ptr, len| String::from_utf8(bytes(ptr, len)).unwrap();
        let from = text(from_ptr, from_len);
        if from == V3_SENDER {
            V3_EVENTS.lock().unwrap().push((
                event_type,
                text(room_ptr, room_len),
                from,
                text(via_ptr, via_len),
                sender_auth,
                bytes(data_ptr, data_len),
            ));
        }
    }

    /// A neighbour may write any `from`. The host must be able to see who
    /// handed the message over, and that the sender is not verified.
    #[test]
    fn hosts_see_the_neighbour_and_an_unverified_sender() {
        // dispatch_event uses the process-wide engine, see above.
        let _guard = crate::events::tests::TEST_LOCK.lock().unwrap();
        let (tx, events) = std::sync::mpsc::channel();
        crate::register_host_event_handler(move |event| {
            if event.from.0 == V3_SENDER {
                let _ = tx.send(event.clone());
            }
        });
        crate::ffi::register_event_callback_v3(Some(record_v3));

        let engine = super::super::MistEngine::new();
        let ov = router();
        let (ctx, _) = fake_ctx_with_handler(ov.clone());
        let sender = NodeId(V3_SENDER.to_string());
        let neighbour = NodeId("v3-neighbour".to_string());
        let receive = |hop: &NodeId, seq: u64, data: &'static [u8]| {
            let frame = OverlayEnvelope {
                from: sender.clone(),
                content: MessageContent::Raw(Bytes::from_static(data)),
                ..envelope(seq, seq, "")
            };
            engine
                .runtime
                .block_on(engine.handle_overlay_envelope(frame, hop.clone(), &ctx, &ov));
        };
        // Held until seq 1 arrives, over another neighbour.
        receive(&neighbour, 2, b"relayed");
        receive(&sender, 1, b"direct");
        crate::dispatch_event(crate::EVENT_PEER_DISCONNECTED, V3_ROOM, &sender, b"left");

        let mut expected = Vec::new();
        for (event_type, via, data) in [
            (crate::EVENT_RAW, V3_SENDER, &b"direct"[..]),
            (crate::EVENT_RAW, "v3-neighbour", b"relayed"),
            (crate::EVENT_PEER_DISCONNECTED, "", b"left"),
        ] {
            let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
            let seen = (
                event.event_type,
                event.room_id,
                event.from.0,
                event.via.0,
                event.sender_auth,
                event.data,
            );
            let want: V3Event = (
                event_type,
                V3_ROOM.into(),
                V3_SENDER.into(),
                via.into(),
                crate::SENDER_UNVERIFIED,
                data.to_vec(),
            );
            assert_eq!(seen, want);
            expected.push(want);
        }
        // The C callback runs after the Rust one for the same event.
        let deadline = Instant::now() + Duration::from_secs(5);
        while V3_EVENTS.lock().unwrap().len() < expected.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        crate::ffi::register_event_callback_v3(None);
        crate::clear_host_event_handler();
        assert_eq!(*V3_EVENTS.lock().unwrap(), expected);
        assert!(!super::super::ENGINE.global_callback_v3.is_set());
    }

    /// Only a key-bound sender that is itself the neighbour is reported as
    /// verified. A neighbour forwarding for it could have written anything.
    #[test]
    fn only_a_direct_key_bound_sender_is_reported_as_verified() {
        let _guard = crate::events::tests::TEST_LOCK.lock().unwrap();
        let bound = |digit: &str| NodeId(format!("k1{}", digit.repeat(32)));
        let (sender, neighbour) = (bound("a"), bound("b"));
        let (tx, events) = std::sync::mpsc::channel();
        let expected = sender.clone();
        crate::register_host_event_handler(move |event| {
            if event.from == expected {
                let _ = tx.send((event.via.clone(), event.sender_auth));
            }
        });
        let engine = super::super::MistEngine::new();
        let ov = router();
        let (ctx, _) = fake_ctx_with_handler(ov.clone());
        for (seq, hop) in [(1, &sender), (2, &neighbour)] {
            let frame = OverlayEnvelope {
                from: sender.clone(),
                content: MessageContent::Raw(Bytes::from_static(b"x")),
                ..envelope(seq, seq, "")
            };
            engine
                .runtime
                .block_on(engine.handle_overlay_envelope(frame, hop.clone(), &ctx, &ov));
        }
        let next = || events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(next(), (sender, crate::SENDER_AUTHENTICATED));
        assert_eq!(next(), (neighbour, crate::SENDER_UNVERIFIED));
        crate::clear_host_event_handler();
    }

    /// Frames arriving while the periodic flush is still dispatching an expired gap must not
    /// overtake it. In the engine the two run on different tasks of a multi-threaded runtime
    /// (`spawn_background_loops` / `process_network_events`).
    ///
    /// Frames 1 and 2 are missing. Frame 3 is a signaling frame only because that gives the
    /// test a place to hold the flush: its dispatch needs the dispatcher's lock. The rest are
    /// application messages. Waits out the real `REORDER_GAP_TIMEOUT`.
    #[test]
    fn frames_arriving_during_expired_flush_keep_order_and_are_delivered_once() {
        const PEER: &str = "expired-flush-test-peer";

        // dispatch_event uses the process-wide engine, see above.
        let guard = crate::events::tests::TEST_LOCK.lock().unwrap();
        let (event_tx, events) = std::sync::mpsc::channel();
        *super::super::ENGINE.rust_event_callback.lock().unwrap() =
            Some(Arc::new(move |_, from, data| {
                if from == PEER {
                    let _ = event_tx.send(String::from_utf8(data).unwrap());
                }
            }));

        let engine = super::super::MistEngine::new();
        let ov = router();
        let (ctx, _) = fake_ctx_with_handler(ov.clone());
        let peer = NodeId(PEER.to_string());
        let receive = |seq: u64, msg_id: u64, content: MessageContent| {
            let mut frame = OverlayEnvelope {
                from: peer.clone(),
                content,
                ..envelope(seq, msg_id, "")
            };
            // Signaling must name the peer it arrives from.
            if let MessageContent::Data(data) = &mut frame.content {
                data.sender_id = peer.clone();
            }
            engine
                .runtime
                .block_on(engine.handle_overlay_envelope(frame, peer.clone(), &ctx, &ov));
        };
        let raw = |text: &'static str| MessageContent::Raw(Bytes::from_static(text.as_bytes()));

        receive(3, 3, envelope(3, 3, "signaling").content);
        receive(4, 4, raw("m4"));

        let dispatcher = ctx.p2p_signaling_dispatcher.as_ref().unwrap();
        let hold_flush = dispatcher.state.lock().unwrap();
        // Dispatching frame 3 registers its sender just before it needs the held lock,
        // and by then the whole gap has left the reorder buffer.
        let flush_started = || {
            let store = ctx.node_store.lock().unwrap();
            store.nodes.contains_key(&peer)
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !flush_started() && Instant::now() < deadline {
                    engine.flush_expired_reorder(&ctx);
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            while !flush_started() {
                assert!(Instant::now() < deadline, "the gap was never flushed");
                std::thread::sleep(Duration::from_millis(5));
            }

            let (arrived_tx, arrived) = std::sync::mpsc::channel();
            let (receive, raw) = (&receive, &raw);
            scope.spawn(move || {
                receive(5, 5, raw("m5"));
                receive(5, 5, raw("m5")); // same envelope again
                receive(4, 4, raw("m4")); // same envelope as one being flushed
                receive(4, 6, raw("m4")); // same position under a new message ID
                receive(2, 2, raw("m2")); // skipped by the flush, so too late
                receive(1, 7, raw("restarted")); // the sender starts a new stream
                let _ = arrived_tx.send(());
            });
            // Give the arrivals every chance to overtake the flush before it continues.
            let _ = arrived.recv_timeout(Duration::from_secs(1));
            drop(hold_flush);
        });

        // FIFO barrier: everything dispatched above is ahead of it.
        let end = ReceivedMessage {
            via: peer.clone(),
            content: raw("end"),
        };
        engine.dispatch_local_message(end, peer.clone(), &ctx);
        let mut seen = Vec::new();
        while seen.last().is_none_or(|event| event != "end") {
            seen.push(events.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        *super::super::ENGINE.rust_event_callback.lock().unwrap() = None;
        drop(guard);
        assert_eq!(seen, ["m4", "m5", "restarted", "end"]);
    }
}
