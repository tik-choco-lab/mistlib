//! Relay role (`peerRelay.serve`): adverts, registration, circuit admission
//! and rate-limited forwarding between registered direct neighbours. When the
//! target is not a neighbour, the circuit continues through one other relay
//! that is (`TransitOpen`); it never crosses more than two relays.
use super::wire::{CloseReason, Frame, MAX_ADVERT_PEERS};
use super::{is_reliable, method_from_u8, Ctx, Effect, Inner, State};
use crate::runtime::AsyncRuntime;
use crate::types::{ConnectionState, DeliveryMethod, NodeId};
use bytes::Bytes;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use web_time::{Duration, Instant};

const OPENS_PER_WINDOW: usize = 8;
const OPENS_PER_TRANSIT_WINDOW: usize = 32;
const OPEN_WINDOW: Duration = Duration::from_secs(10);
const UNRELIABLE_QUEUE_BYTES: usize = 256 * 1024;

static WORKER_IDS: AtomicU64 = AtomicU64::new(1);

struct Bucket {
    rate: f64,
    cap: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(rate: u32, max_frame: usize, now: Instant) -> Self {
        let rate = f64::from(rate.max(1));
        let cap = (rate / 4.0).max(2.0 * max_frame as f64);
        Self {
            rate,
            cap,
            tokens: cap,
            at: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rate).min(self.cap);
        self.at = now;
    }

    /// Frames larger than the bucket pass once it is full.
    fn ready(&self, n: usize) -> bool {
        self.tokens >= (n as f64).min(self.cap)
    }

    fn wait(&self, n: usize) -> Duration {
        let need = (n as f64).min(self.cap) - self.tokens;
        Duration::from_secs_f64((need / self.rate).max(0.001))
    }
}

#[derive(Default)]
struct Dir {
    /// (frame, method, is_close); Close travels behind earlier data.
    reliable: VecDeque<(Bytes, DeliveryMethod, bool)>,
    reliable_bytes: usize,
    unreliable: VecDeque<(Bytes, DeliveryMethod)>,
    unreliable_bytes: usize,
    worker: Option<u64>,
}

pub(super) struct Circuit {
    /// The neighbours the frames come from and go to. One of them is the other
    /// relay, not an endpoint, when the circuit crosses two relays.
    a: NodeId,
    b: NodeId,
    /// The endpoints, `[initiator, responder]`.
    ends: [NodeId; 2],
    accepted: bool,
    created: Instant,
    last_activity: Instant,
    closing: Option<Instant>,
    /// [0] = a→b, [1] = b→a.
    dirs: [Dir; 2],
}

impl Circuit {
    fn involves(&self, node: &NodeId) -> bool {
        self.a == *node || self.b == *node
    }

    fn serves(&self, end: &NodeId) -> bool {
        self.ends.contains(end)
    }
}

/// Another relay's latest `RelayPeers`.
struct Transit {
    accepting: bool,
    peers: HashSet<NodeId>,
    at: Instant,
}

#[derive(Default)]
pub(super) struct Relay {
    registered: HashSet<NodeId>,
    /// Neighbours that sent an `Advert`, so are relays themselves.
    relays: HashSet<NodeId>,
    transits: HashMap<NodeId, Transit>,
    pub circuits: HashMap<u64, Circuit>,
    opens: HashMap<NodeId, VecDeque<Instant>>,
    global: Option<Bucket>,
    per_source: HashMap<NodeId, Bucket>,
    last_advert: Option<Instant>,
    last_digest: u64,
    pub forwarded_bytes: u64,
    pub dropped_bytes: u64,
    pub rejected_opens: u64,
}

impl Relay {
    pub fn handles(&self, circuit: u64, from: &NodeId) -> bool {
        self.circuits
            .get(&circuit)
            .is_some_and(|c| c.involves(from))
    }

    fn close_both(&mut self, ctx: &Ctx, circuit: u64, reason: CloseReason, fx: &mut Vec<Effect>) {
        if let Some(c) = self.circuits.remove(&circuit) {
            let frame = ctx.encode(&Frame::Close {
                circuit,
                reason: reason as u8,
            });
            fx.push(Effect::Send(c.a, frame.clone()));
            fx.push(Effect::Send(c.b, frame));
        }
    }

    fn eligible(&self, ctx: &Ctx, node: &NodeId) -> bool {
        self.registered.contains(node) && connected(ctx, node)
    }

    /// The other relay to reach `target` through; the closest one if several.
    fn transit_to(&self, ctx: &Ctx, target: &NodeId, from: &NodeId) -> Option<NodeId> {
        let rtt = |relay: &NodeId| ctx.host.rtt_ms(relay).unwrap_or(100.0);
        self.transits
            .iter()
            .filter(|(relay, t)| {
                *relay != from && t.accepting && t.peers.contains(target) && connected(ctx, relay)
            })
            .min_by(|a, b| {
                rtt(a.0)
                    .total_cmp(&rtt(b.0))
                    .then_with(|| a.0 .0.cmp(&b.0 .0))
            })
            .map(|(relay, _)| relay.clone())
    }

    /// Whether the circuit's leg to `hop`, on the way to `end`, is still usable.
    fn leg_up(&self, hop: &NodeId, end: &NodeId) -> bool {
        if hop == end {
            self.registered.contains(hop)
        } else {
            self.relays.contains(hop)
        }
    }

    /// Reliable queue bound per direction: an endpoint honouring the window
    /// never exceeds it, so overflowing it is a protocol violation.
    fn reliable_cap(ctx: &Ctx) -> usize {
        ctx.inner.t.window_bytes + 4 * ctx.inner.max_message_bytes + 64 * 1024
    }
}

fn connected(ctx: &Ctx, node: &NodeId) -> bool {
    ctx.direct(node) == ConnectionState::Connected
}

pub(super) fn note_relay(st: &mut State, ctx: &Ctx, from: &NodeId) {
    if ctx.inner.cfg.serve && connected(ctx, from) {
        st.serve.relays.insert(from.clone());
    }
}

pub(super) fn on_frame(
    st: &mut State,
    ctx: &Ctx,
    from: &NodeId,
    frame: Frame,
    fx: &mut Vec<Effect>,
) {
    let serving = ctx.inner.cfg.serve;
    let relay = &mut st.serve;
    match frame {
        Frame::Register => {
            if serving && connected(ctx, from) {
                relay.registered.insert(from.clone());
            }
        }
        Frame::Open {
            circuit,
            peer,
            nonce,
            tag,
        } => {
            let open = OpenRequest {
                circuit,
                initiator: from.clone(),
                target: peer,
                nonce,
                tag,
            };
            on_open(relay, ctx, from, open, fx)
        }
        Frame::TransitOpen {
            circuit,
            initiator,
            peer,
            nonce,
            tag,
        } => {
            let open = OpenRequest {
                circuit,
                initiator,
                target: peer,
                nonce,
                tag,
            };
            on_open(relay, ctx, from, open, fx)
        }
        Frame::RelayPeers { accepting, peers } => {
            if serving && connected(ctx, from) {
                relay.relays.insert(from.clone());
                let transit = Transit {
                    accepting,
                    peers: peers.into_iter().collect(),
                    at: ctx.now,
                };
                relay.transits.insert(from.clone(), transit);
            }
        }
        Frame::Accept {
            circuit,
            nonce,
            tag,
        } => {
            let Some(c) = relay.circuits.get_mut(&circuit) else {
                return;
            };
            if c.b == *from && !c.accepted && c.closing.is_none() {
                c.accepted = true;
                c.last_activity = ctx.now;
                let accept = ctx.encode(&Frame::Accept {
                    circuit,
                    nonce,
                    tag,
                });
                fx.push(Effect::Send(c.a.clone(), accept));
            }
        }
        Frame::Data {
            circuit,
            method,
            counter,
            sealed,
        } => {
            let Some(m) = method_from_u8(method) else {
                return;
            };
            let Some(c) = relay.circuits.get_mut(&circuit) else {
                return;
            };
            if !c.accepted || c.closing.is_some() {
                return;
            }
            let dir = usize::from(c.b == *from);
            let size = sealed.len();
            let frame = ctx.encode(&Frame::Data {
                circuit,
                method,
                counter,
                sealed,
            });
            let d = &mut c.dirs[dir];
            if is_reliable(m) {
                if d.reliable_bytes + frame.len() > Relay::reliable_cap(ctx) {
                    return relay.close_both(ctx, circuit, CloseReason::Violation, fx);
                }
                d.reliable_bytes += frame.len();
                d.reliable.push_back((frame, m, false));
            } else if d.unreliable_bytes + frame.len() > UNRELIABLE_QUEUE_BYTES {
                relay.dropped_bytes += size as u64;
                return;
            } else {
                d.unreliable_bytes += frame.len();
                d.unreliable.push_back((frame, m));
            }
            c.last_activity = ctx.now;
            spawn_worker(c, circuit, dir, fx);
        }
        Frame::Close { circuit, reason } => {
            let Some(c) = relay.circuits.get_mut(&circuit) else {
                return;
            };
            if c.closing.is_some() {
                return;
            }
            let dir = usize::from(c.b == *from);
            c.closing = Some(ctx.now);
            c.dirs[1 - dir] = Dir::default();
            let close = ctx.encode(&Frame::Close { circuit, reason });
            c.dirs[dir]
                .reliable
                .push_back((close, DeliveryMethod::ReliableOrdered, true));
            spawn_worker(c, circuit, dir, fx);
        }
        Frame::Advert { .. } | Frame::RelayedOpen { .. } => {}
    }
}

fn spawn_worker(c: &mut Circuit, circuit: u64, dir: usize, fx: &mut Vec<Effect>) {
    let d = &mut c.dirs[dir];
    if d.worker.is_none() {
        let id = WORKER_IDS.fetch_add(1, Ordering::Relaxed);
        d.worker = Some(id);
        fx.push(Effect::SpawnForward(circuit, dir, id));
    }
}

struct OpenRequest {
    circuit: u64,
    /// The sender itself, or the endpoint another relay (the sender) serves.
    /// The endpoints authenticate each other, so a relay that lies about it
    /// only produces a circuit the responder refuses.
    initiator: NodeId,
    target: NodeId,
    nonce: [u8; 32],
    tag: [u8; 16],
}

fn on_open(relay: &mut Relay, ctx: &Ctx, from: &NodeId, open: OpenRequest, fx: &mut Vec<Effect>) {
    let OpenRequest {
        circuit,
        initiator,
        target,
        nonce,
        tag,
    } = open;
    let cfg = &ctx.inner.cfg;
    let mut reject = |relay: &mut Relay, reason: CloseReason| {
        relay.rejected_opens += 1;
        let close = ctx.encode(&Frame::Close {
            circuit,
            reason: reason as u8,
        });
        fx.push(Effect::Send(from.clone(), close));
    };
    if !cfg.serve {
        return reject(relay, CloseReason::Refused);
    }
    // Another relay speaks for all of its neighbours, so it may open more.
    let transit_in = initiator != *from;
    let max_opens = if transit_in {
        OPENS_PER_TRANSIT_WINDOW
    } else {
        OPENS_PER_WINDOW
    };
    let log = relay.opens.entry(from.clone()).or_default();
    log.retain(|t| ctx.now - *t < OPEN_WINDOW);
    if log.len() >= max_opens {
        return reject(relay, CloseReason::Limit);
    }
    log.push_back(ctx.now);
    let local = &ctx.inner.local;
    let source_ok = if transit_in {
        relay.relays.contains(from) && connected(ctx, from) && initiator != *local
    } else {
        relay.eligible(ctx, from)
    };
    if !source_ok || target == *from || target == initiator || target == *local {
        return reject(relay, CloseReason::Refused);
    }
    let next = if relay.eligible(ctx, &target) {
        target.clone()
    } else {
        // A circuit that already crossed a relay must end at a neighbour.
        match relay.transit_to(ctx, &target, from) {
            Some(next) if !transit_in => next,
            _ => return reject(relay, CloseReason::Refused),
        }
    };
    if relay.circuits.contains_key(&circuit) {
        return reject(relay, CloseReason::Refused);
    }
    let per_peer = |n: &NodeId| relay.circuits.values().filter(|c| c.serves(n)).count();
    let max_per_peer = cfg.max_circuits_per_peer as usize;
    if relay.circuits.len() >= cfg.max_circuits as usize
        || per_peer(&initiator) >= max_per_peer
        || per_peer(&target) >= max_per_peer
    {
        return reject(relay, CloseReason::Limit);
    }
    relay.circuits.insert(
        circuit,
        Circuit {
            a: from.clone(),
            b: next.clone(),
            ends: [initiator.clone(), target.clone()],
            accepted: false,
            created: ctx.now,
            last_activity: ctx.now,
            closing: None,
            dirs: Default::default(),
        },
    );
    let open = if next == target {
        Frame::RelayedOpen {
            circuit,
            peer: initiator,
            nonce,
            tag,
        }
    } else {
        Frame::TransitOpen {
            circuit,
            initiator,
            peer: target,
            nonce,
            tag,
        }
    };
    fx.push(Effect::Send(next, ctx.encode(&open)));
}

enum Step {
    Exit,
    Wait(Duration),
    Send {
        to: NodeId,
        data: Bytes,
        method: DeliveryMethod,
        close: bool,
    },
}

fn next_forward(st: &mut State, ctx: &Ctx, circuit: u64, dir: usize, id: u64) -> Step {
    if ctx.inner.closed.load(Ordering::SeqCst) {
        return Step::Exit;
    }
    let Relay {
        circuits,
        global,
        per_source,
        forwarded_bytes,
        dropped_bytes,
        ..
    } = &mut st.serve;
    let Some(c) = circuits.get_mut(&circuit) else {
        return Step::Exit;
    };
    let to = if dir == 0 { &c.b } else { &c.a };
    let src = &c.ends[dir];
    let d = &mut c.dirs[dir];
    if d.worker != Some(id) {
        return Step::Exit;
    }
    let (cfg, max_frame) = (&ctx.inner.cfg, ctx.inner.max_message_bytes + 1024);
    let global =
        global.get_or_insert_with(|| Bucket::new(cfg.max_bytes_per_second, max_frame, ctx.now));
    let source = per_source
        .entry(src.clone())
        .or_insert_with(|| Bucket::new(cfg.max_bytes_per_second_per_peer, max_frame, ctx.now));
    global.refill(ctx.now);
    source.refill(ctx.now);
    // Unreliable first; over the rate it is dropped rather than delayed.
    while let Some((data, method)) = d.unreliable.pop_front() {
        let n = data.len();
        d.unreliable_bytes -= n;
        if global.ready(n) && source.ready(n) {
            global.tokens -= n as f64;
            source.tokens -= n as f64;
            *forwarded_bytes += n as u64;
            return Step::Send {
                to: to.clone(),
                data,
                method,
                close: false,
            };
        }
        *dropped_bytes += n as u64;
    }
    let Some((data, _, close)) = d.reliable.front() else {
        d.worker = None;
        return Step::Exit;
    };
    let (n, close) = (data.len(), *close);
    let ready = close || global.ready(n) && source.ready(n);
    if !ready {
        return Step::Wait(global.wait(n).max(source.wait(n)));
    }
    let (data, method, _) = d.reliable.pop_front().expect("front exists");
    if !close {
        // Close frames are queued without counting against the bound.
        d.reliable_bytes -= n;
        global.tokens -= n as f64;
        source.tokens -= n as f64;
        *forwarded_bytes += n as u64;
    }
    Step::Send {
        to: to.clone(),
        data,
        method,
        close,
    }
}

/// One worker per circuit direction, so a slow destination only delays its
/// own circuit; circuits share nothing but the global rate.
pub(super) async fn forward(
    weak: Weak<Inner>,
    runtime: Arc<dyn AsyncRuntime>,
    circuit: u64,
    dir: usize,
    id: u64,
) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let Some(host) = inner.host() else {
            return;
        };
        let step = inner
            .with(|st, ctx, _| next_forward(st, ctx, circuit, dir, id))
            .unwrap_or(Step::Exit);
        drop(inner);
        match step {
            Step::Exit => return,
            Step::Wait(delay) => runtime.sleep(delay).await,
            Step::Send {
                to,
                data,
                method,
                close,
            } => {
                let ok = host.send_direct(&to, data, method).await.is_ok();
                if ok && !close {
                    continue;
                }
                if let Some(inner) = weak.upgrade() {
                    inner.with(|st, ctx, fx| {
                        if close {
                            st.serve.circuits.remove(&circuit);
                        } else {
                            st.serve.close_both(ctx, circuit, CloseReason::Normal, fx);
                        }
                    });
                }
                return;
            }
        }
    }
}

pub(super) fn tick(st: &mut State, ctx: &Ctx, fx: &mut Vec<Effect>) {
    let relay = &mut st.serve;
    if !ctx.inner.cfg.serve {
        return;
    }
    let t = &ctx.inner.t;
    let mut neighbors: Vec<NodeId> = ctx
        .host
        .direct_states()
        .into_iter()
        .filter(|(_, s)| *s == ConnectionState::Connected)
        .map(|(id, _)| id)
        .collect();
    neighbors.sort_by(|a, b| a.0.cmp(&b.0));
    let up: HashSet<&NodeId> = neighbors.iter().collect();
    relay.registered.retain(|n| up.contains(n));
    relay.relays.retain(|n| up.contains(n));
    let ttl = t.advert_interval * 3;
    relay
        .transits
        .retain(|n, transit| up.contains(n) && ctx.now - transit.at <= ttl);
    let circuits = &relay.circuits;
    relay
        .per_source
        .retain(|n, _| up.contains(n) || circuits.values().any(|c| c.serves(n)));
    relay.opens.retain(|_, log| {
        log.retain(|at| ctx.now - *at < OPEN_WINDOW);
        !log.is_empty()
    });
    let mut doomed = Vec::new();
    let mut reaped = Vec::new();
    for (id, c) in &relay.circuits {
        if let Some(at) = c.closing {
            if ctx.now - at > t.drain {
                reaped.push(*id);
            }
        } else if !relay.leg_up(&c.a, &c.ends[0]) || !relay.leg_up(&c.b, &c.ends[1]) {
            doomed.push((*id, CloseReason::Normal));
        } else if !c.accepted && ctx.now - c.created > t.open_timeout
            || ctx.now - c.last_activity > t.idle_timeout
        {
            doomed.push((*id, CloseReason::Timeout));
        }
    }
    for id in reaped {
        relay.circuits.remove(&id);
    }
    for (id, reason) in doomed {
        relay.close_both(ctx, id, reason, fx);
    }
    send_adverts(relay, ctx, &neighbors, fx);
}

fn send_adverts(relay: &mut Relay, ctx: &Ctx, neighbors: &[NodeId], fx: &mut Vec<Effect>) {
    let (t, max) = (&ctx.inner.t, ctx.inner.cfg.max_circuits as usize);
    let accepting = relay.circuits.len() < max;
    let load = (relay.circuits.len() * 100 / max.max(1)).min(100) as u8;
    let available: Vec<NodeId> = neighbors
        .iter()
        .filter(|n| relay.registered.contains(*n))
        .cloned()
        .collect();
    // Members only another relay reaches: (member, that relay), sorted.
    let mut transit: Vec<(&NodeId, &NodeId)> = relay
        .transits
        .iter()
        .filter(|(_, t)| t.accepting)
        .flat_map(|(via, t)| t.peers.iter().map(move |peer| (peer, via)))
        .filter(|(peer, _)| **peer != ctx.inner.local && !available.contains(peer))
        .collect();
    transit.sort_by(|a, b| (&a.0 .0, &a.1 .0).cmp(&(&b.0 .0, &b.1 .0)));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (accepting, load, &available, neighbors, &transit).hash(&mut hasher);
    let digest = hasher.finish();
    let since = relay.last_advert.map(|at| ctx.now - at);
    let due = since.is_none_or(|s| {
        s >= t.advert_interval || digest != relay.last_digest && s >= t.advert_min_gap
    });
    if !due {
        return;
    }
    relay.last_advert = Some(ctx.now);
    relay.last_digest = digest;
    for n in neighbors {
        let direct = || available.iter().filter(|p| *p != n);
        // What `n` itself told us about is no news to it.
        let mut indirect: Vec<&NodeId> = transit
            .iter()
            .filter(|(peer, via)| *peer != n && *via != n)
            .map(|(peer, _)| *peer)
            .collect();
        indirect.dedup();
        let advert = Frame::Advert {
            accepting,
            load,
            registered: relay.registered.contains(n),
            peers: direct()
                .chain(indirect)
                .take(MAX_ADVERT_PEERS)
                .cloned()
                .collect(),
        };
        fx.push(Effect::Send(n.clone(), ctx.encode(&advert)));
        if relay.relays.contains(n) {
            let peers = Frame::RelayPeers {
                accepting,
                peers: direct().take(MAX_ADVERT_PEERS).cloned().collect(),
            };
            fx.push(Effect::Send(n.clone(), ctx.encode(&peers)));
        }
    }
}

pub(super) fn close_all(st: &mut State, ctx: &Ctx, fx: &mut Vec<Effect>) {
    let ids: Vec<u64> = st.serve.circuits.keys().copied().collect();
    for id in ids {
        st.serve.close_both(ctx, id, CloseReason::Refused, fx);
    }
}
