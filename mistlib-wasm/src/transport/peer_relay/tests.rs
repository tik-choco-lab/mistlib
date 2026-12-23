use super::*;
use crate::signaling::WasmNostrSignaler;
use mistlib_core::action::OverlayAction;
use mistlib_core::config::{ConnectionMode, NdRoomConfig};
use mistlib_core::overlay::dnve3::{DNVE3ConnectionBalancer, Vector3};
use mistlib_core::overlay::{wire, NodeStore, OverlayEnvelope, OverlayRouter};
use mistlib_core::signaling::MessageContent;
use std::sync::Mutex;
use wasm_bindgen_test::wasm_bindgen_test;

fn id(name: &str) -> NodeId {
    NodeId(name.into())
}

fn transports(cfg: &Config) -> (Arc<WasmWebRtcTransport>, Arc<RelayedTransport>) {
    let signaler = Arc::new(WasmNostrSignaler::new(id("local"), Default::default()));
    let direct = Arc::new(WasmWebRtcTransport::new(signaler.clone(), id("local")));
    use ConnectionState::*;
    direct.connection_states.write().unwrap().extend([
        (id("seed"), Connected),
        (id("a"), Connecting),
        (id("b"), Connecting),
        (id("c"), Connecting),
        (id("retry"), Reconnecting),
        (id("failed"), Failed),
        (id("gone"), Disconnected),
    ]);
    let relay = Arc::new(RelayedTransport::new(
        direct.clone(),
        signaler,
        cfg,
        id("local"),
        "room".into(),
    ));
    (direct, relay)
}

#[wasm_bindgen_test]
fn active_circuits_override_direct_retries_without_double_counting() {
    let (_, relay) = transports(&Config::default());
    use ConnectionState::*;
    let states = relay.active_states_with_relays(vec![
        (id("retry"), Connected),
        (id("a"), Connected),
        (id("circuit"), Connected),
    ]);
    assert_eq!(states.len(), 6);
    let states: HashMap<_, _> = states.into_iter().collect();
    assert_eq!(states.len(), 6);
    for name in ["seed", "a", "retry", "circuit"] {
        assert_eq!(states[&id(name)], Connected);
    }
    assert_eq!(states[&id("b")], Connecting);
}

#[wasm_bindgen_test]
fn dnve3_skips_pending_attempts_without_promoting_them_to_neighbors() {
    let mut cfg = Config::default();
    cfg.dnve.connection_mode = ConnectionMode::NodeListProximity;
    let (direct, relay) = transports(&cfg);
    let networks: [Arc<dyn Transport>; 2] = [direct, relay];
    for network in networks {
        let states = network.get_active_connection_states();
        assert_eq!(states.len(), 5);
        assert!(states.contains(&(id("retry"), ConnectionState::Reconnecting)));
        assert_eq!(network.get_connected_nodes(), [id("seed")]);
        let peers = ["a", "b", "c", "d"].map(|name| (id(name), Vector3::new(1., 0., 0.)));
        let actions = DNVE3ConnectionBalancer::new(&cfg).select_connections(
            &cfg,
            Vector3::new(0., 0., 0.),
            &peers,
            &states,
            &id("local"),
        );
        assert!(matches!(actions.as_slice(), [OverlayAction::Connect { to }] if *to == id("d")));
    }
}

fn deliver(actions: &[OverlayAction], target: &str, router: &OverlayRouter) {
    for action in actions {
        let OverlayAction::SendMessage { to, data, .. } = action else {
            continue;
        };
        if *to == id(target) {
            let env: OverlayEnvelope = wire::deserialize(data).unwrap();
            if let MessageContent::Overlay(msg) = env.content {
                if msg.is_nd_control() {
                    router.handle_overlay_message(env.from, msg.message_type, &msg.payload);
                }
            }
        }
    }
}

#[wasm_bindgen_test]
fn nd_uses_the_next_candidate_while_the_first_three_are_connecting() {
    let mut cfg = Config::default();
    cfg.limits.max_connection_count = 8;
    cfg.limits.reserved_connection_count = 0;
    cfg.nd_rooms.insert(
        "room".into(),
        NdRoomConfig {
            dimensions: 4,
            aoi_range: 20.,
            unit: "m".into(),
        },
    );
    let router = |name: &str| {
        OverlayRouter::for_room(
            &cfg,
            Arc::new(Mutex::new(NodeStore::new())),
            id(name),
            "room",
        )
        .unwrap()
    };
    let connected = |name: &str| (id(name), ConnectionState::Connected);
    // Have one neighbor introduce four candidates using the actual ND list codec.
    let seed = router("seed");
    let names = ["local", "a", "b", "c", "d"];
    let links = names.map(connected);
    seed.tick(&cfg, &links);
    for (index, name) in names.into_iter().enumerate() {
        let source = router(name);
        source
            .nd()
            .unwrap()
            .update_position(&[index as f32; 4])
            .unwrap();
        deliver(&source.tick(&cfg, &[connected("seed")]), "seed", &seed);
    }
    seed.nd().unwrap().update_position(&[5.; 4]).unwrap();
    let introductions = seed.tick(&cfg, &links);
    let (direct, relay) = transports(&cfg);
    let networks: [Arc<dyn Transport>; 2] = [direct, relay];
    for network in networks {
        let local = router("local");
        let states = network.get_active_connection_states();
        local.tick(&cfg, &states);
        deliver(&introductions, "local", &local);
        local.nd().unwrap().update_position(&[0.; 4]).unwrap();
        let targets: Vec<_> = local
            .tick(&cfg, &states)
            .into_iter()
            .filter_map(|action| match action {
                OverlayAction::Connect { to } => Some(to),
                _ => None,
            })
            .collect();
        assert_eq!(targets, [id("d")]);
    }
}
