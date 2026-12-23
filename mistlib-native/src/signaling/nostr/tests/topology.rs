use super::*;

fn topology_rank(signaler: &NostrSignaler, room_id: &str) -> String {
    signaler
        .codec_config
        .topology_rank(room_id, &signaler.identity.public_key)
}

fn sort_by_topology_rank(room_id: &str, nodes: &mut Vec<&NostrSignaler>) {
    nodes.sort_by_key(|node| {
        (
            topology_rank(node, room_id),
            node.identity.public_key.clone(),
        )
    });
}

fn event_from_published_frame(frame: &str) -> NostrEvent {
    let value: serde_json::Value = serde_json::from_str(frame).unwrap();
    let items = value.as_array().expect("relay frame must be an array");
    assert_eq!(
        items.first().and_then(serde_json::Value::as_str),
        Some("EVENT")
    );
    serde_json::from_value(items[1].clone()).unwrap()
}

async fn next_event(rx: &mut mpsc::Receiver<String>) -> NostrEvent {
    timeout(Duration::from_secs(3), async {
        loop {
            let frame = rx.recv().await.expect("publisher stopped");
            if frame.starts_with("[\"EVENT\"") {
                return event_from_published_frame(&frame);
            }
        }
    })
    .await
    .expect("missing Nostr event")
}

fn nd_signaler(node: &str) -> NostrSignaler {
    NostrSignaler::new(NodeId(node.into()), config())
        .with_nd_features(Some(["nd1.37".into(), "ndp.01abcdef2345".into()]))
}

#[tokio::test]
async fn nd_mismatch_reannounces_to_a_late_joiner_without_ping_pong_or_requests() {
    let room = "nd-mismatch";
    let early = nd_signaler("early");
    let late = NostrSignaler::new(NodeId("late".into()), config())
        .with_nd_features(Some(["nd1.37".into(), "ndp.01abcdef2346".into()]));
    early.set_room_id(room).await.unwrap();
    late.set_room_id(room).await.unwrap();
    let (tx, mut early_wire) = mpsc::channel(8);
    early.senders.lock().await.push(tx);
    let (tx, mut late_wire) = mpsc::channel(8);
    late.senders.lock().await.push(tx);
    let (incoming, mut received) = mpsc::channel(8);

    // The late participant missed the initial advertisement on the relay.
    late.publish_discovery(room).await.unwrap();
    early
        .process_event(next_event(&mut late_wire).await, incoming.clone())
        .await
        .unwrap();
    let reply = next_event(&mut early_wire).await;
    assert_eq!(reply.kind, early.codec_config.discovery_kind);
    assert_eq!(reply.tag_value("mistproto_reply"), Some("1"));
    assert!(!serde_json::to_string(&reply)
        .unwrap()
        .contains(&late.identity.public_key));
    late.process_event(reply, incoming.clone()).await.unwrap();
    for node in [&early, &late] {
        let diagnostics =
            mistlib_core::protocol::diagnostics(&[], node.protocols.incompatible_peers(room));
        let reason = diagnostics["incompatiblePeers"][0]["reason"]
            .as_str()
            .unwrap();
        assert!(reason.contains("ndp.01abcdef2345") && reason.contains("ndp.01abcdef2346"));
        assert!(node.requested_pubkeys.lock().await.is_empty());
        assert!(node
            .discovery_table
            .lock()
            .await
            .active_pubkeys()
            .is_empty());
    }
    assert!(late_wire.try_recv().is_err());
    // A fresh signed ordinary advertisement from the same key cannot
    // trigger a second publication.
    late.publish_discovery(room).await.unwrap();
    early
        .process_event(next_event(&mut late_wire).await, incoming)
        .await
        .unwrap();
    assert!(early_wire.try_recv().is_err());
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn nd_late_join_handshake_uses_a_verified_request_then_allows_offers() {
    let room = "late-join";
    let a = nd_signaler("early");
    let b = nd_signaler("late");
    a.set_room_id(room).await.unwrap();
    b.set_room_id(room).await.unwrap();
    let (tx, mut early) = mpsc::channel(8);
    a.senders.lock().await.push(tx);
    let (tx, mut late) = mpsc::channel(8);
    b.senders.lock().await.push(tx);
    let (incoming, mut received) = mpsc::channel(8);

    // Only A sees a standalone advertisement. B missed A's ephemeral join.
    b.publish_discovery(room).await.unwrap();
    let discovery = next_event(&mut late).await;
    let ad = mistlib_core::protocol::Announcement::from_tags(&discovery.tags).unwrap();
    assert!(ad.features.contains(&"nd1.37".into()));
    assert!(ad.features.contains(&"ndp.01abcdef2345".into()));
    a.process_event(discovery, incoming.clone()).await.unwrap();
    let request = next_event(&mut early).await;
    assert!(!b.peer_protocol(&a.local_node_id).can_connect());
    b.process_event(request.clone(), incoming.clone())
        .await
        .unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Request
    );
    assert!(b.peer_protocol(&a.local_node_id).permits("nd1.37"));
    let response = next_event(&mut late).await;
    a.process_event(response, incoming.clone()).await.unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Request
    );
    assert!(a
        .peer_protocol(&b.local_node_id)
        .permits("ndp.01abcdef2345"));
    assert_eq!(
        a.peer_link_secret(&b.local_node_id).await.unwrap(),
        b.peer_link_secret(&a.local_node_id).await.unwrap()
    );

    // Re-delivery of the Request must not rebind or trigger a second reply.
    b.process_event(request, incoming.clone()).await.unwrap();
    assert!(received.try_recv().is_err());
    assert!(late.try_recv().is_err());
    let offer = data(
        &a.local_node_id,
        &b.local_node_id,
        room,
        SignalingType::Offer,
    );
    a.send_signaling(&b.local_node_id, MessageContent::Data(offer))
        .await
        .unwrap();
    b.process_event(next_event(&mut early).await, incoming)
        .await
        .unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Offer
    );
}

#[tokio::test]
async fn nd_unconfirmed_or_mismatched_senders_cannot_bind_even_with_a_newer_epoch() {
    use mistlib_core::signaling::nostr::build_message_event_with_protocol;
    let room = "nd-rejoin";
    let local = nd_signaler("local");
    local.set_room_id(room).await.unwrap();
    let peer = nd_signaler("peer");
    let fresh = nd_signaler("peer");
    let legacy = NostrSignaler::new(peer.local_node_id.clone(), config());
    let wrong = NostrSignaler::new(peer.local_node_id.clone(), config())
        .with_nd_features(Some(["nd1.37".into(), "ndp.01abcdef2346".into()]));
    let (incoming, mut received) = mpsc::channel(10);
    let event = |sender: &NostrSignaler, epoch, kind| {
        build_message_event_with_protocol(
            &sender.codec_config,
            &sender.crypto,
            &sender.identity,
            &local.identity.public_key,
            &data(&sender.local_node_id, &local.local_node_id, room, kind),
            1,
            Some(epoch),
            Some((&sender.protocols, &[])),
        )
        .unwrap()
    };
    local
        .process_event(event(&peer, 1, SignalingType::Request), incoming.clone())
        .await
        .unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Request
    );
    for message in [
        event(&legacy, 100, SignalingType::Request),
        event(&fresh, 100, SignalingType::Offer),
        event(&wrong, 100, SignalingType::Request),
    ] {
        local
            .process_event(message, incoming.clone())
            .await
            .unwrap();
        assert!(received.try_recv().is_err());
        assert_eq!(
            local
                .discovery_table
                .lock()
                .await
                .pubkey_for_node(&peer.local_node_id)
                .unwrap(),
            peer.identity.public_key
        );
    }
    assert_eq!(local.protocols.incompatible_peers(room).len(), 3);
    local
        .process_event(event(&fresh, 2, SignalingType::Request), incoming.clone())
        .await
        .unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Rejoin
    );
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Request
    );
    local
        .process_event(event(&peer, 101, SignalingType::Request), incoming)
        .await
        .unwrap();
    assert!(received.try_recv().is_err());
    assert_eq!(
        local
            .discovery_table
            .lock()
            .await
            .pubkey_for_node(&peer.local_node_id)
            .unwrap(),
        fresh.identity.public_key
    );
}

#[tokio::test]
async fn nd_profile_is_retained_across_key_rotation_and_periodic_refresh() {
    let mut cfg = config();
    cfg.ttl_seconds = 1;
    let room = "nd-refresh";
    let local = NostrSignaler::new(NodeId("local".into()), cfg)
        .with_nd_features(Some(["nd1.37".into(), "ndp.01abcdef2345".into()]));
    local.set_room_id(room).await.unwrap();
    let (tx, mut relay) = mpsc::channel(8);
    local.senders.lock().await.push(tx);
    local.reset_session().await.unwrap();
    let key = local.current_identity().await.public_key;
    assert_ne!(key, local.identity.public_key);
    for _ in 0..2 {
        let event = next_event(&mut relay).await;
        assert_eq!(event.pubkey, key);
        decode_discovery_event(&local.codec_config, &local.crypto, &event, room).unwrap();
        let ad = mistlib_core::protocol::Announcement::from_tags(&event.tags).unwrap();
        assert!(ad.features.contains(&"nd1.37".into()));
        assert!(ad.features.contains(&"ndp.01abcdef2345".into()));
    }
    local.close().await.unwrap();
}

async fn assert_direct_request_from(
    rx: &mut mpsc::Receiver<String>,
    sender: &NostrSignaler,
    receiver: &NostrSignaler,
    receiver_id: &NodeId,
    room_id: &str,
) {
    let frame = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .expect("expected direct Request frame");
    let event = event_from_published_frame(&frame);
    let decoded = decode_message_event(
        &sender.codec_config,
        &sender.crypto,
        &receiver.identity,
        receiver_id,
        &event,
        room_id,
    )
    .unwrap();

    assert_eq!(decoded.sender_pubkey, sender.identity.public_key);
    assert_eq!(decoded.data.sender_id, sender.local_node_id);
    assert_eq!(decoded.data.receiver_id, NodeId::broadcast());
    assert_eq!(decoded.data.signaling_type, SignalingType::Request);
}

async fn seed_known_peers(
    local: &NostrSignaler,
    ranked: &[&NostrSignaler],
    subject: &NostrSignaler,
    room_id: &str,
) {
    let mut table = local.discovery_table.lock().await;
    for peer in ranked {
        if peer.identity.public_key == local.identity.public_key
            || peer.identity.public_key == subject.identity.public_key
        {
            continue;
        }
        table.insert_pubkey_with_rank(
            peer.identity.public_key.clone(),
            u64::MAX,
            topology_rank(peer, room_id),
        );
    }
}

#[tokio::test]
async fn only_two_ranked_responders_request_discovered_peer() {
    let room_id = "room-a";
    let nodes: Vec<NostrSignaler> = (b'A'..=b'E')
        .map(|label| NostrSignaler::new(NodeId((label as char).to_string()), config()))
        .collect();
    let mut ranked = nodes.iter().collect::<Vec<_>>();
    sort_by_topology_rank(room_id, &mut ranked);
    let subject = ranked[3];
    let responders = [ranked[2], ranked[1]];
    let non_responder = ranked[0];
    let discovery = build_discovery_event(
        &subject.codec_config,
        &subject.crypto,
        &subject.identity,
        room_id,
    )
    .unwrap();

    for responder in responders {
        responder.set_room_id(room_id).await.unwrap();
        seed_known_peers(responder, &ranked, subject, room_id).await;
        let (tx, mut rx) = mpsc::channel(4);
        responder.senders.lock().await.push(tx);
        responder
            .process_event(discovery.clone(), mpsc::channel(1).0)
            .await
            .unwrap();

        assert_direct_request_from(&mut rx, responder, subject, &subject.local_node_id, room_id)
            .await;
        assert!(rx.try_recv().is_err(), "responder must send one request");
    }

    non_responder.set_room_id(room_id).await.unwrap();
    seed_known_peers(non_responder, &ranked, subject, room_id).await;
    let (tx, mut rx) = mpsc::channel(4);
    non_responder.senders.lock().await.push(tx);
    non_responder
        .process_event(discovery, mpsc::channel(1).0)
        .await
        .unwrap();
    assert!(
        rx.try_recv().is_err(),
        "non responder must not request discovered peer"
    );
}

#[tokio::test]
async fn higher_rank_node_requests_discovered_predecessor() {
    let room_id = "room-a";
    let a = NostrSignaler::new(NodeId("A".to_string()), config());
    let b = NostrSignaler::new(NodeId("B".to_string()), config());
    let mut ranked = vec![&a, &b];
    sort_by_topology_rank(room_id, &mut ranked);
    let subject = ranked[0];
    let local = ranked[1];

    local.set_room_id(room_id).await.unwrap();

    let (tx, mut rx) = mpsc::channel(4);
    local.senders.lock().await.push(tx);

    let discovery = build_discovery_event(
        &subject.codec_config,
        &subject.crypto,
        &subject.identity,
        room_id,
    )
    .unwrap();

    local
        .process_event(discovery, mpsc::channel(1).0)
        .await
        .unwrap();

    assert_direct_request_from(&mut rx, local, subject, &subject.local_node_id, room_id).await;
    assert!(
        rx.try_recv().is_err(),
        "local must send exactly one request"
    );
}

fn ordered_edge(left: &NodeId, right: &NodeId) -> (String, String) {
    if left.0 <= right.0 {
        (left.0.clone(), right.0.clone())
    } else {
        (right.0.clone(), left.0.clone())
    }
}

async fn drain_request_edges(
    receivers: &mut [(NodeId, mpsc::Receiver<MessageContent>)],
    edges: &mut std::collections::BTreeSet<(String, String)>,
) {
    for (receiver_id, rx) in receivers.iter_mut() {
        loop {
            match timeout(Duration::from_millis(25), rx.recv()).await {
                Ok(Some(MessageContent::Data(data)))
                    if data.signaling_type == SignalingType::Request =>
                {
                    edges.insert(ordered_edge(&data.sender_id, receiver_id));
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    }
}

fn graph_is_connected(
    ids: &[NodeId],
    edges: &std::collections::BTreeSet<(String, String)>,
) -> bool {
    let Some(first) = ids.first() else {
        return true;
    };
    let mut seen = std::collections::BTreeSet::from([first.0.clone()]);
    let mut changed = true;
    while changed {
        changed = false;
        for (left, right) in edges {
            if seen.contains(left) && seen.insert(right.clone()) {
                changed = true;
            }
            if seen.contains(right) && seen.insert(left.clone()) {
                changed = true;
            }
        }
    }
    ids.iter().all(|id| seen.contains(&id.0))
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn has_cross_edge(
    edges: &std::collections::BTreeSet<(String, String)>,
    local_prefix: &str,
    remote_prefix: &str,
) -> bool {
    edges.iter().any(|(left, right)| {
        (left.starts_with(local_prefix) && right.starts_with(remote_prefix))
            || (left.starts_with(remote_prefix) && right.starts_with(local_prefix))
    })
}

#[tokio::test]
#[ignore = "requires `just nostr relay` or MIST_NOSTR_RELAY_URL"]
async fn live_go_relay_six_nodes_secret_rank_topology() {
    let room_id = format!("nostr-six-room-{}", random_subscription_id());
    let ids: Vec<NodeId> = (b'A'..=b'F')
        .map(|label| NodeId(format!("node-{}-{}", label as char, room_id)))
        .collect();
    let nodes: Vec<NostrSignaler> = ids
        .iter()
        .cloned()
        .map(|id| NostrSignaler::new(id, config()))
        .collect();
    let mut receivers = Vec::new();

    for (id, node) in ids.iter().zip(nodes.iter()) {
        let (tx, rx) = mpsc::channel(64);
        node.connect(tx).await.expect("node connects to relay");
        receivers.push((id.clone(), rx));
    }

    let mut edges = std::collections::BTreeSet::new();
    for node in &nodes {
        node.set_room_id(&room_id).await.unwrap();
        node.publish_discovery(&room_id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        drain_request_edges(&mut receivers, &mut edges).await;
    }

    assert!(graph_is_connected(&ids, &edges));
    assert!(
        edges.len() <= nodes.len() * 2,
        "secret-rank bootstrap should stay sparse, got {} edges: {:?}",
        edges.len(),
        edges
    );
}

async fn discover_until_edge(
    nodes: &[&NostrSignaler],
    receivers: &mut [(NodeId, mpsc::Receiver<MessageContent>)],
    room_id: &str,
    edge: &(String, String),
    rounds: usize,
) -> bool {
    let mut edges = std::collections::BTreeSet::new();
    for _ in 0..rounds {
        for node in nodes {
            node.set_room_id(room_id).await.unwrap();
            node.publish_discovery(room_id).await.unwrap();
            tokio::time::sleep(Duration::from_millis(175)).await;
            drain_request_edges(receivers, &mut edges).await;
        }
        if edges.contains(edge) {
            return true;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    drain_request_edges(receivers, &mut edges).await;
    edges.contains(edge)
}

async fn discover_rounds(
    nodes: &[&NostrSignaler],
    receivers: &mut [(NodeId, mpsc::Receiver<MessageContent>)],
    room_id: &str,
    edges: &mut std::collections::BTreeSet<(String, String)>,
    rounds: usize,
) {
    for _ in 0..rounds {
        for node in nodes {
            node.set_room_id(room_id).await.unwrap();
            node.publish_discovery(room_id).await.unwrap();
            tokio::time::sleep(Duration::from_millis(175)).await;
            drain_request_edges(receivers, edges).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        drain_request_edges(receivers, edges).await;
    }
}

#[tokio::test]
#[ignore = "requires `just nostr relay` or MIST_NOSTR_RELAY_URL"]
async fn live_go_relay_six_nodes_reconnect_one_peer_keeps_graph_connected() {
    let room_id = format!("nostr-six-reconnect-room-{}", random_subscription_id());
    let ids: Vec<NodeId> = (b'A'..=b'F')
        .map(|label| NodeId(format!("six-reconnect-node-{}-{}", label as char, room_id)))
        .collect();
    let nodes: Vec<NostrSignaler> = ids
        .iter()
        .cloned()
        .map(|id| NostrSignaler::new(id, config()))
        .collect();
    let mut receivers = Vec::new();
    for (id, node) in ids.iter().zip(nodes.iter()) {
        let (tx, rx) = mpsc::channel(64);
        node.connect(tx).await.expect("node connects to relay");
        receivers.push((id.clone(), rx));
    }

    // Bootstrap the full six-node graph.
    let node_refs: Vec<&NostrSignaler> = nodes.iter().collect();
    let mut edges = std::collections::BTreeSet::new();
    discover_rounds(&node_refs, &mut receivers, &room_id, &mut edges, 3).await;
    assert!(
        graph_is_connected(&ids, &edges),
        "six-node graph should be connected before reconnect, got edges: {:?}",
        edges
    );

    // One peer (node D) disconnects and reconnects on the SAME instance.
    // Its prior links are gone; the five survivors keep their existing edges,
    // so model that by dropping every bootstrap edge that touched the victim.
    let victim = 3usize;
    let victim_id = ids[victim].0.clone();
    edges.retain(|(left, right)| *left != victim_id && *right != victim_id);

    nodes[victim].close().await.expect("victim disconnects");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (victim_tx, victim_rx) = mpsc::channel(64);
    nodes[victim]
        .connect(victim_tx)
        .await
        .expect("victim reconnects");
    receivers[victim] = (ids[victim].clone(), victim_rx);
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Re-discover: the rejoined peer must re-acquire edges and the union of
    // surviving edges plus the new ones must keep the whole graph connected.
    discover_rounds(&node_refs, &mut receivers, &room_id, &mut edges, 4).await;
    assert!(
        edges
            .iter()
            .any(|(left, right)| *left == victim_id || *right == victim_id),
        "rejoined peer {} should re-acquire at least one signaling edge, got edges: {:?}",
        victim_id,
        edges
    );
    assert!(
        graph_is_connected(&ids, &edges),
        "six-node graph should stay connected after one peer rejoins, got edges: {:?}",
        edges
    );

    for node in nodes {
        node.close().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires `just nostr relay` or MIST_NOSTR_RELAY_URL"]
async fn live_go_relay_peer_reconnects_after_disconnect() {
    let room_id = format!("nostr-reconnect-room-{}", random_subscription_id());
    let alice_id = NodeId(format!("reconnect-alice-{room_id}"));
    let bob_id = NodeId(format!("reconnect-bob-{room_id}"));
    let expected_edge = ordered_edge(&alice_id, &bob_id);

    let alice = NostrSignaler::new(alice_id.clone(), config());
    let bob = NostrSignaler::new(bob_id.clone(), config());

    // First connection: both peers join and should discover each other.
    let (alice_tx, alice_rx) = mpsc::channel(64);
    let (bob_tx, bob_rx) = mpsc::channel(64);
    alice.connect(alice_tx).await.expect("alice connects");
    bob.connect(bob_tx).await.expect("bob connects");
    let mut receivers = vec![(alice_id.clone(), alice_rx), (bob_id.clone(), bob_rx)];

    assert!(
        discover_until_edge(&[&alice, &bob], &mut receivers, &room_id, &expected_edge, 3).await,
        "alice and bob should form a signaling edge on first connect",
    );

    // Bob disconnects.
    bob.close().await.expect("bob disconnects");
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Drop bob's stale receiver so reconnection uses a fresh channel.
    receivers.pop();

    // Bob reconnects with a fresh inbound channel.
    let (bob_tx2, bob_rx2) = mpsc::channel(64);
    bob.connect(bob_tx2).await.expect("bob reconnects");
    receivers.push((bob_id.clone(), bob_rx2));
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(
        discover_until_edge(&[&alice, &bob], &mut receivers, &room_id, &expected_edge, 4).await,
        "alice and bob should re-form a signaling edge after bob reconnects",
    );

    alice.close().await.unwrap();
    bob.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires `just nostr relay` or MIST_NOSTR_RELAY_URL"]
async fn live_go_relay_mixed_six_native_nodes_connect_to_wasm_nodes() {
    let room_id = env_string("MIST_NOSTR_ROOM_ID")
        .unwrap_or_else(|| format!("nostr-mixed-six-room-{}", random_subscription_id()));
    let ids: Vec<NodeId> = (b'A'..=b'F')
        .map(|label| NodeId(format!("native-node-{}-{}", label as char, room_id)))
        .collect();
    let nodes: Vec<NostrSignaler> = ids
        .iter()
        .cloned()
        .map(|id| NostrSignaler::new(id, config()))
        .collect();
    let mut receivers = Vec::new();

    for (id, node) in ids.iter().zip(nodes.iter()) {
        let (tx, rx) = mpsc::channel(64);
        node.connect(tx)
            .await
            .expect("native node connects to relay");
        receivers.push((id.clone(), rx));
    }

    tokio::time::sleep(Duration::from_millis(3_500)).await;

    let mut edges = std::collections::BTreeSet::new();
    for _round in 0..2 {
        for node in &nodes {
            node.set_room_id(&room_id).await.unwrap();
            node.publish_discovery(&room_id).await.unwrap();
            tokio::time::sleep(Duration::from_millis(175)).await;
            drain_request_edges(&mut receivers, &mut edges).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        drain_request_edges(&mut receivers, &mut edges).await;
    }

    tokio::time::sleep(Duration::from_millis(1_000)).await;
    drain_request_edges(&mut receivers, &mut edges).await;

    assert!(
        graph_is_connected(&ids, &edges),
        "native mixed six-node Nostr signaling graph should be connected, got edges: {:?}",
        edges
    );
    assert!(
        has_cross_edge(&edges, "native-node-", "wasm-node-"),
        "native nodes should receive at least one request edge from WASM nodes, got edges: {:?}",
        edges
    );

    for node in nodes {
        node.close().await.unwrap();
    }
}

#[tokio::test]
async fn protocol_admission_covers_discovery_requests_and_rejoins() {
    use mistlib_core::protocol::{Announcement, Decision, IncompatibilityReason};
    use mistlib_core::signaling::nostr::{
        build_discovery_event_with_protocol, build_message_event_with_sequence_and_joined_at,
    };
    let room = "protocol";
    let local = NostrSignaler::new(NodeId("local".into()), config());
    let peer = NostrSignaler::new(NodeId("peer".into()), config());
    let restarted = NostrSignaler::new(peer.local_node_id.clone(), config());
    let future = NostrSignaler::new(NodeId("future".into()), config());
    local.set_room_id(room).await.unwrap();
    let (tx, mut relay) = mpsc::channel(8);
    local.senders.lock().await.push(tx);
    let (incoming, mut received) = mpsc::channel(8);
    let discovery = |sender: &NostrSignaler, announcement: Option<&Announcement>| {
        build_discovery_event_with_protocol(
            &sender.codec_config,
            &sender.crypto,
            &sender.identity,
            room,
            Some(1),
            &[],
            announcement,
        )
        .unwrap()
    };
    let request = |sender: &NostrSignaler, epoch, sequence| {
        let mut request = data(
            &sender.local_node_id,
            &local.local_node_id,
            room,
            SignalingType::Request,
        );
        request.data.clear();
        build_message_event_with_sequence_and_joined_at(
            &sender.codec_config,
            &sender.crypto,
            &sender.identity,
            &local.identity.public_key,
            &request,
            sequence,
            Some(epoch),
        )
        .unwrap()
    };
    let incompatible = Announcement {
        wire_generation: 6,
        min_wire_generation: 5,
        library_version: "0.9.0".into(),
        features: vec![],
    };
    for _ in 0..2 {
        local
            .process_event(discovery(&future, Some(&incompatible)), incoming.clone())
            .await
            .unwrap();
    }
    local
        .process_event(request(&future, 1, 1), incoming.clone())
        .await
        .unwrap();
    local.maintain_bootstrap(0).await;
    assert!(!local
        .requested_pubkeys
        .lock()
        .await
        .contains(&future.identity.public_key));
    assert!(local
        .discovery_table
        .lock()
        .await
        .active_pubkeys()
        .is_empty());
    assert!(received.try_recv().is_err());
    assert!(relay.try_recv().is_err());
    let rejected = local.protocols.incompatible_peers(room);
    assert_eq!(rejected.len(), 1);
    let info = mistlib_core::protocol::diagnostics(&[], rejected);
    assert_eq!(
        info["incompatiblePeers"][0]["signalingPubkey"],
        future.identity.public_key
    );

    // An announcement without ru1 restricts even a later per-link advertisement.
    let announced = Announcement {
        features: vec![],
        ..Announcement::local(&[])
    };
    local
        .process_event(discovery(&peer, Some(&announced)), incoming.clone())
        .await
        .unwrap();
    assert_direct_request_from(&mut relay, &local, &peer, &peer.local_node_id, room).await;
    local
        .process_event(request(&peer, 1, 1), incoming.clone())
        .await
        .unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Request
    );
    assert!(!local.peer_protocol(&peer.local_node_id).permits("ru1"));

    local
        .process_event(discovery(&peer, None), incoming.clone())
        .await
        .unwrap();
    local
        .process_event(request(&peer, 2, 2), incoming.clone())
        .await
        .unwrap();
    assert!(received.try_recv().is_err());
    assert!(local.peer_retry_token(&peer.local_node_id).await.is_none());
    assert!(matches!(
        local.peer_protocol(&peer.local_node_id),
        Decision::Incompatible {
            reason: IncompatibilityReason::Downgrade { .. }
        }
    ));

    // Same NodeId with a genuinely new identity follows the old path,
    // including the local Rejoin before delivery of its unchanged Request.
    local
        .process_event(discovery(&restarted, None), incoming.clone())
        .await
        .unwrap();
    assert_direct_request_from(
        &mut relay,
        &local,
        &restarted,
        &restarted.local_node_id,
        room,
    )
    .await;
    local
        .process_event(request(&restarted, 3, 1), incoming)
        .await
        .unwrap();
    assert_eq!(
        recv_available(&mut received).await.unwrap().signaling_type,
        SignalingType::Rejoin
    );
    let legacy = recv_available(&mut received).await.unwrap();
    assert_eq!(legacy.signaling_type, SignalingType::Request);
    assert_eq!(legacy.data, "");
    assert_eq!(
        local.peer_protocol(&peer.local_node_id),
        Decision::Legacy { generation: 4 }
    );
}
