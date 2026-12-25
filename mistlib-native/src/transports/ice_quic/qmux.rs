//! QMux over TCP/TLS (SPEC-28): the path for networks that block UDP.
//!
//! One connection attempt runs ICE+QUIC and this side by side. Both use the
//! certificates whose fingerprints the peers signaled, so whichever is chosen
//! authenticates the same peer with TLS 1.3 and mutual pinning. ALPN and the
//! TLS server name keep the two protocols and concurrent attempts apart.
//!
//! Either peer may be reachable, so both listen and both dial. The offerer
//! then picks one connection by opening the ordered stream on it
//! ([`super::connect`]); every other one is dropped.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures::stream::{FuturesUnordered, StreamExt};
use mistlib_core::config::WebRtcConfig;
use qmux::transport::Stream;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Notify, OnceCell, Semaphore};
use tokio::time::Instant;
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};
use web_transport_trait::Session as _;

use super::connect::Identity;
use super::signal::{QmuxParams, MAX_QMUX_ADDRESSES};
use super::IceQuicError;

/// The mapping of messages to streams is iq1's; the first part names the draft.
pub(super) const ALPN: &[u8] = b"qmux-02.mistlib-qm1";
/// Server names are `<start of the certificate fingerprint>.qm1.mistlib.invalid`.
const SERVER_NAME_SUFFIX: &str = ".qm1.mistlib.invalid";
const TOKEN_LEN: usize = 32;

/// Time an incoming connection gets to name the attempt it belongs to.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// TCP (and proxy), TLS and QMux handshakes of one connection.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// Incoming connections in their handshake, for the whole listener.
const MAX_HANDSHAKES: usize = 128;
/// Delay between dialing two addresses of the peer (RFC 8305 §5).
const DIAL_STAGGER: Duration = Duration::from_millis(150);

/// Receive windows: enough for 40 Mbit/s at 200 ms on one stream.
const STREAM_WINDOW: u64 = 1024 * 1024;
const CONNECTION_WINDOW: u64 = 4 * 1024 * 1024;
/// Unsent bytes the kernel may hold (Linux, Android). Whatever waits above
/// this can still be reordered by priority or dropped when it goes stale.
#[cfg(any(target_os = "linux", target_os = "android"))]
const NOTSENT_LOWAT: u32 = 32 * 1024;

/// TCP delivers late instead of losing, so an update that has waited this long
/// is dropped before it is written.
const DATAGRAM_MAX_AGE: Duration = Duration::from_millis(200);
const DATAGRAM_QUEUE: usize = 256;
/// Below the 64 datagrams `qmux` queues; beyond those it drops the newest.
const DATAGRAM_BURST: usize = 32;

/// This process's side of QMux for one room.
#[derive(Debug)]
pub(crate) struct Endpoint {
    port: u16,
    addresses: Vec<SocketAddr>,
    loopback_only: bool,
    /// Empty when binding failed: the peer may still be reachable from here.
    listener: OnceCell<Option<Arc<Listener>>>,
}

impl Endpoint {
    pub(crate) fn new(config: &WebRtcConfig) -> Arc<Self> {
        Arc::new(Self {
            port: config.qmux_port,
            addresses: config.qmux_addresses.clone(),
            loopback_only: false,
            listener: OnceCell::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn loopback() -> Arc<Self> {
        Arc::new(Self {
            port: 0,
            addresses: Vec::new(),
            loopback_only: true,
            listener: OnceCell::new(),
        })
    }

    /// Attempts and connections in progress must not outlive their use.
    #[cfg(test)]
    pub(super) async fn open_attempts(&self) -> usize {
        let listener = self.listener().await.unwrap();
        let count = listener.routes.lock().unwrap().len();
        count
    }

    async fn listener(&self) -> Option<Arc<Listener>> {
        self.listener
            .get_or_init(|| async {
                Listener::shared(self.port, self.loopback_only)
                    .inspect_err(|error| {
                        tracing::warn!(port = self.port, %error, "QMux: cannot listen, dialing only");
                    })
                    .ok()
            })
            .await
            .clone()
    }

    /// Accept connections for one attempt. `hosts` and `mapped` are its ICE
    /// host and server-reflexive addresses.
    pub(super) async fn register(
        &self,
        identity: &Identity,
        hosts: Vec<IpAddr>,
        mapped: Vec<IpAddr>,
    ) -> Registration {
        let (pin, pinned) = watch::channel(None);
        let (tx, incoming) = mpsc::channel(4);
        let token = token(&identity.fingerprint()).to_string();
        let mut params = QmuxParams::default();
        let listener = self.listener().await;
        if let Some(listener) = &listener {
            listener.routes.lock().unwrap().insert(
                token.clone(),
                Route {
                    config: pinned,
                    accepted: tx,
                },
            );
            // Only a fixed port can have been forwarded on the NAT.
            let mapped = if self.port == 0 { Vec::new() } else { mapped };
            let own = hosts.into_iter().chain(mapped);
            let own = own.map(|ip| SocketAddr::new(ip, listener.port));
            for addr in self.addresses.iter().copied().chain(own) {
                if usable(&addr, self.loopback_only) && !params.addresses.contains(&addr) {
                    params.addresses.push(addr);
                }
            }
            params.addresses.truncate(MAX_QMUX_ADDRESSES);
        }
        Registration {
            params,
            pin,
            incoming,
            token,
            listener,
            loopback_only: self.loopback_only,
        }
    }
}

fn token(fingerprint: &str) -> &str {
    &fingerprint[..TOKEN_LEN]
}

/// Whether to dial an address the peer named, or offer it.
fn usable(addr: &SocketAddr, loopback: bool) -> bool {
    let ip = addr.ip().to_canonical();
    let special = match ip {
        IpAddr::V4(ip) => ip.is_link_local() || ip.is_broadcast(),
        // A link-local IPv6 address means nothing without its interface.
        IpAddr::V6(ip) => ip.is_unicast_link_local(),
    };
    addr.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !special
        && (loopback || !ip.is_loopback())
}

struct Route {
    /// Known once the peer's fingerprint is; an answerer may dial earlier.
    config: watch::Receiver<Option<Arc<rustls::ServerConfig>>>,
    accepted: mpsc::Sender<QmuxConnection>,
}

/// A TCP listener that hands each connection to the attempt named in its TLS
/// ClientHello, and drops connections that name none.
#[derive(Debug)]
struct Listener {
    port: u16,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Route")
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listener {
    /// Rooms share the listener of a fixed port, which closes with the last one.
    fn shared(port: u16, loopback: bool) -> io::Result<Arc<Self>> {
        static FIXED: OnceLock<Mutex<HashMap<u16, Weak<Listener>>>> = OnceLock::new();
        if port == 0 {
            return Self::bind(port, loopback).map(Arc::new);
        }
        let mut fixed = FIXED.get_or_init(Mutex::default).lock().unwrap();
        if let Some(listener) = fixed.get(&port).and_then(Weak::upgrade) {
            return Ok(listener);
        }
        let listener = Arc::new(Self::bind(port, loopback)?);
        fixed.insert(port, Arc::downgrade(&listener));
        Ok(listener)
    }

    fn bind(port: u16, loopback: bool) -> io::Result<Self> {
        let socket = if loopback {
            listen((Ipv4Addr::LOCALHOST, port).into())?
        } else {
            // One dual-stack socket, or IPv4 where there is no IPv6.
            listen((Ipv6Addr::UNSPECIFIED, port).into())
                .or_else(|_| listen((Ipv4Addr::UNSPECIFIED, port).into()))?
        };
        let port = socket.local_addr()?.port();
        let routes: Arc<Mutex<HashMap<String, Route>>> = Arc::default();
        let task = tokio::spawn(accept_loop(socket, routes.clone()));
        Ok(Self { port, routes, task })
    }
}

fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    // On Windows this option would let another process take over the port.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    TcpListener::from_std(socket.into())
}

async fn accept_loop(socket: TcpListener, routes: Arc<Mutex<HashMap<String, Route>>>) {
    let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    loop {
        let Ok(permit) = handshakes.clone().acquire_owned().await else {
            return;
        };
        let tcp = match socket.accept().await {
            Ok((tcp, _)) => tcp,
            Err(error) => {
                // E.g. out of file descriptors: retrying at once would spin.
                tracing::debug!(%error, "QMux: accept");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let routes = routes.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = accept(tcp, &routes).await {
                tracing::debug!(%error, "QMux: incoming connection dropped");
            }
        });
    }
}

async fn accept(tcp: TcpStream, routes: &Mutex<HashMap<String, Route>>) -> io::Result<()> {
    let (io, stats) = MeteredIo::new(tcp)?;
    let hello = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), io);
    let hello = tokio::time::timeout(HELLO_TIMEOUT, hello).await??;
    let (mut config, accepted) = {
        let hello = hello.client_hello();
        let token = hello
            .server_name()
            .and_then(|name| name.strip_suffix(SERVER_NAME_SUFFIX));
        let routes = routes.lock().unwrap();
        let route = token.and_then(|token| routes.get(token));
        let route = route.ok_or_else(|| io::Error::other("unknown attempt"))?;
        (route.config.clone(), route.accepted.clone())
    };
    let connection = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let config = config
            .wait_for(Option::is_some)
            .await
            .map_err(io::Error::other)?
            .clone()
            .expect("waited for a config");
        let tls = hello.into_stream(config).await?;
        QmuxConnection::establish(tls, stats, true).await
    })
    .await??;
    let _ = accepted.send(connection).await;
    Ok(())
}

/// One attempt's entry in the listener, removed on drop.
pub(super) struct Registration {
    pub(super) params: QmuxParams,
    pin: watch::Sender<Option<Arc<rustls::ServerConfig>>>,
    incoming: mpsc::Receiver<QmuxConnection>,
    token: String,
    listener: Option<Arc<Listener>>,
    loopback_only: bool,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(listener) = &self.listener {
            listener.routes.lock().unwrap().remove(&self.token);
        }
    }
}

/// Connections to and from the peer, in the order they become usable.
pub(super) struct Candidates {
    registration: Registration,
    dials: FuturesUnordered<futures::future::BoxFuture<'static, Option<QmuxConnection>>>,
}

impl Registration {
    /// The peer's payload arrived: accept from it, and dial it after `delay`.
    pub(super) fn start(
        self,
        identity: &Identity,
        fingerprint: &str,
        remote: &QmuxParams,
        delay: Duration,
    ) -> Result<Candidates, IceQuicError> {
        let server = identity.server_tls(fingerprint, ALPN)?.0;
        self.pin.send_replace(Some(Arc::new(server)));

        let client = Arc::new(identity.client_tls(fingerprint, ALPN)?.0);
        let name = format!("{}{SERVER_NAME_SUFFIX}", token(fingerprint));
        let name = ServerName::try_from(name).map_err(|e| IceQuicError::Setup(e.to_string()))?;
        let addresses = remote.addresses.iter().copied();
        let dials = addresses
            .filter(|addr| usable(addr, self.loopback_only))
            .take(MAX_QMUX_ADDRESSES)
            .enumerate()
            .map(|(index, addr)| {
                let (client, name) = (client.clone(), name.clone());
                let dial = async move {
                    tokio::time::sleep(delay + DIAL_STAGGER * index as u32).await;
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, dial(addr, client, name)).await {
                        Ok(Ok(connection)) => Some(connection),
                        Ok(Err(error)) => {
                            tracing::debug!(%addr, %error, "QMux: dial");
                            None
                        }
                        Err(_) => None,
                    }
                };
                Box::pin(dial) as futures::future::BoxFuture<'static, _>
            })
            .collect();
        Ok(Candidates {
            registration: self,
            dials,
        })
    }
}

async fn dial(
    addr: SocketAddr,
    config: Arc<rustls::ClientConfig>,
    name: ServerName<'static>,
) -> io::Result<QmuxConnection> {
    let tcp = crate::proxy::connect(true, &addr.ip().to_string(), addr.port()).await?;
    let (io, stats) = MeteredIo::new(tcp)?;
    let tls = TlsConnector::from(config).connect(name, io).await?;
    QmuxConnection::establish(tls, stats, false).await
}

impl Candidates {
    /// The next usable connection. Waits forever once every dial failed, since
    /// the peer may still reach us.
    pub(super) async fn next(&mut self) -> QmuxConnection {
        loop {
            tokio::select! {
                Some(connection) = self.registration.incoming.recv() => return connection,
                Some(dialed) = self.dials.next() => {
                    if let Some(connection) = dialed {
                        return connection;
                    }
                }
                else => std::future::pending::<()>().await,
            }
        }
    }
}

/// A QMux session over TLS. Dropping it closes the session.
pub(super) struct QmuxConnection {
    pub(super) session: qmux::Session,
    pub(super) io: Arc<IoStats>,
    datagrams: Arc<DatagramQueue>,
    pump: tokio::task::JoinHandle<()>,
}

impl Drop for QmuxConnection {
    fn drop(&mut self) {
        self.pump.abort();
        self.session.close(super::close_code::NORMAL, "closed");
    }
}

impl QmuxConnection {
    async fn establish<T>(tls: T, io: Arc<IoStats>, server: bool) -> io::Result<Self>
    where
        T: AsyncRead + AsyncWrite + NegotiatedAlpn + Send + 'static,
    {
        // An endpoint without ALPN would otherwise be let through.
        if tls.alpn() != Some(ALPN) {
            return Err(io::Error::other("ALPN mismatch"));
        }
        let mut config = qmux::Config::new(qmux::Version::QMux02);
        config.max_streams_bidi = 1;
        config.max_data = CONNECTION_WINDOW;
        config.max_stream_data_bidi_local = STREAM_WINDOW;
        config.max_stream_data_bidi_remote = STREAM_WINDOW;
        config.max_stream_data_uni = STREAM_WINDOW;
        config.max_idle_timeout = super::DEFAULT_IDLE_TIMEOUT.as_millis() as u64;
        // The kernel reports the RTT; keep-alive pings come from the idle timeout.
        config.rtt_interval = Duration::ZERO;
        let mut stream = Stream::new(tls, config.version, config.max_record_size);
        if let Some(stats) = io.socket.clone() {
            stream = stream.with_socket_stats(stats);
        }
        let session = if server {
            qmux::Session::accept(stream, config).await
        } else {
            qmux::Session::connect(stream, config).await
        }
        .map_err(io::Error::other)?;
        let datagrams = Arc::new(DatagramQueue::default());
        let pump = tokio::spawn(pump_datagrams(
            session.clone(),
            datagrams.clone(),
            io.clone(),
        ));
        Ok(Self {
            session,
            io,
            datagrams,
            pump,
        })
    }

    pub(super) fn send_datagram(&self, data: Bytes) {
        self.datagrams.push(data);
    }

    pub(super) fn id(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }
}

trait NegotiatedAlpn {
    fn alpn(&self) -> Option<&[u8]>;
}

impl<T> NegotiatedAlpn for tokio_rustls::client::TlsStream<T> {
    fn alpn(&self) -> Option<&[u8]> {
        self.get_ref().1.alpn_protocol()
    }
}

impl<T> NegotiatedAlpn for tokio_rustls::server::TlsStream<T> {
    fn alpn(&self) -> Option<&[u8]> {
        self.get_ref().1.alpn_protocol()
    }
}

/// Datagrams waiting for the socket, oldest first. When full, the oldest goes.
#[derive(Default)]
struct DatagramQueue {
    waiting: Mutex<VecDeque<(Instant, Bytes)>>,
    added: Notify,
}

impl DatagramQueue {
    fn push(&self, data: Bytes) {
        let mut waiting = self.waiting.lock().unwrap();
        if waiting.len() == DATAGRAM_QUEUE {
            waiting.pop_front();
        }
        waiting.push_back((Instant::now(), data));
        drop(waiting);
        self.added.notify_one();
    }

    fn pop_fresh(&self) -> Option<Bytes> {
        let mut waiting = self.waiting.lock().unwrap();
        while let Some((queued, data)) = waiting.pop_front() {
            if queued.elapsed() <= DATAGRAM_MAX_AGE {
                return Some(data);
            }
        }
        None
    }
}

/// Moves datagrams to the session only while the socket accepts data, so that
/// they wait here, where they can go stale, and not in a queue below.
async fn pump_datagrams(session: qmux::Session, queue: Arc<DatagramQueue>, io: Arc<IoStats>) {
    let mut burst = 0;
    loop {
        io.writable().await;
        let Some(data) = queue.pop_fresh() else {
            burst = 0;
            queue.added.notified().await;
            continue;
        };
        if session.send_datagram(data).is_err() {
            return;
        }
        burst += 1;
        if burst == DATAGRAM_BURST {
            burst = 0;
            // Let the session's writer take what it was given.
            let _ = tokio::time::timeout(Duration::from_millis(2), io.wrote.notified()).await;
        }
    }
}

/// Socket counters shared with the connection.
#[derive(Default)]
pub(super) struct IoStats {
    sent: AtomicU64,
    received: AtomicU64,
    blocked: AtomicBool,
    unblocked: Notify,
    wrote: Notify,
    socket: Option<qmux::SharedSocketStats>,
}

impl IoStats {
    /// Bytes written to and read from TCP, including TLS.
    pub(super) fn bytes(&self) -> (u64, u64) {
        (
            self.sent.load(Ordering::Relaxed),
            self.received.load(Ordering::Relaxed),
        )
    }

    /// Waits while the socket takes no data.
    pub(super) async fn writable(&self) {
        loop {
            let unblocked = self.unblocked.notified();
            if !self.blocked.load(Ordering::Acquire) {
                return;
            }
            unblocked.await;
        }
    }
}

struct MeteredIo {
    tcp: TcpStream,
    stats: Arc<IoStats>,
}

impl MeteredIo {
    fn new(tcp: TcpStream) -> io::Result<(Self, Arc<IoStats>)> {
        tcp.set_nodelay(true)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let socket = socket2::SockRef::from(&tcp);
            socket.set_tcp_notsent_lowat(NOTSENT_LOWAT)?;
            // A path that swallows our data ends as fast as an idle one.
            socket.set_tcp_user_timeout(Some(super::DEFAULT_IDLE_TIMEOUT))?;
        }
        #[cfg(unix)]
        let socket = qmux::TcpStats::new(&tcp)
            .ok()
            .map(|stats| Arc::new(stats) as qmux::SharedSocketStats);
        #[cfg(not(unix))]
        let socket = None;
        let stats = Arc::new(IoStats {
            socket,
            ..IoStats::default()
        });
        let io = Self {
            tcp,
            stats: stats.clone(),
        };
        Ok((io, stats))
    }

    fn wrote(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        let stats = &self.stats;
        stats.blocked.store(result.is_pending(), Ordering::Release);
        if let Poll::Ready(result) = &result {
            stats
                .sent
                .fetch_add(*result.as_ref().unwrap_or(&0) as u64, Ordering::Relaxed);
            stats.unblocked.notify_waiters();
            stats.wrote.notify_waiters();
        }
        result
    }
}

impl Drop for MeteredIo {
    fn drop(&mut self) {
        // Whoever waits for this socket has to find the session closed.
        self.stats.blocked.store(false, Ordering::Release);
        self.stats.unblocked.notify_waiters();
    }
}

impl AsyncRead for MeteredIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.tcp).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        self.stats
            .received
            .fetch_add(read as u64, Ordering::Relaxed);
        result
    }
}

impl AsyncWrite for MeteredIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.tcp).poll_write(cx, buf);
        self.wrote(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs);
        self.wrote(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_routable_addresses_are_dialed() {
        for (addr, expected) in [
            ("192.0.2.1:443", true),
            ("[fd00::1]:5000", true),
            ("[2001:db8::1]:443", true),
            ("192.0.2.1:0", false),
            ("127.0.0.1:443", false),
            ("[::1]:443", false),
            ("[::ffff:127.0.0.1]:443", false),
            ("0.0.0.0:443", false),
            ("169.254.169.254:80", false),
            ("224.0.0.1:443", false),
            ("255.255.255.255:443", false),
            ("[fe80::1]:443", false),
        ] {
            assert_eq!(usable(&addr.parse().unwrap(), false), expected, "{addr}");
        }
        assert!(usable(&"127.0.0.1:443".parse().unwrap(), true));
    }

    #[tokio::test]
    async fn waiting_datagrams_drop_the_oldest_and_the_stale() {
        let queue = DatagramQueue::default();
        for index in 0..=DATAGRAM_QUEUE {
            queue.push(Bytes::from(index.to_be_bytes().to_vec()));
        }
        assert_eq!(queue.pop_fresh().unwrap()[..], 1usize.to_be_bytes());
        tokio::time::sleep(DATAGRAM_MAX_AGE + Duration::from_millis(1)).await;
        queue.push(Bytes::from_static(b"new"));
        assert_eq!(queue.pop_fresh().unwrap(), "new");
        assert_eq!(queue.pop_fresh(), None);
    }

    #[tokio::test]
    async fn a_writer_waiting_for_a_full_socket_is_released_when_it_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap());
        let (mut io, stats) = MeteredIo::new(tcp.await.unwrap()).unwrap();
        let (_unread, _) = listener.accept().await.unwrap();
        let fill = async {
            loop {
                tokio::io::AsyncWriteExt::write_all(&mut io, &[0; 65536])
                    .await
                    .unwrap();
            }
        };
        let filled = tokio::time::timeout(Duration::from_millis(500), fill).await;
        assert!(filled.is_err());
        let waiting = tokio::spawn(async move { stats.writable().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(io);
        let released = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        released.expect("still waiting").unwrap();
    }

    #[tokio::test]
    async fn rooms_share_the_listener_of_a_fixed_port() {
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let first = Listener::shared(port, true).unwrap();
        let second = Listener::shared(port, true).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.port, port);
    }
}
