//! Outgoing TCP connections, through a proxy when the environment names one.
//!
//! `HTTPS_PROXY` (for `wss:`, `https:` and TURN), `HTTP_PROXY` (for `ws:` and
//! `http:`), `ALL_PROXY` and `NO_PROXY` are read as curl and reqwest do. The
//! proxy resolves the destination name, so local DNS may be unavailable.
//! Loopback destinations are always reached directly.

use std::error::Error as StdError;
use std::io;
use std::net::IpAddr;

use hyper_util::client::legacy::connect::proxy::{SocksV5, Tunnel};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::proxy::matcher::Matcher;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{
    self,
    client::{uri_mode, IntoClientRequest},
    error::UrlError,
    http::Uri,
    stream::Mode,
};
use tokio_tungstenite::{client_async_tls, MaybeTlsStream, WebSocketStream};
use tower_service::Service;

pub(crate) type WebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Opens a TCP connection to `host:port`. `secure` selects `HTTPS_PROXY` over
/// `HTTP_PROXY`; the caller does the TLS handshake with the destination.
pub(crate) async fn connect(secure: bool, host: &str, port: u16) -> io::Result<TcpStream> {
    connect_with(&Matcher::from_env(), secure, host, port).await
}

/// `tokio_tungstenite::connect_async` over [`connect`].
pub(crate) async fn connect_websocket(url: &str) -> Result<WebSocket, tungstenite::Error> {
    let request = url.into_client_request()?;
    let uri = request.uri();
    let secure = matches!(uri_mode(uri)?, Mode::Tls);
    let host = uri.host().ok_or(UrlError::NoHostName)?;
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let stream = connect(secure, host, port).await?;
    Ok(client_async_tls(request, stream).await?.0)
}

pub(crate) async fn connect_with(
    proxies: &Matcher,
    secure: bool,
    host: &str,
    port: u16,
) -> io::Result<TcpStream> {
    // URL parsers differ in whether they keep the brackets of an IPv6 address.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if is_loopback(host) {
        return TcpStream::connect((host, port)).await;
    }
    let scheme = if secure { "https" } else { "http" };
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let target: Uri = format!("{scheme}://{authority}")
        .parse()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let Some(proxy) = proxies.intercept(&target) else {
        return TcpStream::connect((host, port)).await;
    };

    let mut tcp = HttpConnector::new();
    tcp.enforce_http(false);
    let stream = match proxy.uri().scheme_str() {
        Some("http") => {
            let mut tunnel = Tunnel::new(proxy.uri().clone(), tcp);
            if let Some(auth) = proxy.basic_auth() {
                tunnel = tunnel.with_auth(auth.clone());
            }
            tunnel.call(target).await.map_err(BoxError::from)
        }
        Some("socks5" | "socks5h") => {
            let mut socks = SocksV5::new(proxy.uri().clone(), tcp);
            if let Some((user, password)) = proxy.raw_auth() {
                socks = socks.with_auth(user.into(), password.into());
            }
            socks.call(target).await.map_err(BoxError::from)
        }
        _ => Err("only http://, socks5:// and socks5h:// proxies are supported".into()),
    };
    stream
        .map(|stream| stream.into_inner())
        .map_err(|error| proxy_error(proxy.uri(), &*error))
}

type BoxError = Box<dyn StdError + Send + Sync>;

/// Keeps the kind of the underlying I/O error, which decides about retries, and
/// names the proxy. `Uri` has no credentials here; `Matcher` removes them.
fn proxy_error(proxy: &Uri, error: &(dyn StdError + 'static)) -> io::Error {
    let mut kind = io::ErrorKind::Other;
    let mut message = format!("proxy {proxy}: {error}");
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            kind = io.kind();
        }
        source = cause.source();
    }
    io::Error::new(kind, message)
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::Engine;
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    /// Not a real account: only the fake proxies in these tests see it.
    const DUMMY_LOGIN: &str = "dummy-user:dummy-password";

    /// A CONNECT proxy that sends every tunnel to `target` and reports the
    /// request heads. Host names are never resolved.
    pub(crate) async fn http_proxy(
        target: SocketAddr,
    ) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(client.read_u8().await.unwrap());
                    }
                    let head = String::from_utf8(head).unwrap();
                    let allowed = !head.starts_with("CONNECT denied.");
                    tx.send(head).unwrap();
                    if !allowed {
                        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
                        return;
                    }
                    let mut server = TcpStream::connect(target).await.unwrap();
                    client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = copy_bidirectional(&mut client, &mut server).await;
                });
            }
        });
        (addr, rx)
    }

    async fn echo() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        addr
    }

    async fn assert_echoes(mut stream: TcpStream) {
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
    }

    #[tokio::test]
    async fn http_proxy_gets_the_unresolved_name_and_credentials() {
        let (proxy, mut requests) = http_proxy(echo().await).await;
        let proxies = Matcher::builder()
            .https(format!("http://{DUMMY_LOGIN}@{proxy}"))
            .build();
        let stream = connect_with(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap();
        assert_echoes(stream).await;
        let head = requests.recv().await.unwrap();
        assert!(head.starts_with("CONNECT relay.example.invalid:443 HTTP/1.1\r\n"));
        let login = base64::engine::general_purpose::STANDARD.encode(DUMMY_LOGIN);
        assert!(head.contains(&format!("Proxy-Authorization: Basic {login}\r\n")));
    }

    #[tokio::test]
    async fn socks5_proxy_gets_the_unresolved_name() {
        let target = echo().await;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 2];
            client.read_exact(&mut greeting).await.unwrap();
            let mut methods = vec![0; greeting[1].into()];
            client.read_exact(&mut methods).await.unwrap();
            client.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 5];
            client.read_exact(&mut request).await.unwrap();
            assert_eq!(request[..4], [5, 1, 0, 3], "CONNECT by domain name");
            let mut name = vec![0; request[4].into()];
            client.read_exact(&mut name).await.unwrap();
            assert_eq!(name, b"relay.example.invalid");
            assert_eq!(client.read_u16().await.unwrap(), 443);
            client
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut target = TcpStream::connect(target).await.unwrap();
            let _ = copy_bidirectional(&mut client, &mut target).await;
        });
        let proxies = Matcher::builder().all(format!("socks5h://{proxy}")).build();
        let stream = connect_with(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap();
        assert_echoes(stream).await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_and_no_proxy_destinations_are_direct() {
        let target = echo().await;
        // Nothing listens on the proxy address.
        let proxies = Matcher::builder().all("http://127.0.0.1:1").build();
        for host in ["127.0.0.1", "localhost"] {
            let stream = connect_with(&proxies, false, host, target.port())
                .await
                .unwrap();
            assert_echoes(stream).await;
        }
        let proxies = Matcher::builder()
            .all("http://127.0.0.1:1")
            .no("example.invalid")
            .build();
        let error = connect_with(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("proxy"), "{error}");
    }

    #[tokio::test]
    async fn errors_name_the_proxy_without_its_credentials() {
        let refused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = refused.local_addr().unwrap();
        drop(refused);
        let proxies = Matcher::builder()
            .all(format!("http://{DUMMY_LOGIN}@{addr}"))
            .build();
        let error = connect_with(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
        assert!(error.to_string().contains(&addr.to_string()), "{error}");
        assert!(!error.to_string().contains("dummy-password"), "{error}");

        let (proxy, _requests) = http_proxy(addr).await;
        let proxies = Matcher::builder().all(format!("http://{proxy}")).build();
        let error = connect_with(&proxies, true, "denied.example.invalid", 443)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);

        let proxies = Matcher::builder().all("https://proxy.invalid:1").build();
        let error = connect_with(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("only http://"), "{error}");
    }
}
