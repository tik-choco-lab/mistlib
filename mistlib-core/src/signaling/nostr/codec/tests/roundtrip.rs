use super::*;

#[test]
fn discovery_event_round_trips_without_node_id() {
    let (_raw, codec, crypto) = config();
    let identity = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );

    let event = build_discovery_event(&codec, &crypto, &identity, "secret-room").unwrap();
    let event_json = serde_json::to_string(&event).unwrap();
    assert!(!event_json.contains("alice"));
    assert!(!event_json.contains("secret-room"));
    assert!(!event_json.contains("webrtc"));
    assert!(!event_json.contains("mistlib"));
    assert!(!event_json.contains("room"));
    assert!(!event_json.contains("joined_at"));
    assert!(event.tag_value(TAG_NONCE).is_some());

    let second = build_discovery_event(&codec, &crypto, &identity, "secret-room").unwrap();
    assert_ne!(event.id, second.id);

    let decoded = decode_discovery_event(&codec, &crypto, &event, "secret-room").unwrap();
    assert_eq!(decoded.signaling_pubkey, identity.public_key);
    assert_eq!(
        decoded.topology_rank,
        codec.topology_rank("secret-room", &identity.public_key)
    );
    assert!(decoded.transports.is_empty());
}

#[test]
fn discovery_without_transports_keeps_the_legacy_tag_set() {
    let (_raw, codec, crypto) = config();
    let identity = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );
    let event =
        build_discovery_event_with_transports(&codec, &crypto, &identity, "room", Some(7), &[])
            .unwrap();
    let names: Vec<&str> = event.tags.iter().map(|tag| tag[0].as_str()).collect();
    assert_eq!(
        names,
        [
            TAG_INVITE_SCOPE,
            TAG_NONCE,
            TAG_EXPIRATION,
            TAG_DISCOVERY_PROOF,
            TAG_JOINED_AT
        ]
    );
    assert!(event.content.is_empty());
    let decoded = decode_discovery_event(&codec, &crypto, &event, "room").unwrap();
    assert!(decoded.transports.is_empty());
}

#[test]
fn discovery_transports_round_trip_and_old_readers_still_decode() {
    use crate::signaling::capabilities::{TRANSPORT_ICE_QUIC_V1, TRANSPORT_WEBRTC};
    let (_raw, codec, crypto) = config();
    let identity = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );
    let event = build_discovery_event_with_transports(
        &codec,
        &crypto,
        &identity,
        "room",
        Some(7),
        &[TRANSPORT_WEBRTC, TRANSPORT_ICE_QUIC_V1],
    )
    .unwrap();
    assert!(event.tags.contains(&vec![
        TAG_TRANSPORTS.to_string(),
        "webrtc".to_string(),
        "iq1".to_string()
    ]));

    let decoded = decode_discovery_event(&codec, &crypto, &event, "room").unwrap();
    assert_eq!(decoded.transports, ["webrtc", "iq1"]);

    // An old reader is this decoder without the transports lookup: shape,
    // signature, scope and proof checks only read the tags they know, so the
    // extra tag must leave every legacy field exactly as without it.
    let plain =
        build_discovery_event_with_joined_at(&codec, &crypto, &identity, "room", Some(7)).unwrap();
    let legacy = decode_discovery_event(&codec, &crypto, &plain, "room").unwrap();
    assert_eq!(decoded.signaling_pubkey, legacy.signaling_pubkey);
    assert_eq!(decoded.topology_rank, legacy.topology_rank);
    assert_eq!(decoded.joined_at, legacy.joined_at);
    assert_eq!(
        DecodedDiscovery {
            transports: Vec::new(),
            expires_at: legacy.expires_at,
            ..decoded
        },
        legacy
    );

    // The tag survives the relay frame JSON (the form an old relay or peer
    // parses) and is ignored by a reader that does not know it.
    let frame = event_frame_json(&event).unwrap();
    let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
    let wire_event: NostrEvent = serde_json::from_value(value[1].clone()).unwrap();
    assert!(decode_discovery_event(&codec, &crypto, &wire_event, "room").is_ok());
}

/// A far-future session epoch would keep the owner of a node id locked out.
#[test]
fn joined_at_beyond_the_clock_tolerance_is_rejected() {
    let (_raw, codec, crypto) = config();
    let key = |byte| {
        TemporarySignalingIdentity::from_secret_key(SignalingSecretKey::from_bytes_for_tests(
            [byte; 32],
        ))
    };
    let (alice, bob) = (key(1u8), key(2u8));
    let data = SignalingData {
        sender_id: NodeId("alice".to_string()),
        receiver_id: NodeId("bob".to_string()),
        room_id: "room".to_string(),
        data: String::new(),
        signaling_type: SignalingType::Offer,
    };
    let now = crate::signaling::nostr::util::now_unix_seconds();
    let tolerance = codec.max_clock_skew_seconds;
    for (joined_at, accepted) in [
        ((now + tolerance) * 1000, true),
        ((now + tolerance + 60) * 1000, false),
        (u64::MAX, false),
    ] {
        let discovery =
            build_discovery_event_with_joined_at(&codec, &crypto, &alice, "room", Some(joined_at))
                .unwrap();
        assert_eq!(
            decode_discovery_event(&codec, &crypto, &discovery, "room").is_ok(),
            accepted
        );
        let message = build_message_event_with_sequence_and_joined_at(
            &codec,
            &crypto,
            &alice,
            &bob.public_key,
            &data,
            1,
            Some(joined_at),
        )
        .unwrap();
        assert_eq!(
            decode_message_event(&codec, &crypto, &bob, &data.receiver_id, &message, "room")
                .is_ok(),
            accepted
        );
    }
}

#[test]
fn message_event_round_trips_and_hides_plaintext() {
    let (_raw, codec, crypto) = config();
    let alice = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );
    let bob = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([2u8; 32]),
    );
    let data = SignalingData {
        sender_id: NodeId("private:alice".to_string()),
        receiver_id: NodeId("private:bob".to_string()),
        room_id: "private:room".to_string(),
        data: "v=0\r\nsdp".to_string(),
        signaling_type: SignalingType::Offer,
    };

    let event = build_message_event(&codec, &crypto, &alice, &bob.public_key, &data).unwrap();
    let event_json = serde_json::to_string(&event).unwrap();
    assert!(!event.content.contains("v=0"));
    assert!(!event.content.contains(r#""mistpsk1""#));
    // Probe complete private values outside the ciphertext alphabet. Short
    // words such as "bob" can occur by chance in valid randomized ciphertext.
    assert!(!event_json.contains(&data.sender_id.0));
    assert!(!event_json.contains(&data.receiver_id.0));
    assert!(!event_json.contains(&data.room_id));
    assert!(event
        .content
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    assert!(!event_json.contains(r#""mistlib""#));
    assert!(!event_json.contains(r#""room""#));
    // Directed messages tag the real recipient pubkey (standard Nostr `p`
    // tag targeting) so the relay can filter without decrypting; this is an
    // intentional, documented metadata tradeoff for O(1) fan-out (see
    // the signaling design notes).
    assert_eq!(event.tag_value(TAG_P), Some(bob.public_key.as_str()));
    let decoded = decode_message_event(
        &codec,
        &crypto,
        &bob,
        &data.receiver_id,
        &event,
        &data.room_id,
    )
    .unwrap();
    assert_eq!(decoded.sender_pubkey, alice.public_key);
    assert_eq!(decoded.data, data);
    assert_eq!(decoded.sequence, Some(1));
    assert_eq!(decoded.message_id.as_deref().unwrap().len(), 32);
}

#[test]
fn message_event_sequence_round_trips() {
    let (_raw, codec, crypto) = config();
    let alice = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );
    let bob = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([2u8; 32]),
    );
    let data = SignalingData {
        sender_id: NodeId("alice".to_string()),
        receiver_id: NodeId("bob".to_string()),
        room_id: "secret-room".to_string(),
        data: "v=0\r\nsdp".to_string(),
        signaling_type: SignalingType::Offer,
    };

    let event =
        build_message_event_with_sequence(&codec, &crypto, &alice, &bob.public_key, &data, 7)
            .unwrap();
    let decoded = decode_message_event(
        &codec,
        &crypto,
        &bob,
        &NodeId("bob".to_string()),
        &event,
        "secret-room",
    )
    .unwrap();

    assert_eq!(decoded.sequence, Some(7));
    assert_eq!(decoded.message_id.as_deref().unwrap().len(), 32);
    assert_eq!(decoded.data, data);
}

#[test]
fn message_event_sender_joined_at_round_trips() {
    let (_raw, codec, crypto) = config();
    let alice = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );
    let bob = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([2u8; 32]),
    );
    let data = SignalingData {
        sender_id: NodeId("alice".to_string()),
        receiver_id: NodeId("bob".to_string()),
        room_id: "secret-room".to_string(),
        data: "v=0\r\nsdp".to_string(),
        signaling_type: SignalingType::Offer,
    };

    let event = build_message_event_with_sequence_and_joined_at(
        &codec,
        &crypto,
        &alice,
        &bob.public_key,
        &data,
        8,
        Some(1234),
    )
    .unwrap();
    let decoded = decode_message_event(
        &codec,
        &crypto,
        &bob,
        &NodeId("bob".to_string()),
        &event,
        "secret-room",
    )
    .unwrap();

    assert_eq!(decoded.sequence, Some(8));
    assert_eq!(decoded.sender_joined_at, Some(1234));
    assert_eq!(decoded.data, data);
}

#[test]
fn zero_message_sequence_is_rejected() {
    let (_raw, codec, crypto) = config();
    let alice = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([1u8; 32]),
    );
    let bob = TemporarySignalingIdentity::from_secret_key(
        SignalingSecretKey::from_bytes_for_tests([2u8; 32]),
    );
    let data = SignalingData {
        sender_id: NodeId("alice".to_string()),
        receiver_id: NodeId("bob".to_string()),
        room_id: "secret-room".to_string(),
        data: "v=0\r\nsdp".to_string(),
        signaling_type: SignalingType::Offer,
    };

    assert!(
        build_message_event_with_sequence(&codec, &crypto, &alice, &bob.public_key, &data, 0)
            .is_err()
    );
}

#[test]
fn protocol_discovery_uses_the_unmodified_legacy_reader() {
    use crate::protocol::Announcement;
    let (_, codec, crypto) = config();
    let identity = TemporarySignalingIdentity::generate();
    for transports in [&[][..], &["webrtc", "iq1"][..]] {
        let local = Announcement::local(transports);
        let event = build_discovery_event_with_protocol(
            &codec,
            &crypto,
            &identity,
            "room",
            Some(7),
            transports,
            Some(&local),
        )
        .unwrap();
        let frame = event_frame_json(&event).unwrap();
        let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
        let mut wire: NostrEvent = serde_json::from_value(value[1].clone()).unwrap();
        // The discovery decoder still knows only the pre-mistproto fields.
        let decoded = decode_discovery_event(&codec, &crypto, &wire, "room").unwrap();
        assert_eq!(decoded.signaling_pubkey, identity.public_key);
        assert_eq!(decoded.joined_at, Some(7));
        assert_eq!(decoded.transports, transports);
        assert_eq!(Announcement::from_tags(&wire.tags), Some(local));
        // Removing the announcement without re-signing must invalidate the event.
        wire.tags.pop();
        wire.refresh_id();
        assert!(decode_discovery_event(&codec, &crypto, &wire, "room").is_err());
    }
}

/// A key-bound node id is usable only with its key's statement for the sending
/// pubkey, whatever `joined_at` claims.
#[tokio::test]
async fn key_bound_senders_need_their_keys_proof() {
    use crate::node_identity::tests::test_identity;
    let (_raw, codec, crypto) = config();
    let identity = |seed| {
        TemporarySignalingIdentity::from_secret_key(SignalingSecretKey::from_bytes_for_tests(
            [seed; 32],
        ))
    };
    let (alice, mallory) = (test_identity(1), test_identity(2));
    let bob = identity(3);
    let decode = |sender: &TemporarySignalingIdentity| {
        let data = SignalingData {
            sender_id: alice.node_id(),
            receiver_id: NodeId("bob".into()),
            room_id: "room".into(),
            data: String::new(),
            signaling_type: SignalingType::Request,
        };
        let joined = Some(now_unix_seconds() * 1000);
        let event = build_message_event_with_sequence_and_joined_at(
            &codec,
            &crypto,
            sender,
            &bob.public_key,
            &data,
            1,
            joined,
        )
        .unwrap();
        decode_message_event(&codec, &crypto, &bob, &NodeId("bob".into()), &event, "room")
    };

    let genuine = identity(1).vouched_by(Some(&alice)).await.unwrap();
    assert_eq!(decode(&genuine).unwrap().data.sender_id, alice.node_id());
    // The same node after a restart, with a new signaling key.
    let restarted = identity(4).vouched_by(Some(&alice)).await.unwrap();
    assert!(decode(&restarted).is_ok());

    let unvouched = identity(5);
    assert!(decode(&unvouched).is_err());
    let own_key = identity(5).vouched_by(Some(&mallory)).await.unwrap();
    assert!(decode(&own_key).is_err());
    // Alice's statement is about her signaling key, not the one that copied it.
    let copied = identity(5).with_node_proof_for_tests(genuine.node_proof().cloned());
    assert!(decode(&copied).is_err());
}
