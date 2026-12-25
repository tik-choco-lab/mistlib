//! Key-bound node IDs over real WebRTC and ICE+QUIC links, with the signaling
//! wrappers the engine uses.
use super::*;
use crate::transports::ice_quic::IceQuicConfig;
use ed25519_dalek::{Signer, SigningKey};
use mistlib_core::config::Config;
use mistlib_core::node_identity::{NodeIdentity, NodeSigner};
use mistlib_core::overlay::node_store::NodeStore;
use mistlib_core::overlay::{ActionHandler, OverlayRouter, OverlayTransport};
use mistlib_core::signaling::{RoutedSignaler, RoutedSignalingHandler, Signaler, SignalingRoute};
use mistlib_core::transport::NetworkEvent;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;

const ROOM: &str = "room";

struct DummySigner(SigningKey);
#[async_trait]
impl NodeSigner for DummySigner {
    async fn sign(&self, message: &[u8]) -> Result<[u8; 64]> {
        Ok(self.0.sign(message).to_bytes())
    }
}

fn identity(seed: u8) -> Arc<NodeIdentity> {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let public_key = key.verifying_key().to_bytes();
    Arc::new(NodeIdentity::new(&public_key, Arc::new(DummySigner(key))).unwrap())
}

struct NoActions;
impl ActionHandler for NoActions {
    fn handle_action(&self, _: mistlib_core::action::OverlayAction) {}
}

/// Stands in for a relay without sender checks (WebSocket signaling).
struct Relay(mpsc::UnboundedSender<MessageContent>);
#[async_trait]
impl Signaler for Relay {
    async fn send_signaling(&self, _: &NodeId, message: MessageContent) -> Result<()> {
        let _ = self.0.send(message);
        Ok(())
    }
    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

struct Inbox(mpsc::UnboundedSender<NetworkEvent>);
impl NetworkEventHandler for Inbox {
    fn on_event(&self, event: NetworkEvent) {
        let _ = self.0.send(event);
    }
}

struct Node {
    id: NodeId,
    links: Arc<LinkSelector>,
    handler: Arc<RoutedSignalingHandler>,
    outgoing: mpsc::UnboundedReceiver<MessageContent>,
    inbox: mpsc::UnboundedReceiver<NetworkEvent>,
}

async fn node(id: NodeId, peer: &NodeId, key: Option<Arc<NodeIdentity>>, quic: bool) -> Node {
    let (relay, outgoing) = mpsc::unbounded_channel();
    let overlay = Arc::new(OverlayTransport {
        router: Arc::new(OverlayRouter::new(
            &Config::new_default(),
            Arc::new(Mutex::new(NodeStore::new())),
            id.clone(),
        )),
        action_handler: Arc::new(NoActions),
    });
    let signaler = Arc::new(
        RoutedSignaler::new(Arc::new(Relay(relay)), overlay).with_node_identity(
            ROOM.into(),
            id.clone(),
            key,
        ),
    );
    signaler.remember_route(peer, SignalingRoute::WebSocket);
    let webrtc = Arc::new(WebRtcTransport::new(signaler.clone(), id.clone()));
    webrtc.set_room_id(ROOM.into());
    let links = if quic {
        let peers = IceQuicPeers::new(
            id.clone(),
            ROOM.into(),
            signaler.clone(),
            IceQuicConfig {
                loopback_only: true,
                ..Default::default()
            },
            &webrtc,
        );
        LinkSelector::with_local_caps(webrtc, LOCAL_CAPS_ICE_QUIC).with_ice_quic(peers)
    } else {
        LinkSelector::new(webrtc)
    };
    let links = Arc::new(links);
    if quic {
        links.links.learn_remote_caps(peer, LOCAL_CAPS_ICE_QUIC);
    }
    let (tx, inbox) = mpsc::unbounded_channel();
    links.start(Arc::new(Inbox(tx))).await.unwrap();
    Node {
        id,
        handler: Arc::new(RoutedSignalingHandler::new(
            signaler,
            links.clone(),
            SignalingRoute::WebSocket,
        )),
        links,
        outgoing,
        inbox,
    }
}

fn deliver(from: &mut Node, to: &Node) {
    let (_, closed) = mpsc::unbounded_channel();
    let mut outgoing = std::mem::replace(&mut from.outgoing, closed);
    let handler = to.handler.clone();
    tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            let _ = handler.handle_message(message).await;
        }
    });
}

/// Lets `claimant` and `victim` negotiate and reports whether a link came up on
/// the victim's side within `wait`.
async fn links_up(claimant: &mut Node, victim: &mut Node, wait: Duration) -> bool {
    deliver(claimant, victim);
    deliver(victim, claimant);
    let _ = claimant.links.connect(&victim.id).await;
    let _ = victim.links.connect(&claimant.id).await;
    let deadline = tokio::time::Instant::now() + wait;
    while victim.links.get_connection_state(&claimant.id) != ConnectionState::Connected {
        if tokio::time::Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// The lower ID makes the offer, so the two victims cover a claim made in an
/// offer (`zed`) and one made in an answer (`bob`).
async fn check(victim: &str, quic: bool) {
    let alice = identity(1);
    let (id, victim_id) = (alice.node_id(), NodeId(victim.into()));

    let mut genuine = node(id.clone(), &victim_id, Some(alice), quic).await;
    let mut victim = node(victim_id.clone(), &id, None, quic).await;
    assert!(links_up(&mut genuine, &mut victim, Duration::from_secs(20)).await);
    let kind = victim.links.link_for(&id);
    assert_eq!(matches!(kind, Link::IceQuic(_)), quic);
    victim
        .links
        .send(
            &id,
            Bytes::from_static(b"hi"),
            DeliveryMethod::ReliableOrdered,
        )
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), genuine.inbox.recv());
    assert_eq!(event.await.unwrap().unwrap().from, victim_id);

    // Someone else announces Alice's ID, without her key.
    let mut thief = node(id.clone(), &victim_id, None, quic).await;
    let mut victim = node(victim_id, &id, None, quic).await;
    assert!(!links_up(&mut thief, &mut victim, Duration::from_secs(3)).await);
    assert!(victim.inbox.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_offerer_needs_the_key_of_its_id() {
    check("zed", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_answerer_needs_the_key_of_its_id() {
    check("bob", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ice_quic_offerer_needs_the_key_of_its_id() {
    check("zed", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ice_quic_answerer_needs_the_key_of_its_id() {
    check("bob", true).await;
}
