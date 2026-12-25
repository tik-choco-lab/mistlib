use super::{default_ice_servers, Config, IceServer, SpatialPartitionType, DEFAULT_STUN_URLS};

fn ice_server(urls: &[&str], username: Option<&str>, credential: Option<&str>) -> IceServer {
    IceServer {
        urls: urls.iter().map(|s| s.to_string()).collect(),
        username: username.map(String::from),
        credential: credential.map(String::from),
    }
}

#[test]
fn stun_server_without_credentials_is_usable() {
    assert!(ice_server(&["stun:stun.example.com:19302"], None, None).is_usable());
}

#[test]
fn turn_server_with_credentials_is_usable() {
    assert!(ice_server(&["turn:turn.example.com:3478"], Some("u"), Some("p")).is_usable());
}

#[test]
fn turn_server_without_credentials_is_not_usable() {
    // webrtc-rs and browsers both reject this at PeerConnection construction,
    // which would fail every connection attempt in the session.
    assert!(!ice_server(&["turn:turn.example.com:3478"], None, None).is_usable());
    assert!(!ice_server(&["turn:turn.example.com:3478"], Some("u"), None).is_usable());
    assert!(!ice_server(&["turn:turn.example.com:3478"], None, Some("p")).is_usable());
    assert!(!ice_server(&["turn:turn.example.com:3478"], Some(""), Some("")).is_usable());
}

#[test]
fn turns_scheme_is_detected_case_insensitively() {
    assert!(!ice_server(&["TURNS:turn.example.com:5349"], None, None).is_usable());
    assert!(ice_server(&["TURNS:turn.example.com:5349"], Some("u"), Some("p")).is_usable());
}

#[test]
fn mixed_stun_and_turn_urls_require_credentials() {
    // One credential-less turn URL poisons the whole entry (per-URL
    // validation in the PC constructor), even if a stun URL is also present.
    assert!(!ice_server(
        &["stun:stun.example.com:19302", "turn:turn.example.com:3478"],
        None,
        None
    )
    .is_usable());
}

#[test]
fn entry_without_urls_is_not_usable() {
    assert!(!ice_server(&[], None, None).is_usable());
}

#[test]
fn auto_direction_threshold_is_tighter_than_legacy_default_for_26_dirs() {
    let threshold = Config::effective_direction_threshold_for(26, 0.0);
    assert!(
        threshold > 0.7,
        "auto threshold should be tighter than 0.7, got {threshold}"
    );
    assert!(
        threshold < 1.0,
        "auto threshold must remain a valid cosine, got {threshold}"
    );
}

#[test]
fn explicit_direction_threshold_override_is_preserved() {
    let threshold = Config::effective_direction_threshold_for(26, 0.82);
    assert!((threshold - 0.82).abs() < f32::EPSILON);
}

#[test]
fn auto_direction_threshold_uses_partition_direction_count() {
    let mut config = Config::new_default();
    config.dnve.spatial_partition_type = SpatialPartitionType::Icosahedron;
    config.dnve.density_resolution = 6;

    assert_eq!(
        config.effective_direction_threshold(),
        Config::effective_direction_threshold_for(20, 0.0)
    );
}

/// `webrtc.ice_servers` used to be reachable only by supplying a *complete*
/// nested `Config` -- every section spelled out -- because `FlatConfig` had no
/// field for it and `deny_unknown_fields` rejected one. That left a host
/// application no practical way to point mistlib at its own TURN relay, which
/// is the only thing that gets a connection through symmetric NAT.
#[test]
fn flat_config_can_set_stun_and_turn_servers() {
    let mut config = Config::new_default();
    config
        .update_from_json(
            r#"{
                "aoiRange": 20.0,
                "iceServers": [
                    { "urls": ["stun:stun.example.com:3478"] },
                    {
                        "urls": ["turn:turn.example.com:3478"],
                        "username": "u",
                        "credential": "p"
                    }
                ]
            }"#,
        )
        .expect("flat config carrying iceServers must parse");

    assert_eq!(config.dnve.aoi_range, 20.0);
    assert_eq!(config.webrtc.ice_servers.len(), 2);
    let turn = &config.webrtc.ice_servers[1];
    assert_eq!(turn.urls, vec!["turn:turn.example.com:3478"]);
    assert_eq!(turn.username.as_deref(), Some("u"));
    assert!(turn.is_usable(), "TURN with credentials must be usable");
}

/// `get_config()` emits the flat form, so whatever it prints has to be valid
/// input to `set_config()` -- otherwise a read-modify-write round trip would
/// silently drop the host's TURN credentials.
#[test]
fn ice_servers_survive_a_flat_json_round_trip() {
    let mut config = Config::new_default();
    config
        .update_from_json(
            r#"{"iceServers":[{"urls":["turn:turn.example.com:3478"],"username":"u","credential":"p"}]}"#,
        )
        .unwrap();

    let dumped = config.to_json_string();
    let mut reloaded = Config::new_default();
    reloaded
        .update_from_json(&dumped)
        .expect("get_config() output must be accepted by set_config()");

    assert_eq!(reloaded.webrtc.ice_servers, config.webrtc.ice_servers);
}

#[test]
fn flat_config_can_select_browser_webrtc_ab_profile() {
    let mut config = Config::new_default();
    config
        .update_from_json(
            r#"{
                "webrtcConnectionTimeoutMs": 6000,
                "webrtcDeferConnectionWatchdogUntilNegotiated": false,
                "webrtcBufferEarlyIceCandidates": false
            }"#,
        )
        .unwrap();

    assert_eq!(config.webrtc.connection_timeout_ms, 6000);
    assert!(!config.webrtc.defer_connection_watchdog_until_negotiated);
    assert!(!config.webrtc.buffer_early_ice_candidates);
}

#[test]
fn ice_quic_is_on_by_default_in_flat_and_full_config() {
    let config = Config::new_default();
    assert!(config.webrtc.ice_quic);

    for (json, expected) in [
        (r#"{"webrtcIceQuic":false}"#, false),
        (r#"{"webrtcIceQuic":true}"#, true),
        (r#"{"maxConnectionCount":12}"#, true),
    ] {
        let mut config = Config::new_default();
        config.update_from_json(json).unwrap();
        assert_eq!(config.webrtc.ice_quic, expected, "{json}");
    }

    // Full Config JSON: `webrtc.iceQuic`, defaulting to true when absent
    // (configs written before the flag existed).
    let mut full: serde_json::Value = serde_json::to_value(Config::new_default()).unwrap();
    assert_eq!(full["webrtc"]["iceQuic"], serde_json::json!(true));
    full["webrtc"].as_object_mut().unwrap().remove("iceQuic");
    let mut config = Config::new_default();
    config.update_from_json(&full.to_string()).unwrap();
    assert!(config.webrtc.ice_quic);
    full["webrtc"]["iceQuic"] = serde_json::json!(false);
    config.update_from_json(&full.to_string()).unwrap();
    assert!(!config.webrtc.ice_quic);

    // The flat export round-trips an explicit opt-out.
    let mut reloaded = Config::new_default();
    reloaded.update_from_json(&config.to_json_string()).unwrap();
    assert!(!reloaded.webrtc.ice_quic);
}

#[test]
fn qmux_is_opt_in_and_absent_from_a_default_export() {
    let mut config = Config::new_default();
    assert!(!config.webrtc.qmux);
    assert!(!config.to_json_string().contains("Qmux"));

    config
        .update_from_json(
            r#"{"webrtcQmux":true,"webrtcQmuxPort":443,"webrtcQmuxAddresses":["192.0.2.1:443","[2001:db8::1]:443"]}"#,
        )
        .unwrap();
    let mut reloaded = Config::new_default();
    reloaded.update_from_json(&config.to_json_string()).unwrap();
    assert!(reloaded.webrtc.qmux);
    assert_eq!(reloaded.webrtc.qmux_port, 443);
    assert_eq!(reloaded.webrtc.qmux_addresses.len(), 2);

    // Full Config JSON written before QMux existed.
    let mut full: serde_json::Value = serde_json::to_value(Config::new_default()).unwrap();
    for key in ["qmux", "qmuxPort", "qmuxAddresses"] {
        assert!(full["webrtc"]
            .as_object_mut()
            .unwrap()
            .remove(key)
            .is_some());
    }
    let mut config = Config::new_default();
    config.update_from_json(&full.to_string()).unwrap();
    assert!(!config.webrtc.qmux);

    assert!(Config::new_default()
        .update_from_json(r#"{"webrtcQmuxAddresses":["not-an-address"]}"#)
        .is_err());
}

#[test]
fn webrtc_sctp_congestion_defaults_to_reno_and_parses_both_forms() {
    use super::SctpCongestion;
    let mut config = Config::new_default();
    assert_eq!(config.webrtc.sctp_congestion, SctpCongestion::Reno);
    config
        .update_from_json(r#"{"webrtcSctpCongestion":"bbr3"}"#)
        .unwrap();
    assert_eq!(config.webrtc.sctp_congestion, SctpCongestion::Bbr3);
    assert!(Config::new_default()
        .update_from_json(r#"{"webrtcSctpCongestion":"cubic"}"#)
        .is_err());

    // Full Config JSON: absent means Reno (configs written before the field).
    let mut full: serde_json::Value = serde_json::to_value(Config::new_default()).unwrap();
    assert_eq!(full["webrtc"]["sctpCongestion"], serde_json::json!("reno"));
    full["webrtc"]
        .as_object_mut()
        .unwrap()
        .remove("sctpCongestion");
    let mut config = Config::new_default();
    config.update_from_json(&full.to_string()).unwrap();
    assert_eq!(config.webrtc.sctp_congestion, SctpCongestion::Reno);
    full["webrtc"]["sctpCongestion"] = serde_json::json!("bbr3");
    config.update_from_json(&full.to_string()).unwrap();
    assert_eq!(config.webrtc.sctp_congestion, SctpCongestion::Bbr3);

    // The flat export round-trips it.
    let mut reloaded = Config::new_default();
    reloaded.update_from_json(&config.to_json_string()).unwrap();
    assert_eq!(reloaded.webrtc.sctp_congestion, SctpCongestion::Bbr3);
}

#[test]
fn browser_webrtc_connection_timeout_must_be_positive() {
    let mut config = Config::new_default();
    let err = config
        .update_from_json(r#"{"webrtcConnectionTimeoutMs":0}"#)
        .expect_err("zero timeout must be rejected");
    assert!(err.to_string().contains("greater than zero"));
}

/// Every default STUN entry must be a bare `stun:` URL: a `turn:` default would
/// need credentials, and `IceServer::is_usable` would drop the whole entry at
/// construction time, leaving peers with no reflexive candidate at all.
#[test]
fn default_ice_servers_are_usable_stun_only() {
    let servers = default_ice_servers();
    assert_eq!(servers.len(), 1);
    assert!(servers[0].is_usable());
    assert_eq!(servers[0].urls.len(), DEFAULT_STUN_URLS.len());
    for url in &servers[0].urls {
        assert!(
            url.starts_with("stun:"),
            "unexpected default ICE URL: {url}"
        );
    }
}

#[test]
fn storage_transfer_defaults_are_cp50_in_rust_flat_and_full_json() {
    let expected = super::StorageTransferConfig {
        unsequenced_bulk: true,
        control_priority: true,
        bulk_channel: true,
        bulk_target_delay_ms: 50,
        bulk_queue_bytes: 1024 * 1024,
        get_concurrency: 4,
        max_fetches_per_provider: 0,
        coalesce_fetches: false,
        native_sctp_receive_buffer_bytes: 0,
    };
    assert_eq!(super::StorageTransferConfig::default(), expected);
    assert_eq!(
        serde_json::from_str::<super::StorageTransferConfig>("{}").unwrap(),
        expected
    );
    for json in ["{}", r#"{"aoiRange":20}"#, r#"{"storageTransfer":{}}"#] {
        let mut config = Config::default();
        config.update_from_json(json).unwrap();
        assert_eq!(config.storage.transfer, expected);
    }
    let mut full = serde_json::to_value(Config::default()).unwrap();
    full["storage"].as_object_mut().unwrap().remove("transfer");
    let mut config = Config::default();
    config.update_from_json(&full.to_string()).unwrap();
    assert_eq!(config.storage.transfer, expected);
}

#[test]
fn storage_transfer_explicit_false_and_zero_override_cp50() {
    for key in [
        "unsequencedBulk",
        "controlPriority",
        "bulkChannel",
        "bulkTargetDelayMs",
    ] {
        let mut expected = serde_json::to_value(super::StorageTransferConfig::default()).unwrap();
        let disabled = if key == "bulkTargetDelayMs" {
            serde_json::json!(0)
        } else {
            serde_json::json!(false)
        };
        expected[key] = disabled.clone();
        let mut transfer = serde_json::json!({});
        transfer[key] = disabled;
        let flat = serde_json::json!({"storageTransfer": transfer});
        let mut full = serde_json::to_value(Config::default()).unwrap();
        full["storage"]["transfer"] = transfer;
        for json in [flat, full] {
            let mut config = Config::default();
            config.update_from_json(&json.to_string()).unwrap();
            assert_eq!(
                serde_json::to_value(&config.storage.transfer).unwrap(),
                expected
            );
        }
    }
}

#[test]
fn explicit_legacy_storage_transfer_disables_pipeline() {
    let transfer: super::StorageTransferConfig = serde_json::from_str(
        r#"{"unsequencedBulk":false,"controlPriority":false,"bulkChannel":false,"bulkTargetDelayMs":0}"#,
    ).unwrap();
    assert!(!crate::transport::send::pipeline_enabled(&transfer));
    assert!(crate::transport::send::pipeline_enabled(
        &super::StorageTransferConfig::default()
    ));
}

#[test]
fn peer_relay_defaults_in_rust_flat_and_full_json() {
    let expected = super::PeerRelayConfig {
        enabled: true,
        serve: false,
        fallback_delay_ms: 5000,
        max_circuits: 16,
        max_circuits_per_peer: 4,
        max_bytes_per_second: 2_000_000,
        max_bytes_per_second_per_peer: 1_000_000,
    };
    assert_eq!(super::PeerRelayConfig::default(), expected);
    assert_eq!(
        serde_json::from_str::<super::PeerRelayConfig>("{}").unwrap(),
        expected
    );
    let mut full = serde_json::to_value(Config::default()).unwrap();
    assert_eq!(full["peerRelay"]["use"], serde_json::json!(true));
    assert_eq!(
        full["peerRelay"]["fallbackDelayMs"],
        serde_json::json!(5000)
    );
    full.as_object_mut().unwrap().remove("peerRelay");
    let mut config = Config::default();
    config.update_from_json(&full.to_string()).unwrap();
    assert_eq!(config.peer_relay, expected);
    config.update_from_json(r#"{"aoiRange":20}"#).unwrap();
    assert_eq!(config.peer_relay, expected);
}

#[test]
fn peer_relay_flat_and_full_overrides_round_trip() {
    let mut config = Config::default();
    config
        .update_from_json(r#"{"peerRelay":{"use":false,"serve":true,"maxCircuits":3}}"#)
        .unwrap();
    assert!(!config.peer_relay.enabled);
    assert!(config.peer_relay.serve);
    assert_eq!(config.peer_relay.max_circuits, 3);
    assert_eq!(config.peer_relay.max_circuits_per_peer, 4);
    let mut reloaded = Config::default();
    reloaded.update_from_json(&config.to_json_string()).unwrap();
    assert_eq!(reloaded.peer_relay, config.peer_relay);

    let mut full = serde_json::to_value(Config::default()).unwrap();
    full["peerRelay"] = serde_json::json!({"serve": true, "maxBytesPerSecond": 5});
    let mut config = Config::default();
    config.update_from_json(&full.to_string()).unwrap();
    assert!(config.peer_relay.serve);
    assert_eq!(config.peer_relay.max_bytes_per_second, 5);
}

#[test]
fn peer_relay_zero_limits_are_rejected_only_when_serving() {
    for key in [
        "maxCircuits",
        "maxCircuitsPerPeer",
        "maxBytesPerSecond",
        "maxBytesPerSecondPerPeer",
    ] {
        let mut relay = serde_json::json!({"serve": true});
        relay[key] = serde_json::json!(0);
        let flat = serde_json::json!({ "peerRelay": relay.clone() });
        let mut full = serde_json::to_value(Config::default()).unwrap();
        full["peerRelay"] = relay.clone();
        for json in [flat, full] {
            let mut config = Config::default();
            let err = config
                .update_from_json(&json.to_string())
                .expect_err("zero limit must be rejected while serving");
            assert!(err.to_string().contains("greater than zero"), "{key}");
            assert_eq!(config.peer_relay, super::PeerRelayConfig::default());
        }
        relay["serve"] = serde_json::json!(false);
        let mut config = Config::default();
        config
            .update_from_json(&serde_json::json!({ "peerRelay": relay }).to_string())
            .unwrap();
    }
}
