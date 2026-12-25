use super::server::serve_connection;
use crate::engine::tests::session_registry::{session_with_webrtc_transport, REGISTRY_TEST_LOCK};
use crate::engine::ENGINE;
use crate::events::{tests::TEST_LOCK, EVENT_PEER_CONNECTED, EVENT_PEER_DISCONNECTED};
use crate::transports::{LinkSelector, WebRtcTransport};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use mistlib_core::config::{Config, LocalLinkConfig};
use mistlib_core::error::Result as CoreResult;
use mistlib_core::signaling::{
    MessageContent, Signaler, SignalingData, SignalingHandler, SignalingType,
};
use mistlib_core::transport::local_link::{
    decode_frame, encode_frame, Control, Hello, Role, Transcript,
};
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{duplex, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, handshake::client::Response, http::StatusCode, Error, Message,
};
use tokio_tungstenite::{client_async, WebSocketStream};
use tokio_util::sync::CancellationToken;

const ORIGIN: &str = "https://mist.example";
const ROOM: &str = "local-link-test";
const BROWSER: &str = "browser-local-link-test";
const SECRET: [u8; 32] = [7; 32];
const LIMIT: u32 = 512;
const METHOD: DeliveryMethod = DeliveryMethod::ReliableOrdered;
const WAIT: Duration = Duration::from_secs(3);

type Client = WebSocketStream<DuplexStream>;

#[derive(Default)]
struct FakeSignaler {
    connected: AtomicUsize,
    resolved: AtomicUsize,
}

#[async_trait]
impl Signaler for FakeSignaler {
    async fn send_signaling(&self, _: &NodeId, _: MessageContent) -> CoreResult<()> {
        Ok(())
    }

    async fn close(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn peer_link_secret(&self, _: &NodeId) -> Option<[u8; 32]> {
        Some(SECRET)
    }

    fn note_peer_connected(&self, _: &NodeId) {
        self.connected.fetch_add(1, Ordering::Relaxed);
    }

    async fn resolve_peer_key(&self, _: &NodeId) {
        self.resolved.fetch_add(1, Ordering::Relaxed);
    }
}

struct Handler(mpsc::UnboundedSender<NetworkEvent>);

impl NetworkEventHandler for Handler {
    fn on_event(&self, event: NetworkEvent) {
        let _ = self.0.send(event);
    }
}

async fn session(
    signaler: Arc<FakeSignaler>,
) -> (Arc<LinkSelector>, mpsc::UnboundedReceiver<NetworkEvent>) {
    let wt = Arc::new(WebRtcTransport::new(
        signaler,
        NodeId("native-local-link-test".into()),
    ));
    wt.set_room_id(ROOM.into());
    let ctx = session_with_webrtc_transport(ROOM, wt);
    let selector = ctx.link_selector.clone().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    selector.start(Arc::new(Handler(tx))).await.unwrap();
    assert!(ENGINE.insert_session(ROOM.into(), ctx).await);
    (selector, rx)
}

async fn client(
    origin: Option<&str>,
    host: Option<&str>,
    signaler: Arc<FakeSignaler>,
) -> (Result<(Client, Response), Error>, JoinHandle<()>) {
    let (stream, accepted) = duplex(8192);
    let peer = SocketAddr::from(([127, 0, 0, 1], 12345));
    let server = tokio::spawn(async move {
        let config = LocalLinkConfig {
            allowed_origins: vec![ORIGIN.into()],
            ..Default::default()
        };
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        serve_connection(
            accepted,
            peer,
            (config, 4096),
            permit,
            CancellationToken::new(),
            |_| Some(signaler),
        )
        .await;
    });

    let mut request = "ws://localhost:6491/".into_client_request().unwrap();
    let headers = request.headers_mut();
    if let Some(origin) = origin {
        headers.insert("origin", origin.parse().unwrap());
    }
    if let Some(host) = host {
        headers.insert("host", host.parse().unwrap());
    }
    headers.insert(
        "access-control-request-private-network",
        "true".parse().unwrap(),
    );
    (
        timeout(WAIT, client_async(request, stream)).await.unwrap(),
        server,
    )
}

async fn open(signaler: Arc<FakeSignaler>) -> (Client, JoinHandle<()>) {
    let (result, server) = client(Some(ORIGIN), None, signaler).await;
    let (ws, response) = result.unwrap();
    assert_eq!(
        response.headers()["access-control-allow-private-network"],
        "true"
    );
    (ws, server)
}

async fn read(client: &mut Client) -> Message {
    timeout(WAIT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn send_control(client: &mut Client, control: Control) {
    client
        .send(Message::Text(control.encode().into()))
        .await
        .unwrap();
}

async fn read_control(client: &mut Client) -> Control {
    let Message::Text(text) = read(client).await else {
        panic!("expected control message");
    };
    Control::decode(text.as_str()).unwrap()
}

async fn offer_proof(client: &mut Client, secret: &[u8; 32]) {
    let browser = Hello::new(ROOM.into(), NodeId(BROWSER.into()), LIMIT);
    send_control(client, Control::Hello(browser.clone())).await;
    let Control::Hello(native) = read_control(client).await else {
        panic!("expected native hello");
    };
    assert!(native.is_valid());
    assert_eq!(native.room, ROOM);
    let transcript = Transcript { browser, native };
    let Control::Proof { mac } = read_control(client).await else {
        panic!("expected native proof");
    };
    assert!(transcript.verify(&SECRET, Role::Native, &mac));
    send_control(
        client,
        Control::Proof {
            mac: transcript.proof(secret, Role::Browser),
        },
    )
    .await;
}

async fn finish(server: JoinHandle<()>) {
    timeout(WAIT, server).await.unwrap().unwrap();
}

#[tokio::test]
async fn rejects_wrong_origin_missing_origin_and_wrong_host() {
    for (origin, host) in [
        (Some("https://other.example"), None),
        (None, None),
        (Some(ORIGIN), Some("mist.example:123")),
    ] {
        let (result, server) = client(origin, host, Arc::new(FakeSignaler::default())).await;
        let Err(Error::Http(response)) = result else {
            panic!("expected an HTTP rejection");
        };
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        finish(server).await;
    }
}

#[tokio::test]
async fn rejects_unknown_room_when_auto_join_is_off() {
    let (mut client, server) = open(Arc::new(FakeSignaler::default())).await;
    let hello = Hello::new("local-link-unknown".into(), NodeId(BROWSER.into()), LIMIT);
    send_control(&mut client, Control::Hello(hello)).await;
    assert_eq!(
        read_control(&mut client).await,
        Control::Error {
            reason: "room-not-joined".into()
        }
    );
    assert!(matches!(read(&mut client).await, Message::Close(_)));
    finish(server).await;
}

#[tokio::test]
async fn rejects_wrong_proof_without_installing_peer() {
    let _registry = REGISTRY_TEST_LOCK.lock().await;
    let signaler = Arc::new(FakeSignaler::default());
    let (selector, _) = session(signaler.clone()).await;
    let (mut client, server) = open(signaler.clone()).await;
    offer_proof(&mut client, &[9; 32]).await;
    assert_eq!(
        read_control(&mut client).await,
        Control::Error {
            reason: "bad-proof".into()
        }
    );
    assert!(matches!(read(&mut client).await, Message::Close(_)));
    finish(server).await;
    assert!(selector.get_connected_nodes().is_empty());
    assert_eq!(signaler.connected.load(Ordering::Relaxed), 0);
    assert_eq!(signaler.resolved.load(Ordering::Relaxed), 1);
    selector.stop_session_sweeper();
    ENGINE.remove_session(ROOM).await;
}

#[test]
fn carries_messages_replaces_without_events_and_disconnects() {
    let _callbacks = TEST_LOCK.lock().unwrap();
    ENGINE.runtime.block_on(async {
        let _registry = REGISTRY_TEST_LOCK.lock().await;
        let (events, mut event_rx) = mpsc::unbounded_channel();
        *ENGINE.rust_event_callback.lock().unwrap() = Some(Arc::new(move |code, from, _| {
            if from == BROWSER && matches!(code, EVENT_PEER_CONNECTED | EVENT_PEER_DISCONNECTED) {
                let _ = events.send(code);
            }
        }));
        let signaler = Arc::new(FakeSignaler::default());
        let (selector, mut incoming) = session(signaler.clone()).await;
        let node = NodeId(BROWSER.into());
        selector
            .webrtc()
            .connection_states
            .write()
            .unwrap()
            .insert(node.clone(), ConnectionState::Connected);
        crate::events::on_connected_internal(ROOM.into(), node.clone());
        assert_eq!(
            timeout(WAIT, event_rx.recv()).await.unwrap(),
            Some(EVENT_PEER_CONNECTED)
        );
        let (mut client, server) = open(signaler.clone()).await;
        offer_proof(&mut client, &SECRET).await;
        assert_eq!(
            timeout(WAIT, event_rx.recv()).await.unwrap(),
            Some(EVENT_PEER_DISCONNECTED)
        );
        assert_eq!(
            timeout(WAIT, event_rx.recv()).await.unwrap(),
            Some(EVENT_PEER_CONNECTED)
        );
        assert_eq!(
            selector.get_connection_state(&node),
            ConnectionState::Connected
        );
        assert_eq!(selector.message_size_limit(&node), Some(LIMIT));

        let data = Bytes::from_static(b"native");
        selector
            .send_wait(&node, data.clone(), METHOD)
            .await
            .unwrap();
        assert_eq!(
            read(&mut client).await,
            Message::Binary(encode_frame(METHOD, &data))
        );
        client
            .send(Message::Binary(encode_frame(METHOD, b"browser")))
            .await
            .unwrap();
        let event = timeout(WAIT, incoming.recv()).await.unwrap().unwrap();
        assert_eq!(event.from, node);
        assert_eq!(event.data, Bytes::from_static(b"browser"));

        let offer = MessageContent::Data(SignalingData {
            sender_id: node.clone(),
            receiver_id: selector.webrtc().local_node_id.clone(),
            room_id: ROOM.into(),
            data: "invalid SDP".into(),
            signaling_type: SignalingType::Offer,
        });
        selector.handle_message(offer).await.unwrap();
        assert!(!selector.webrtc().has_active_session(&node));
        selector.connect(&node).await.unwrap();
        assert!(!selector.webrtc().has_active_session(&node));

        let (mut replacement, new_server) = open(signaler.clone()).await;
        offer_proof(&mut replacement, &SECRET).await;
        assert!(matches!(read(&mut client).await, Message::Close(_)));
        finish(server).await;
        assert_eq!(selector.get_connected_nodes(), vec![node.clone()]);
        assert_eq!(signaler.connected.load(Ordering::Relaxed), 1);
        selector.broadcast(data.clone(), METHOD).await.unwrap();
        let Message::Binary(frame) = read(&mut replacement).await else {
            panic!("expected broadcast frame");
        };
        assert_eq!(decode_frame(frame), Some(data));

        selector.disconnect(&node).await.unwrap();
        assert!(matches!(read(&mut replacement).await, Message::Close(_)));
        finish(new_server).await;
        assert_eq!(
            timeout(WAIT, event_rx.recv()).await.unwrap(),
            Some(EVENT_PEER_DISCONNECTED)
        );
        assert!(event_rx.try_recv().is_err());
        assert!(selector.get_connected_nodes().is_empty());

        selector.stop_session_sweeper();
        ENGINE.remove_session(ROOM).await;
        *ENGINE.rust_event_callback.lock().unwrap() = None;
    });
}

#[tokio::test]
async fn listener_binds_ephemeral_port_reconfigures_and_stops() {
    let _registry = REGISTRY_TEST_LOCK.lock().await;
    let mut config = Config::new_default();
    config.local_link.listen = Some("127.0.0.1:0".into());
    super::apply_config(&config);
    let addr = timeout(WAIT, async {
        loop {
            if let Some(addr) = super::local_link_addr() {
                break addr;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(addr.ip(), SocketAddr::from(([127, 0, 0, 1], 0)).ip());
    assert_ne!(addr.port(), 0);

    config.local_link.allowed_origins = vec![ORIGIN.into()];
    super::apply_config(&config);
    assert_eq!(super::local_link_addr(), Some(addr));

    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rebound = occupied.local_addr().unwrap();
    config.local_link.listen = Some(rebound.to_string());
    super::apply_config(&config);
    wait_for_addr(None).await;
    assert!(TcpStream::connect(addr).await.is_err());
    drop(occupied);
    wait_for_addr(Some(rebound)).await;

    super::stop();
    wait_for_addr(None).await;
    assert!(TcpStream::connect(rebound).await.is_err());
}

async fn wait_for_addr(expected: Option<SocketAddr>) {
    timeout(WAIT, async {
        while super::local_link_addr() != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
