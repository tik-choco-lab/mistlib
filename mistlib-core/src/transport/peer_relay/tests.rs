//! In-memory network scenarios for the peer relay.
mod harness;

use super::wire::{self, CloseReason, Frame};
use crate::config::PeerRelayConfig;
use crate::transport::peer_route::RelayedRoute;
use crate::types::{ConnectionState, DeliveryMethod, NodeId};
use bytes::Bytes;
use harness::*;
use std::sync::atomic::Ordering;
use web_time::{Duration, Instant};

const MARKER: &[u8] = b"PLAINTEXT-MARKER-7f3a";

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

fn opens(world: &World, from: &str, to: &str) -> usize {
    world
        .frames(from, to)
        .iter()
        .filter(|(_, f)| matches!(f, Frame::Open { .. }))
        .count()
}

fn via(world: &World, node: &str) -> String {
    world.relay(node).stats().relayed_peers[0].via.0.clone()
}

async fn ready(relays: &[&str]) -> World {
    let world = World::triangle(relays, timings());
    world.wait_covered(relays).await;
    world.establish("a", "b").await;
    world
}

#[tokio::test]
async fn falls_back_to_relay_only_after_the_delay() {
    let mut t = timings();
    t.fallback_delay = Duration::from_millis(250);
    let world = World::triangle(&["r"], t);
    world.wait_covered(&["r"]).await;
    let start = Instant::now();
    world.want("a", "b");
    world.want("b", "a");
    assert!(wait_until(3000, || opens(&world, "a", "r") > 0).await);
    assert!(start.elapsed() >= Duration::from_millis(250));
    assert!(
        wait_until(3000, || world.has_event("a", "up:b")
            && world.has_event("b", "up:a"))
        .await
    );
    assert_eq!(
        world.relay("a").state(&id("b")),
        Some(ConnectionState::Connected)
    );
    assert_eq!(via(&world, "a"), "r");
    assert_eq!(
        world.relay("a").routes(),
        vec![RelayedRoute {
            id: id("b"),
            via: Some(id("r")),
            direct_state: ConnectionState::Failed,
        }]
    );
    world.send("a", "b", Bytes::from_static(b"hi")).await;
    assert!(wait_until(2000, || world.relayed("b", "a").len() == 1).await);
    assert!(world
        .relay("a")
        .sealed_peers()
        .read()
        .unwrap()
        .contains(&id("b")));
}

#[tokio::test]
async fn direct_link_within_the_delay_opens_no_circuit() {
    let world = World::triangle(&["r"], timings());
    world.wait_covered(&["r"]).await;
    world.want("a", "b");
    world.want("b", "a");
    sleep_ms(30).await;
    world.link("a", "b", ConnectionState::Connected);
    assert!(world.relay("a").note_direct_connected(&id("b")));
    assert!(world.relay("b").note_direct_connected(&id("a")));
    sleep_ms(400).await;
    assert_eq!(opens(&world, "a", "r") + opens(&world, "b", "r"), 0);
    assert!(world.events("a").is_empty() && world.events("b").is_empty());
    assert!(!world.relay("a").carries(&id("b")));
    // Wanting an already connected peer does nothing either.
    world.want("a", "b");
    sleep_ms(200).await;
    assert_eq!(opens(&world, "a", "r"), 0);
}

#[tokio::test]
async fn upgrade_to_direct_without_down_up_flaps() {
    let world = ready(&["r"]).await;
    for i in 0..100 {
        world.send("a", "b", msg(i, 300)).await;
    }
    world.link("a", "b", ConnectionState::Connected);
    // Announced over the relay already: the app must not see a second connect.
    assert!(!world.relay("a").note_direct_connected(&id("b")));
    assert!(!world.relay("b").note_direct_connected(&id("a")));
    // The circuit drains, but it is no longer the path to the peer.
    assert_eq!(via(&world, "a"), "r");
    assert!(world.relay("a").routes().is_empty());
    for i in 100..200 {
        world.send("a", "b", msg(i, 300)).await;
    }
    assert!(wait_until(3000, || world.delivered("b", "a", None).len() >= 200).await);
    assert!(
        wait_until(3000, || world.relay("a").stats().relayed_peers.is_empty()
            && world.relay("b").stats().relayed_peers.is_empty())
        .await
    );
    sleep_ms(100).await;
    let mut got = indices(&world.delivered("b", "a", None));
    got.sort_unstable();
    assert_eq!(got, (0..200).collect::<Vec<_>>(), "lost or duplicated");
    assert_eq!(world.events("a"), vec!["up:b"]);
    assert_eq!(world.events("b"), vec!["up:a"]);
    assert_eq!(world.relay("a").state(&id("b")), None);
    assert!(!world
        .relay("a")
        .sealed_peers()
        .read()
        .unwrap()
        .contains(&id("b")));
}

#[tokio::test]
async fn relay_never_sees_plaintext() {
    let world = ready(&["r"]).await;
    let mut payload = MARKER.to_vec();
    payload.extend_from_slice(&[b'x'; 5000][..MAX_MSG - MARKER.len()]);
    world.send("a", "b", Bytes::from(payload.clone())).await;
    world.send("b", "a", Bytes::from_static(MARKER)).await;
    let unreliable = Bytes::from(payload.clone());
    world
        .relay("a")
        .enqueue(&id("b"), unreliable, DeliveryMethod::Unreliable)
        .await
        .unwrap();
    assert!(wait_until(2000, || world.relayed("b", "a").len() == 2).await);
    assert!(wait_until(2000, || world.relayed("a", "b").len() == 1).await);
    assert_eq!(world.relayed("b", "a")[0], payload);
    let tap = world.net.tap.lock().unwrap();
    assert!(tap.iter().any(|(f, _, _)| f.0 == "r"));
    for (from, to, data) in tap.iter() {
        assert!(
            !contains(data, MARKER),
            "plaintext visible on {} -> {}",
            from.0,
            to.0
        );
    }
}

#[tokio::test]
async fn tampered_frames_are_rejected() {
    let world = ready(&["r"]).await;
    *world.net.tamper.lock().unwrap() =
        Some(Box::new(|from: &NodeId, to: &NodeId, data: Bytes| {
            if from.0 != "r" || to.0 != "b" {
                return Some(data);
            }
            match wire::decode(&data) {
                Some(Frame::Data {
                    circuit,
                    method,
                    counter,
                    sealed,
                }) => {
                    let mut sealed = sealed.to_vec();
                    sealed[0] ^= 1;
                    let frame = Frame::Data {
                        circuit,
                        method,
                        counter,
                        sealed: Bytes::from(sealed),
                    };
                    Some(wire::encode(from, &frame))
                }
                _ => Some(data),
            }
        }));
    world.send("a", "b", Bytes::from_static(b"tampered")).await;
    sleep_ms(300).await;
    assert!(world.relayed("b", "a").is_empty());
}

#[tokio::test]
async fn replayed_data_and_open_are_ignored() {
    let world = ready(&["r"]).await;
    world.send("a", "b", Bytes::from_static(b"once")).await;
    assert!(wait_until(2000, || world.relayed("b", "a").len() == 1).await);
    let captured: Vec<Bytes> = world.frames("r", "b").into_iter().map(|(b, _)| b).collect();
    assert!(captured
        .iter()
        .any(|b| matches!(wire::decode(b), Some(Frame::RelayedOpen { .. }))));
    for data in &captured {
        world
            .net
            .send(&id("r"), &id("b"), data.clone())
            .await
            .unwrap();
    }
    sleep_ms(200).await;
    assert_eq!(world.relayed("b", "a").len(), 1, "replayed data delivered");
    // The replayed Open must not take over the live circuit.
    for i in 0..20 {
        world.send("a", "b", msg(i, 100)).await;
    }
    assert!(wait_until(2000, || world.relayed("b", "a").len() == 21).await);
    assert_eq!(world.events("b"), vec!["up:a"]);
    assert_eq!(via(&world, "b"), "r");
}

#[tokio::test]
async fn forged_opens_are_refused() {
    let mut specs = vec![("a", endpoint()), ("b", endpoint()), ("r", relay_cfg())];
    // An unregistered member: with `use` off it never answers adverts.
    let silent = PeerRelayConfig {
        enabled: false,
        ..PeerRelayConfig::default()
    };
    specs.push(("m", silent));
    let world = World::new(&specs, timings());
    for n in ["a", "b", "m"] {
        world.link(n, "r", ConnectionState::Connected);
    }
    world.link("m", "b", ConnectionState::Connected);
    world.wait_covered(&["r"]).await;

    // Unregistered source is refused by the relay.
    let open = Frame::Open {
        circuit: 77,
        peer: id("b"),
        nonce: [1; 32],
        tag: [2; 16],
    };
    world
        .net
        .send(&id("m"), &id("r"), wire::encode(&id("m"), &open))
        .await
        .unwrap();
    // A forged RelayedOpen claiming to come from `a` fails the tag check.
    let forged = Frame::RelayedOpen {
        circuit: 78,
        peer: id("a"),
        nonce: [3; 32],
        tag: [4; 16],
    };
    world
        .net
        .send(&id("m"), &id("b"), wire::encode(&id("m"), &forged))
        .await
        .unwrap();
    assert!(wait_until(1000, || world.closes("r", "m").contains(&77)).await);
    assert!(wait_until(1000, || world.closes("b", "m").contains(&78)).await);
    sleep_ms(100).await;
    assert!(world.relay("r").stats().rejected_opens >= 1);
    assert!(!world
        .frames("r", "b")
        .iter()
        .any(|(_, f)| matches!(f, Frame::RelayedOpen { circuit: 77, .. })));
    assert!(!world
        .frames("b", "m")
        .iter()
        .any(|(_, f)| matches!(f, Frame::Accept { .. })));
    assert!(world.events("b").is_empty());
}

#[tokio::test]
async fn forged_acks_do_not_complete_sends() {
    let world = ready(&["r"]).await;
    let circuit = world.data_circuit("a", "r");
    // Nothing reaches `b`, so no genuine ack can come back.
    *world.net.tamper.lock().unwrap() =
        Some(Box::new(|from: &NodeId, to: &NodeId, data: Bytes| {
            (from.0 != "r" || to.0 != "b").then_some(data)
        }));
    let relay = world.relay("a").clone();
    let send = tokio::spawn(async move {
        relay
            .send_wait(
                &id("b"),
                Bytes::from_static(b"x"),
                DeliveryMethod::ReliableOrdered,
            )
            .await
    });
    sleep_ms(20).await;
    for counter in 1000..1050u64 {
        let forged = Frame::Data {
            circuit,
            method: 0,
            counter,
            sealed: Bytes::from(vec![2u8; 29]),
        };
        world
            .net
            .send(&id("r"), &id("a"), wire::encode(&id("r"), &forged))
            .await
            .unwrap();
    }
    sleep_ms(300).await;
    assert!(
        !send.is_finished(),
        "a forged ack completed a reliable send"
    );
    send.abort();
}

#[tokio::test]
async fn failover_to_second_relay_keeps_burst_in_order() {
    let world = ready(&["r1", "r2"]).await;
    let first = via(&world, "a");
    let second = if first == "r1" { "r2" } else { "r1" };
    let mut seen = 0;
    let dying = first.clone();
    // The first relay stops delivering mid-burst, then disappears.
    *world.net.tamper.lock().unwrap() =
        Some(Box::new(move |from: &NodeId, to: &NodeId, data: Bytes| {
            if from.0 == dying
                && to.0 == "b"
                && matches!(wire::decode(&data), Some(Frame::Data { .. }))
            {
                seen += 1;
                if seen > 20 {
                    return None;
                }
            }
            Some(data)
        }));
    for i in 0..300 {
        world.send("a", "b", msg(i, 200)).await;
    }
    sleep_ms(20).await;
    world.link("a", &first, ConnectionState::Disconnected);
    world.link("b", &first, ConnectionState::Disconnected);
    assert!(wait_until(5000, || world.relayed("b", "a").len() >= 300).await);
    sleep_ms(100).await;
    assert_eq!(
        indices(&world.relayed("b", "a")),
        (0..300).collect::<Vec<_>>()
    );
    assert_eq!(via(&world, "a"), second);
    assert_eq!(world.events("a"), vec!["up:b"]);
    assert_eq!(world.events("b"), vec!["up:a"]);
}

#[tokio::test]
async fn direct_recovery_during_grace_replays_unacked_chunks_before_queued_data() {
    use crate::storage::cid::{compute_cid, MULTICODEC_RAW};
    use crate::storage::protocol::{
        build_have_chunk_message, parse_have_chunk_message, WantRegistry,
    };

    let world = ready(&["r"]).await;
    let block = b"abcdefghi";
    let cid = compute_cid(block, MULTICODEC_RAW);
    let registry = WantRegistry::new();
    let mut want = registry.register_attempt(&cid, id("a"));
    registry.track_path(want.id, "main");
    let chunk = |i: u16| {
        let start = i as usize * 3;
        Bytes::from(build_have_chunk_message(
            &cid,
            i,
            3,
            &block[start..start + 3],
        ))
    };
    // Lose the ACK of chunk zero. Chunk one never reaches the receiver.
    *world.net.tamper.lock().unwrap() = Some(Box::new(|from, to, data| {
        if from.0 == "b" && to.0 == "r" && matches!(wire::decode(&data), Some(Frame::Data { .. })) {
            return None;
        }
        Some(data)
    }));
    world.send("a", "b", chunk(0)).await;
    assert!(wait_until(2000, || world.relayed("b", "a") == [chunk(0)]).await);
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = dropped.clone();
    *world.net.tamper.lock().unwrap() = Some(Box::new(move |from, _, data| {
        if matches!(wire::decode(&data), Some(Frame::Data { .. })) {
            if from.0 == "a" {
                observed.store(true, Ordering::Relaxed);
            }
            return None;
        }
        Some(data)
    }));
    let receipt = world
        .relay("a")
        .try_reserve(&id("b"), chunk(1).len())
        .unwrap()
        .commit(chunk(1), DeliveryMethod::ReliableOrdered)
        .unwrap();
    assert!(wait_until(1000, || dropped.load(Ordering::Relaxed)).await);
    world.link("a", "r", ConnectionState::Disconnected);
    world.link("b", "r", ConnectionState::Disconnected);
    assert!(
        wait_until(1000, || world
            .relay("a")
            .routes()
            .iter()
            .any(|r| r.via.is_none()))
        .await
    );
    world.send("a", "b", chunk(2)).await;
    *world.net.tamper.lock().unwrap() = None;
    world.link("a", "b", ConnectionState::Connected);
    assert!(!world.relay("a").note_direct_connected(&id("b")));
    assert!(!world.relay("b").note_direct_connected(&id("a")));
    tokio::time::timeout(Duration::from_secs(1), receipt)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(wait_until(1000, || world.delivered("b", "a", Some(false)).len() >= 3).await);
    assert_eq!(
        world.delivered("b", "a", Some(false)),
        [chunk(0), chunk(1), chunk(2)]
    );
    for frame in world.delivered("b", "a", None) {
        let (key, index, total, data) = parse_have_chunk_message(&frame).unwrap();
        registry.fulfill_chunk_in("main", &key, &id("a"), index, total, data);
    }
    assert_eq!(want.progress.borrow().received, 4);
    assert_eq!(want.progress.borrow().accepted, 3);
    assert_eq!(want.data.try_recv().unwrap(), block);
    assert_eq!(world.events("a"), ["up:b"]);
}

#[tokio::test]
async fn peer_down_after_grace_without_another_relay() {
    let world = ready(&["r"]).await;
    let lost = Instant::now();
    world.link("a", "r", ConnectionState::Disconnected);
    world.link("b", "r", ConnectionState::Disconnected);
    // Grace keeps the logical link up for a while.
    sleep_ms(100).await;
    assert_eq!(
        world.relay("a").state(&id("b")),
        Some(ConnectionState::Connected)
    );
    let routes = world.relay("a").routes();
    assert_eq!((routes.len(), &routes[0].via), (1, &None));
    assert!(
        wait_until(3000, || world.has_event("a", "down:b")
            && world.has_event("b", "down:a"))
        .await
    );
    assert!(lost.elapsed() >= Duration::from_millis(400));
    assert_eq!(world.relay("a").state(&id("b")), None);
    assert!(world.relay("a").try_reserve(&id("b"), 10).is_err());
}

#[tokio::test]
async fn relay_enforces_circuit_limits() {
    let relay = PeerRelayConfig {
        serve: true,
        max_circuits: 1,
        ..PeerRelayConfig::default()
    };
    let specs: Vec<_> = ["a", "b", "c", "d"]
        .iter()
        .map(|n| (*n, endpoint()))
        .chain([("r", relay)])
        .collect();
    let world = World::new(&specs, timings());
    for n in ["a", "b", "c", "d"] {
        world.link(n, "r", ConnectionState::Connected);
    }
    world.wait_covered(&["r"]).await;
    world.establish("a", "b").await;
    world.want("c", "d");
    world.want("d", "c");
    sleep_ms(800).await;
    assert!(world.events("c").is_empty() && world.events("d").is_empty());
    assert_eq!(world.relay("r").stats().served_circuits, 1);
}

#[tokio::test]
async fn relay_enforces_per_peer_circuit_limit() {
    let relay = PeerRelayConfig {
        serve: true,
        max_circuits_per_peer: 1,
        ..PeerRelayConfig::default()
    };
    let specs = [
        ("a", endpoint()),
        ("b", endpoint()),
        ("c", endpoint()),
        ("r", relay),
    ];
    let world = World::new(&specs, timings());
    for n in ["a", "b", "c"] {
        world.link(n, "r", ConnectionState::Connected);
    }
    world.wait_covered(&["r"]).await;
    for (x, y) in [("a", "b"), ("b", "a"), ("a", "c"), ("c", "a")] {
        world.want(x, y);
    }
    assert!(wait_until(2000, || !world.events("a").is_empty()).await);
    sleep_ms(800).await;
    assert_eq!(world.events("a").len(), 1, "{:?}", world.events("a"));
    assert_eq!(world.relay("r").stats().served_circuits, 1);
    assert!(world.relay("r").stats().rejected_opens >= 1);
}

#[tokio::test]
async fn relay_rate_bounds_throughput() {
    let relay = PeerRelayConfig {
        serve: true,
        max_bytes_per_second_per_peer: 20_000,
        ..PeerRelayConfig::default()
    };
    let world = World::new(
        &[("a", endpoint()), ("b", endpoint()), ("r", relay)],
        timings(),
    );
    world.link("a", "r", ConnectionState::Connected);
    world.link("b", "r", ConnectionState::Connected);
    world.wait_covered(&["r"]).await;
    world.establish("a", "b").await;
    let start = Instant::now();
    for i in 0..40 {
        world.send("a", "b", msg(i, 1000)).await;
    }
    assert!(wait_until(10_000, || world.relayed("b", "a").len() == 40).await);
    // ~44 KB against a 10 KB burst allowance at 20 KB/s.
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(1200), "{elapsed:?}");
    assert_eq!(
        indices(&world.relayed("b", "a")),
        (0..40).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn window_violator_is_closed() {
    let mut t = timings();
    t.window_bytes = 64 * 1024;
    let world = World::triangle(&["r"], t);
    world.wait_covered(&["r"]).await;
    world.establish("a", "b").await;
    let circuit = world.data_circuit("a", "r");
    world.net.blocked.lock().unwrap().insert(id("b"));
    // Far beyond window + slack, ignoring acks.
    for counter in 1..=60u64 {
        let frame = Frame::Data {
            circuit,
            method: 0,
            counter: 10_000 + counter,
            sealed: Bytes::from(vec![0u8; 4000]),
        };
        world
            .net
            .send(&id("a"), &id("r"), wire::encode(&id("a"), &frame))
            .await
            .unwrap();
    }
    let violation = CloseReason::Violation as u8;
    let closed = wait_until(1000, || {
        world.frames("r", "a").iter().any(|(_, f)| {
            *f == Frame::Close {
                circuit,
                reason: violation,
            }
        })
    })
    .await;
    world.net.blocked.lock().unwrap().clear();
    assert!(closed);
    assert_eq!(world.relay("r").stats().served_circuits, 0);
}

#[tokio::test]
async fn non_serving_member_never_advertises_or_forwards() {
    let world = World::new(
        &[("a", endpoint()), ("b", endpoint()), ("r", endpoint())],
        timings(),
    );
    world.link("a", "r", ConnectionState::Connected);
    world.link("b", "r", ConnectionState::Connected);
    world.want("a", "b");
    world.want("b", "a");
    let open = Frame::Open {
        circuit: 9,
        peer: id("b"),
        nonce: [0; 32],
        tag: [0; 16],
    };
    world
        .net
        .send(&id("a"), &id("r"), wire::encode(&id("a"), &open))
        .await
        .unwrap();
    sleep_ms(500).await;
    for to in ["a", "b"] {
        assert!(!world
            .frames("r", to)
            .iter()
            .any(|(_, f)| matches!(f, Frame::Advert { .. })));
    }
    assert!(!world
        .frames("r", "b")
        .iter()
        .any(|(_, f)| matches!(f, Frame::RelayedOpen { .. })));
    assert!(world.closes("r", "a").contains(&9));
    assert!(world.events("a").is_empty() && world.events("b").is_empty());
    assert!(!world.relay("a").carries(&id("b")));
}

#[tokio::test]
async fn max_size_messages_fragment_within_the_link_limit() {
    let world = ready(&["r"]).await;
    let big: Vec<u8> = (0..MAX_MSG).map(|i| (i % 251) as u8).collect();
    let big = Bytes::from(big);
    world.send("a", "b", big.clone()).await;
    world
        .relay("a")
        .enqueue(&id("b"), big.clone(), DeliveryMethod::Unreliable)
        .await
        .unwrap();
    assert!(wait_until(2000, || world.relayed("b", "a").len() == 2).await);
    assert!(world.relayed("b", "a").iter().all(|m| *m == big));
    for (from, to) in [("a", "r"), ("r", "b")] {
        let data: Vec<_> = world
            .frames(from, to)
            .into_iter()
            .filter(|(_, f)| matches!(f, Frame::Data { .. }))
            .collect();
        assert!(data.len() >= 4);
        assert!(
            data.iter().all(|(b, _)| b.len() <= MAX_MSG),
            "{from}->{to} too big"
        );
    }
    let too_big = Bytes::from(vec![0; MAX_MSG + 1]);
    assert!(world
        .relay("a")
        .try_enqueue(&id("b"), too_big, DeliveryMethod::ReliableOrdered)
        .is_err());
}

#[tokio::test]
async fn glare_settles_on_one_circuit() {
    let mut t = timings();
    t.glare_wait = Duration::ZERO;
    let world = World::triangle(&["r"], t);
    world.wait_covered(&["r"]).await;
    world.establish("a", "b").await;
    sleep_ms(300).await;
    assert_eq!(world.events("a"), vec!["up:b"]);
    assert_eq!(world.events("b"), vec!["up:a"]);
    world.send("a", "b", Bytes::from_static(b"ab")).await;
    world.send("b", "a", Bytes::from_static(b"ba")).await;
    assert!(
        wait_until(2000, || world.relayed("b", "a").len() == 1
            && world.relayed("a", "b").len() == 1)
        .await
    );
}

#[tokio::test]
async fn mixed_sizes_stay_ordered_both_ways() {
    let world = ready(&["r"]).await;
    let sizes = [10, 3000, MAX_MSG, 1, 700];
    for i in 0..300u32 {
        let len = sizes[i as usize % sizes.len()];
        world.send("a", "b", msg(i, len)).await;
        world.send("b", "a", msg(i, len)).await;
    }
    assert!(
        wait_until(5000, || world.relayed("b", "a").len() == 300
            && world.relayed("a", "b").len() == 300)
        .await
    );
    let expected: Vec<u32> = (0..300).collect();
    assert_eq!(indices(&world.relayed("b", "a")), expected);
    assert_eq!(indices(&world.relayed("a", "b")), expected);
}

#[tokio::test]
async fn close_releases_all_tasks() {
    let world = ready(&["r"]).await;
    for i in 0..50 {
        world.send("a", "b", msg(i, 500)).await;
    }
    assert!(world.rt.live.load(Ordering::SeqCst) > 0);
    world.close_all();
    assert!(wait_until(2000, || world.rt.live.load(Ordering::SeqCst) == 0).await);
    assert!(world.relay("a").try_reserve(&id("b"), 1).is_err());
    assert!(world.relay("a").sealed_peers().read().unwrap().is_empty());
}

#[tokio::test]
async fn unordered_reliable_frames_survive_failover_and_keep_flowing() {
    let world = ready(&["r1", "r2"]).await;
    let methods = [
        DeliveryMethod::ReliableOrdered,
        DeliveryMethod::ReliableUnordered,
    ];
    for i in 0..400u32 {
        if i == 200 {
            let used = via(&world, "a");
            world.link("a", &used, ConnectionState::Disconnected);
            world.link("b", &used, ConnectionState::Disconnected);
        }
        world
            .relay("a")
            .enqueue(&id("b"), msg(i, 900), methods[i as usize % 2])
            .await
            .unwrap();
    }
    assert!(wait_until(5000, || world.relayed("b", "a").len() == 400).await);
    // Links keep no order between their channels, so one must carry the stream.
    for (_, frame) in world
        .frames("a", "r1")
        .into_iter()
        .chain(world.frames("a", "r2"))
    {
        if let Frame::Data { method, .. } = frame {
            assert_eq!(method, DeliveryMethod::ReliableOrdered as u32 as u8);
        }
    }
}

#[tokio::test]
async fn small_message_flood_is_not_a_window_violation() {
    let mut t = timings();
    t.window_bytes = 64 * 1024;
    let world = World::triangle(&["r"], t);
    world.wait_covered(&["r"]).await;
    world.establish("a", "b").await;
    world.net.blocked.lock().unwrap().insert(id("b"));
    for i in 0..2000 {
        world
            .relay("a")
            .try_enqueue(&id("b"), msg(i, 8), DeliveryMethod::ReliableOrdered)
            .unwrap();
    }
    sleep_ms(300).await;
    assert_eq!(world.relay("r").stats().served_circuits, 1);
    world.net.blocked.lock().unwrap().clear();
    assert!(wait_until(5000, || world.relayed("b", "a").len() == 2000).await);
}

#[tokio::test]
async fn disconnect_ends_the_peer_at_once_without_reopening() {
    let world = ready(&["r"]).await;
    let before = opens(&world, "a", "r") + opens(&world, "b", "r");
    let start = Instant::now();
    world.relay("a").disconnect(&id("b"));
    assert!(wait_until(1000, || world.has_event("b", "down:a")).await);
    assert!(start.elapsed() < timings().grace);
    assert!(world.has_event("a", "down:b"));
    sleep_ms(500).await;
    assert_eq!(opens(&world, "a", "r") + opens(&world, "b", "r"), before);
    assert_eq!(world.relay("r").stats().served_circuits, 0);
}

#[tokio::test]
async fn incoming_attempts_and_lost_links_are_relayed_without_connect_calls() {
    let world = World::triangle(&["r"], timings());
    world.wait_covered(&["r"]).await;
    world.link("a", "b", ConnectionState::Connecting);
    sleep_ms(50).await;
    world.link("a", "b", ConnectionState::Failed);
    assert!(
        wait_until(3000, || world.has_event("a", "up:b")
            && world.has_event("b", "up:a"))
        .await
    );
}

#[tokio::test]
async fn a_pair_lost_with_its_relay_returns_with_it_after_the_want_ttl() {
    let mut t = timings();
    t.want_ttl = Duration::from_millis(900);
    let world = World::triangle(&["r"], t);
    world.wait_covered(&["r"]).await;
    world.want("a", "b");
    let up = |n| move |events: Vec<String>| events.iter().filter(|e| *e == "up:b").count() == n;
    assert!(wait_until(3000, || up(1)(world.events("a"))).await);
    sleep_ms(1000).await;
    let relay_links = |state: ConnectionState| {
        world.link("a", "r", state);
        world.link("b", "r", state);
    };
    relay_links(ConnectionState::Disconnected);
    assert!(wait_until(3000, || world.has_event("a", "down:b")).await);
    sleep_ms(100).await;
    relay_links(ConnectionState::Connected);
    assert!(wait_until(3000, || up(2)(world.events("a"))).await);
}

#[tokio::test]
async fn covered_wants_stay_sealed_past_their_ttl() {
    let mut t = timings();
    t.want_ttl = Duration::from_millis(50);
    t.fallback_delay = Duration::from_secs(60);
    let world = World::triangle(&["r"], t);
    world.wait_covered(&["r"]).await;
    world.want("a", "b");
    let sealed = || {
        let peers = world.relay("a").sealed_peers();
        let peers = peers.read().unwrap();
        peers.contains(&id("b"))
    };
    sleep_ms(300).await;
    assert!(sealed());
    world.link("b", "r", ConnectionState::Disconnected);
    assert!(wait_until(2000, || !sealed()).await);
}

#[tokio::test]
async fn relayed_peers_keep_retrying_the_direct_link_quietly() {
    let world = ready(&["r"]).await;
    assert!(wait_until(2000, || world.node("a").retries.load(Ordering::SeqCst) >= 2).await);
    // A failed retry is not a disconnect while the circuit is up.
    assert!(!world.relay("a").note_direct_disconnected(&id("b")));
    world.link("a", "b", ConnectionState::Connected);
    sleep_ms(50).await;
    let before = world.node("a").retries.load(Ordering::SeqCst);
    sleep_ms(400).await;
    assert_eq!(world.node("a").retries.load(Ordering::SeqCst), before);
    assert_eq!(world.events("a"), vec!["up:b"]);
}

#[tokio::test]
async fn new_wants_replace_stale_unserved_ones_at_the_limit() {
    let world = World::triangle(&["r"], timings());
    world.wait_covered(&["r"]).await;
    // Twice the harness's connection limit of 8.
    for i in 0..16 {
        world.want("a", &format!("gone{i}"));
    }
    world.establish("a", "b").await;
}

#[tokio::test]
async fn missing_and_stale_keys_are_resolved_then_retried() {
    for (a, b) in [
        (Key::Missing, Key::Known),
        (Key::Known, Key::Missing),
        (Key::Stale, Key::Missing),
    ] {
        let world = World::triangle(&["r"], timings());
        world.wait_covered(&["r"]).await;
        *world.node("a").key.lock().unwrap() = a;
        *world.node("b").key.lock().unwrap() = b;
        world.establish("a", "b").await;
    }
}

/// `a`-`r1`-`r2`-`b`: each endpoint reaches only its own relay.
async fn chain(extra: &[(&str, &str)]) -> World {
    let specs = [
        ("a", endpoint()),
        ("b", endpoint()),
        ("r1", relay_cfg()),
        ("r2", relay_cfg()),
        ("r3", relay_cfg()),
    ];
    let world = World::new(&specs, timings());
    world.link("a", "b", ConnectionState::Failed);
    for (x, y) in [("a", "r1"), ("r1", "r2"), ("r2", "b")].iter().chain(extra) {
        world.link(x, y, ConnectionState::Connected);
    }
    world
}

#[tokio::test]
async fn circuit_crosses_two_relays_sealed_and_ordered() {
    let world = chain(&[]).await;
    world.establish("a", "b").await;
    assert_eq!(via(&world, "a"), "r1");
    assert_eq!(via(&world, "b"), "r2");
    let mut payload = MARKER.to_vec();
    payload.resize(3000, b'x');
    world.send("a", "b", Bytes::from(payload.clone())).await;
    for i in 0..200 {
        world.send("a", "b", msg(i, 900)).await;
        world.send("b", "a", msg(i, 900)).await;
    }
    assert!(
        wait_until(5000, || world.relayed("b", "a").len() == 201
            && world.relayed("a", "b").len() == 200)
        .await
    );
    assert_eq!(world.relayed("b", "a")[0], payload);
    let expected: Vec<u32> = (0..200).collect();
    assert_eq!(indices(&world.relayed("b", "a")[1..]), expected);
    assert_eq!(indices(&world.relayed("a", "b")), expected);
    for relay in ["r1", "r2"] {
        assert_eq!(world.relay(relay).stats().served_circuits, 1);
    }
    for (from, to) in [("a", "r1"), ("r1", "r2"), ("r2", "b")] {
        assert!(world
            .frames(from, to)
            .iter()
            .all(|(bytes, _)| !contains(bytes, MARKER)));
    }
    // An explicit disconnect crosses both relays and frees both.
    world.relay("a").disconnect(&id("b"));
    assert!(wait_until(1000, || world.has_event("b", "down:a")).await);
    assert!(
        wait_until(1000, || ["r1", "r2"].iter().all(|r| world
            .relay(r)
            .stats()
            .served_circuits
            == 0))
        .await
    );
}

#[tokio::test]
async fn circuits_never_cross_three_relays() {
    let world = World::new(
        &[
            ("a", endpoint()),
            ("b", endpoint()),
            ("r1", relay_cfg()),
            ("r2", relay_cfg()),
            ("r3", relay_cfg()),
        ],
        timings(),
    );
    for (x, y) in [("a", "r1"), ("r1", "r2"), ("r2", "r3"), ("r3", "b")] {
        world.link(x, y, ConnectionState::Connected);
    }
    world.want("a", "b");
    world.want("b", "a");
    // r2 reaches b through r3, but must not offer that to r1.
    assert!(wait_until(2000, || world.advertised("r2", "r1", "b")).await);
    sleep_ms(800).await;
    assert!(!world.advertised("r1", "a", "b"));
    let forced = Frame::TransitOpen {
        circuit: 77,
        initiator: id("a"),
        peer: id("b"),
        nonce: [0; 32],
        tag: [0; 16],
    };
    world
        .net
        .send(&id("r1"), &id("r2"), wire::encode(&id("r1"), &forced))
        .await
        .unwrap();
    assert!(wait_until(1000, || world.closes("r2", "r1").contains(&77)).await);
    assert!(world.events("a").is_empty() && world.events("b").is_empty());
}

#[tokio::test]
async fn transit_open_is_refused_from_a_member_that_is_not_a_relay() {
    let world = World::triangle(&["r"], timings());
    world.wait_covered(&["r"]).await;
    let forged = Frame::TransitOpen {
        circuit: 78,
        initiator: id("someone"),
        peer: id("b"),
        nonce: [0; 32],
        tag: [0; 16],
    };
    world
        .net
        .send(&id("a"), &id("r"), wire::encode(&id("a"), &forged))
        .await
        .unwrap();
    assert!(wait_until(1000, || world.closes("r", "a").contains(&78)).await);
    assert!(world
        .frames("r", "b")
        .iter()
        .all(|(_, f)| !matches!(f, Frame::RelayedOpen { circuit: 78, .. })));
}

#[tokio::test]
async fn losing_the_second_relay_moves_the_circuit_to_another() {
    let world = chain(&[("r1", "r3"), ("r3", "b")]).await;
    world.establish("a", "b").await;
    let used = via(&world, "b");
    for peer in ["r1", "b"] {
        world.link(peer, &used, ConnectionState::Disconnected);
    }
    for i in 0..100 {
        world.send("a", "b", msg(i, 500)).await;
    }
    assert!(wait_until(5000, || world.relayed("b", "a").len() == 100).await);
    assert_eq!(
        indices(&world.relayed("b", "a")),
        (0..100).collect::<Vec<_>>()
    );
    assert_ne!(via(&world, "b"), used);
    assert_eq!(world.events("a"), vec!["up:b"]);
}
