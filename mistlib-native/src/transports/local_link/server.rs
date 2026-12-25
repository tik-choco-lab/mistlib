use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mistlib_core::config::{Config, LocalLinkConfig};
use mistlib_core::error::MistError;
use mistlib_core::signaling::Signaler;
use mistlib_core::transport::local_link::{
    decode_frame, encode_frame, Control, Hello, Role, Transcript, HANDSHAKE_TIMEOUT, KEY_POLL,
    KEY_REQUEST_INTERVAL,
};
use mistlib_core::types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval_at, sleep, timeout, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{uri::Authority, StatusCode};
use tokio_tungstenite::tungstenite::{
    error::ProtocolError, protocol::WebSocketConfig, Error, Message,
};
use tokio_tungstenite::{accept_hdr_async_with_config, WebSocketStream};
use tokio_util::sync::CancellationToken;

use crate::engine::{SessionCtx, ENGINE};
use crate::layers::native_l0::{begin_local_room, joined_session, leave_idle_local_rooms};
use crate::transports::send_queue::Queued;

use super::LocalLinkPeers;

const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const ROOM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

type Socket<S> = WebSocketStream<S>;

#[derive(Clone)]
struct Listen {
    addr: SocketAddr,
    cancel: CancellationToken,
}

static BOUND: Mutex<Option<SocketAddr>> = Mutex::new(None);
static LISTEN: LazyLock<watch::Sender<Option<Listen>>> = LazyLock::new(|| {
    let (tx, rx) = watch::channel(None);
    ENGINE.runtime.spawn(run(rx));
    ENGINE.runtime.spawn(async {
        loop {
            sleep(Duration::from_secs(1)).await;
            leave_idle_local_rooms(ROOM_IDLE_TIMEOUT);
        }
    });
    tx
});

pub(crate) fn apply_config(config: &Config) {
    set_addr(config.local_link.listen_addr());
}

pub(crate) fn stop() {
    if let Some(listen) = LazyLock::get(&LISTEN) {
        update_addr(listen, None);
    }
}

fn set_addr(addr: Option<SocketAddr>) {
    if addr.is_some() {
        update_addr(&LISTEN, addr);
    } else {
        stop();
    }
}

fn update_addr(listen: &watch::Sender<Option<Listen>>, addr: Option<SocketAddr>) {
    listen.send_if_modified(|current| {
        if current.as_ref().map(|current| current.addr) == addr {
            return false;
        }
        if let Some(old) = current.take() {
            old.cancel.cancel();
        }
        *current = addr.map(|addr| Listen {
            addr,
            cancel: CancellationToken::new(),
        });
        true
    });
}

/// The bound loopback address of the local-link server, when listening.
pub fn local_link_addr() -> Option<SocketAddr> {
    *BOUND.lock().unwrap()
}

async fn run(mut config: watch::Receiver<Option<Listen>>) {
    let connections = Arc::new(Semaphore::new(64));
    let unauthenticated = Arc::new(Semaphore::new(16));
    loop {
        let listen = config.borrow_and_update().clone();
        if let Some(listen) = listen {
            tokio::select! {
                biased;
                _ = listen.cancel.cancelled() => {}
                _ = listen_on(&listen, &connections, &unauthenticated) => {}
            }
            *BOUND.lock().unwrap() = None;
        }
        if config.changed().await.is_err() {
            return;
        }
    }
}

async fn listen_on(
    listen: &Listen,
    connections: &Arc<Semaphore>,
    unauthenticated: &Arc<Semaphore>,
) {
    let mut delay = Duration::from_secs(1);
    let listener = loop {
        match TcpListener::bind(listen.addr).await {
            Ok(listener) => break listener,
            Err(error) => {
                tracing::error!(addr = %listen.addr, %error, "local link bind failed");
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    };
    *BOUND.lock().unwrap() = listener.local_addr().ok();
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let (Ok(connection), Ok(handshake)) = (
                    connections.clone().try_acquire_owned(),
                    unauthenticated.clone().try_acquire_owned(),
                ) else {
                    continue;
                };
                let settings = {
                    let config = ENGINE.config.lock().unwrap();
                    (config.local_link.clone(), config.limits.max_message_bytes)
                };
                let cancel = listen.cancel.clone();
                tokio::spawn(async move {
                    let _connection = connection;
                    serve_connection(stream, peer, settings, handshake, cancel, |ctx| {
                        ctx.bootstrap_signaler
                            .clone()
                            .map(|signaler| signaler as Arc<dyn Signaler>)
                    })
                    .await;
                });
            }
            Err(error) => {
                tracing::debug!(%error, "local link accept failed");
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

fn loopback_host(host: &str) -> bool {
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    if host.contains('@') {
        return false;
    }
    let host = authority.host();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// tungstenite requires its HTTP response type in the callback.
#[allow(clippy::result_large_err)]
fn check_upgrade(
    request: &Request,
    mut response: Response,
    config: &LocalLinkConfig,
) -> Result<Response, ErrorResponse> {
    let headers = request.headers();
    let single_header = |name| {
        let mut values = headers.get_all(name).iter();
        values
            .next()
            .filter(|_| values.next().is_none())?
            .to_str()
            .ok()
    };
    if !single_header("origin")
        .is_some_and(|origin| !origin.is_empty() && config.allows_origin(origin))
        || !single_header("host").is_some_and(loopback_host)
    {
        let mut denied = ErrorResponse::new(None);
        *denied.status_mut() = StatusCode::FORBIDDEN;
        return Err(denied);
    }
    if headers
        .get("access-control-request-private-network")
        .is_some_and(|value| value == "true")
    {
        response.headers_mut().insert(
            "access-control-allow-private-network",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static("true"),
        );
    }
    Ok(response)
}

pub(super) async fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    peer: SocketAddr,
    (config, limit): (LocalLinkConfig, u32),
    unauthenticated: OwnedSemaphorePermit,
    server_cancel: CancellationToken,
    bootstrap: impl FnOnce(&SessionCtx) -> Option<Arc<dyn Signaler>>,
) {
    if !peer.ip().is_loopback() {
        return;
    }
    let frame_limit = (limit as usize).saturating_add(1);
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(frame_limit))
        .max_frame_size(Some(frame_limit));
    #[allow(clippy::result_large_err)]
    let upgrade = accept_hdr_async_with_config(
        stream,
        |request: &Request, response| check_upgrade(request, response, &config),
        Some(ws_config),
    );
    let mut socket = tokio::select! {
        biased;
        _ = server_cancel.cancelled() => return,
        result = timeout(FIRST_MESSAGE_TIMEOUT, upgrade) => match result {
            Ok(Ok(socket)) => socket,
            _ => return,
        },
    };

    let result = tokio::select! {
        biased;
        _ = server_cancel.cancelled() => return close(&mut socket).await,
        result = read_hello(&mut socket) => result,
    };
    let browser = match result {
        Ok(browser) => browser,
        Err(reason) => return reject(&mut socket, reason).await,
    };
    let room = &browser.room;
    let Some(_room_use) = begin_local_room(room, config.join_rooms, &server_cancel) else {
        return reject(&mut socket, "room-not-joined").await;
    };
    let ctx = tokio::select! {
        biased;
        _ = server_cancel.cancelled() => return close(&mut socket).await,
        ctx = timeout(HANDSHAKE_TIMEOUT, wait_for_room(room)) => ctx,
    };
    let Ok(ctx) = ctx else {
        return reject(&mut socket, "room-not-joined").await;
    };
    let Some(selector) = ctx.link_selector.clone() else {
        return reject(&mut socket, "room-not-joined").await;
    };
    let local = selector.webrtc().local_node_id.clone();
    if browser.node == local {
        return reject(&mut socket, "bad-hello").await;
    }
    let Some(signaler) = bootstrap(&ctx) else {
        return reject(&mut socket, "no-key").await;
    };
    let cancel = ctx.cancel.child_token();
    drop(ctx);

    let transcript = Transcript {
        native: Hello::new(room.clone(), local, limit),
        browser,
    };
    let proof = tokio::select! {
        biased;
        _ = server_cancel.cancelled() => return close(&mut socket).await,
        _ = cancel.cancelled() => return close(&mut socket).await,
        proof = authenticate(&mut socket, &transcript, signaler.as_ref()) => proof,
    };
    match proof {
        Ok(()) => {}
        Err(HandshakeError::Reject(reason)) => return reject(&mut socket, reason).await,
        Err(HandshakeError::Closed) => return close(&mut socket).await,
    }

    let Hello { room, node, .. } = &transcript.browser;
    let limit = transcript.message_limit();
    let Some((id, queue)) = selector
        .install_local_link(
            node,
            limit,
            cancel.clone(),
            &server_cancel,
            signaler.as_ref(),
        )
        .await
    else {
        return close(&mut socket).await;
    };
    drop(unauthenticated);
    let peers = Arc::downgrade(selector.local_links());
    drop(selector);
    drop(signaler);

    let (mut writer, mut reader) = socket.split();
    let peer_closed = tokio::select! {
        biased;
        _ = server_cancel.cancelled() => false,
        _ = cancel.cancelled() => false,
        closed = read_data(&mut reader, &peers, node, limit) => closed,
        _ = write_data(&mut writer, queue) => false,
    };
    if let Some(peers) = peers.upgrade() {
        peers.remove_if_current(room, node, id);
    }
    let _ = timeout(CLOSE_TIMEOUT, async {
        if !peer_closed {
            let _ = writer.send(Message::Close(None)).await;
        }
        let _ = writer.flush().await;
    })
    .await;
}

async fn read_hello(
    socket: &mut Socket<impl AsyncRead + AsyncWrite + Unpin>,
) -> Result<Hello, &'static str> {
    let message = timeout(FIRST_MESSAGE_TIMEOUT, socket.next())
        .await
        .map_err(|_| "timeout")?;
    if let Some(Ok(Message::Text(text))) = message {
        if let Some(Control::Hello(hello)) = Control::decode(text.as_str()) {
            if hello.is_valid() && hello.node != *ENGINE.self_id.lock().unwrap() {
                return Ok(hello);
            }
        }
    }
    Err("bad-hello")
}

async fn wait_for_room(room: &str) -> Arc<SessionCtx> {
    loop {
        if let Some(ctx) = joined_session(room) {
            return ctx;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

enum HandshakeError {
    Reject(&'static str),
    Closed,
}

async fn authenticate(
    socket: &mut Socket<impl AsyncRead + AsyncWrite + Unpin>,
    transcript: &Transcript,
    signaler: &dyn Signaler,
) -> Result<(), HandshakeError> {
    send_control(socket, Control::Hello(transcript.native.clone())).await?;
    let node = &transcript.browser.node;
    let secret = timeout(HANDSHAKE_TIMEOUT, wait_for_secret(signaler, node))
        .await
        .map_err(|_| HandshakeError::Reject("no-key"))?;
    send_control(
        socket,
        Control::Proof {
            mac: transcript.proof(&secret, Role::Native),
        },
    )
    .await?;
    let verified = timeout(HANDSHAKE_TIMEOUT, async {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Some(Control::Proof { mac }) = Control::decode(text.as_str()) {
                    return Ok(signaler
                        .peer_link_secret(node)
                        .await
                        .is_some_and(|secret| transcript.verify(&secret, Role::Browser, &mac)));
                }
                Ok(false)
            }
            None
            | Some(Ok(Message::Close(_)))
            | Some(Err(
                Error::ConnectionClosed
                | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake),
            )) => {
                tracing::debug!(%node, "local link closed before browser proof");
                Err(HandshakeError::Closed)
            }
            Some(Err(error)) => {
                tracing::debug!(%node, %error, "local link interrupted before browser proof");
                Err(HandshakeError::Reject("bad-proof"))
            }
            _ => Ok(false),
        }
    })
    .await
    .map_err(|_| HandshakeError::Reject("timeout"))??;
    if !verified {
        let _ = timeout(FIRST_MESSAGE_TIMEOUT, signaler.resolve_peer_key(node)).await;
        return Err(HandshakeError::Reject("bad-proof"));
    }
    Ok(())
}

async fn wait_for_secret(signaler: &dyn Signaler, node: &NodeId) -> [u8; 32] {
    let mut request_at = Instant::now();
    loop {
        if let Some(secret) = signaler.peer_link_secret(node).await {
            return secret;
        }
        if Instant::now() >= request_at {
            request_at = Instant::now() + KEY_REQUEST_INTERVAL;
            signaler.resolve_peer_key(node).await;
        }
        sleep(KEY_POLL).await;
    }
}

async fn send_control(
    socket: &mut Socket<impl AsyncRead + AsyncWrite + Unpin>,
    control: Control,
) -> Result<(), HandshakeError> {
    match timeout(
        FIRST_MESSAGE_TIMEOUT,
        socket.send(Message::Text(control.encode().into())),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(HandshakeError::Closed),
        Err(_) => Err(HandshakeError::Reject("timeout")),
    }
}

async fn reject(socket: &mut Socket<impl AsyncRead + AsyncWrite + Unpin>, reason: &str) {
    let _ = send_control(
        socket,
        Control::Error {
            reason: reason.to_owned(),
        },
    )
    .await;
    close(socket).await;
}

async fn close(socket: &mut Socket<impl AsyncRead + AsyncWrite + Unpin>) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        let _ = socket.close(None).await;
        let _ = socket.flush().await;
    })
    .await;
}

async fn read_data(
    reader: &mut (impl StreamExt<Item = Result<Message, Error>> + Unpin),
    peers: &Weak<LocalLinkPeers>,
    node: &NodeId,
    limit: u32,
) -> bool {
    while let Ok(Some(Ok(message))) = timeout(IDLE_TIMEOUT, reader.next()).await {
        match message {
            Message::Binary(frame) => {
                let Some(data) = decode_frame(frame).filter(|data| data.len() <= limit as usize)
                else {
                    break;
                };
                let Some(peers) = peers.upgrade() else {
                    break;
                };
                peers.receive(node, data);
            }
            Message::Close(_) => return true,
            _ => {}
        }
    }
    false
}

async fn write_data(
    writer: &mut (impl SinkExt<Message, Error = Error> + Unpin),
    mut queue: mpsc::Receiver<Queued>,
) {
    let mut ping = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = ping.tick() => {
                if writer.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            item = queue.recv() => {
                let Some(item) = item else { break };
                let result = writer.send(Message::Binary(encode_frame(item.method, &item.data))).await;
                let failed = result.is_err();
                if let Some(done) = item.done {
                    let _ = done.send(result.map_err(|error| MistError::Network(error.to_string())));
                }
                if failed {
                    break;
                }
            }
        }
    }
}
