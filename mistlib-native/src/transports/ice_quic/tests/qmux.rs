//! ICE+QUIC and QMux side by side in one attempt (SPEC-28).

use super::*;
use crate::transports::ice_quic::qmux::Endpoint;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn qmux_config() -> IceQuicConfig {
    IceQuicConfig {
        qmux: Some(Endpoint::loopback()),
        ..config()
    }
}

/// ICE connects, but no QUIC packet gets through.
fn quic_blocked() -> IceQuicConfig {
    IceQuicConfig {
        drop_outgoing_quic: true,
        ..qmux_config()
    }
}

/// Connects a pair after `edit` changed the signaled offer and answer.
async fn connect_edited(
    offerer: IceQuicConfig,
    answerer: IceQuicConfig,
    edit: impl Fn(&mut IceQuicParams),
) -> (
    Result<IceQuicLink, IceQuicError>,
    Result<IceQuicLink, IceQuicError>,
) {
    let offerer = IceQuicOfferer::gather(offerer).await.unwrap();
    let mut offer = signal(&offerer.offer());
    edit(&mut offer.0);
    let answerer = IceQuicAnswerer::gather(answerer, offer).await.unwrap();
    let mut answer = signal(&answerer.answer());
    edit(&mut answer.0);
    step("connect", async {
        tokio::join!(offerer.connect(answer), answerer.connect())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_is_kept_when_it_works() {
    let (a, b) = pair_with(qmux_config(), qmux_config()).await;
    assert!(!a.is_qmux() && !b.is_qmux());
    assert_exchange(&a, &b).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_quic_connects_over_qmux_and_closes_cleanly() {
    let (offer_side, answer_side) = (quic_blocked(), quic_blocked());
    let endpoints = [offer_side.qmux.clone(), answer_side.qmux.clone()];
    let (a, b) = pair_with(offer_side, answer_side).await;
    assert!(a.is_qmux() && b.is_qmux());
    assert_exchange(&a, &b).await;
    assert!(a.stats().bytes_sent > 0 && a.stats().bytes_received > 0);
    for endpoint in endpoints.into_iter().flatten() {
        assert_eq!(endpoint.open_attempts().await, 0);
    }

    let mut state = b.state();
    a.close().await;
    wait_state(&mut state, IceQuicState::Disconnected).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_udp_connects_over_qmux() {
    let start = std::time::Instant::now();
    let (a, b) = connect_edited(qmux_config(), qmux_config(), |params| {
        params.candidates = vec!["1 1 udp 2130706431 192.0.2.1 9 typ host".into()];
    })
    .await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a.is_qmux() && b.is_qmux());
    assert!(start.elapsed() >= Duration::from_secs(2), "QUIC goes first");
    assert_exchange(&a, &b).await;
}

/// Only one of the peers can accept connections, as behind a NAT.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_reachable_peer_is_enough() {
    let run = |hidden: usize| async move {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (a, b) = connect_edited(quic_blocked(), quic_blocked(), |params| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == hidden {
                params.qmux.as_mut().unwrap().addresses.clear();
            }
        })
        .await;
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.is_qmux() && b.is_qmux());
        assert_exchange(&a, &b).await;
    };
    tokio::join!(run(0), run(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_without_qmux_see_an_unchanged_payload() {
    let old = IceQuicConfig {
        drop_outgoing_quic: true,
        quic_silence_timeout: Duration::from_millis(200),
        ..config()
    };
    let offerer = IceQuicOfferer::gather(old.clone()).await.unwrap();
    let json = serde_json::to_value(offerer.offer()).unwrap();
    assert!(json.get("qmux").is_none());
    // The answer to such an offer does not mention QMux either.
    let answerer = IceQuicAnswerer::gather(qmux_config(), offerer.offer())
        .await
        .unwrap();
    assert_eq!(answerer.answer().0.qmux, None);

    // And a peer that ignores the offered field fails as before, at once.
    let (a, b) = connect_edited(
        IceQuicConfig {
            quic_silence_timeout: Duration::from_millis(200),
            ..quic_blocked()
        },
        old,
        |_| {},
    )
    .await;
    assert!(matches!(a, Err(IceQuicError::QuicSilent(_))));
    assert!(matches!(b, Err(IceQuicError::QuicSilent(_))));
}

#[test]
fn unknown_qmux_versions_are_ignored() {
    let payload = |qmux: serde_json::Value| {
        serde_json::from_value::<IceQuicParams>(serde_json::json!({
            "version": "iq1", "iceUfrag": "u", "icePwd": "p", "candidates": ["c"],
            "certSha256": "ab".repeat(32), "maxMessageBytes": 1, "qmux": qmux,
        }))
        .unwrap()
        .qmux
    };
    for unknown in [
        serde_json::json!({"version": "qm2", "addresses": ["192.0.2.1:1"]}),
        serde_json::json!({"version": "qm1", "addresses": ["host.example.invalid:1"]}),
        serde_json::json!("qm1"),
        serde_json::Value::Null,
    ] {
        assert_eq!(payload(unknown), None);
    }
    let known = serde_json::json!({"version": "qm1", "addresses": ["192.0.2.1:1"], "new": 1});
    assert_eq!(payload(known).unwrap().addresses.len(), 1);
}

/// A peer that does not hold the signaled certificate gets no link.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qmux_requires_the_signaled_certificate() {
    let (a, b) = connect_edited(quic_blocked(), quic_blocked(), |params| {
        params.cert_sha256.replace_range(40.., &"0".repeat(24));
    })
    .await;
    assert!(a.is_err() && b.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strangers_on_the_listener_are_dropped() {
    let answer_side = quic_blocked();
    let offerer = IceQuicOfferer::gather(quic_blocked()).await.unwrap();
    let addr = offerer.offer().0.qmux.unwrap().addresses[0];
    let answerer = IceQuicAnswerer::gather(answer_side, offerer.offer())
        .await
        .unwrap();
    let answer = answerer.answer();

    let mut stranger = tokio::net::TcpStream::connect(addr).await.unwrap();
    stranger.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    // It gets at most a TLS alert before the connection ends.
    let mut reply = Vec::new();
    let _ = step("drop stranger", stranger.read_to_end(&mut reply)).await;
    assert!(reply.len() < 16);

    let (a, b) = step("connect", async {
        tokio::join!(offerer.connect(answer), answerer.connect())
    })
    .await;
    assert!(a.unwrap().is_qmux() && b.unwrap().is_qmux());
}

/// Bulk data on independent streams must not hold back ordered messages or
/// break the order and completeness of either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn qmux_carries_bulk_and_ordered_messages_together() {
    const BULK: u32 = 400;
    const ORDERED: u32 = 500;
    let (a, b) = pair_with(quic_blocked(), quic_blocked()).await;
    let mut rx = b.take_receiver().unwrap();
    let bulk = async {
        for i in 0..BULK {
            let data = indexed(i, 60_000);
            a.send(DeliveryMethod::ReliableUnordered, data)
                .await
                .unwrap();
        }
    };
    let ordered = async {
        for i in 0..ORDERED {
            a.send(DeliveryMethod::ReliableOrdered, indexed(i, 64))
                .await
                .unwrap();
        }
    };
    let receive = async {
        let (mut bulk, mut next) = (BTreeSet::new(), 0);
        while bulk.len() < BULK as usize || next < ORDERED {
            let (method, data) = recv(&mut rx).await;
            if method == DeliveryMethod::ReliableOrdered {
                assert_eq!(index(&data), next);
                next += 1;
            } else {
                assert_eq!(data.len(), 60_000);
                assert!(bulk.insert(index(&data)), "delivered twice");
            }
        }
    };
    tokio::join!(bulk, ordered, receive);
}
