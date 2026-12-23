use async_trait::async_trait;
pub use mistlib_core::signaling::*;
use mistlib_core::types::SessionReestablishedHook;
use std::sync::Arc;
use tokio::sync::mpsc;

pub mod nostr;
pub mod ws;
pub use nostr::NostrSignaler;
pub use ws::WebSocketSignaler;

pub enum BootstrapSignaler {
    WebSocket(Arc<WebSocketSignaler>),
    Nostr(Arc<NostrSignaler>),
}

impl BootstrapSignaler {
    /// `background` marks a join retried after its failure was reported: Nostr
    /// then tries each relay once instead of using the initial retry burst.
    pub async fn connect(
        &self,
        incoming_tx: mpsc::Sender<MessageContent>,
        background: bool,
    ) -> crate::error::Result<()> {
        match self {
            Self::WebSocket(signaler) => signaler.connect(incoming_tx).await,
            Self::Nostr(signaler) if background => signaler.connect_once(incoming_tx).await,
            Self::Nostr(signaler) => signaler.connect(incoming_tx).await,
        }
    }
}

#[async_trait]
impl Signaler for BootstrapSignaler {
    fn protocols(&self) -> Option<&mistlib_core::protocol::PeerProtocols> {
        match self {
            Self::WebSocket(_) => None,
            Self::Nostr(signaler) => signaler.protocols(),
        }
    }

    async fn send_signaling(
        &self,
        to: &mistlib_core::types::NodeId,
        msg: MessageContent,
    ) -> mistlib_core::error::Result<()> {
        match self {
            Self::WebSocket(signaler) => signaler.send_signaling(to, msg).await,
            Self::Nostr(signaler) => signaler.send_signaling(to, msg).await,
        }
    }

    fn note_peer_connected(&self, peer: &mistlib_core::types::NodeId) {
        match self {
            Self::WebSocket(s) => s.note_peer_connected(peer),
            Self::Nostr(s) => s.note_peer_connected(peer),
        }
    }

    async fn peer_retry_token(&self, peer: &mistlib_core::types::NodeId) -> Option<String> {
        match self {
            Self::WebSocket(s) => s.peer_retry_token(peer).await,
            Self::Nostr(s) => s.peer_retry_token(peer).await,
        }
    }
    async fn retry_peer(
        &self,
        peer: &mistlib_core::types::NodeId,
    ) -> mistlib_core::error::Result<()> {
        match self {
            Self::WebSocket(s) => s.retry_peer(peer).await,
            Self::Nostr(s) => s.retry_peer(peer).await,
        }
    }

    fn end_connection_attempt(&self, peer: &mistlib_core::types::NodeId) {
        match self {
            Self::WebSocket(s) => s.end_connection_attempt(peer),
            Self::Nostr(s) => s.end_connection_attempt(peer),
        }
    }

    async fn note_peer_alive(&self, peer: &mistlib_core::types::NodeId) {
        match self {
            Self::WebSocket(signaler) => signaler.note_peer_alive(peer).await,
            Self::Nostr(signaler) => signaler.note_peer_alive(peer).await,
        }
    }

    async fn note_peer_disconnected(&self, peer: &mistlib_core::types::NodeId) {
        match self {
            Self::WebSocket(signaler) => signaler.note_peer_disconnected(peer).await,
            Self::Nostr(signaler) => signaler.note_peer_disconnected(peer).await,
        }
    }

    async fn maintain_bootstrap(&self, connected_peers: usize) {
        match self {
            Self::WebSocket(signaler) => signaler.maintain_bootstrap(connected_peers).await,
            Self::Nostr(signaler) => signaler.maintain_bootstrap(connected_peers).await,
        }
    }

    async fn peer_link_secret(&self, peer: &mistlib_core::types::NodeId) -> Option<[u8; 32]> {
        match self {
            Self::WebSocket(signaler) => signaler.peer_link_secret(peer).await,
            Self::Nostr(signaler) => signaler.peer_link_secret(peer).await,
        }
    }

    async fn resolve_peer_key(&self, peer: &mistlib_core::types::NodeId) {
        match self {
            Self::WebSocket(signaler) => signaler.resolve_peer_key(peer).await,
            Self::Nostr(signaler) => signaler.resolve_peer_key(peer).await,
        }
    }

    async fn request_discovery_keys(&self, preferred: &[u64]) {
        if let Self::Nostr(signaler) = self {
            signaler.request_discovery_keys(preferred).await;
        }
    }

    async fn reset_session_with_reason(&self, reason: &str) -> mistlib_core::error::Result<()> {
        match self {
            Self::WebSocket(signaler) => signaler.reset_session_with_reason(reason).await,
            Self::Nostr(signaler) => signaler.reset_session_with_reason(reason).await,
        }
    }

    async fn reset_session(&self) -> mistlib_core::error::Result<()> {
        match self {
            Self::WebSocket(signaler) => signaler.reset_session().await,
            Self::Nostr(signaler) => signaler.reset_session().await,
        }
    }

    fn set_on_session_reestablished(&self, hook: SessionReestablishedHook) {
        match self {
            Self::WebSocket(signaler) => signaler.set_on_session_reestablished(hook),
            Self::Nostr(signaler) => signaler.set_on_session_reestablished(hook),
        }
    }

    async fn close(&self) -> mistlib_core::error::Result<()> {
        match self {
            Self::WebSocket(signaler) => signaler.close().await,
            Self::Nostr(signaler) => signaler.close().await,
        }
    }
}
