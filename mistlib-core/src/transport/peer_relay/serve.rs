//! Relay role (`peerRelay.serve`): adverts, registration, circuit admission
//! and rate-limited forwarding between registered direct neighbours.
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
    a: NodeId,
    b: NodeId,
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
}

#[derive(Default)]
pub(super) struct Relay {
    registered: HashSet<NodeId>,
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

    /// Reliable queue bound per direction: an endpoint honouring the window
    /// never exceeds it, so overflowing it is a protocol violation.
    fn reliable_cap(ctx: &Ctx) -> usize {
        ctx.inner.t.window_bytes + 4 * ctx.inner.max_message_bytes + 64 * 1024
    }
}

fn connected(ctx: &Ctx, node: &NodeId) -> bool {
    ctx.direct(node) == ConnectionState::Connected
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
        } => on_open(relay, ctx, from, circuit, peer, nonce, tag, fx),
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

#[allow(clippy::too_many_arguments)]
fn on_open(
    relay: &mut Relay,
    ctx: &Ctx,
    from: &NodeId,
    circuit: u64,
    target: NodeId,
    nonce: [u8; 32],
    tag: [u8; 16],
    fx: &mut Vec<Effect>,
) {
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
    let log = relay.opens.entry(from.clone()).or_default();
    log.retain(|t| ctx.now - *t < OPEN_WINDOW);
    if log.len() >= OPENS_PER_WINDOW {
        return reject(relay, CloseReason::Limit);
    }
    log.push_back(ctx.now);
    let eligible = |n: &NodeId| relay.registered.contains(n) && connected(ctx, n);
    if *from == target || target == ctx.inner.local || !eligible(from) || !eligible(&target) {
        return reject(relay, CloseReason::Refused);
    }
    if relay.circuits.contains_key(&circuit) {
        return reject(relay, CloseReason::Refused);
    }
    let per_peer = |n: &NodeId| relay.circuits.values().filter(|c| c.involves(n)).count();
    let max_per_peer = cfg.max_circuits_per_peer as usize;
    if relay.circuits.len() >= cfg.max_circuits as usize
        || per_peer(from) >= max_per_peer
        || per_peer(&target) >= max_per_peer
    {
        return reject(relay, CloseReason::Limit);
    }
    relay.circuits.insert(
        circuit,
        Circuit {
            a: from.clone(),
            b: target.clone(),
            accepted: false,
            created: ctx.now,
            last_activity: ctx.now,
            closing: None,
            dirs: Default::default(),
        },
    );
    let open = Frame::RelayedOpen {
        circuit,
        peer: from.clone(),
        nonce,
        tag,
    };
    fx.push(Effect::Send(target, ctx.encode(&open)));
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
    let (src, to) = if dir == 0 { (&c.a, &c.b) } else { (&c.b, &c.a) };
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
    d.reliable_bytes -= n;
    if !close {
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
    relay.per_source.retain(|n, _| up.contains(n));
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
        } else if !relay.registered.contains(&c.a) || !relay.registered.contains(&c.b) {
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
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (accepting, load, &available, neighbors).hash(&mut hasher);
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
        let advert = Frame::Advert {
            accepting,
            load,
            registered: relay.registered.contains(n),
            peers: available
                .iter()
                .filter(|p| *p != n)
                .take(MAX_ADVERT_PEERS)
                .cloned()
                .collect(),
        };
        fx.push(Effect::Send(n.clone(), ctx.encode(&advert)));
    }
}

pub(super) fn close_all(st: &mut State, ctx: &Ctx, fx: &mut Vec<Effect>) {
    let ids: Vec<u64> = st.serve.circuits.keys().copied().collect();
    for id in ids {
        st.serve.close_both(ctx, id, CloseReason::Refused, fx);
    }
}
