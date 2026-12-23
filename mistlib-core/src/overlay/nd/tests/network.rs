//! Round-based regression for the actual ND strategy, codec and AOI events.
//! Admission is pre-verified. Omitted updates model a saturated send queue,
//! not IP packet loss. Connections are symmetric and capacity-limited.
use super::*;
use rand::{rngs::StdRng, SeedableRng};
use std::collections::BTreeSet;

const ROUNDS: usize = 60;
const SEED: u64 = 20261218;

fn node(i: usize) -> NodeId {
    NodeId(format!("sim-{i:03}"))
}

fn index(id: &NodeId) -> usize {
    id.0.strip_prefix("sim-").unwrap().parse().unwrap()
}

#[derive(Default)]
struct Sample {
    expected: usize,
    seen: usize,
    matches: usize,
    isolated: usize,
    bytes: usize,
}

// The reference has all coordinates and knows nothing about the overlay.
fn reference(a: &[f32], b: &[f32]) -> f64 {
    let mut total = 0.0;
    for axis in 0..a.len() {
        total += (a[axis] as f64 - b[axis] as f64).powi(2);
    }
    total.sqrt()
}

/// Keep the same starting layout and motion for all network conditions.
fn run(seed: u64, count: usize, n: u32, split: bool, omit: bool, rejoin: bool) -> Sample {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut network = StdRng::seed_from_u64(seed + 1);
    let mut positions: Vec<Vec<f32>> = (0..count)
        .map(|i| {
            let mut x: Vec<_> = (0..n).map(|_| rng.gen_range(-0.5..0.5)).collect();
            if split && i % 2 == 1 {
                x[n as usize - 1] += 2. * (n as f32).sqrt();
            }
            x
        })
        .collect();
    let mut cfg = config(n);
    // Select a nonempty AOI of about eight other peers on average. An
    // unscaled radius would mostly measure empty sets in high dimensions.
    let mut distances = Vec::new();
    for (i, a) in positions.iter().enumerate() {
        for b in &positions[..i] {
            distances.push(reference(a, b));
        }
    }
    distances.sort_unstable_by(f64::total_cmp);
    let radius = distances[4 * count] as f32;
    cfg.nd_rooms.get_mut("test").unwrap().aoi_range = radius;
    let open = |i| router(&cfg, &node(i).0).nd().unwrap().clone();
    let mut peers: Vec<_> = (0..count).map(open).collect();
    let mut links = vec![BTreeSet::<usize>::new(); count];
    let max = cfg.limits.max_connection_count as usize;
    let mut windows: [Sample; 4] = Default::default();
    let start = Instant::now();
    for t in 0..ROUNDS {
        let sample = &mut windows[match t {
            0..10 => 0,
            10..30 => 1,
            30..40 => 2,
            _ => 3,
        }];
        let now = start + Duration::from_secs(t as u64);
        for p in &mut positions {
            for x in p {
                *x += rng.gen_range(-0.01..0.01);
            }
        }
        // Each newcomer has four discovery contacts. Leave tears down both
        // ends of its links before a new session with the same ID can join.
        if t == 0 || (rejoin && t == ROUNDS / 2) {
            let joining = if t == 0 { count } else { count / 5 };
            for i in 0..joining {
                if t > 0 {
                    peers[i] = open(i);
                    for j in std::mem::take(&mut links[i]) {
                        links[j].remove(&i);
                        peers[j].forget_peer(&node(i));
                    }
                }
            }
            for i in 0..joining {
                for delta in [1, 2, count - 1, count - 2] {
                    let j = (i + delta) % count;
                    if links[j].len() < max {
                        links[i].insert(j);
                        links[j].insert(i);
                    }
                }
            }
        }
        let mut frames = Vec::new();
        let mut connect = Vec::new();
        let mut disconnect = Vec::new();
        for (i, peer) in peers.iter().enumerate() {
            peer.update_position(&positions[i]).unwrap();
            let states: Vec<_> = links[i]
                .iter()
                .map(|&j| (node(j), ConnectionState::Connected))
                .collect();
            for action in peer.tick_at(&cfg, &states, now) {
                match action {
                    OverlayAction::SendMessage { to, data, .. } => {
                        let env: OverlayEnvelope = envelope_wire::deserialize(&data).unwrap();
                        let MessageContent::Overlay(m) = env.content else {
                            panic!()
                        };
                        if matches!(m.message_type, POSITION | LIST) {
                            assert_eq!(env.from, peer.id);
                            assert_eq!(env.to, to);
                            assert!(links[i].contains(&index(&to)));
                            if omit && network.gen_bool(0.1) {
                                continue;
                            }
                            sample.bytes += data.len();
                            frames.push((index(&to), env.from, m));
                        }
                    }
                    OverlayAction::Connect { to } => connect.push((i, index(&to))),
                    OverlayAction::Disconnect { to } => disconnect.push((i, index(&to))),
                    _ => {}
                }
            }
        }
        let after = now + Duration::from_millis(50);
        for (i, from, m) in frames {
            peers[i].receive(&from, m.message_type, &m.payload, after);
        }
        for (i, peer) in peers.iter().enumerate() {
            let found = Mutex::default();
            peer.aoi_at(&found, after);
            let found = found.into_inner().unwrap();
            sample.isolated += usize::from(links[i].is_empty());
            sample.seen += found.len();
            for (j, point) in positions.iter().enumerate() {
                if i != j && reference(&positions[i], point) <= f64::from(radius) {
                    sample.expected += 1;
                    sample.matches += usize::from(found.contains(&node(j)));
                }
            }
        }
        for (i, j) in disconnect {
            links[i].remove(&j);
            links[j].remove(&i);
            peers[i].forget_peer(&node(j));
            peers[j].forget_peer(&node(i));
        }
        for (i, j) in connect {
            assert_ne!(i, j);
            if links[i].len() < max && links[j].len() < max {
                links[i].insert(j);
                links[j].insert(i);
            }
        }
    }
    for (window, sample) in windows.iter().enumerate() {
        assert!(sample.expected > 0 && sample.matches > 0);
        if !omit {
            assert_eq!(
                sample.matches, sample.seen,
                "only direct, current positions"
            );
        }
        println!(
            "nd,{seed},{count},{n},{split},{omit},{rejoin},{window},{},{},{},{},{}",
            sample.expected, sample.seen, sample.matches, sample.isolated, sample.bytes
        );
    }
    windows.into_iter().last().unwrap()
}

#[test]
fn network_convergence() {
    let baseline = run(SEED, 50, 7, false, false, false);
    assert!(
        baseline.matches * 2 > baseline.expected,
        "must improve over a four-link ring"
    );
    run(SEED, 128, 64, true, true, true);
    // Extend the same mandatory regression with a release-mode evaluation.
    if std::env::var_os("MISTLIB_ND_SWEEP").is_some() {
        for count in [50, 128] {
            for n in [3, 4, 7, 32, 64, 97] {
                for split in [false, true] {
                    for omit in [false, true] {
                        for rejoin in [false, true] {
                            for seed in [SEED, 42, 2027] {
                                if seed == SEED
                                    && matches!(
                                        (count, n, split, omit, rejoin),
                                        (50, 7, false, false, false) | (128, 64, true, true, true)
                                    )
                                {
                                    continue;
                                }
                                run(seed, count, n, split, omit, rejoin);
                            }
                        }
                    }
                }
            }
        }
    }
}
