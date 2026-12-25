use super::NostrSignaler;
use crate::error::{MistError, Result};
use mistlib_core::signaling::nostr::{
    normalize_relays, relays_for_placeholder_invite, resolve_relay_sources, split_local_relays,
    RelayListFailure,
};
use tokio::time::{timeout, Duration};
use tokio_native_tls::{native_tls, TlsConnector};
use url::Url;

mod http;

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

impl NostrSignaler {
    pub(super) fn local_inline_relays(&self) -> Vec<String> {
        split_local_relays(normalize_relays(self.relays.clone()).unwrap_or_default()).0
    }

    pub(super) async fn resolve_relays(&self) -> Result<Vec<String>> {
        let mut relays = self.relays.clone();
        if let Some(url) = &self.relay_list_url {
            let fetched = fetch_relay_list(url).await.map_err(|err| err.to_string());
            relays = resolve_listed_relays(relays, url, fetched)?;
        }
        let mut relays = normalize_relays(relays)?;
        if self.local_relays_only {
            relays = relays_for_placeholder_invite(relays)?;
        }
        Ok(relays)
    }
}

fn resolve_listed_relays(
    inline: Vec<String>,
    url: &str,
    fetched: std::result::Result<String, String>,
) -> Result<Vec<String>> {
    match resolve_relay_sources(inline, url, fetched) {
        Ok(resolved) => {
            if let Some(warning) = &resolved.warning {
                tracing::warn!("NostrSignaler: {}", warning);
            }
            Ok(resolved.relays)
        }
        Err(RelayListFailure::Fetch(message)) => Err(MistError::Network(message)),
        Err(RelayListFailure::Parse(message)) => Err(MistError::Signaling(message)),
    }
}

async fn fetch_relay_list(url: &str) -> Result<String> {
    timeout(FETCH_TIMEOUT, fetch_relay_list_inner(url))
        .await
        .map_err(|_| MistError::Network("Nostr relay list fetch timed out".to_string()))?
}

async fn fetch_relay_list_inner(url: &str) -> Result<String> {
    let url = Url::parse(url)
        .map_err(|err| MistError::Config(format!("invalid Nostr relay list URL: {err}")))?;
    let host = url
        .host_str()
        .ok_or_else(|| MistError::Config("Nostr relay list URL is missing host".to_string()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| MistError::Config("unsupported Nostr relay list URL scheme".to_string()))?;
    let stream = crate::proxy::connect(url.scheme() == "https", host, port).await?;

    match url.scheme() {
        "http" => http::get(stream, &url).await,
        "https" => {
            let connector = native_tls::TlsConnector::new()
                .map(TlsConnector::from)
                .map_err(|err| MistError::Network(format!("TLS setup failed: {err}")))?;
            let stream = connector
                .connect(host, stream)
                .await
                .map_err(|err| MistError::Network(format!("TLS connect failed: {err}")))?;
            http::get(stream, &url).await
        }
        scheme => Err(MistError::Config(format!(
            "unsupported Nostr relay list URL scheme: {scheme}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{fetch_relay_list, resolve_listed_relays};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn fetches_relay_list_from_local_http_fixture() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut byte = [0u8; 1];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n[\"ws://127.0.0.1:7778\"]",
                )
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        });

        let json = fetch_relay_list(&format!("http://{addr}/relays.json"))
            .await
            .unwrap();

        server.await.unwrap();
        assert_eq!(json, r#"["ws://127.0.0.1:7778"]"#);
    }

    async fn serve_once(body: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut byte = [0u8; 1];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            socket.write_all(body).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        (format!("http://{addr}/relays.json"), server)
    }

    #[tokio::test]
    async fn unreachable_relay_list_reuses_last_good_list() {
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n[\"ws://127.0.0.1:7779\"]",
        )
        .await;
        let fetched = fetch_relay_list(&url).await.map_err(|err| err.to_string());
        server.await.unwrap();
        let relays = resolve_listed_relays(vec![], &url, fetched).unwrap();
        assert_eq!(relays, ["ws://127.0.0.1:7779"]);

        // The listener is gone, so the second fetch is refused.
        let fetched = fetch_relay_list(&url).await.map_err(|err| err.to_string());
        assert!(fetched.is_err());
        let relays = resolve_listed_relays(vec![], &url, fetched).unwrap();
        assert_eq!(relays, ["ws://127.0.0.1:7779"]);
    }

    #[tokio::test]
    async fn invalid_chunk_length_falls_back_to_inline_relays() {
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nffffffffffffffff\r\n[]\r\n",
        )
        .await;
        let fetched = fetch_relay_list(&url).await.map_err(|err| err.to_string());
        server.await.unwrap();
        assert!(fetched.is_err());
        let inline = vec!["ws://127.0.0.1:7780".to_string()];
        let relays = resolve_listed_relays(inline.clone(), &url, fetched).unwrap();
        assert_eq!(relays, inline);
    }

    #[tokio::test]
    async fn unreachable_relay_list_without_relays_explains_the_fix() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/relays.json", listener.local_addr().unwrap());
        drop(listener);
        let fetched = fetch_relay_list(&url).await.map_err(|err| err.to_string());
        let message = resolve_listed_relays(vec![], &url, fetched)
            .unwrap_err()
            .to_string();
        assert!(message.contains(&url), "{message}");
        assert!(message.contains("signaling.nostr.relays"), "{message}");
    }
}
