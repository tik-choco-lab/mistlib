//! In-memory network of `PeerRelay` nodes with controllable direct links,
//! a tap on every frame, and hooks to stall or tamper with traffic.
use crate::config::PeerRelayConfig;
use crate::error::{MistError, Result};
use crate::runtime::{AsyncRuntime, BoxTask};
use crate::transport::peer_relay::wire::{self, Frame};
use crate::transport::peer_relay::{PeerRelay, PeerRelayHost, PeerRelayTimings};
use crate::transport::NetworkEvent;
use crate::types::{ConnectionState, DeliveryMethod, NodeId};
use async_trait::async_trait;
use bytes::Bytes;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use web_time::{Duration, Instant};

pub const MAX_MSG: usize = 4096;

struct LiveGuard(Arc<AtomicUsize>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts live spawned tasks so tests can check that `close()` ends them.
#[derive(Default)]
pub struct TestRuntime {
    pub live: Arc<AtomicUsize>,
}

#[async_trait]
impl AsyncRuntime for TestRuntime {
    fn spawn(&self, future: BoxTask) {
        self.live.fetch_add(1, Ordering::SeqCst);
        let guard = LiveGuard(self.live.clone());
        tokio::spawn(async move {
            let _guard = guard;
            future.await;
        });
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

pub type Tamper = Box<dyn FnMut(&NodeId, &NodeId, Bytes) -> Option<Bytes> + Send>;

#[derive(Default)]
pub struct Net {
    nodes: Mutex<HashMap<NodeId, Arc<Node>>>,
    links: Mutex<HashMap<(NodeId, NodeId), ConnectionState>>,
    /// Sends to these destinations stall until removed.
    pub blocked: Mutex<HashSet<NodeId>>,
    pub tamper: Mutex<Option<Tamper>>,
    /// Every delivered frame: (from, to, bytes).
    pub tap: Mutex<Vec<(NodeId, NodeId, Bytes)>>,
}

fn key(a: &NodeId, b: &NodeId) -> (NodeId, NodeId) {
    if a.0 <= b.0 {
        (a.clone(), b.clone())
    } else {
        (b.clone(), a.clone())
    }
}

impl Net {
    fn state(&self, a: &NodeId, b: &NodeId) -> ConnectionState {
        self.links
            .lock()
            .unwrap()
            .get(&key(a, b))
            .copied()
            .unwrap_or(ConnectionState::Disconnected)
    }

    fn states_of(&self, node: &NodeId) -> Vec<(NodeId, ConnectionState)> {
        self.links
            .lock()
            .unwrap()
            .iter()
            .filter_map(|((x, y), s)| {
                if x == node {
                    Some((y.clone(), *s))
                } else if y == node {
                    Some((x.clone(), *s))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Direct-link delivery; synchronous into the receiver, so per-link order holds.
    pub async fn send(&self, from: &NodeId, to: &NodeId, data: Bytes) -> Result<()> {
        while self.blocked.lock().unwrap().contains(to) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if self.state(from, to) != ConnectionState::Connected {
            return Err(MistError::Network("link down".into()));
        }
        let data = match self.tamper.lock().unwrap().as_mut() {
            Some(tamper) => match tamper(from, to, data) {
                Some(data) => data,
                None => return Ok(()),
            },
            None => data,
        };
        self.tap
            .lock()
            .unwrap()
            .push((from.clone(), to.clone(), data.clone()));
        let node = self.nodes.lock().unwrap().get(to).cloned();
        if let Some(node) = node {
            node.receive(NetworkEvent {
                from: from.clone(),
                data,
            });
        }
        Ok(())
    }
}

/// What this node knows about every peer's signaling key.
#[derive(Default)]
pub enum Key {
    #[default]
    Known,
    Stale,
    Missing,
}

pub struct Node {
    pub id: NodeId,
    net: Weak<Net>,
    relay: OnceLock<PeerRelay>,
    /// (from, data, came through the relay link)
    pub delivered: Mutex<Vec<(NodeId, Bytes, bool)>>,
    pub events: Mutex<Vec<String>>,
    pub retries: AtomicUsize,
    pub key: Mutex<Key>,
}

impl Node {
    pub fn receive(&self, event: NetworkEvent) {
        if self.relay().on_network_event(&event) {
            return;
        }
        self.delivered
            .lock()
            .unwrap()
            .push((event.from, event.data, false));
    }

    pub fn relay(&self) -> &PeerRelay {
        self.relay.get().expect("relay installed")
    }
}

pub fn pair_secret(a: &NodeId, b: &NodeId) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let (x, y) = if a.0 <= b.0 { (a, b) } else { (b, a) };
    Sha256::digest(format!("{}\0{}", x.0, y.0)).into()
}

#[async_trait]
impl PeerRelayHost for Node {
    fn direct_states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.net
            .upgrade()
            .map(|net| net.states_of(&self.id))
            .unwrap_or_default()
    }

    fn direct_state(&self, node: &NodeId) -> ConnectionState {
        self.net
            .upgrade()
            .map_or(ConnectionState::Disconnected, |net| {
                net.state(&self.id, node)
            })
    }

    async fn send_direct(&self, node: &NodeId, data: Bytes, _method: DeliveryMethod) -> Result<()> {
        let net = self
            .net
            .upgrade()
            .ok_or_else(|| MistError::Network("net gone".into()))?;
        net.send(&self.id, node, data).await
    }

    async fn link_secret(&self, node: &NodeId) -> Option<[u8; 32]> {
        match *self.key.lock().unwrap() {
            Key::Known => Some(pair_secret(&self.id, node)),
            Key::Stale => Some([7; 32]),
            Key::Missing => None,
        }
    }

    async fn resolve_key(&self, _node: &NodeId) {
        *self.key.lock().unwrap() = Key::Known;
    }

    fn deliver(&self, event: NetworkEvent) {
        self.delivered
            .lock()
            .unwrap()
            .push((event.from, event.data, true));
    }

    fn peer_up(&self, node: NodeId) {
        self.events.lock().unwrap().push(format!("up:{}", node.0));
    }

    fn retry_direct(&self, _node: NodeId) {
        self.retries.fetch_add(1, Ordering::SeqCst);
    }

    fn peer_down(&self, node: NodeId) {
        self.events.lock().unwrap().push(format!("down:{}", node.0));
    }
}

pub fn id(name: &str) -> NodeId {
    NodeId(name.to_string())
}

pub fn endpoint() -> PeerRelayConfig {
    PeerRelayConfig::default()
}

pub fn relay_cfg() -> PeerRelayConfig {
    PeerRelayConfig {
        serve: true,
        ..PeerRelayConfig::default()
    }
}

pub fn timings() -> PeerRelayTimings {
    PeerRelayTimings {
        tick: Duration::from_millis(10),
        fallback_delay: Duration::from_millis(100),
        glare_wait: Duration::from_millis(100),
        grace: Duration::from_millis(400),
        relay_cooldown: Duration::from_secs(2),
        drain: Duration::from_millis(300),
        open_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(10),
        keepalive: Duration::from_secs(1),
        advert_interval: Duration::from_millis(200),
        advert_min_gap: Duration::from_millis(20),
        ack_delay: Duration::from_millis(5),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        want_ttl: Duration::from_secs(10),
        direct_retry_min: Duration::from_millis(100),
        direct_retry_max: Duration::from_millis(200),
        window_bytes: 512 * 1024,
    }
}

pub struct World {
    pub net: Arc<Net>,
    pub rt: Arc<TestRuntime>,
    nodes: HashMap<String, Arc<Node>>,
}

impl World {
    pub fn new(specs: &[(&str, PeerRelayConfig)], timings: PeerRelayTimings) -> Self {
        let net = Arc::new(Net::default());
        let rt = Arc::new(TestRuntime::default());
        let mut nodes = HashMap::new();
        for (name, cfg) in specs {
            let node = Arc::new(Node {
                id: id(name),
                net: Arc::downgrade(&net),
                relay: OnceLock::new(),
                delivered: Mutex::default(),
                events: Mutex::default(),
                retries: AtomicUsize::new(0),
                key: Mutex::default(),
            });
            let host: Arc<dyn PeerRelayHost> = node.clone();
            let runtime: Arc<dyn AsyncRuntime> = rt.clone();
            let relay = PeerRelay::new_with_timings(
                id(name),
                cfg.clone(),
                timings.clone(),
                8,
                MAX_MSG,
                runtime,
                Arc::downgrade(&host),
            );
            assert!(node.relay.set(relay.clone()).is_ok());
            relay.start();
            net.nodes.lock().unwrap().insert(id(name), node.clone());
            nodes.insert(name.to_string(), node);
        }
        Self { net, rt, nodes }
    }

    /// Endpoints `a` and `b` whose direct link failed, plus serving relays
    /// directly connected to both.
    pub fn triangle(relays: &[&str], timings: PeerRelayTimings) -> Self {
        let mut specs = vec![("a", endpoint()), ("b", endpoint())];
        specs.extend(relays.iter().map(|r| (*r, relay_cfg())));
        let world = Self::new(&specs, timings);
        world.link("a", "b", ConnectionState::Failed);
        for r in relays {
            world.link("a", r, ConnectionState::Connected);
            world.link("b", r, ConnectionState::Connected);
        }
        world
    }

    pub fn node(&self, name: &str) -> &Arc<Node> {
        &self.nodes[name]
    }

    pub fn relay(&self, name: &str) -> &PeerRelay {
        self.node(name).relay()
    }

    pub fn link(&self, a: &str, b: &str, state: ConnectionState) {
        self.net
            .links
            .lock()
            .unwrap()
            .insert(key(&id(a), &id(b)), state);
    }

    pub fn want(&self, a: &str, b: &str) {
        self.relay(a).note_connect(&id(b));
    }

    pub fn events(&self, name: &str) -> Vec<String> {
        self.node(name).events.lock().unwrap().clone()
    }

    pub fn has_event(&self, name: &str, event: &str) -> bool {
        self.events(name).iter().any(|e| e == event)
    }

    /// Payloads `node` received from `from` through the relay link.
    pub fn relayed(&self, node: &str, from: &str) -> Vec<Bytes> {
        self.delivered(node, from, Some(true))
    }

    pub fn delivered(&self, node: &str, from: &str, via_relay: Option<bool>) -> Vec<Bytes> {
        self.node(node)
            .delivered
            .lock()
            .unwrap()
            .iter()
            .filter(|(f, _, relayed)| f.0 == from && via_relay.is_none_or(|v| v == *relayed))
            .map(|(_, data, _)| data.clone())
            .collect()
    }

    pub fn frames(&self, from: &str, to: &str) -> Vec<(Bytes, Frame)> {
        self.net
            .tap
            .lock()
            .unwrap()
            .iter()
            .filter(|(f, t, _)| f.0 == from && t.0 == to)
            .filter_map(|(_, _, data)| Some((data.clone(), wire::decode(data)?)))
            .collect()
    }

    pub fn closes(&self, from: &str, to: &str) -> Vec<u64> {
        self.frames(from, to)
            .into_iter()
            .filter_map(|(_, frame)| match frame {
                Frame::Close { circuit, .. } => Some(circuit),
                _ => None,
            })
            .collect()
    }

    /// Circuit id of the first Data frame `from` sent to `to`.
    pub fn data_circuit(&self, from: &str, to: &str) -> u64 {
        self.frames(from, to)
            .into_iter()
            .find_map(|(_, frame)| match frame {
                Frame::Data { circuit, .. } => Some(circuit),
                _ => None,
            })
            .expect("a data frame was sent")
    }

    pub fn advertised(&self, relay: &str, to: &str, peer: &str) -> bool {
        self.frames(relay, to).into_iter().any(|(_, frame)| {
            matches!(frame, Frame::Advert { registered: true, peers, .. } if peers.contains(&id(peer)))
        })
    }

    pub async fn wait_covered(&self, relays: &[&str]) {
        for r in relays {
            let ok = wait_until(2000, || {
                self.advertised(r, "a", "b") && self.advertised(r, "b", "a")
            })
            .await;
            assert!(ok, "relay {r} never advertised the pair");
        }
    }

    pub async fn establish(&self, a: &str, b: &str) {
        self.want(a, b);
        self.want(b, a);
        let up = wait_until(3000, || {
            self.has_event(a, &format!("up:{b}")) && self.has_event(b, &format!("up:{a}"))
        })
        .await;
        assert!(up, "relay link {a}<->{b} never came up");
    }

    /// What a link layer does: the relay link when it carries the peer,
    /// otherwise the direct link.
    pub async fn send(&self, from: &str, to: &str, data: Bytes) {
        let relay = self.relay(from);
        if relay.carries(&id(to)) {
            relay
                .enqueue(&id(to), data, DeliveryMethod::ReliableOrdered)
                .await
                .unwrap();
        } else {
            self.net.send(&id(from), &id(to), data).await.unwrap();
        }
    }

    pub fn close_all(&self) {
        for node in self.nodes.values() {
            node.relay().close();
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.close_all();
    }
}

pub async fn wait_until(timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if cond() {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// `m000123:` followed by padding up to `len`.
pub fn msg(i: u32, len: usize) -> Bytes {
    let mut data = format!("m{i:06}:").into_bytes();
    data.resize(len.max(data.len()), b'.');
    Bytes::from(data)
}

pub fn indices(messages: &[Bytes]) -> Vec<u32> {
    messages
        .iter()
        .filter_map(|m| std::str::from_utf8(m.get(1..7)?).ok()?.parse().ok())
        .collect()
}

pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}
