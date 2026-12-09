//! End-to-end coverage, over real WebRTC connections, for a peer that restarts
//! under the same `NodeId` (e.g. a CLI or app with a fixed node id).
//!
//! Each node is a `WebRtcTransport` plus its own `OverlayRouter`; ordered
//! application messages are stamped by `OverlayRouter::wrap_data` and every
//! inbound envelope goes through `reorder_inbound`, the same path the engine
//! uses (`engine/network.rs`). A message only counts as delivered when
//! `reorder_inbound` returns it.
//!
//! The restarted process starts with fresh sequence state, while the surviving
//! node still holds the old session's counters. Recovery must not depend on who
//! speaks first after the reconnect, nor on whether the surviving node noticed
//! the teardown before the peer came back: every message must be delivered on
//! arrival (not held until the 8s reorder gap timeout), and the two sides must
//! not keep resetting each other's streams (every message stuck at seq 1).
use super::disconnect::wait_for_state;
use super::*;
use mistlib_core::config::Config;
use mistlib_core::overlay::node_store::NodeStore;
use mistlib_core::overlay::OverlayRouter;
use mistlib_core::signaling::{MessageContent, SignalingData, SignalingHandler, SignalingType};
use mistlib_core::transport::{NetworkEvent, NetworkEventHandler, Transport};
use mistlib_core::types::{ConnectionState, DeliveryMethod, NodeId};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// Far below the 8s `REORDER_GAP_TIMEOUT`: a message held in the reorder
/// buffer shows up as a timeout here rather than as a late delivery.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// (seq, number of messages `reorder_inbound` released for this arrival)
type Arrival = (u64, usize);

struct RouterInbox {
    router: Arc<OverlayRouter>,
    tx: mpsc::UnboundedSender<Arrival>,
}

impl NetworkEventHandler for RouterInbox {
    fn on_event(&self, event: NetworkEvent) {
        let Ok(envelope) = mistlib_core::overlay::wire::deserialize::<
            mistlib_core::overlay::OverlayEnvelope,
        >(&event.data) else {
            return;
        };
        let delivered = self
            .router
            .reorder_inbound(&envelope.from, envelope.seq, envelope.content);
        let _ = self.tx.send((envelope.seq, delivered.len()));
    }
}

struct Node {
    id: NodeId,
    transport: Arc<WebRtcTransport>,
    router: Arc<OverlayRouter>,
    inbox: mpsc::UnboundedReceiver<Arrival>,
    /// Stops forwarding this node's outgoing signaling once it "dies".
    alive: Arc<AtomicBool>,
}

impl Node {
    /// Like the engine's overlay tick: feed the transport snapshot to the router.
    fn sync(&self) {
        self.router
            .sync_connection_states(&self.transport.get_active_connection_states());
    }
}

/// Signaling destination that can be repointed at a restarted process.
type Slot = Arc<Mutex<Option<Arc<WebRtcTransport>>>>;

fn spawn_signaling_route(mut rx: mpsc::UnboundedReceiver<MessageContent>, dest: Slot) {
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let target = dest.lock().unwrap().clone();
            if let Some(target) = target {
                let _ = target.handle_message(msg).await;
            }
        }
    });
}

struct SlotSignaler {
    tx: mpsc::UnboundedSender<MessageContent>,
    alive: Arc<AtomicBool>,
}

#[async_trait]
impl Signaler for SlotSignaler {
    async fn send_signaling(&self, _to: &NodeId, msg: MessageContent) -> MistResult<()> {
        if self.alive.load(Ordering::SeqCst) {
            let _ = self.tx.send(msg);
        }
        Ok(())
    }

    async fn close(&self) -> MistResult<()> {
        Ok(())
    }
}

/// Builds a node whose signaling is delivered to whatever transport `peer` holds.
async fn spawn_node(id: &str, peer: Slot) -> Node {
    let id = NodeId(id.to_string());
    let alive = Arc::new(AtomicBool::new(true));
    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
    spawn_signaling_route(sig_rx, peer);
    let transport = Arc::new(WebRtcTransport::new(
        Arc::new(SlotSignaler {
            tx: sig_tx,
            alive: alive.clone(),
        }),
        id.clone(),
    ));
    let router = Arc::new(OverlayRouter::new(
        &Config::default(),
        Arc::new(Mutex::new(NodeStore::new())),
        id.clone(),
    ));
    let (tx, inbox) = mpsc::unbounded_channel();
    transport
        .start(Arc::new(RouterInbox {
            router: router.clone(),
            tx,
        }))
        .await
        .unwrap();
    Node {
        id,
        transport,
        router,
        inbox,
        alive,
    }
}

async fn connect(from: &Node, to: &Node) {
    from.transport
        .connect(&to.id)
        .await
        .expect("connect should not fail");
    assert!(
        wait_for_state(&from.transport, &to.id, ConnectionState::Connected, 10_000).await,
        "{} did not reach Connected toward {}",
        from.id,
        to.id
    );
    assert!(
        wait_for_state(&to.transport, &from.id, ConnectionState::Connected, 10_000).await,
        "{} did not reach Connected toward {}",
        to.id,
        from.id
    );
    from.sync();
    to.sync();
}

/// Sends one ordered message `from -> to` and returns its seq, asserting that
/// the receiver's reorder buffer releases it on arrival.
async fn send_ordered(from: &Node, to: &mut Node) -> u64 {
    let mistlib_core::action::OverlayAction::SendMessage { data, method, .. } =
        from.router.wrap_data(
            &to.id,
            bytes::Bytes::from_static(b"msg"),
            DeliveryMethod::ReliableOrdered,
        )
    else {
        panic!("wrap_data must produce SendMessage");
    };
    from.transport
        .send(&to.id, data, method)
        .await
        .expect("send over a connected peer must succeed");
    let (seq, delivered) = tokio::time::timeout(DELIVERY_TIMEOUT, to.inbox.recv())
        .await
        .unwrap_or_else(|_| panic!("{} -> {}: message never arrived", from.id, to.id))
        .expect("inbox closed");
    assert_eq!(
        delivered, 1,
        "{} -> {} seq {seq}: held in the receiver's reorder buffer instead of delivered",
        from.id, to.id
    );
    seq
}

/// Alternating request/response rounds; returns the last seq each way.
async fn rounds(first: &mut Node, second: &mut Node, count: usize) -> (u64, u64) {
    let mut last = (0, 0);
    for _ in 0..count {
        last.0 = send_ordered(first, second).await;
        last.1 = send_ordered(second, first).await;
    }
    last
}

#[derive(Clone, Copy)]
enum Scenario {
    /// The survivor notices the teardown; it speaks first after the reconnect.
    SurvivorSpeaksAfterTeardown,
    /// The survivor notices the teardown; the restarted peer speaks first.
    PeerSpeaksAfterTeardown,
    /// The survivor never sees the link down (teardown and reconnect fall
    /// between two overlay ticks); the restarted peer speaks first.
    PeerSpeaksTeardownUnseen,
}

async fn run(scenario: Scenario) {
    let slot_a: Slot = Arc::new(Mutex::new(None));
    let slot_b: Slot = Arc::new(Mutex::new(None));
    let mut a = spawn_node("survivor", slot_b.clone()).await;
    let mut b = spawn_node("restarting", slot_a.clone()).await;
    *slot_a.lock().unwrap() = Some(a.transport.clone());
    *slot_b.lock().unwrap() = Some(b.transport.clone());

    connect(&a, &b).await;
    let (ab, ba) = rounds(&mut a, &mut b, 3).await;
    assert_eq!(
        (ab, ba),
        (3, 3),
        "sanity: one stream each way before restart"
    );

    // B's process dies abruptly: it stops signaling and its signaling inbox
    // now belongs to the new process. A learns of the restart through the
    // `Rejoin` the signaling layer injects ahead of the new process' offer.
    b.alive.store(false, Ordering::SeqCst);
    let mut b2 = spawn_node("restarting", slot_a.clone()).await;
    *slot_b.lock().unwrap() = Some(b2.transport.clone());
    a.transport
        .handle_message(MessageContent::Data(SignalingData {
            sender_id: b2.id.clone(),
            receiver_id: a.id.clone(),
            room_id: String::new(),
            data: "restart".to_string(),
            signaling_type: SignalingType::Rejoin,
        }))
        .await
        .expect("Rejoin handling must not fail");
    assert_ne!(
        a.transport.get_connection_state(&b2.id),
        ConnectionState::Connected,
        "Rejoin must tear down the stale session"
    );
    let _ = b.transport.disconnect(&a.id).await;

    match scenario {
        Scenario::SurvivorSpeaksAfterTeardown | Scenario::PeerSpeaksAfterTeardown => a.sync(),
        Scenario::PeerSpeaksTeardownUnseen => {}
    }

    connect(&b2, &a).await;
    let (first_way, second_way) = match scenario {
        Scenario::SurvivorSpeaksAfterTeardown => rounds(&mut a, &mut b2, 6).await,
        Scenario::PeerSpeaksAfterTeardown | Scenario::PeerSpeaksTeardownUnseen => {
            let (b_to_a, a_to_b) = rounds(&mut b2, &mut a, 6).await;
            (a_to_b, b_to_a)
        }
    };
    // Each direction settles on one new stream: 6 messages => seq 6. A
    // perpetual reset ping-pong would leave every message at seq 1.
    assert_eq!(first_way, 6, "survivor -> restarted stream did not settle");
    assert_eq!(second_way, 6, "restarted -> survivor stream did not settle");

    let _ = a.transport.disconnect(&b2.id).await;
    let _ = b2.transport.disconnect(&a.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarted_peer_recovers_when_survivor_speaks_first() {
    run(Scenario::SurvivorSpeaksAfterTeardown).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarted_peer_recovers_when_it_speaks_first() {
    run(Scenario::PeerSpeaksAfterTeardown).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarted_peer_recovers_when_survivor_missed_the_teardown() {
    run(Scenario::PeerSpeaksTeardownUnseen).await;
}
