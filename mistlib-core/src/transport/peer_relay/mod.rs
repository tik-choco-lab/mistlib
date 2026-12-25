//! SPEC-26 peer relay: two endpoints that cannot connect directly exchange
//! end-to-end sealed frames through a native room member both are directly
//! connected to, or through two such members that are directly connected to
//! each other. One [`PeerRelay`] per room session covers both roles: the
//! endpoint (`peerRelay.use`) and the relay (`peerRelay.serve`).
//!
//! Ownership: the relay holds its host and every task holds the relay only
//! through `Weak`, so dropping the last [`PeerRelay`] handle (or `close()`)
//! ends all tasks; host callbacks run without internal locks held. Host sync
//! methods (`direct_state(s)`, `rtt_ms`) are called with the internal lock
//! held and must not call back into the relay.
use crate::config::PeerRelayConfig;
use crate::error::{MistError, Result};
use crate::overlay::routing_table::SealedPeers;
use crate::runtime::AsyncRuntime;
use crate::transport::peer_route::RelayedRoute;
use crate::transport::send::{closed_send, SendFuture, SendReceipt};
use crate::transport::NetworkEvent;
use crate::types::{ConnectionState, DeliveryMethod, HostSendSync, NodeId};
use async_trait::async_trait;
use bytes::Bytes;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio::sync::{oneshot, Notify};
use web_time::{Duration, Instant};

mod crypto;
mod endpoint;
mod serve;
mod stream;
#[cfg(test)]
mod tests;
mod wire;

pub use wire::{is_relay_frame, PEER_RELAY_NODE_ID};

/// The link layer as seen by the peer relay. Every method concerns direct
/// links only; a peer reached through a relay circuit is never "direct".
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait PeerRelayHost: HostSendSync {
    fn direct_states(&self) -> Vec<(NodeId, ConnectionState)>;
    /// `Disconnected` for unknown peers.
    fn direct_state(&self, node: &NodeId) -> ConnectionState;
    /// Ordered per destination and backpressured; resolves once queued.
    async fn send_direct(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()>;
    /// `Signaler::peer_link_secret`.
    async fn link_secret(&self, node: &NodeId) -> Option<[u8; 32]>;
    /// `Signaler::resolve_peer_key`: the secret was missing or did not match.
    async fn resolve_key(&self, _node: &NodeId) {}
    fn rtt_ms(&self, _node: &NodeId) -> Option<f32> {
        None
    }
    /// A decrypted inner frame, as if received directly from `event.from`.
    fn deliver(&self, event: NetworkEvent);
    /// The relay link made `node` logically connected / disconnected.
    fn peer_up(&self, node: NodeId);
    fn peer_down(&self, node: NodeId);
    /// Start another direct attempt, subject to the link's own retry policy.
    /// The overlay sees a relayed peer as connected and never asks for one.
    fn retry_direct(&self, node: NodeId);
}

/// Protocol timings. Production uses [`PeerRelayTimings::from_config`];
/// tests shorten them.
#[derive(Debug, Clone)]
pub struct PeerRelayTimings {
    pub tick: Duration,
    pub fallback_delay: Duration,
    pub glare_wait: Duration,
    pub grace: Duration,
    pub relay_cooldown: Duration,
    pub drain: Duration,
    pub open_timeout: Duration,
    pub idle_timeout: Duration,
    pub keepalive: Duration,
    pub advert_interval: Duration,
    pub advert_min_gap: Duration,
    pub ack_delay: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    pub want_ttl: Duration,
    pub direct_retry_min: Duration,
    pub direct_retry_max: Duration,
    pub window_bytes: usize,
}

impl PeerRelayTimings {
    pub fn from_config(config: &PeerRelayConfig) -> Self {
        Self {
            tick: Duration::from_millis(500),
            fallback_delay: Duration::from_millis(config.fallback_delay_ms.into()),
            glare_wait: Duration::from_secs(3),
            grace: Duration::from_secs(10),
            relay_cooldown: Duration::from_secs(30),
            drain: Duration::from_secs(5),
            open_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            keepalive: Duration::from_secs(20),
            advert_interval: Duration::from_secs(5),
            advert_min_gap: Duration::from_millis(500),
            ack_delay: Duration::from_millis(20),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            // Outlives the links' retry backoff, so a relay that appears later
            // is used at once.
            want_ttl: Duration::from_secs(600),
            direct_retry_min: Duration::from_secs(15),
            direct_retry_max: Duration::from_secs(120),
            window_bytes: 512 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RelayedPeer {
    pub id: NodeId,
    pub via: NodeId,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PeerRelayStats {
    pub relayed_peers: Vec<RelayedPeer>,
    pub served_circuits: usize,
    pub forwarded_bytes: u64,
    pub dropped_bytes: u64,
    pub rejected_opens: u64,
}

impl PeerRelayStats {
    /// Adds another room session's numbers.
    pub fn merge(&mut self, other: Self) {
        self.relayed_peers.extend(other.relayed_peers);
        self.served_circuits += other.served_circuits;
        self.forwarded_bytes += other.forwarded_bytes;
        self.dropped_bytes += other.dropped_bytes;
        self.rejected_opens += other.rejected_opens;
    }
}

enum Effect {
    Deliver(NetworkEvent),
    Up(NodeId),
    Down(NodeId),
    RetryDirect(NodeId),
    ResolveKey(NodeId),
    /// One-off control frame (already encoded).
    Send(NodeId, Bytes),
    SpawnPump(NodeId, u64),
    SpawnForward(u64, usize, u64),
    AckTimer(NodeId),
    Initiate(NodeId, u64),
    Respond(endpoint::Respond),
}

struct Ctx<'a> {
    pub inner: &'a Inner,
    pub host: &'a dyn PeerRelayHost,
    pub now: Instant,
}

impl Ctx<'_> {
    pub fn direct(&self, node: &NodeId) -> ConnectionState {
        self.host.direct_state(node)
    }
    pub fn encode(&self, frame: &wire::Frame) -> Bytes {
        wire::encode(&self.inner.local, frame)
    }
}

#[derive(Default)]
struct State {
    pub links: HashMap<NodeId, endpoint::PeerLink>,
    pub adverts: HashMap<NodeId, endpoint::AdvertInfo>,
    pub serve: serve::Relay,
    pub tails: HashMap<NodeId, oneshot::Receiver<()>>,
    pub sealed_dirty: bool,
}

struct Inner {
    pub local: NodeId,
    pub cfg: PeerRelayConfig,
    pub t: PeerRelayTimings,
    pub max_connections: usize,
    pub max_message_bytes: usize,
    /// Plaintext bytes per fragment, leaving room for both envelopes.
    pub chunk: usize,
    pub queue_bytes: usize,
    runtime: Arc<dyn AsyncRuntime>,
    host: Weak<dyn PeerRelayHost>,
    state: Mutex<State>,
    pub closed: AtomicBool,
    started: AtomicBool,
    space: Notify,
    sealed: SealedPeers,
}

/// Room for envelope, frame header, record header and GCM tag; ids are
/// bounded by `wire::MAX_ID_LEN`.
const FRAME_OVERHEAD: usize = 384;
const QUEUE_FRAMES: usize = 2048;

/// Handle to one room session's peer relay. Cheap to clone.
#[derive(Clone)]
pub struct PeerRelay {
    inner: Arc<Inner>,
}

/// Reserved queue capacity for one frame; dropping it releases the slot.
pub struct RelayPermit {
    inner: Arc<Inner>,
    peer: NodeId,
    bytes: usize,
    committed: bool,
}

impl PeerRelay {
    pub fn new(
        local: NodeId,
        config: PeerRelayConfig,
        max_connection_count: usize,
        max_message_bytes: usize,
        runtime: Arc<dyn AsyncRuntime>,
        host: Weak<dyn PeerRelayHost>,
    ) -> Self {
        let timings = PeerRelayTimings::from_config(&config);
        Self::new_with_timings(
            local,
            config,
            timings,
            max_connection_count,
            max_message_bytes,
            runtime,
            host,
        )
    }

    pub fn new_with_timings(
        local: NodeId,
        config: PeerRelayConfig,
        timings: PeerRelayTimings,
        max_connection_count: usize,
        max_message_bytes: usize,
        runtime: Arc<dyn AsyncRuntime>,
        host: Weak<dyn PeerRelayHost>,
    ) -> Self {
        let chunk = max_message_bytes.saturating_sub(FRAME_OVERHEAD).max(256);
        Self {
            inner: Arc::new(Inner {
                local,
                queue_bytes: timings.window_bytes + max_message_bytes,
                cfg: config,
                t: timings,
                max_connections: max_connection_count,
                max_message_bytes,
                chunk,
                runtime,
                host,
                state: Mutex::new(State::default()),
                closed: AtomicBool::new(false),
                started: AtomicBool::new(false),
                space: Notify::new(),
                sealed: SealedPeers::default(),
            }),
        }
    }

    /// Spawns the maintenance loop; it ends after `close()` or the last drop.
    pub fn start(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let runtime = self.inner.runtime.clone();
        let tick = self.inner.t.tick;
        self.inner.runtime.spawn(Box::pin(async move {
            loop {
                runtime.sleep(tick).await;
                let Some(inner) = weak.upgrade() else { return };
                if inner.closed.load(Ordering::SeqCst) {
                    return;
                }
                inner.with(|st, ctx, fx| {
                    endpoint::tick(st, ctx, fx);
                    serve::tick(st, ctx, fx);
                });
            }
        }));
    }

    /// Best-effort `Close` for every circuit, fails queued sends and stops
    /// all tasks. No peer_down is emitted: the session is ending.
    pub fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut fx = Vec::new();
        if let Some(host) = self.inner.host.upgrade() {
            let mut guard = self.inner.lock();
            let st = &mut *guard;
            let ctx = Ctx {
                inner: &self.inner,
                host: host.as_ref(),
                now: Instant::now(),
            };
            endpoint::close_all(st, &ctx, &mut fx);
            serve::close_all(st, &ctx, &mut fx);
            st.tails.clear();
        } else {
            *self.inner.lock() = State::default();
        }
        self.inner
            .sealed
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        // Only the final Close frames go out; nothing else is spawned now.
        fx.retain(|e| matches!(e, Effect::Send(..)));
        self.inner.run(fx);
        self.inner.space.notify_waiters();
    }

    /// True when `event` was a peer-relay frame (consumed, even if invalid).
    pub fn on_network_event(&self, event: &NetworkEvent) -> bool {
        if !is_relay_frame(&event.data) {
            return false;
        }
        if self.inner.closed.load(Ordering::SeqCst) {
            return true;
        }
        let Some(frame) = wire::decode(&event.data) else {
            return true;
        };
        self.inner
            .with(|st, ctx, fx| dispatch(st, ctx, &event.from, frame, fx));
        true
    }

    /// The relay link must carry traffic for `peer` right now.
    pub fn carries(&self, peer: &NodeId) -> bool {
        self.inner
            .with(|st, ctx, _| endpoint::carries(st, ctx, peer))
            .unwrap_or(false)
    }

    /// Overlay view: `Connected` while a circuit is up or in failover grace.
    pub fn state(&self, peer: &NodeId) -> Option<ConnectionState> {
        self.inner
            .with(|st, ctx, _| endpoint::logical_state(st, ctx, peer))
            .flatten()
    }

    pub fn states(&self) -> Vec<(NodeId, ConnectionState)> {
        self.inner
            .with(|st, ctx, _| {
                st.links
                    .keys()
                    .filter_map(|p| Some((p.clone(), endpoint::logical_state(st, ctx, p)?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The peers of [`Self::states`] with the relay in use, for diagnostics.
    /// Unlike `stats().relayed_peers`, this leaves out circuits that only
    /// drain behind a connected direct link.
    pub fn routes(&self) -> Vec<RelayedRoute> {
        self.inner
            .with(|st, ctx, _| {
                st.links
                    .iter()
                    .filter(|(p, _)| endpoint::logical_state(st, ctx, p).is_some())
                    .map(|(p, link)| RelayedRoute {
                        id: p.clone(),
                        via: link.circuit.as_ref().map(|c| c.relay.clone()),
                        direct_state: ctx.direct(p),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn message_size_limit(&self, _peer: &NodeId) -> Option<u32> {
        u32::try_from(self.inner.max_message_bytes).ok()
    }

    pub fn check_size(&self, size: usize) -> Result<()> {
        if size > self.inner.max_message_bytes {
            return Err(MistError::MessageTooLarge {
                size,
                limit: self.inner.max_message_bytes as u32,
            });
        }
        Ok(())
    }

    /// FIFO admission without waiting; safe inside the router's sequence
    /// critical section (no await, no re-entry into the router).
    pub fn try_enqueue(&self, peer: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        self.try_reserve(peer, data.len())?
            .commit(data, method)
            .map(drop)
    }

    pub fn try_reserve(&self, peer: &NodeId, bytes: usize) -> Result<RelayPermit> {
        self.inner
            .try_reserve(peer, bytes)?
            .ok_or_else(|| MistError::Internal(format!("peer relay queue full for {peer}")))
    }

    /// Waits for queue capacity. Owned, so it can outlive the caller's borrow.
    pub fn reserve(&self, peer: &NodeId, bytes: usize) -> SendFuture<'static, Result<RelayPermit>> {
        let inner = self.inner.clone();
        let peer = peer.clone();
        Box::pin(async move {
            loop {
                let notified = inner.space.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(permit) = inner.try_reserve(&peer, bytes)? {
                    return Ok(permit);
                }
                notified.await;
            }
        })
    }

    pub async fn enqueue(&self, peer: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        self.reserve(peer, data.len())
            .await?
            .commit(data, method)
            .map(drop)
    }

    /// Resolves when acked (reliable) or written to the relay (unreliable).
    pub async fn send_wait(
        &self,
        peer: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> Result<()> {
        let receipt = self.reserve(peer, data.len()).await?.commit(data, method)?;
        receipt.await.map_err(|_| closed_send())?
    }

    /// Like `enqueue`, but owned and admitted in call order per peer.
    pub fn retain(
        &self,
        peer: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> SendFuture<'static, Result<()>> {
        let (done, next) = oneshot::channel();
        let previous = self.inner.lock().tails.insert(peer.clone(), next);
        let reserve = self.reserve(peer, data.len());
        Box::pin(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let result = async { reserve.await?.commit(data, method).map(drop) }.await;
            let _ = done.send(());
            result
        })
    }

    /// The link layer is attempting a direct connection to `peer`.
    pub fn note_connect(&self, peer: &NodeId) {
        self.inner
            .with(|st, ctx, _| endpoint::note_connect(st, ctx, peer));
    }

    /// Whether a connection to `peer` has been asked for and is still missing.
    pub fn wants(&self, peer: &NodeId) -> bool {
        let state = self.inner.lock();
        state.links.get(peer).is_some_and(|l| l.wanted.is_some())
    }

    /// The overlay dropped `peer`: close its circuit and forget the want.
    pub fn disconnect(&self, peer: &NodeId) {
        self.inner
            .with(|st, ctx, fx| endpoint::disconnect(st, ctx, peer, fx));
    }

    /// Overlay liveness lost: move to another relay, avoiding this one.
    pub fn suspect(&self, peer: &NodeId) {
        self.inner
            .with(|st, ctx, fx| endpoint::suspect(st, ctx, peer, fx));
    }

    /// Returns whether the application should see a connect event.
    pub fn note_direct_connected(&self, peer: &NodeId) -> bool {
        self.inner
            .with(|st, ctx, fx| endpoint::note_direct_connected(st, ctx, peer, fx))
            .unwrap_or(true)
    }

    /// Returns whether the application should see a disconnect event.
    pub fn note_direct_disconnected(&self, peer: &NodeId) -> bool {
        self.inner
            .with(|st, ctx, fx| endpoint::note_direct_disconnected(st, ctx, peer, fx))
            .unwrap_or(true)
    }

    /// Shared set for `RoutingTable::set_sealed_peers`.
    pub fn sealed_peers(&self) -> SealedPeers {
        self.inner.sealed.clone()
    }

    pub fn stats(&self) -> PeerRelayStats {
        let st = self.inner.lock();
        let mut relayed_peers: Vec<_> = st
            .links
            .iter()
            .filter_map(|(id, link)| {
                Some(RelayedPeer {
                    id: id.clone(),
                    via: link.circuit.as_ref()?.relay.clone(),
                })
            })
            .collect();
        relayed_peers.sort_by(|a, b| a.id.0.cmp(&b.id.0));
        PeerRelayStats {
            relayed_peers,
            served_circuits: st.serve.circuits.len(),
            forwarded_bytes: st.serve.forwarded_bytes,
            dropped_bytes: st.serve.dropped_bytes,
            rejected_opens: st.serve.rejected_opens,
        }
    }
}

impl RelayPermit {
    /// Queues the frame; the receipt resolves like `PeerRelay::send_wait`.
    pub fn commit(mut self, data: Bytes, method: DeliveryMethod) -> Result<SendReceipt> {
        self.committed = true;
        let inner = self.inner.clone();
        let (peer, bytes) = (self.peer.clone(), self.bytes);
        inner
            .with(|st, ctx, fx| endpoint::commit(st, ctx, &peer, bytes, data, method, fx))
            .unwrap_or_else(|| Err(closed_send()))
    }
}

impl Drop for RelayPermit {
    fn drop(&mut self) {
        if !self.committed {
            if let Some(link) = self.inner.lock().links.get_mut(&self.peer) {
                link.release(self.bytes);
            }
            self.inner.space.notify_waiters();
        }
    }
}

fn dispatch(st: &mut State, ctx: &Ctx, from: &NodeId, frame: wire::Frame, fx: &mut Vec<Effect>) {
    use wire::Frame;
    match frame {
        Frame::Register
        | Frame::Open { .. }
        | Frame::RelayPeers { .. }
        | Frame::TransitOpen { .. } => serve::on_frame(st, ctx, from, frame, fx),
        Frame::Advert { .. } => {
            serve::note_relay(st, ctx, from);
            endpoint::on_frame(st, ctx, from, frame, fx)
        }
        Frame::RelayedOpen { .. } => endpoint::on_frame(st, ctx, from, frame, fx),
        Frame::Accept { circuit, .. }
        | Frame::Data { circuit, .. }
        | Frame::Close { circuit, .. } => {
            if st.serve.handles(circuit, from) {
                serve::on_frame(st, ctx, from, frame, fx)
            } else {
                endpoint::on_frame(st, ctx, from, frame, fx)
            }
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn host(&self) -> Option<Arc<dyn PeerRelayHost>> {
        self.host.upgrade()
    }

    /// Runs `f` under the state lock, then executes its effects unlocked.
    fn with<R>(
        self: &Arc<Self>,
        f: impl FnOnce(&mut State, &Ctx<'_>, &mut Vec<Effect>) -> R,
    ) -> Option<R> {
        let host = self.host.upgrade()?;
        let mut fx = Vec::new();
        let result = {
            let mut guard = self.lock();
            let st = &mut *guard;
            let ctx = Ctx {
                inner: self,
                host: host.as_ref(),
                now: Instant::now(),
            };
            let result = f(st, &ctx, &mut fx);
            if std::mem::take(&mut st.sealed_dirty) {
                let sealed = endpoint::sealed_set(st, &ctx);
                *self.sealed.write().unwrap_or_else(|e| e.into_inner()) = sealed;
            }
            result
        };
        drop(host);
        self.run(fx);
        Some(result)
    }

    fn try_reserve(self: &Arc<Self>, peer: &NodeId, bytes: usize) -> Result<Option<RelayPermit>> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_send());
        }
        if bytes > self.max_message_bytes {
            return Err(MistError::MessageTooLarge {
                size: bytes,
                limit: self.max_message_bytes as u32,
            });
        }
        let reserved = self
            .with(|st, ctx, _| endpoint::reserve(st, ctx, peer, bytes))
            .unwrap_or_else(|| Err(closed_send()))?;
        Ok(reserved.then(|| RelayPermit {
            inner: self.clone(),
            peer: peer.clone(),
            bytes,
            committed: false,
        }))
    }

    fn notify_space(&self) {
        self.space.notify_waiters();
    }

    fn run(self: &Arc<Self>, fx: Vec<Effect>) {
        if fx.is_empty() {
            return;
        }
        let Some(host) = self.host.upgrade() else {
            return;
        };
        for effect in fx {
            match effect {
                Effect::Deliver(event) => host.deliver(event),
                Effect::Up(peer) => host.peer_up(peer),
                Effect::Down(peer) => host.peer_down(peer),
                Effect::RetryDirect(peer) => host.retry_direct(peer),
                Effect::ResolveKey(peer) => {
                    let host = host.clone();
                    self.runtime
                        .spawn(Box::pin(async move { host.resolve_key(&peer).await }));
                }
                Effect::Send(to, frame) => {
                    let host = host.clone();
                    self.runtime.spawn(Box::pin(async move {
                        let _ = host
                            .send_direct(&to, frame, DeliveryMethod::ReliableOrdered)
                            .await;
                    }));
                }
                Effect::SpawnPump(peer, id) => {
                    let weak = Arc::downgrade(self);
                    self.runtime.spawn(Box::pin(stream::pump(weak, peer, id)));
                }
                Effect::SpawnForward(circuit, dir, id) => {
                    let weak = Arc::downgrade(self);
                    let runtime = self.runtime.clone();
                    self.runtime
                        .spawn(Box::pin(serve::forward(weak, runtime, circuit, dir, id)));
                }
                Effect::AckTimer(peer) => {
                    let weak = Arc::downgrade(self);
                    let runtime = self.runtime.clone();
                    let delay = self.t.ack_delay;
                    self.runtime.spawn(Box::pin(async move {
                        runtime.sleep(delay).await;
                        if let Some(inner) = weak.upgrade() {
                            inner.with(|st, _, fx| endpoint::ack_timer(st, &peer, fx));
                        }
                    }));
                }
                Effect::Initiate(peer, circuit) => {
                    let weak = Arc::downgrade(self);
                    let host = host.clone();
                    self.runtime.spawn(Box::pin(async move {
                        let secret = host.link_secret(&peer).await;
                        drop(host);
                        if let Some(inner) = weak.upgrade() {
                            inner.with(|st, ctx, fx| {
                                endpoint::initiate(st, ctx, &peer, circuit, secret, fx)
                            });
                        }
                    }));
                }
                Effect::Respond(respond) => {
                    let weak = Arc::downgrade(self);
                    let host = host.clone();
                    self.runtime.spawn(Box::pin(async move {
                        let secret = host.link_secret(&respond.initiator).await;
                        drop(host);
                        if let Some(inner) = weak.upgrade() {
                            inner.with(|st, ctx, fx| {
                                endpoint::respond(st, ctx, respond, secret, fx)
                            });
                        }
                    }));
                }
            }
        }
    }
}

fn is_reliable(method: DeliveryMethod) -> bool {
    matches!(
        method,
        DeliveryMethod::ReliableOrdered | DeliveryMethod::ReliableUnordered
    )
}

fn method_from_u8(method: u8) -> Option<DeliveryMethod> {
    Some(match method {
        0 => DeliveryMethod::ReliableOrdered,
        1 => DeliveryMethod::UnreliableOrdered,
        2 => DeliveryMethod::Unreliable,
        3 => DeliveryMethod::ReliableUnordered,
        _ => return None,
    })
}
