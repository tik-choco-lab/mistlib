//! Which TURN client transports give a native peer a working relay, measured
//! against loopback servers. Nothing leaves the machine. CONNECTIVITY.md
//! records the result.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::turn::{
    auth::{generate_auth_key, AuthHandler},
    relay::relay_static::RelayAddressGeneratorStatic,
    server::{
        config::{ConnConfig, ServerConfig},
        Server,
    },
};
use webrtc::util::vnet::net::Net;

use super::*;

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const STEP: Duration = Duration::from_secs(30);

struct Auth;

impl AuthHandler for Auth {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        _: SocketAddr,
    ) -> std::result::Result<Vec<u8>, webrtc::turn::Error> {
        Ok(generate_auth_key(username, realm, "dummy"))
    }
}

/// A TURN server on UDP, and a TCP listener on the same port number that only
/// counts connection attempts.
struct Servers {
    turn: Server,
    addr: SocketAddr,
    tcp_connections: Arc<AtomicUsize>,
}

async fn servers() -> Servers {
    let (tcp, udp) = loop {
        let tcp = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        // The same UDP port may be taken by another process.
        if let Ok(udp) = UdpSocket::bind(tcp.local_addr().unwrap()).await {
            break (tcp, udp);
        }
    };
    let addr = udp.local_addr().unwrap();
    let turn = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn: Arc::new(udp),
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: LOOPBACK,
                address: LOOPBACK.to_string(),
                net: Arc::new(Net::new(None)),
            }),
        }],
        realm: "mistlib.test".into(),
        auth_handler: Arc::new(Auth),
        channel_bind_timeout: Duration::ZERO,
        alloc_close_notify: None,
    })
    .await
    .unwrap();
    let tcp_connections = Arc::new(AtomicUsize::new(0));
    let count = tcp_connections.clone();
    tokio::spawn(async move {
        while tcp.accept().await.is_ok() {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    Servers {
        turn,
        addr,
        tcp_connections,
    }
}

/// A peer that may use relay candidates only.
async fn relay_only(url: &str) -> RTCPeerConnection {
    let mut settings = SettingEngine::default();
    settings.set_include_loopback_candidate(true);
    APIBuilder::new()
        .with_setting_engine(settings)
        .build()
        .new_peer_connection(RTCConfiguration {
            ice_servers: map_ice_servers(&[mistlib_core::config::IceServer {
                urls: vec![url.into()],
                username: Some("user".into()),
                credential: Some("dummy".into()),
            }]),
            ice_transport_policy: RTCIceTransportPolicy::Relay,
            ..Default::default()
        })
        .await
        .unwrap()
}

/// Gathers to completion and returns the description with its candidates.
async fn describe(pc: &RTCPeerConnection, offer: bool) -> RTCSessionDescription {
    let mut gathered = pc.gathering_complete_promise().await;
    let description = if offer {
        pc.create_offer(None).await
    } else {
        pc.create_answer(None).await
    };
    pc.set_local_description(description.unwrap())
        .await
        .unwrap();
    tokio::time::timeout(STEP, gathered.recv())
        .await
        .expect("gathering timed out");
    pc.local_description().await.unwrap()
}

fn candidate_types(description: &RTCSessionDescription) -> BTreeSet<String> {
    description
        .sdp
        .lines()
        .filter(|line| line.starts_with("a=candidate:"))
        .filter_map(|line| line.split(" typ ").nth(1)?.split(' ').next())
        .map(str::to_string)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_over_udp_relays_data_between_relay_only_peers() {
    let servers = servers().await;
    let url = format!("turn:{}?transport=udp", servers.addr);
    let (a, b) = (relay_only(&url).await, relay_only(&url).await);

    let (tx, mut rx) = mpsc::channel(1);
    b.on_data_channel(Box::new(move |channel| {
        let tx = tx.clone();
        channel.on_message(Box::new(move |message| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send(message.data).await;
            })
        }));
        Box::pin(async {})
    }));
    let channel = a.create_data_channel("relay", None).await.unwrap();
    let sender = channel.clone();
    channel.on_open(Box::new(move || {
        Box::pin(async move {
            sender
                .send(&Bytes::from_static(b"through TURN"))
                .await
                .unwrap();
        })
    }));

    let started = Instant::now();
    let offer = describe(&a, true).await;
    assert_eq!(candidate_types(&offer), BTreeSet::from(["relay".into()]));
    b.set_remote_description(offer).await.unwrap();
    let answer = describe(&b, false).await;
    assert_eq!(candidate_types(&answer), BTreeSet::from(["relay".into()]));
    a.set_remote_description(answer).await.unwrap();
    let data = tokio::time::timeout(STEP, rx.recv())
        .await
        .expect("no data through the relay");
    assert_eq!(data.unwrap().as_ref(), b"through TURN");
    println!("udp: data received after {:?}", started.elapsed());

    a.close().await.unwrap();
    // `a` has already ended the SCTP association, so `b` may fail to send its
    // stream reset. `close` still finishes; only its final state matters here.
    if let Err(error) = b.close().await {
        println!("udp: closing after the remote peer: {error}");
    }
    assert_eq!(b.connection_state(), RTCPeerConnectionState::Closed);
    servers.turn.close().await.unwrap();
}

/// When this fails because a transport became supported, update
/// `config::ice_url_problems`, CONNECTIVITY.md and the READMEs with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_over_tcp_or_tls_is_not_attempted() {
    let servers = servers().await;
    for (scheme, transport) in [
        ("turn", "tcp"),
        ("turns", "tcp"), // TLS
        ("turns", "udp"), // DTLS
    ] {
        let url = format!("{scheme}:{}?transport={transport}", servers.addr);
        let pc = relay_only(&url).await;
        pc.create_data_channel("relay", None).await.unwrap();
        let started = Instant::now();
        let offer = describe(&pc, true).await;
        println!("{url}: gathered in {:?}", started.elapsed());
        assert!(candidate_types(&offer).is_empty(), "{url}: {}", offer.sdp);
        pc.close().await.unwrap();
    }
    assert_eq!(servers.tcp_connections.load(Ordering::SeqCst), 0);
    servers.turn.close().await.unwrap();
}
