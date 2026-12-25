//! Which TURN client transports give a native peer a working relay, measured
//! against loopback servers. Nothing leaves the machine. CONNECTIVITY.md
//! records the result.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

/// A TURN server on UDP, and a listener on the same TCP port number that hands
/// its connections to the server as a TURN server with TCP support does.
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
        while let Ok((stream, _)) = tcp.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(bridge(stream, addr));
        }
    });
    Servers {
        turn,
        addr,
        tcp_connections,
    }
}

/// Forwards STUN and ChannelData messages between a stream and a UDP server,
/// with framing written independently of `turn_stream`.
async fn bridge(stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite, server: SocketAddr) {
    let udp = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    udp.connect(server).await.unwrap();
    let (mut read, mut write) = tokio::io::split(stream);
    let upstream = async {
        loop {
            let mut message = vec![0; 4];
            read.read_exact(&mut message).await?;
            let length = u16::from_be_bytes([message[2], message[3]]) as usize;
            let body = if message[0] < 0x40 {
                length + 16
            } else {
                length.div_ceil(4) * 4
            };
            message.resize(4 + body, 0);
            read.read_exact(&mut message[4..]).await?;
            udp.send(&message).await?;
        }
        #[allow(unreachable_code)]
        std::io::Result::Ok(())
    };
    let downstream = async {
        let mut buffer = vec![0; 65536];
        loop {
            let length = udp.recv(&mut buffer).await?;
            let padded = length.div_ceil(4) * 4;
            buffer[length..padded].fill(0);
            write.write_all(&buffer[..padded]).await?;
        }
        #[allow(unreachable_code)]
        std::io::Result::Ok(())
    };
    let _ = tokio::select! {
        result = upstream => result,
        result = downstream => result,
    };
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
    assert_eq!(relays_data("udp").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_over_tcp_relays_data_between_relay_only_peers() {
    assert_eq!(relays_data("tcp").await, 2);
}

/// Returns how many TCP connections the TURN server got.
async fn relays_data(transport: &str) -> usize {
    let servers = servers().await;
    let url = format!("turn:{}?transport={transport}", servers.addr);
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
    println!("{transport}: data received after {:?}", started.elapsed());

    a.close().await.unwrap();
    // `a` has already ended the SCTP association, so `b` may fail to send its
    // stream reset. `close` still finishes; only its final state matters here.
    if let Err(error) = b.close().await {
        println!("{transport}: closing after the remote peer: {error}");
    }
    assert_eq!(b.connection_state(), RTCPeerConnectionState::Closed);
    servers.turn.close().await.unwrap();
    servers.tcp_connections.load(Ordering::SeqCst)
}

/// When this fails because the transport became supported, update
/// `config::ice_url_problems`, CONNECTIVITY.md and the READMEs with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_over_dtls_is_not_attempted() {
    let servers = servers().await;
    let pc = relay_only(&format!("turns:{}?transport=udp", servers.addr)).await;
    pc.create_data_channel("relay", None).await.unwrap();
    let offer = describe(&pc, true).await;
    assert!(candidate_types(&offer).is_empty(), "{}", offer.sdp);
    pc.close().await.unwrap();
    assert_eq!(servers.tcp_connections.load(Ordering::SeqCst), 0);
    servers.turn.close().await.unwrap();
}

/// A `turns:` URL through a CONNECT proxy, down to the relayed address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_over_tls_allocates_through_a_proxy() {
    use crate::transports::turn_stream::open;
    use hyper_util::client::proxy::matcher::Matcher;
    use tokio_native_tls::native_tls;

    const HOST: &str = "turn.example.invalid";
    let servers = servers().await;
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(vec![HOST.into()]).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let certificate = params.self_signed(&key).unwrap();
    let identity = native_tls::Identity::from_pkcs8(
        certificate.pem().as_bytes(),
        key.serialize_pem().as_bytes(),
    )
    .unwrap();
    let acceptor =
        tokio_native_tls::TlsAcceptor::from(native_tls::TlsAcceptor::new(identity).unwrap());
    let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
    let tls_addr = listener.local_addr().unwrap();
    let turn = servers.addr;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(stream).await {
                    bridge(stream, turn).await;
                }
            });
        }
    });
    let (proxy, mut requests) = crate::proxy::tests::http_proxy(tls_addr).await;
    let proxies = Matcher::builder().https(format!("http://{proxy}")).build();
    let tcp = || async {
        crate::proxy::connect_with(&proxies, true, HOST, 443)
            .await
            .unwrap()
    };
    let trusting = || {
        native_tls::TlsConnector::builder()
            .add_root_certificate(
                native_tls::Certificate::from_pem(certificate.pem().as_bytes()).unwrap(),
            )
            .build()
            .unwrap()
    };

    let conn = open(tcp().await, HOST, Some(trusting())).await.unwrap();
    assert!(requests
        .recv()
        .await
        .unwrap()
        .starts_with("CONNECT turn.example.invalid:443 "));
    let conn = Arc::new(conn);
    let client = webrtc::turn::client::Client::new(webrtc::turn::client::ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: webrtc::util::Conn::remote_addr(&*conn).unwrap().to_string(),
        username: "user".into(),
        password: "dummy".into(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn,
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    let relay = client.allocate().await.unwrap();
    let relayed = webrtc::util::Conn::local_addr(&relay).unwrap();
    assert_eq!(relayed.ip(), LOOPBACK);

    // The certificate has to be trusted and to match the host name.
    let untrusting = native_tls::TlsConnector::new().unwrap();
    assert!(open(tcp().await, HOST, Some(untrusting)).await.is_err());
    assert!(open(tcp().await, "other.example.invalid", Some(trusting()))
        .await
        .is_err());
    client.close().await.unwrap();
    servers.turn.close().await.unwrap();
}
