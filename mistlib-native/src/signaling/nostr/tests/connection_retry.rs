use super::{config, extract_sub_id, NostrSignaler, FIRST_CLOSED_RETRY_DEADLINE};
use crate::signaling::nostr::connection::{
    RELAY_CONNECT_ATTEMPT_TIMEOUT, RELAY_CONNECT_MAX_ATTEMPTS,
};
use futures_util::{SinkExt, StreamExt};
use mistlib_core::signaling::Signaler;
use mistlib_core::types::NodeId;
use std::collections::HashMap;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{timeout, timeout_at, Duration, Instant};
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn rejecting_relay(
    reason: &'static str,
    copies: usize,
) -> (String, mpsc::Receiver<String>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel(128);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message {
                if text.starts_with("[\"REQ\"") {
                    let id = extract_sub_id(&text);
                    if tx.send(id.clone()).await.is_err() {
                        break;
                    }
                    let closed = serde_json::json!(["CLOSED", id, reason]).to_string();
                    for _ in 0..copies {
                        if ws.send(Message::Text(closed.clone().into())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });
    (url, rx, server)
}

async fn connect_room(url: String, periodic: bool) -> NostrSignaler {
    let mut cfg = config();
    cfg.relays = vec![url];
    let signaler = NostrSignaler::new(NodeId("retry-test".into()), cfg);
    signaler.set_room_id("retry-room").await.unwrap();
    if !periodic {
        signaler.cancel_room_resubscribe();
    }
    signaler.connect(mpsc::channel(8).0).await.unwrap();
    signaler
}

async fn collect_requests(rx: &mut mpsc::Receiver<String>, duration: Duration) -> Vec<String> {
    let deadline = Instant::now() + duration;
    let mut requests = Vec::new();
    while let Ok(Some(id)) = timeout_at(deadline, rx.recv()).await {
        requests.push(id);
        assert!(requests.len() < 128, "CLOSED amplified REQ traffic");
    }
    requests
}

#[tokio::test]
async fn repeated_rate_limited_closed_is_bounded_and_coalesced_per_subscription() {
    let (url, mut requests, server) = rejecting_relay("rate-limited: slow down", 16).await;
    let signaler = connect_room(url, false).await;
    let frames = collect_requests(&mut requests, Duration::from_secs(3)).await;
    signaler.close().await.unwrap();
    server.abort();

    let mut counts = HashMap::new();
    for id in frames {
        *counts.entry(id).or_insert(0) += 1;
    }
    assert_eq!(counts.len(), 2);
    // Initial two REQs, then at most two retries each (>=0.8s, >=1.6s).
    // Duplicate CLOSED frames must neither reserve more work nor burn budget.
    assert!(counts.values().all(|count| (2..=3).contains(count)));
}

#[tokio::test]
async fn auth_required_closed_does_not_retry() {
    let (url, mut requests, server) = rejecting_relay("auth-required: login", 16).await;
    let signaler = connect_room(url, false).await;
    let frames = collect_requests(&mut requests, Duration::from_millis(1500)).await;
    signaler.close().await.unwrap();
    server.abort();
    assert_eq!(frames.len(), 2);
    assert_ne!(frames[0], frames[1]);
}

#[tokio::test]
async fn permanent_closed_does_not_amplify_periodic_resubscribe() {
    let (url, mut requests, server) = rejecting_relay("auth-required: login", 16).await;
    let signaler = connect_room(url, true).await;
    let frames = collect_requests(&mut requests, Duration::from_millis(1550)).await;
    signaler.close().await.unwrap();
    server.abort();
    // Test builds refresh both filters every 300ms. CLOSED adds no traffic.
    assert!((10..=12).contains(&frames.len()), "{} REQs", frames.len());
}

#[tokio::test]
async fn eose_and_event_reset_closed_retry_backoff() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", listener.local_addr().unwrap())];
    let signaler = NostrSignaler::new(NodeId("accepted-test".into()), cfg);
    signaler.set_room_id("retry-room").await.unwrap();
    signaler.cancel_room_resubscribe();
    let event = mistlib_core::signaling::nostr::build_discovery_event(
        &signaler.codec_config,
        &signaler.crypto,
        &signaler.identity,
        "retry-room",
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let discovery = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert_ne!(extract_sub_id(&discovery), extract_sub_id(&message));
        let id = extract_sub_id(&message);
        let accepted = [
            None,
            Some(serde_json::json!(["EOSE", id])),
            Some(serde_json::json!(["EVENT", id, event])),
        ];
        for acceptance in accepted {
            if let Some(acceptance) = acceptance {
                ws.send(Message::Text(acceptance.to_string().into()))
                    .await
                    .unwrap();
            }
            let closed = serde_json::json!(["CLOSED", id, "rate-limited: slow down"]);
            ws.send(Message::Text(closed.to_string().into()))
                .await
                .unwrap();
            let started = Instant::now();
            timeout(FIRST_CLOSED_RETRY_DEADLINE, async {
                loop {
                    if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                        if text.starts_with("[\"REQ\"") {
                            assert_eq!(extract_sub_id(&text), id);
                            return;
                        }
                    }
                }
            })
            .await
            .expect("accepted subscription should restart at the 1s backoff");
            assert!(started.elapsed() >= Duration::from_millis(800));
            assert!(started.elapsed() <= FIRST_CLOSED_RETRY_DEADLINE);
        }
    });
    signaler.connect(mpsc::channel(8).0).await.unwrap();
    let result = timeout(Duration::from_secs(5), server).await;
    signaler.close().await.unwrap();
    result.unwrap().unwrap();
}

#[tokio::test]
async fn immediate_relay_disconnects_keep_growing_reconnect_backoff() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            tx.send(Instant::now()).await.unwrap();
            ws.close(None).await.unwrap();
        }
    });
    let mut cfg = config();
    cfg.relays = vec![url];
    let signaler = NostrSignaler::new(NodeId("disconnect-test".into()), cfg);
    signaler.connect(mpsc::channel(8).0).await.unwrap();
    let attempts = timeout(Duration::from_secs(6), async {
        let mut attempts = Vec::new();
        for _ in 0..4 {
            attempts.push(rx.recv().await.unwrap());
        }
        attempts
    })
    .await;
    signaler.close().await.unwrap();
    server.abort();
    let attempts = attempts.expect("relay should reconnect three times");
    let delays: Vec<_> = attempts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    for (delay, minimum_ms) in delays.iter().zip([400, 800, 1600]) {
        assert!(*delay >= Duration::from_millis(minimum_ms), "{delays:?}");
    }
    assert!(delays.windows(2).all(|pair| pair[1] > pair[0]));
}

#[tokio::test]
async fn hung_handshake_times_out_while_other_relay_connects_in_parallel() {
    let hung = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let healthy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    // Put the stalled relay first to catch sequential connection attempts.
    cfg.relays = vec![
        format!("ws://{}", hung.local_addr().unwrap()),
        format!("ws://{}", healthy.local_addr().unwrap()),
    ];
    let (healthy_tx, healthy_rx) = tokio::sync::oneshot::channel();
    let hung_server = tokio::spawn(async move {
        let (_stream, _) = hung.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let healthy_server = tokio::spawn(async move {
        let (stream, _) = healthy.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        healthy_tx.send(()).unwrap();
        while ws.next().await.is_some() {}
    });
    let signaler =
        NostrSignaler::new(NodeId("parallel-test".into()), cfg).with_local_relay_preference(true);
    let connecting_signaler = signaler.clone();
    let started = Instant::now();
    let connecting =
        tokio::spawn(async move { connecting_signaler.connect(mpsc::channel(8).0).await });
    timeout(Duration::from_secs(1), healthy_rx)
        .await
        .expect("healthy relay must connect before the hung relay times out")
        .unwrap();
    // A retry of the hung relay could not finish before roughly two attempt
    // timeouts (3.5s + backoff + 3.5s), so this slack still catches one while
    // tolerating scheduling delays on a loaded test run.
    let slack = Duration::from_secs(2);
    let result = timeout(RELAY_CONNECT_ATTEMPT_TIMEOUT + slack, connecting).await;
    signaler.close().await.unwrap();
    hung_server.abort();
    healthy_server.abort();
    result
        .expect("connect must have a deadline")
        .unwrap()
        .unwrap();
    // join_all waits for the in-flight attempt of every relay, but the hung
    // relay is not retried once the healthy one has opened.
    let elapsed = started.elapsed();
    assert!(elapsed >= RELAY_CONNECT_ATTEMPT_TIMEOUT);
    assert!(elapsed < RELAY_CONNECT_ATTEMPT_TIMEOUT + slack);
}

#[tokio::test]
async fn close_cancels_initial_hung_handshake() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", listener.local_addr().unwrap())];
    let signaler =
        NostrSignaler::new(NodeId("cancel-test".into()), cfg).with_local_relay_preference(true);
    let connecting_signaler = signaler.clone();
    let connecting =
        tokio::spawn(async move { connecting_signaler.connect(mpsc::channel(8).0).await });
    let (_stream, _) = listener.accept().await.unwrap();
    signaler.close().await.unwrap();
    // Without cancellation the hung handshake would only end at the 3.5s
    // attempt timeout, so 1.5s still proves close() interrupted it.
    assert!(timeout(Duration::from_millis(1500), connecting)
        .await
        .expect("cancel should interrupt the handshake")
        .unwrap()
        .is_err());
    assert!(signaler.senders.lock().await.is_empty());
}

#[tokio::test]
async fn initial_handshake_failure_does_not_start_supervisor() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", listener.local_addr().unwrap())];
    let (tx, mut rx) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
            tx.send(()).await.unwrap();
        }
    });
    let signaler = NostrSignaler::new(NodeId("initial-failure-test".into()), cfg);
    assert!(signaler.connect(mpsc::channel(8).0).await.is_err());
    // A connection dropped before the upgrade is transient: the bounded
    // initial schedule uses every attempt, then nothing reconnects.
    for _ in 0..RELAY_CONNECT_MAX_ATTEMPTS {
        rx.recv().await.unwrap();
    }
    assert!(timeout(Duration::from_millis(1300), rx.recv())
        .await
        .is_err());
    signaler.close().await.unwrap();
    server.abort();
}

/// Background joins repeat on their own backoff, so one round must not spend
/// the initial burst on a relay that is down.
#[tokio::test]
async fn connect_once_tries_each_relay_once() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", listener.local_addr().unwrap())];
    let (tx, mut rx) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
            tx.send(()).await.unwrap();
        }
    });
    let signaler = NostrSignaler::new(NodeId("connect-once-test".into()), cfg);
    assert!(signaler.connect_once(mpsc::channel(8).0).await.is_err());
    rx.recv().await.unwrap();
    assert!(timeout(Duration::from_millis(1300), rx.recv())
        .await
        .is_err());
    signaler.close().await.unwrap();
    server.abort();
}

/// The measured failure: TCP connects but the WebSocket upgrade never
/// completes on the first connection. A fresh connection must rescue the join.
#[tokio::test]
async fn stalled_upgrade_is_retried_on_a_fresh_connection() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", listener.local_addr().unwrap())];
    let (accepted_tx, mut accepted_rx) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        let (stalled, stalled_peer) = listener.accept().await.unwrap();
        accepted_tx.send(stalled_peer).await.unwrap();
        let (stream, peer) = listener.accept().await.unwrap();
        accepted_tx.send(peer).await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while ws.next().await.is_some() {}
        drop(stalled);
    });
    let signaler = NostrSignaler::new(NodeId("stalled-upgrade".into()), cfg);
    let started = Instant::now();
    timeout(
        RELAY_CONNECT_ATTEMPT_TIMEOUT + Duration::from_secs(2),
        signaler.connect(mpsc::channel(8).0),
    )
    .await
    .expect("the retry must finish within one attempt timeout plus backoff")
    .expect("join must succeed via the retry");
    assert!(started.elapsed() >= RELAY_CONNECT_ATTEMPT_TIMEOUT);
    let first = accepted_rx.recv().await.unwrap();
    let second = accepted_rx.recv().await.unwrap();
    assert_ne!(first, second, "fresh TCP connection per attempt");
    assert_eq!(signaler.senders.lock().await.len(), 1);
    signaler.close().await.unwrap();
    server.abort();
}

/// An HTTP response refusing the upgrade is permanent and not retried.
#[tokio::test]
async fn refused_http_upgrade_is_not_retried() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", listener.local_addr().unwrap())];
    let (accepted_tx, mut accepted_rx) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            accepted_tx.send(()).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                if stream.read_exact(&mut byte).await.is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let response = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
            let _ = stream.write_all(response).await;
        }
    });
    let signaler = NostrSignaler::new(NodeId("upgrade-refused".into()), cfg);
    let started = Instant::now();
    let err = signaler.connect(mpsc::channel(8).0).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("failed to connect to any relay"), "{msg}");
    assert!(started.elapsed() < Duration::from_secs(1));
    accepted_rx.recv().await.unwrap();
    assert!(timeout(Duration::from_millis(800), accepted_rx.recv())
        .await
        .is_err());
    signaler.close().await.unwrap();
    server.abort();
}

/// A refused TCP connection is retried, but the attempt cap keeps a dead relay
/// from looping until the budget runs out.
#[tokio::test]
async fn refused_connection_retries_are_bounded() {
    let refused = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", refused.local_addr().unwrap())];
    drop(refused);
    let signaler = NostrSignaler::new(NodeId("refused-bounded".into()), cfg);
    let started = Instant::now();
    assert!(signaler.connect(mpsc::channel(8).0).await.is_err());
    // Three retry delays: 250 + 500 + 1000ms, each ±20%.
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(1400), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2800), "{elapsed:?}");
    signaler.close().await.unwrap();
}

#[tokio::test]
async fn close_cancels_writer_blocked_on_send() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ws = accept_async(stream).await.unwrap();
        std::future::pending::<()>().await;
    });
    let signaler = connect_room(url, false).await;
    let tx = signaler.senders.lock().await[0].clone();
    // A non-reading relay cannot drain this frame into the TCP send buffer.
    tx.send("x".repeat(16 * 1024 * 1024)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    signaler.close().await.unwrap();
    // The relay never reads, so an uncancelled writer would block forever.
    timeout(Duration::from_secs(2), tx.closed())
        .await
        .expect("cancel must drop the writer and its receiver during send");
    server.abort();
}

#[tokio::test]
async fn healthy_local_skips_remote_and_relay_list() {
    let local = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let list = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![
        format!(" ws://{} ", local.local_addr().unwrap()),
        "ws://unreachable.example.invalid:7777".into(),
    ];
    cfg.relay_list_url = Some(format!("http://{}/relays.json", list.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let (stream, _) = local.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while ws.next().await.is_some() {}
    });
    let signaler =
        NostrSignaler::new(NodeId("prefer-local".into()), cfg).with_local_relay_preference(true);
    timeout(Duration::from_secs(3), signaler.connect(mpsc::channel(8).0))
        .await
        .expect("remote relay and list must not delay a healthy local relay")
        .unwrap();
    assert!(timeout(Duration::from_millis(200), list.accept())
        .await
        .is_err());
    signaler.close().await.unwrap();
    server.abort();
}

async fn relay_list_fallback_test(with_refused_local: bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let fallback = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let list = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let refused = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let refused_url = format!("ws://{}", refused.local_addr().unwrap());
    drop(refused);
    let fallback_url = format!("ws://{}", fallback.local_addr().unwrap());
    let mut cfg = config();
    cfg.relays = if with_refused_local {
        vec![refused_url.clone()]
    } else {
        vec![]
    };
    cfg.relay_list_url = Some(format!("http://{}/relays.json", list.local_addr().unwrap()));
    let list_server = tokio::spawn(async move {
        let (mut stream, _) = list.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        let body = serde_json::json!([refused_url, fallback_url]).to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
    let relay_server = tokio::spawn(async move {
        let (stream, _) = fallback.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        connected_tx.send(()).unwrap();
        while ws.next().await.is_some() {}
    });
    let signaler =
        NostrSignaler::new(NodeId("fallback".into()), cfg).with_local_relay_preference(true);
    timeout(Duration::from_secs(3), signaler.connect(mpsc::channel(8).0))
        .await
        .unwrap()
        .unwrap();
    connected_rx.await.unwrap();
    signaler.close().await.unwrap();
    list_server.await.unwrap();
    relay_server.abort();
}

#[tokio::test]
async fn refused_local_falls_back_to_relay_list() {
    relay_list_fallback_test(true).await;
}

#[tokio::test]
async fn no_inline_local_still_fetches_and_connects_relay_list() {
    relay_list_fallback_test(false).await;
}

#[tokio::test]
async fn failed_local_is_not_retried_from_fetched_list() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let failed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let fallback = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let list = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let failed_url = format!("ws://{}", failed.local_addr().unwrap());
    let fallback_url = format!("ws://{}", fallback.local_addr().unwrap());
    let mut cfg = config();
    cfg.relays = vec![failed_url.clone()];
    cfg.relay_list_url = Some(format!("http://{}/relays.json", list.local_addr().unwrap()));
    let list_server = tokio::spawn(async move {
        let (mut stream, _) = list.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        let body = serde_json::json!([failed_url, fallback_url]).to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let failed_server = tokio::spawn(async move {
        let (stream, _) = failed.accept().await.unwrap();
        drop(stream);
        timeout(Duration::from_millis(500), failed.accept())
            .await
            .is_err()
    });
    let relay_server = tokio::spawn(async move {
        let (stream, _) = fallback.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while ws.next().await.is_some() {}
    });
    let signaler =
        NostrSignaler::new(NodeId("no-local-retry".into()), cfg).with_local_relay_preference(true);
    timeout(Duration::from_secs(3), signaler.connect(mpsc::channel(8).0))
        .await
        .unwrap()
        .unwrap();
    assert!(
        failed_server.await.unwrap(),
        "the failed local relay was retried"
    );
    signaler.close().await.unwrap();
    list_server.await.unwrap();
    relay_server.abort();
}

#[tokio::test]
async fn close_cancels_pending_fallback_list_fetch() {
    let list = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    let refused = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    cfg.relays = vec![format!("ws://{}", refused.local_addr().unwrap())];
    drop(refused);
    cfg.relay_list_url = Some(format!("http://{}/relays.json", list.local_addr().unwrap()));
    let signaler =
        NostrSignaler::new(NodeId("cancel-list".into()), cfg).with_local_relay_preference(true);
    let connecting_signaler = signaler.clone();
    let connecting =
        tokio::spawn(async move { connecting_signaler.connect(mpsc::channel(8).0).await });
    let (_stream, _) = timeout(Duration::from_secs(3), list.accept())
        .await
        .unwrap()
        .unwrap();
    signaler.close().await.unwrap();
    assert!(timeout(Duration::from_secs(1), connecting)
        .await
        .unwrap()
        .unwrap()
        .is_err());
}

#[tokio::test]
async fn nostr_without_preference_fetches_list_and_connects_all_relays() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let local = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let listed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let list = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = config();
    cfg.relays = vec![format!("ws://{}", local.local_addr().unwrap())];
    cfg.relay_list_url = Some(format!("http://{}/relays.json", list.local_addr().unwrap()));
    let listed_url = format!("ws://{}", listed.local_addr().unwrap());
    let list_server = tokio::spawn(async move {
        let (mut stream, _) = list.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        let body = serde_json::json!([listed_url]).to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let (connected_tx, mut connected_rx) = mpsc::channel(2);
    let mut servers = Vec::new();
    for listener in [local, listed] {
        let connected_tx = connected_tx.clone();
        servers.push(tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            connected_tx.send(()).await.unwrap();
            while ws.next().await.is_some() {}
        }));
    }
    let signaler = NostrSignaler::new(NodeId("nostr-all-relays".into()), cfg);
    timeout(Duration::from_secs(3), signaler.connect(mpsc::channel(8).0))
        .await
        .unwrap()
        .unwrap();
    assert!(connected_rx.recv().await.is_some());
    assert!(connected_rx.recv().await.is_some());
    assert_eq!(signaler.senders.lock().await.len(), 2);
    signaler.close().await.unwrap();
    list_server.await.unwrap();
    for server in servers {
        server.abort();
    }
}

#[tokio::test]
async fn healthy_local_from_relay_list_skips_listed_remote_relays() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // The default public relay list itself contains a loopback relay, so the
    // local-first rule must also apply to fetched lists, not only inline relays.
    let local = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let list = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let local_url = format!("ws://localhost:{}/", local.local_addr().unwrap().port());
    let mut cfg = config();
    cfg.relays = vec![];
    cfg.relay_list_url = Some(format!("http://{}/relays.json", list.local_addr().unwrap()));
    let list_server = tokio::spawn(async move {
        let (mut stream, _) = list.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        // A non-routable (RFC 5737 TEST-NET-1) remote relay would hang until RELAY_CONNECT_BUDGET
        // if it were attempted alongside the local one.
        let body = serde_json::json!([local_url, "ws://192.0.2.1:7777"]).to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let relay_server = tokio::spawn(async move {
        let (stream, _) = local.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while ws.next().await.is_some() {}
    });
    let signaler =
        NostrSignaler::new(NodeId("listed-local".into()), cfg).with_local_relay_preference(true);
    timeout(Duration::from_secs(3), signaler.connect(mpsc::channel(8).0))
        .await
        .expect("a listed remote relay must not be attempted once the listed local relay opens")
        .unwrap();
    assert_eq!(signaler.senders.lock().await.len(), 1);
    signaler.close().await.unwrap();
    list_server.await.unwrap();
    relay_server.abort();
}
