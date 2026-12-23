use super::*;
use crate::engine::EngineEvent;
use crate::events::*;
use crate::overlay::{wire as envelope_wire, NodeStore, OverlayEnvelope, OverlayRouter};
use crate::signaling::MessageContent;
use serde_json::{json, Value};

#[cfg(all(feature = "sim", not(target_arch = "wasm32")))]
mod network;

#[cfg(not(target_arch = "wasm32"))]
mod writer;

#[test]
fn list_work_rotates_without_delaying_positions_or_the_first_introduction() {
    let mut cfg = config(7);
    cfg.limits.max_connection_count = 64;
    let r = router(&cfg, "self");
    let nd = r.nd().unwrap();
    nd.update_position(&[0.; 7]).unwrap();
    let links: Vec<_> = (0..40)
        .map(|i| connected(&format!("peer-{i:02}")))
        .collect();
    let now = Instant::now();
    nd.tick_at(&cfg, &links, now);
    for (i, (id, _)) in links.iter().enumerate() {
        receive(nd, &point(&id.0, &[i as f32; 7]), now);
    }
    let mut targeted = HashSet::new();
    for second in [1, 3] {
        let actions = nd.tick_at(&cfg, &links, now + Duration::from_secs(second));
        assert_eq!(frames(actions.clone(), POSITION).len(), links.len());
        let pages = frames(actions, LIST);
        assert_eq!(pages.len(), 32);
        for page in pages {
            let rows = nd.codec.decode(&nd.id, LIST, payload(&page)).unwrap();
            if page.to.0 == "peer-10" {
                let ids: Vec<_> = rows.iter().map(|row| &*row.id.0).collect();
                assert_eq!(ids, ["peer-09", "peer-11", "peer-08", "peer-12"]);
            }
            targeted.insert(page.to);
        }
    }
    assert_eq!(targeted.len(), links.len());
}

impl NdStrategy {
    fn aoi_at(&self, previous: &Mutex<HashSet<NodeId>>, now: Instant) -> Vec<EngineEvent> {
        let connected = self
            .state
            .lock()
            .unwrap()
            .links
            .keys()
            .cloned()
            .map(NodeId)
            .collect();
        self.aoi_snapshot(previous, &connected, now)
    }
}

fn config(dimensions: u32) -> Config {
    let mut c = Config::default();
    c.nd_rooms.insert(
        "test".into(),
        NdRoomConfig {
            dimensions,
            aoi_range: 5.0,
            unit: "m".into(),
        },
    );
    c
}

fn router(c: &Config, id: &str) -> OverlayRouter {
    OverlayRouter::for_room(
        c,
        Arc::new(Mutex::new(NodeStore::new())),
        NodeId(id.into()),
        "test",
    )
    .unwrap()
}

fn point(id: &str, coordinates: &[f32]) -> Point {
    Point {
        id: NodeId(id.into()),
        session: 23,
        revision: 7,
        coordinates: Arc::from(coordinates),
    }
}

fn frames(actions: Vec<OverlayAction>, kind: u32) -> Vec<OverlayEnvelope> {
    actions
        .into_iter()
        .filter_map(|action| {
            let OverlayAction::SendMessage { to, data, .. } = action else {
                return None;
            };
            let env: OverlayEnvelope = envelope_wire::deserialize(&data).unwrap();
            assert_eq!(to, env.to);
            if matches!(&env.content, MessageContent::Overlay(m) if m.message_type == kind) {
                assert_eq!(env.seq, 0);
                assert_ne!(env.msg_id, 0);
                assert_eq!(env.hop_count, 0);
                Some(env)
            } else {
                None
            }
        })
        .collect()
}

fn payload(env: &OverlayEnvelope) -> &[u8] {
    let MessageContent::Overlay(m) = &env.content else {
        panic!("expected overlay control")
    };
    assert!(m.is_internal_control());
    &m.payload
}

fn encode(nd: &NdStrategy, source: &Point) -> OverlayEnvelope {
    frames(
        nd.codec.send(&source.id, &nd.id, POSITION, &[source]),
        POSITION,
    )
    .remove(0)
}

fn connected(id: &str) -> (NodeId, ConnectionState) {
    (NodeId(id.into()), ConnectionState::Connected)
}

fn events(events: Vec<EngineEvent>) -> Vec<(u32, NodeId, Vec<u8>)> {
    events
        .into_iter()
        .map(EngineEvent::into_application_event)
        .collect()
}

#[test]
fn arbitrary_runtime_lengths_preserve_every_axis_and_bound_the_encoded_envelope() {
    for limit in [512, 16_384, 65_536, u32::MAX] {
        let max = max_dimensions(limit);
        let mut invalid = config(max + 1);
        invalid.limits.max_message_bytes = limit;
        assert!(invalid.validate_nd_rooms().is_err());
        let sizes: Vec<_> = if limit == 65_536 && std::env::var_os("MISTLIB_ND_SWEEP").is_some() {
            (1..=max).collect()
        } else {
            [1, 2, 3, 4, 7, 11, 32, 97, 127, 257, 4_001, max]
                .into_iter()
                .filter(|d| *d <= max)
                .collect()
        };
        for dimensions in sizes {
            let mut cfg = config(dimensions);
            cfg.limits.max_message_bytes = limit;
            let id = "x".repeat(wire::MAX_ID);
            let r = router(&cfg, &id);
            let nd = r.nd().unwrap();
            let axes: Vec<_> = (0..dimensions).map(|i| (i as f32 - 3.5) * 0.5).collect();
            let peer = point(&"y".repeat(wire::MAX_ID), &axes);
            let mut env = encode(nd, &peer);
            env.msg_id = u64::MAX;
            let data = envelope_wire::serialize(&env).unwrap();
            assert!(data.len() <= (limit as usize).min(65_536));
            if dimensions == max && limit >= 16_384 {
                assert!((limit as usize).min(65_536) - data.len() < 4);
            }
            assert_eq!(
                nd.codec.decode(&peer.id, POSITION, payload(&env)).unwrap(),
                vec![peer]
            );
        }
    }
    assert_eq!(max_dimensions(0), 0);
    assert_eq!(max_dimensions(u32::MAX), max_dimensions(65_536));
}

#[test]
fn pages_are_independent_and_cannot_impersonate_the_sender() {
    let mut c = config(20);
    c.limits.max_message_bytes = 350;
    let r = router(&c, "self");
    let nd = r.nd().unwrap();
    let peer = NodeId("sender".into());
    let points: Vec<_> = (0..LIST_ROWS)
        .map(|i| point(&format!("{i:064}"), &[i as f32; 20]))
        .collect();
    let rows: Vec<_> = points.iter().collect();
    let pages = frames(nd.codec.send(&peer, &nd.id, LIST, &rows), LIST);
    assert_eq!(pages.len(), LIST_ROWS);
    for (p, page) in points.iter().zip(pages.iter()) {
        assert!(envelope_wire::serialize(page).unwrap().len() <= 350);
        assert_eq!(&nd.codec.decode(&peer, LIST, payload(page)).unwrap()[0], p);
        assert!(nd.codec.decode(&peer, POSITION, payload(page)).is_none());
    }
    assert!(nd
        .codec
        .send(&peer, &nd.id, POSITION, &[&points[0]])
        .is_empty());
    assert!(nd.codec.send(&points[0].id, &nd.id, LIST, &rows).is_empty());
}

#[test]
fn malformed_or_cross_room_frames_are_rejected_atomically() {
    let c = config(7);
    let r = router(&c, "host");
    let nd = r.nd().unwrap();
    let source = point("peer", &[3.0; 7]);
    let env = encode(nd, &source);
    let data = payload(&env);
    let reject = |bytes: &[u8]| assert!(nd.codec.decode(&source.id, POSITION, bytes).is_none());
    for i in 0..data.len() {
        reject(&data[..i]);
    }
    reject(&[data, &[0]].concat());
    reject(&vec![0; 65537]);
    for i in 0..9 {
        let mut bad = data.to_vec();
        bad[i] ^= 1;
        reject(&bad);
    }
    for number in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.01e12] {
        let mut bad = data.to_vec();
        bad[data.len() - 4..].copy_from_slice(&number.to_le_bytes());
        reject(&bad);
    }
    let other = Codec::new("other", &c.nd_rooms["test"], c.limits.max_message_bytes);
    assert!(other.decode(&source.id, POSITION, data).is_none());
    for field in ["unit", "range", "budget"] {
        let mut c = c.clone();
        let room = c.nd_rooms.get_mut("test").unwrap();
        match field {
            "unit" => room.unit = "km".into(),
            "range" => room.aoi_range = 6.0,
            _ => c.limits.max_message_bytes = 32_768,
        }
        let other = router(&c, "host");
        assert_ne!(
            nd.protocol_features(),
            other.nd().unwrap().protocol_features()
        );
        assert!(other
            .nd()
            .unwrap()
            .codec
            .decode(&source.id, POSITION, data)
            .is_none());
    }
    for id in ["", "server", "~peer-relay", "bad\n", &"0".repeat(65)] {
        assert!(
            OverlayRouter::for_room(&c, Default::default(), NodeId(id.into()), "test").is_err()
        );
    }
}

#[test]
fn protocol_is_hop_local_and_explicit_even_for_three_dimensions() {
    let c = config(3);
    let r = router(&c, "host");
    let legacy = router(&Config::default(), "host");
    let nd = r.nd().unwrap();
    assert_eq!(nd.protocol_features()[0], "nd1.3");
    assert!(legacy.nd().is_none());
    let p = point("peer", &[1.0; 3]);
    let valid = encode(nd, &p);
    let drop = |r: &OverlayRouter, env: OverlayEnvelope, via: &str| {
        let result = r.handle_envelope(env, NodeId(via.into()));
        assert!(!result.should_deliver);
        assert!(result.actions.is_empty());
    };
    drop(&legacy, valid.clone(), "peer");
    drop(&r, valid.clone(), "peer"); // unknown connection
    nd.tick(&c, &[connected("peer")]);
    drop(&r, encode(nd, &p), "spoof");
    for i in 0..5 {
        let mut invalid = encode(nd, &p);
        match i {
            0 => invalid.hop_count = 1,
            1 => invalid.seq = 1,
            2 => invalid.to = NodeId::broadcast(),
            3 => invalid.to = NodeId("other".into()),
            _ => invalid.msg_id = 0,
        }
        drop(&r, invalid, "peer");
    }
    assert!(nd.state.lock().unwrap().links["peer"].last.is_none());
    let valid = encode(nd, &p);
    drop(&r, valid.clone(), "peer");
    drop(&r, valid, "peer");
    assert_eq!(
        nd.state.lock().unwrap().links["peer"]
            .last
            .as_ref()
            .unwrap()
            .point,
        p
    );
    assert!(r.node_store.lock().unwrap().nodes.is_empty());
    assert!(legacy.node_store.lock().unwrap().nodes.is_empty());
}

fn codes(events: Vec<EngineEvent>) -> Vec<u32> {
    events
        .into_iter()
        .map(|e| e.into_application_event().0)
        .collect()
}

fn receive(nd: &NdStrategy, source: &Point, now: Instant) {
    let frame = encode(nd, source);
    nd.receive(&source.id, POSITION, payload(&frame), now);
}

#[test]
fn inbound_budgets_cover_invalid_frames_reset_and_are_per_link() {
    let cfg = config(4);
    let r = router(&cfg, "me");
    let nd = r.nd().unwrap();
    let now = Instant::now();
    nd.tick_at(&cfg, &[connected("a"), connected("b")], now);
    let a = point("a", &[1.; 4]);
    let b = point("b", &[2.; 4]);
    let hint = point("hint", &[0.; 4]);
    let page = frames(nd.codec.send(&a.id, &nd.id, LIST, &[&hint]), LIST).remove(0);
    for _ in 0..64 {
        nd.receive(&a.id, POSITION, &[0], now);
    }
    receive(nd, &a, now);
    receive(nd, &b, now);
    {
        let state = nd.state.lock().unwrap();
        assert!(state.links["a"].last.is_none());
        assert!(state.links["b"].last.is_some());
    }
    let next = now + Duration::from_secs(1);
    receive(nd, &a, next);
    for _ in 0..64 {
        nd.receive(&a.id, LIST, &[0], next);
    }
    nd.receive(&a.id, LIST, payload(&page), next);
    assert!(nd.state.lock().unwrap().hints.is_empty());
    nd.receive(&a.id, LIST, payload(&page), next + Duration::from_secs(1));
    assert!(nd.state.lock().unwrap().hints.contains_key("hint"));
}

#[test]
fn last_axis_boundaries_zero_distance_and_failed_updates_are_exact() {
    for dim in [1, 2, 3, 4, 7, 32, 97, 509] {
        let c = config(dim);
        let router = router(&c, "self");
        let nd = router.nd().unwrap();
        let now = Instant::now();
        let aoi = Mutex::default();
        let links = &[connected("peer")];
        let unknown = nd.tick_at(&c, links, now);
        assert!(frames(unknown, POSITION).is_empty());
        let mut axes = vec![0.0; dim as usize];
        let peer = point("peer", &axes);
        receive(nd, &peer, now);
        // No local position until a valid update, even if the peer is at zero.
        assert_eq!(codes(nd.aoi_at(&aoi, now)), [EVENT_AOI_NODES]);
        nd.update_position(&axes).unwrap();
        assert_eq!(
            codes(nd.aoi_at(&aoi, now)),
            [
                EVENT_AOI_ENTERED,
                EVENT_AOI_NODES,
                EVENT_ND_POSITION_UPDATED
            ]
        );
        *axes.last_mut().unwrap() = 5.0;
        nd.update_position(&axes).unwrap();
        assert_eq!(
            codes(nd.aoi_at(&aoi, now)),
            [EVENT_AOI_NODES, EVENT_ND_POSITION_UPDATED]
        );
        assert!(nd.update_position(&axes[1..]).is_err());
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 2.0e12] {
            *axes.last_mut().unwrap() = bad;
            assert!(nd.update_position(&axes).is_err());
        }
        let state = nd.state.lock().unwrap();
        assert_eq!(state.local.as_ref().unwrap().last().copied(), Some(5.0));
        drop(state);
        *axes.last_mut().unwrap() = 5.0f32.next_up();
        nd.update_position(&axes).unwrap();
        assert_eq!(
            codes(nd.aoi_at(&aoi, now)),
            [EVENT_AOI_LEFT, EVENT_AOI_NODES]
        );
        let later = now + Duration::from_secs(1);
        let sent = frames(nd.tick_at(&c, links, later), POSITION);
        assert_eq!(sent.len(), 1);
        let decoded = nd
            .codec
            .decode(&nd.id, POSITION, payload(&sent[0]))
            .unwrap();
        assert_eq!(&*decoded[0].coordinates, &axes);
        assert!(frames(nd.tick_at(&c, links, later), POSITION).is_empty());
    }
}

#[test]
fn rounding_before_subtraction_or_before_ranking_changes_the_answer() {
    let x = [1.0, 0.0, 0.0, 0.0];
    let y = [-0.00000001, 0.0, 0.0, 0.0];
    assert_eq!(x[0] - y[0], 1.0f32);
    assert!(distance_squared(&x, &y) > 1.0);
    let mut outside = [0.0; 97];
    outside[0] = 5.0;
    outside[96] = 0.0001;
    let d2 = distance_squared(&[0.0; 97], &outside);
    assert_eq!(d2 as f32, 25.0);
    assert!(d2 > 25.0);
    let c = config(97);
    let r = router(&c, "self");
    let nd = r.nd().unwrap();
    nd.update_position(&[0.0; 97]).unwrap();
    nd.tick(&c, &[connected("peer")]);
    let now = Instant::now();
    receive(nd, &point("peer", &outside), now);
    assert_eq!(codes(nd.aoi_at(&Mutex::default(), now)), [EVENT_AOI_NODES]);
}

#[test]
fn queued_refresh_from_a_closed_link_cannot_claim_a_new_peers_session_or_liveness() {
    let mut cfg = config(4);
    cfg.intervals.ping = 1.0;
    cfg.limits.ping_timeout_count = 1;
    let router = Arc::new(router(&cfg, "host"));
    let nd = router.nd().unwrap();
    nd.update_position(&[0.; 4]).unwrap();
    let links = [connected("same")];
    let start = Instant::now();
    nd.tick_at(&cfg, &links, start);
    let (sender, mut inbox) = crate::engine::network_inbox(Some(&router));
    let enqueue = |p: &Point| {
        sender.on_event(crate::transport::NetworkEvent {
            from: p.id.clone(),
            data: envelope_wire::serialize(&encode(nd, p)).unwrap().into(),
        });
    };
    let mut peer = point("same", &[0.; 4]);
    enqueue(&peer);
    router.end_outgoing_stream(&peer.id);
    nd.tick_at(&cfg, &links, start + Duration::from_secs(1));
    let probes = nd.tick_at(&cfg, &links, start + Duration::from_secs(2));
    assert!(probes
        .iter()
        .any(|a| matches!(a, OverlayAction::SuspectDisconnected { .. })));
    let mut deliver = || {
        let (event, arrival) = inbox.try_recv().unwrap();
        assert!(arrival.is_some());
        let env = envelope_wire::deserialize(&event.data).unwrap();
        router
            .handle_received_envelope(env, event.from, arrival)
            .actions
    };
    assert!(deliver().is_empty());
    assert!(nd.state.lock().unwrap().links["same"].last.is_none());
    let aoi = Mutex::default();
    assert_eq!(codes(nd.aoi_at(&aoi, start)), [EVENT_AOI_NODES]);
    peer.session += 1;
    peer.revision = 1;
    enqueue(&peer);
    assert!(matches!(deliver().as_slice(), [OverlayAction::ClearSuspect {to}] if *to == peer.id));
    let received = nd.state.lock().unwrap().links["same"]
        .last
        .as_ref()
        .unwrap()
        .received;
    assert_eq!(codes(nd.aoi_at(&aoi, received))[0], EVENT_AOI_ENTERED);
    assert_eq!(codes(nd.aoi_at(&aoi, received + nd.ttl))[0], EVENT_AOI_LEFT);
}

#[test]
fn replays_do_not_extend_ttl_and_rejoin_starts_a_fresh_sequence() {
    let c = config(4);
    let r = router(&c, "self");
    let nd = r.nd().unwrap();
    nd.update_position(&[0.0; 4]).unwrap();
    let links = [connected("peer")];
    let aoi = Mutex::default();
    let start = Instant::now();
    nd.tick_at(&c, &links, start);
    let mut peer = point("peer", &[0.0, 0.0, 0.0, -3.5]);
    receive(nd, &peer, start);
    let batch = events(nd.aoi_at(&aoi, start));
    assert_eq!(batch[0].0, EVENT_AOI_ENTERED);
    assert_eq!(batch[2].0, EVENT_ND_POSITION_UPDATED);
    assert_eq!(batch[2].1, peer.id);
    assert_eq!(
        serde_json::from_slice::<Value>(&batch[2].2).unwrap(),
        json!({"coordinates":[0.0,0.0,0.0,-3.5]})
    );
    let late = start + Duration::from_secs(9);
    receive(nd, &peer, late);
    peer.revision -= 1;
    peer.coordinates = Arc::from([0.0, 0.0, 0.0, 6.0]);
    receive(nd, &peer, late);
    assert_eq!(
        codes(nd.aoi_at(&aoi, late)),
        [EVENT_AOI_NODES, EVENT_ND_POSITION_UPDATED]
    );
    let deadline = start + nd.ttl;
    assert_eq!(
        codes(nd.aoi_at(&aoi, deadline)),
        [EVENT_AOI_LEFT, EVENT_AOI_NODES]
    );
    receive(nd, &peer, deadline);
    assert_eq!(codes(nd.aoi_at(&aoi, deadline)), [EVENT_AOI_NODES]);
    peer.session += 1;
    peer.revision = 1;
    peer.coordinates = Arc::from([0.0; 4]);
    receive(nd, &peer, deadline);
    assert_eq!(codes(nd.aoi_at(&aoi, deadline)), [EVENT_AOI_NODES]);
    nd.on_peer_disconnected(&c, &[]);
    nd.tick_at(&c, &links, deadline);
    receive(nd, &peer, deadline);
    assert_eq!(codes(nd.aoi_at(&aoi, deadline))[0], EVENT_AOI_ENTERED);
    nd.on_peer_disconnected(&c, &[]);
    assert_eq!(
        codes(nd.aoi_at(&aoi, deadline)),
        [EVENT_AOI_LEFT, EVENT_AOI_NODES]
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&nd.neighbors_json(&HashSet::from([peer.id]))).unwrap(),
        json!([{"id":"peer","coordinates":null}])
    );
}

#[test]
fn two_hops_discover_and_connect_but_only_direct_coordinates_trigger_aoi() {
    let c = config(7);
    let a = router(&c, "a");
    let b = router(&c, "b");
    let z = router(&c, "z");
    let (a, b, z) = (a.nd().unwrap(), b.nd().unwrap(), z.nd().unwrap());
    let far = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 20.0];
    let near = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0];
    let aoi = Mutex::default();
    let now = Instant::now();
    a.update_position(&[0.0; 7]).unwrap();
    b.update_position(&far).unwrap();
    z.update_position(&near).unwrap();
    let a_links = [connected("b")];
    let b_links = [connected("a"), connected("z")];
    let z_links = [connected("b")];
    for (node, links) in [
        (a, a_links.as_slice()),
        (b, b_links.as_slice()),
        (z, z_links.as_slice()),
    ] {
        node.tick_at(&c, links, now);
    }
    receive(a, &point("b", &far), now);
    receive(b, &point("a", &[0.0; 7]), now);
    receive(b, &point("z", &near), now);
    let t = now + Duration::from_secs(2);
    let page = frames(b.tick_at(&c, &b_links, t), LIST)
        .into_iter()
        .find(|e| e.to == a.id)
        .unwrap();
    a.receive(&b.id, LIST, payload(&page), t);
    let actions = a.tick_at(&c, &a_links, t);
    assert!(actions
        .iter()
        .any(|action| matches!(action, OverlayAction::Connect { to } if to == &z.id)));
    assert!(!actions
        .iter()
        .any(|action| matches!(action, OverlayAction::Disconnect { .. })));
    assert!(frames(actions, LIST).is_empty());
    assert_eq!(codes(a.aoi_at(&aoi, t)), [EVENT_AOI_NODES]);
    a.tick_at(&c, &[connected("b"), connected("z")], t);
    receive(a, &point("z", &near), t);
    assert_eq!(
        codes(a.aoi_at(&aoi, t)),
        [
            EVENT_AOI_ENTERED,
            EVENT_AOI_NODES,
            EVENT_ND_POSITION_UPDATED
        ]
    );
    a.on_peer_disconnected(&c, &a_links);
    a.receive(&b.id, LIST, payload(&page), t);
    assert_eq!(codes(a.aoi_at(&aoi, t)), [EVENT_AOI_LEFT, EVENT_AOI_NODES]);
    a.tick_at(&c, &a_links, t + a.ttl);
    assert!(a.state.lock().unwrap().hints.is_empty());
}

struct Discovery(crate::protocol::PeerProtocols);

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Signaler for Discovery {
    async fn send_signaling(&self, _: &NodeId, _: MessageContent) -> Result<()> {
        Ok(())
    }
    async fn close(&self) -> Result<()> {
        Ok(())
    }
    fn protocols(&self) -> Option<&crate::protocol::PeerProtocols> {
        Some(&self.0)
    }
}

impl Discovery {
    fn confirm(&self, id: &NodeId) {
        let announcement = self.0.announcement(&[]);
        assert!(self.0.observe(&id.0, &announcement, &[announcement.tag()]));
        self.0.bind(id, &id.0);
    }
}

#[test]
fn transport_and_overlay_liveness_are_shared_within_one_room_only() {
    let mut cfg = config(4);
    cfg.intervals.ping = 1.0;
    cfg.limits.ping_timeout_count = 1;
    let a = router(&cfg, "host");
    let b = router(&config(7), "host");
    let peer = point("dual", &[1.; 7]);
    let links = [connected(&peer.id.0)];
    let start = Instant::now();
    let bind = |nd: &NdStrategy| {
        let discovery = Arc::new(Discovery(crate::protocol::PeerProtocols::new(Some(
            nd.protocol_features(),
        ))));
        discovery.confirm(&peer.id);
        nd.bind_signaler(&discovery);
        discovery
    };
    let first = bind(a.nd().unwrap());
    let second = bind(b.nd().unwrap());
    let suspect = |r: &OverlayRouter, sec| {
        r.nd()
            .unwrap()
            .tick_at(&cfg, &links, start + Duration::from_secs(sec))
            .iter()
            .any(|a| matches!(a, OverlayAction::SuspectDisconnected {to} if *to == peer.id))
    };
    for r in [&a, &b] {
        assert!(!suspect(r, 0));
    }
    for r in [&a, &b] {
        assert!(suspect(r, 1));
    }
    assert!(crate::stats::note_transport_activity(&*first, &peer.id));
    assert!(!crate::stats::note_transport_activity(&*first, &peer.id));
    let cleared = b.handle_envelope(encode(b.nd().unwrap(), &peer), peer.id.clone());
    assert!(
        matches!(cleared.actions.as_slice(), [OverlayAction::ClearSuspect {to}] if *to == peer.id)
    );
    assert!(!crate::stats::note_transport_activity(&*second, &peer.id));
    for r in [&a, &b] {
        assert!(!suspect(r, 2));
    }
}

#[test]
fn active_peers_require_a_matching_profile_even_after_reannouncement() {
    let c = config(4);
    let r = router(&c, "self");
    let nd = r.nd().unwrap();
    let discovery = Arc::new(Discovery(crate::protocol::PeerProtocols::new(Some(
        nd.protocol_features(),
    ))));
    nd.bind_signaler(&discovery);
    nd.update_position(&[0.0; 4]).unwrap();
    let peer = point("confirmed", &[1.0; 4]);
    discovery.confirm(&peer.id);
    let now = Instant::now();
    let links = [connected("confirmed")];
    let ids = HashSet::from([peer.id.clone()]);
    nd.tick_at(&c, &links, now);
    receive(nd, &peer, now);
    let aoi = Mutex::default();
    assert_eq!(codes(nd.aoi_events(&aoi, &ids))[0], EVENT_AOI_ENTERED);
    // A link can be absent from the transport snapshot before the next strategy tick.
    assert_eq!(
        codes(nd.aoi_events(&aoi, &HashSet::new())),
        [EVENT_AOI_LEFT, EVENT_AOI_NODES]
    );
    assert_eq!(codes(nd.aoi_events(&aoi, &ids))[0], EVENT_AOI_ENTERED);
    assert!(!discovery
        .0
        .observe("confirmed", &discovery.0.announcement(&[]), &[]));
    assert_eq!(
        codes(nd.aoi_events(&aoi, &ids)),
        [EVENT_AOI_LEFT, EVENT_AOI_NODES]
    );
    assert_eq!(nd.neighbors_json(&ids), b"[]");
    let actions = nd.tick_at(&c, &links, now + Duration::from_secs(1));
    assert!(matches!(actions.as_slice(), [OverlayAction::Disconnect { to }] if to == &peer.id));
}

#[test]
fn list_introductions_match_signed_discoveries_in_distance_order_without_authorizing_a_link() {
    let cfg = config(4);
    let a = router(&cfg, "a");
    let b = router(&cfg, "b");
    let (a, b) = (a.nd().unwrap(), b.nd().unwrap());
    let bind = |nd: &NdStrategy| {
        let d = Arc::new(Discovery(crate::protocol::PeerProtocols::new(Some(
            nd.protocol_features(),
        ))));
        nd.bind_signaler(&d);
        d
    };
    let (known_a, known_b) = (bind(a), bind(b));
    let now = Instant::now();
    let local = [0.0; 4];
    let contacts = [
        point("a", &local),
        point("far", &[2.; 4]),
        point("near", &[1.; 4]),
    ];
    let a_links = [connected("b")];
    known_a.confirm(&b.id);
    let b_links = contacts.each_ref().map(|p| {
        known_b.confirm(&p.id);
        connected(&p.id.0)
    });
    a.tick_at(&cfg, &a_links, now);
    b.tick_at(&cfg, &b_links, now);
    receive(a, &point("b", &[8.; 4]), now);
    for source in &contacts {
        receive(b, source, now);
    }
    b.update_position(&[8.; 4]).unwrap();
    let later = now + Duration::from_secs(1);
    let page = frames(b.tick_at(&cfg, &b_links, later), LIST)
        .into_iter()
        .find(|p| p.to == a.id)
        .unwrap();
    a.receive(&b.id, LIST, payload(&page), later);
    let (actions, lookups) = a.select(&a.state.lock().unwrap(), &local, &a_links, &cfg, later);
    assert!(actions.is_empty());
    assert_eq!(
        lookups,
        ["near", "far"].map(|key| known_a.0.nd_lookup_tag(key).unwrap())
    );
    assert_eq!(
        b.state.lock().unwrap().links["near"]
            .last
            .as_ref()
            .unwrap()
            .point
            .session,
        contacts[2].session
    );
    known_a.confirm(&contacts[2].id);
    let (actions, lookups) = a.select(&a.state.lock().unwrap(), &local, &a_links, &cfg, later);
    assert!(matches!(actions.as_slice(), [OverlayAction::Connect {to}] if *to == contacts[2].id));
    assert_eq!(lookups, [known_a.0.nd_lookup_tag("far").unwrap()]);
}

#[test]
fn a_verified_closer_candidate_can_replace_one_full_slot_even_with_small_limits() {
    for (max, reserved) in [(1, 0), (1, 1), (2, 1), (3, 1), (4, 0)] {
        let mut c = config(4);
        c.limits.max_connection_count = max;
        c.limits.reserved_connection_count = reserved;
        let r = router(&c, "local");
        let nd = r.nd().unwrap();
        let discovery = Arc::new(Discovery(crate::protocol::PeerProtocols::new(Some(
            nd.protocol_features(),
        ))));
        nd.bind_signaler(&discovery);
        let local = [0.0; 4];
        nd.update_position(&local).unwrap();
        let now = Instant::now();
        let mut links: Vec<_> = (0..max).map(|i| connected(&format!("far{i}"))).collect();
        for (id, _) in &links {
            discovery.confirm(id);
        }
        nd.tick_at(&c, &links, now);
        for (i, (id, _)) in links.iter().enumerate() {
            receive(nd, &point(&id.0, &[0.0, 0.0, 0.0, 2.0 + i as f32]), now);
        }
        let unverified = point("unverified", &local);
        let mut near = point("near", &[0.0, 0.0, 0.0, 1.0]);
        near.session += 1;
        let source = &links[0].0;
        let page = frames(
            nd.codec.send(source, &nd.id, LIST, &[&unverified, &near]),
            LIST,
        )
        .remove(0);
        nd.receive(source, LIST, payload(&page), now);
        let (before, query) = nd.select(&nd.state.lock().unwrap(), &local, &links, &c, now);
        assert!(before.is_empty(), "max={max}");
        assert_eq!(query, [unverified.session, near.session]);
        discovery.confirm(&near.id);
        let (actions, query) = nd.select(&nd.state.lock().unwrap(), &local, &links, &c, now);
        let farthest = links.pop().unwrap().0;
        assert_eq!(query, [unverified.session]);
        assert!(
            matches!(actions.as_slice(), [OverlayAction::Disconnect { to }] if to == &farthest)
        );
        let actions = nd.tick_at(&c, &links, now + Duration::from_secs(2));
        let requested: Vec<_> = actions
            .into_iter()
            .filter_map(|action| {
                if let OverlayAction::Connect { to } = action {
                    Some(to)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(requested, vec![near.id]);
    }
}

#[test]
fn a_transport_replacement_between_ticks_cannot_retain_an_old_point() {
    let cfg = config(4);
    let r = router(&cfg, "local");
    let nd = r.nd().unwrap();
    nd.update_position(&[0.0; 4]).unwrap();
    let now = Instant::now();
    let links = [connected("restarted")];
    let aoi = Mutex::default();
    nd.tick_at(&cfg, &links, now);
    let mut peer = point("restarted", &[1.0; 4]);
    receive(nd, &peer, now);
    assert_eq!(codes(nd.aoi_at(&aoi, now))[0], EVENT_AOI_ENTERED);
    r.end_outgoing_stream(&peer.id);
    nd.tick_at(&cfg, &links, now);
    assert_eq!(
        codes(nd.aoi_at(&aoi, now)),
        [EVENT_AOI_LEFT, EVENT_AOI_NODES]
    );
    peer.session += 1;
    peer.revision = 1;
    receive(nd, &peer, now);
    assert_eq!(codes(nd.aoi_at(&aoi, now))[0], EVENT_AOI_ENTERED);
}
