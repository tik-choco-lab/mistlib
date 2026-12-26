//! Endpoint role: wants, relay choice, circuit handshake, failover and the
//! logical connection state. The per-peer data stream lives in `stream.rs`.
use super::crypto::{CircuitKeys, Handshake, HandshakeNonce, Secret};
use super::stream::{is_bye, Circuit, Stream};
use super::wire::{CloseReason, Frame};
use super::{Ctx, Effect, State};
use crate::error::{MistError, Result};
use crate::transport::send::{closed_send, SendReceipt};
use crate::types::{ConnectionState, DeliveryMethod, NodeId};
use bytes::Bytes;
use std::collections::{HashMap, HashSet};
use web_time::{Duration, Instant};

pub(super) struct AdvertInfo {
    accepting: bool,
    load: u8,
    registered: bool,
    peers: HashSet<NodeId>,
    at: Instant,
}

struct PendingOut {
    circuit: u64,
    relay: NodeId,
    nonce: HandshakeNonce,
    started: Instant,
    secret: Option<Secret>,
}

struct PendingIn {
    circuit: Circuit,
    started: Instant,
}

pub(super) struct Respond {
    pub relay: NodeId,
    pub initiator: NodeId,
    circuit: u64,
    nonce: HandshakeNonce,
    tag: [u8; 16],
}

#[derive(Default)]
pub(super) struct PeerLink {
    /// Last `note_connect`; the first one of the current want starts the
    /// fallback delay.
    pub wanted: Option<Instant>,
    wanted_since: Option<Instant>,
    /// The relay link currently represents the logical connection.
    announced: bool,
    pub circuit: Option<Circuit>,
    pending_out: Option<PendingOut>,
    pending_in: Vec<PendingIn>,
    /// (lost_at, until) after losing a circuit while announced.
    grace: Option<(Instant, Instant)>,
    drain_since: Option<Instant>,
    cooldown: HashMap<NodeId, Instant>,
    last_failed: Option<NodeId>,
    backoff: Duration,
    next_attempt: Option<Instant>,
    /// (next direct attempt, delay after it) while relayed.
    direct_retry: Option<(Instant, Duration)>,
    pub stream: Stream,
}

const MAX_PENDING_IN: usize = 2;

fn close_frame(ctx: &Ctx, circuit: u64, reason: CloseReason) -> Bytes {
    ctx.encode(&Frame::Close {
        circuit,
        reason: reason as u8,
    })
}

fn connected(ctx: &Ctx, node: &NodeId) -> bool {
    ctx.direct(node) == ConnectionState::Connected
}

fn relays_for<'a>(
    adverts: &'a HashMap<NodeId, AdvertInfo>,
    ctx: &'a Ctx<'a>,
    peer: &'a NodeId,
) -> impl Iterator<Item = (&'a NodeId, &'a AdvertInfo)> + 'a {
    adverts.iter().filter(move |(relay, advert)| {
        *relay != peer && advert.registered && advert.peers.contains(peer) && connected(ctx, relay)
    })
}

fn covered(adverts: &HashMap<NodeId, AdvertInfo>, ctx: &Ctx, peer: &NodeId) -> bool {
    relays_for(adverts, ctx, peer).next().is_some()
}

impl PeerLink {
    pub fn release(&mut self, bytes: usize) {
        self.stream.release(bytes);
    }

    fn is_idle(&self) -> bool {
        self.wanted.is_none() && self.unused()
    }

    fn only_wanted(&self) -> bool {
        self.wanted.is_some() && self.unused()
    }

    fn unused(&self) -> bool {
        !self.announced
            && self.circuit.is_none()
            && self.pending_out.is_none()
            && self.pending_in.is_empty()
            && self.grace.is_none()
            && self.stream.is_idle()
    }

    fn close_circuits(&mut self, ctx: &Ctx, fx: &mut Vec<Effect>) {
        // The other endpoint answers the bye with the Close.
        if let Some(mut c) = self.circuit.take() {
            let bye = c.seal_bye(ctx);
            fx.push(Effect::Send(c.relay, bye));
        }
        if let Some(p) = self.pending_out.take() {
            fx.push(Effect::Send(
                p.relay,
                close_frame(ctx, p.circuit, CloseReason::Normal),
            ));
        }
        self.pending_in.clear();
    }

    fn open_failed(&mut self, ctx: &Ctx, relay: NodeId) {
        let t = &ctx.inner.t;
        self.last_failed = Some(relay);
        self.backoff = if self.backoff.is_zero() {
            t.backoff_min
        } else {
            (self.backoff * 2).min(t.backoff_max)
        };
        self.next_attempt = Some(ctx.now + self.backoff);
    }

    fn circuit_lost(&mut self, peer: &NodeId, ctx: &Ctx, fx: &mut Vec<Effect>, cooldown: bool) {
        let Some(c) = self.circuit.take() else {
            return;
        };
        if cooldown {
            self.cooldown
                .insert(c.relay.clone(), ctx.now + ctx.inner.t.relay_cooldown);
        }
        self.last_failed = Some(c.relay);
        self.drain_since = None;
        if connected(ctx, peer) {
            // Mid-upgrade: whatever the circuit did not confirm goes direct.
            self.stream.unacked_to_direct();
            self.stream.kick(peer, fx);
        } else {
            self.stream.circuit_lost();
            if self.announced {
                self.grace = Some((ctx.now, ctx.now + ctx.inner.t.grace));
                self.backoff = Duration::ZERO;
                self.next_attempt = None;
            }
        }
    }

    // The circuit may already be gone when the direct link comes up.
    // No more relay ACKs can arrive, so drain the old window before the queue.
    fn resume_direct(&mut self, peer: &NodeId, fx: &mut Vec<Effect>) {
        if self.grace.take().is_some() {
            self.stream.unacked_to_direct();
            self.stream.kick(peer, fx);
        }
    }

    fn activate(&mut self, peer: &NodeId, ctx: &Ctx, circuit: Circuit, fx: &mut Vec<Effect>) {
        if let Some(old) = self.circuit.replace(circuit) {
            fx.push(Effect::Send(
                old.relay,
                close_frame(ctx, old.id, CloseReason::Normal),
            ));
        }
        if let Some(p) = self.pending_out.take() {
            fx.push(Effect::Send(
                p.relay,
                close_frame(ctx, p.circuit, CloseReason::Normal),
            ));
        }
        self.pending_in.clear();
        self.grace = None;
        self.backoff = Duration::ZERO;
        self.next_attempt = None;
        self.stream.circuit_activated();
        if connected(ctx, peer) {
            self.drain_since = Some(ctx.now);
        } else {
            self.drain_since = None;
            self.stream.requeue_to_direct();
            // A reconnecting direct link is still connected to the application.
            if !self.announced && ctx.direct(peer) != ConnectionState::Reconnecting {
                fx.push(Effect::Up(peer.clone()));
            }
            self.announced = true;
        }
        self.stream.kick(peer, fx);
    }

    fn choose_relay(
        &self,
        peer: &NodeId,
        ctx: &Ctx,
        adverts: &HashMap<NodeId, AdvertInfo>,
    ) -> Option<NodeId> {
        relays_for(adverts, ctx, peer)
            .filter(|(relay, advert)| {
                advert.accepting && self.cooldown.get(*relay).is_none_or(|t| *t <= ctx.now)
            })
            .map(|(relay, advert)| {
                let rtt = ctx.host.rtt_ms(relay).unwrap_or(100.0);
                let score = rtt + f32::from(advert.load);
                (self.last_failed.as_ref() == Some(relay), score, relay)
            })
            .min_by(|a, b| {
                (a.0, a.1)
                    .partial_cmp(&(b.0, b.1))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(_, _, relay)| relay.clone())
    }

    fn maybe_open(
        &mut self,
        peer: &NodeId,
        ctx: &Ctx,
        adverts: &HashMap<NodeId, AdvertInfo>,
        slots: &mut usize,
        fx: &mut Vec<Effect>,
    ) {
        let t = &ctx.inner.t;
        if self.circuit.is_some() || self.pending_out.is_some() || !self.pending_in.is_empty() {
            return;
        }
        let base = match (self.grace, self.wanted_since) {
            (Some((lost, _)), _) => lost,
            (None, Some(since)) => since + t.fallback_delay,
            (None, None) => return,
        };
        // The smaller id opens first; the larger one only if nothing arrived.
        let base = if ctx.inner.local.0 > peer.0 {
            base + t.glare_wait
        } else {
            base
        };
        if ctx.now < base || self.next_attempt.is_some_and(|at| ctx.now < at) {
            return;
        }
        if !self.announced && *slots == 0 {
            return;
        }
        let Some(relay) = self.choose_relay(peer, ctx, adverts) else {
            return;
        };
        if !self.announced {
            *slots -= 1;
        }
        let circuit = loop {
            let id = rand::random::<u64>();
            if id != 0 {
                break id;
            }
        };
        self.pending_out = Some(PendingOut {
            circuit,
            relay,
            nonce: rand::random(),
            started: ctx.now,
            secret: None,
        });
        fx.push(Effect::Initiate(peer.clone(), circuit));
    }

    fn tick(
        &mut self,
        peer: &NodeId,
        ctx: &Ctx,
        adverts: &HashMap<NodeId, AdvertInfo>,
        slots: &mut usize,
        fx: &mut Vec<Effect>,
    ) {
        let (t, now) = (&ctx.inner.t, ctx.now);
        let direct = connected(ctx, peer);
        // Expiring a covered want would let its traffic fall back to plaintext.
        let expired = self.wanted.is_some_and(|w| now - w > t.want_ttl)
            && !self.announced
            && !covered(adverts, ctx, peer);
        if direct || expired {
            self.wanted = None;
            self.wanted_since = None;
        }
        // Half the relay's own timeout, so a dead relay leaves time within the
        // failover grace to try another.
        if self
            .pending_out
            .as_ref()
            .is_some_and(|p| now - p.started > t.open_timeout / 2 || !connected(ctx, &p.relay))
        {
            let p = self.pending_out.take().expect("checked");
            fx.push(Effect::Send(
                p.relay.clone(),
                close_frame(ctx, p.circuit, CloseReason::Timeout),
            ));
            self.open_failed(ctx, p.relay);
        }
        self.pending_in
            .retain(|p| now - p.started <= t.open_timeout);
        self.cooldown.retain(|_, until| *until > now);
        if self
            .circuit
            .as_ref()
            .is_some_and(|c| !connected(ctx, &c.relay))
        {
            self.circuit_lost(peer, ctx, fx, true);
        }
        if direct {
            if self.circuit.is_some() {
                let since = *self.drain_since.get_or_insert(now);
                // Ack what we received first, or the peer resends it directly.
                let owed = self.stream.ack_owed();
                if owed {
                    self.stream.request_ack(peer, fx);
                }
                if self.stream.all_acked() && !owed || now - since >= t.drain {
                    let c = self.circuit.take().expect("checked");
                    fx.push(Effect::Send(
                        c.relay,
                        close_frame(ctx, c.id, CloseReason::Normal),
                    ));
                    self.drain_since = None;
                    self.stream.unacked_to_direct();
                    self.stream.kick(peer, fx);
                }
            } else {
                self.resume_direct(peer, fx);
                self.announced = false;
            }
        } else {
            self.stream.requeue_to_direct();
        }
        if self.grace.is_some_and(|(_, until)| now >= until) && self.circuit.is_none() {
            self.grace = None;
            if self.announced && !direct {
                self.announced = false;
                // Lost without a bye. The want may be long past its TTL, and
                // nothing else might ask again once a relay is back.
                self.wanted = self.wanted.map(|_| now);
                fx.push(Effect::Down(peer.clone()));
            }
            self.stream.reset(ctx);
        }
        if self
            .circuit
            .as_ref()
            .is_some_and(|c| now - c.last_tx >= t.keepalive)
        {
            self.stream.request_ack(peer, fx);
        }
        let carried = self.circuit.is_some()
            || self.grace.is_some()
            || self.wanted.is_some() && covered(adverts, ctx, peer);
        if !direct && !carried {
            self.stream.fail_queued(ctx);
        }
        if direct || !self.announced {
            self.direct_retry = None;
        } else {
            let (at, delay) = *self
                .direct_retry
                .get_or_insert((now + t.direct_retry_min, t.direct_retry_min));
            let idle = matches!(
                ctx.direct(peer),
                ConnectionState::Disconnected | ConnectionState::Failed
            );
            if now >= at && idle {
                let delay = (delay * 2).min(t.direct_retry_max);
                self.direct_retry = Some((now + delay, delay));
                fx.push(Effect::RetryDirect(peer.clone()));
            }
        }
        self.stream.expire_partials(now);
        if ctx.inner.cfg.enabled && !direct {
            self.maybe_open(peer, ctx, adverts, slots, fx);
        }
    }
}

fn free_slots(st: &State, ctx: &Ctx) -> usize {
    let direct = ctx
        .host
        .direct_states()
        .iter()
        .filter(|(_, s)| *s == ConnectionState::Connected)
        .count();
    let relayed = st
        .links
        .iter()
        .filter(|(p, l)| l.announced && !connected(ctx, p))
        .count();
    ctx.inner.max_connections.saturating_sub(direct + relayed)
}

pub(super) fn tick(st: &mut State, ctx: &Ctx, fx: &mut Vec<Effect>) {
    let ttl = ctx.inner.t.advert_interval * 3;
    st.adverts
        .retain(|relay, a| ctx.now - a.at <= ttl && connected(ctx, relay));
    // Attempts started by the remote side never pass through `note_connect`.
    for (peer, state) in ctx.host.direct_states() {
        if matches!(
            state,
            ConnectionState::Connecting | ConnectionState::Reconnecting
        ) {
            note_connect(st, ctx, &peer);
        }
    }
    let mut slots = free_slots(st, ctx);
    let State { links, adverts, .. } = &mut *st;
    for (peer, link) in links.iter_mut() {
        link.tick(peer, ctx, adverts, &mut slots, fx);
    }
    links.retain(|_, link| !link.is_idle());
    st.tails.retain(|peer, _| st.links.contains_key(peer));
    st.sealed_dirty = true;
    ctx.inner.notify_space();
}

pub(super) fn carries(st: &State, ctx: &Ctx, peer: &NodeId) -> bool {
    if !ctx.inner.cfg.enabled {
        return false;
    }
    let state = ctx.direct(peer);
    let Some(link) = st.links.get(peer) else {
        return false;
    };
    match state {
        ConnectionState::Connected => false,
        _ if link.circuit.is_some() || link.grace.is_some() => true,
        ConnectionState::Reconnecting => false,
        _ => link.wanted.is_some() && covered(&st.adverts, ctx, peer),
    }
}

pub(super) fn logical_state(st: &State, ctx: &Ctx, peer: &NodeId) -> Option<ConnectionState> {
    let link = st.links.get(peer)?;
    (link.announced && !connected(ctx, peer)).then_some(ConnectionState::Connected)
}

pub(super) fn sealed_set(st: &State, ctx: &Ctx) -> HashSet<NodeId> {
    if !ctx.inner.cfg.enabled {
        return HashSet::new();
    }
    st.links
        .iter()
        .filter(|(peer, link)| {
            !connected(ctx, peer)
                && (link.circuit.is_some()
                    || link.grace.is_some()
                    || link.announced
                    || link.wanted.is_some() && covered(&st.adverts, ctx, peer))
        })
        .map(|(peer, _)| peer.clone())
        .collect()
}

pub(super) fn note_connect(st: &mut State, ctx: &Ctx, peer: &NodeId) {
    let local = &ctx.inner.local;
    if !ctx.inner.cfg.enabled || peer == local || peer.is_broadcast() || connected(ctx, peer) {
        return;
    }
    if !st.links.contains_key(peer) {
        let wants = st.links.values().filter(|l| l.wanted.is_some()).count();
        if wants >= ctx.inner.max_connections.max(1) * 2 {
            // Make room by forgetting the stalest want no relay can serve.
            let stale = st
                .links
                .iter()
                .filter(|(peer, link)| link.only_wanted() && !covered(&st.adverts, ctx, peer))
                .min_by_key(|(_, link)| link.wanted)
                .map(|(peer, _)| peer.clone());
            let Some(stale) = stale else { return };
            st.links.remove(&stale);
        }
    }
    let link = st.links.entry(peer.clone()).or_default();
    if link.wanted.is_none() {
        link.wanted_since = Some(ctx.now);
        st.sealed_dirty = true;
    }
    link.wanted = Some(ctx.now);
}

pub(super) fn disconnect(st: &mut State, ctx: &Ctx, peer: &NodeId, fx: &mut Vec<Effect>) {
    let Some(mut link) = st.links.remove(peer) else {
        return;
    };
    link.close_circuits(ctx, fx);
    link.stream.reset(ctx);
    if link.announced && !connected(ctx, peer) {
        fx.push(Effect::Down(peer.clone()));
    }
    st.sealed_dirty = true;
    ctx.inner.notify_space();
}

pub(super) fn suspect(st: &mut State, ctx: &Ctx, peer: &NodeId, fx: &mut Vec<Effect>) {
    let Some(link) = st.links.get_mut(peer) else {
        return;
    };
    let Some(c) = link.circuit.as_ref().filter(|_| !connected(ctx, peer)) else {
        return;
    };
    fx.push(Effect::Send(
        c.relay.clone(),
        close_frame(ctx, c.id, CloseReason::Normal),
    ));
    link.circuit_lost(peer, ctx, fx, true);
    st.sealed_dirty = true;
}

pub(super) fn note_direct_connected(
    st: &mut State,
    ctx: &Ctx,
    peer: &NodeId,
    fx: &mut Vec<Effect>,
) -> bool {
    let Some(link) = st.links.get_mut(peer) else {
        return true;
    };
    link.wanted = None;
    link.wanted_since = None;
    if let Some(p) = link.pending_out.take() {
        fx.push(Effect::Send(
            p.relay,
            close_frame(ctx, p.circuit, CloseReason::Normal),
        ));
    }
    link.pending_in.clear();
    link.resume_direct(peer, fx);
    if link.circuit.is_some() {
        link.drain_since = Some(ctx.now);
    }
    link.stream.kick(peer, fx);
    st.sealed_dirty = true;
    !std::mem::take(&mut link.announced)
}

pub(super) fn note_direct_disconnected(
    st: &mut State,
    ctx: &Ctx,
    peer: &NodeId,
    fx: &mut Vec<Effect>,
) -> bool {
    let Some(link) = st.links.get_mut(peer) else {
        return true;
    };
    link.stream.requeue_to_direct();
    if link.announced && link.grace.is_some() {
        return false; // a failed direct attempt during relay failover
    }
    if !ctx.inner.cfg.enabled || link.circuit.is_none() {
        link.announced = false;
        return true;
    }
    // The draining circuit takes the logical connection back.
    link.drain_since = None;
    link.announced = true;
    link.stream.kick(peer, fx);
    st.sealed_dirty = true;
    false
}

pub(super) fn reserve(st: &mut State, ctx: &Ctx, peer: &NodeId, bytes: usize) -> Result<bool> {
    // The direct link may have come up since the caller chose this link; the
    // queue then drains to it, so the frame is not lost.
    if !connected(ctx, peer) && !carries(st, ctx, peer) {
        return Err(MistError::RouteNotFound(peer.clone()));
    }
    let link = st.links.entry(peer.clone()).or_default();
    Ok(link.stream.reserve(ctx, bytes))
}

pub(super) fn commit(
    st: &mut State,
    ctx: &Ctx,
    peer: &NodeId,
    reserved: usize,
    data: Bytes,
    method: DeliveryMethod,
    fx: &mut Vec<Effect>,
) -> Result<SendReceipt> {
    let Some(link) = st.links.get_mut(peer) else {
        return Err(closed_send());
    };
    link.stream.release(reserved);
    link.stream.push(ctx, peer, data, method, fx)
}

/// Writing to the relay failed: treat the circuit as lost.
pub(super) fn link_failed(
    st: &mut State,
    ctx: &Ctx,
    peer: &NodeId,
    circuit: u64,
    fx: &mut Vec<Effect>,
) {
    if let Some(link) = st.links.get_mut(peer) {
        if link.circuit.as_ref().is_some_and(|c| c.id == circuit) {
            link.circuit_lost(peer, ctx, fx, true);
            st.sealed_dirty = true;
        }
    }
}

pub(super) fn ack_timer(st: &mut State, peer: &NodeId, fx: &mut Vec<Effect>) {
    if let Some(link) = st.links.get_mut(peer) {
        link.stream.ack_timer_fired(peer, fx);
    }
}

pub(super) fn close_all(st: &mut State, ctx: &Ctx, fx: &mut Vec<Effect>) {
    for (_, mut link) in st.links.drain() {
        link.close_circuits(ctx, fx);
        link.stream.reset(ctx);
    }
    st.adverts.clear();
}

pub(super) fn on_frame(
    st: &mut State,
    ctx: &Ctx,
    from: &NodeId,
    frame: Frame,
    fx: &mut Vec<Effect>,
) {
    match frame {
        Frame::Advert {
            accepting,
            load,
            registered,
            peers,
        } => {
            if !ctx.inner.cfg.enabled || !connected(ctx, from) {
                return;
            }
            if !registered {
                fx.push(Effect::Send(from.clone(), ctx.encode(&Frame::Register)));
            }
            let info = AdvertInfo {
                accepting,
                load,
                registered,
                peers: peers.into_iter().collect(),
                at: ctx.now,
            };
            st.adverts.insert(from.clone(), info);
            st.sealed_dirty = true;
        }
        Frame::RelayedOpen {
            circuit,
            peer,
            nonce,
            tag,
        } => on_relayed_open(st, ctx, from, circuit, peer, nonce, tag, fx),
        Frame::Accept {
            circuit,
            nonce,
            tag,
        } => on_accept(st, ctx, from, circuit, nonce, tag, fx),
        Frame::Data {
            circuit,
            method,
            counter,
            sealed,
        } => on_data(st, ctx, from, circuit, method, counter, &sealed, fx),
        Frame::Close { circuit, reason } => on_close(st, ctx, from, circuit, reason, fx),
        Frame::Register
        | Frame::Open { .. }
        | Frame::RelayPeers { .. }
        | Frame::TransitOpen { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn on_relayed_open(
    st: &mut State,
    ctx: &Ctx,
    relay: &NodeId,
    circuit: u64,
    initiator: NodeId,
    nonce: HandshakeNonce,
    tag: [u8; 16],
    fx: &mut Vec<Effect>,
) {
    let refuse = |fx: &mut Vec<Effect>, reason| {
        fx.push(Effect::Send(
            relay.clone(),
            close_frame(ctx, circuit, reason),
        ));
    };
    let local = &ctx.inner.local;
    if !ctx.inner.cfg.enabled || initiator == *local || connected(ctx, &initiator) {
        return refuse(fx, CloseReason::Refused);
    }
    if !connected(ctx, relay) {
        return;
    }
    let announced = st.links.get(&initiator).is_some_and(|l| l.announced);
    if !announced && free_slots(st, ctx) == 0 {
        return refuse(fx, CloseReason::Limit);
    }
    fx.push(Effect::Respond(Respond {
        relay: relay.clone(),
        initiator,
        circuit,
        nonce,
        tag,
    }));
}

/// Runs once the link secret is known. The responder answers but does not
/// use the circuit until the initiator proves the keys with a valid `Data`,
/// so a replayed `Open` cannot take over a live circuit.
pub(super) fn respond(
    st: &mut State,
    ctx: &Ctx,
    r: Respond,
    secret: Option<Secret>,
    fx: &mut Vec<Effect>,
) {
    let local = &ctx.inner.local;
    let refuse = |fx: &mut Vec<Effect>, reason| {
        fx.push(Effect::Send(
            r.relay.clone(),
            close_frame(ctx, r.circuit, reason),
        ));
    };
    let Some(secret) = secret else {
        fx.push(Effect::ResolveKey(r.initiator.clone()));
        return refuse(fx, CloseReason::Refused);
    };
    let hs = Handshake {
        secret: &secret,
        circuit: r.circuit,
        initiator: &r.initiator,
        responder: local,
    };
    if !hs.verify_open(&r.nonce, &r.tag) {
        fx.push(Effect::ResolveKey(r.initiator.clone()));
        return refuse(fx, CloseReason::Refused);
    }
    let link = st.links.entry(r.initiator.clone()).or_default();
    if connected(ctx, &r.initiator) || link.pending_out.is_some() && local.0 < r.initiator.0 {
        return refuse(fx, CloseReason::Glare);
    }
    // Only an authenticated Open may cancel ours.
    if let Some(p) = link.pending_out.take() {
        fx.push(Effect::Send(
            p.relay,
            close_frame(ctx, p.circuit, CloseReason::Glare),
        ));
    }
    let nonce: HandshakeNonce = rand::random();
    let tag = hs.accept_tag(&r.nonce, &nonce);
    let keys = CircuitKeys::derive(&secret, &r.nonce, &nonce, false);
    if link.pending_in.len() >= MAX_PENDING_IN {
        link.pending_in.remove(0);
    }
    link.pending_in.push(PendingIn {
        circuit: Circuit::new(r.circuit, r.relay.clone(), keys, ctx.now),
        started: ctx.now,
    });
    let accept = Frame::Accept {
        circuit: r.circuit,
        nonce,
        tag,
    };
    fx.push(Effect::Send(r.relay, ctx.encode(&accept)));
}

pub(super) fn initiate(
    st: &mut State,
    ctx: &Ctx,
    peer: &NodeId,
    circuit: u64,
    secret: Option<Secret>,
    fx: &mut Vec<Effect>,
) {
    let Some(link) = st.links.get_mut(peer) else {
        return;
    };
    let Some(p) = link.pending_out.as_mut().filter(|p| p.circuit == circuit) else {
        return;
    };
    let Some(secret) = secret else {
        let relay = p.relay.clone();
        link.pending_out = None;
        fx.push(Effect::ResolveKey(peer.clone()));
        return link.open_failed(ctx, relay);
    };
    p.secret = Some(secret);
    let tag = Handshake {
        secret: &secret,
        circuit,
        initiator: &ctx.inner.local,
        responder: peer,
    }
    .open_tag(&p.nonce);
    let open = Frame::Open {
        circuit,
        peer: peer.clone(),
        nonce: p.nonce,
        tag,
    };
    fx.push(Effect::Send(p.relay.clone(), ctx.encode(&open)));
}

fn on_accept(
    st: &mut State,
    ctx: &Ctx,
    relay: &NodeId,
    circuit: u64,
    nonce: HandshakeNonce,
    tag: [u8; 16],
    fx: &mut Vec<Effect>,
) {
    let Some((peer, link)) = st.links.iter_mut().find(|(_, l)| {
        l.pending_out
            .as_ref()
            .is_some_and(|p| p.circuit == circuit && p.relay == *relay)
    }) else {
        return;
    };
    let p = link.pending_out.as_ref().expect("matched");
    let Some(secret) = p.secret else {
        return;
    };
    let hs = Handshake {
        secret: &secret,
        circuit,
        initiator: &ctx.inner.local,
        responder: peer,
    };
    if !hs.verify_accept(&p.nonce, &nonce, &tag) {
        return;
    }
    let keys = CircuitKeys::derive(&secret, &p.nonce, &nonce, true);
    let p = link.pending_out.take().expect("matched");
    let peer = peer.clone();
    link.activate(
        &peer,
        ctx,
        Circuit::new(circuit, p.relay, keys, ctx.now),
        fx,
    );
    st.sealed_dirty = true;
}

#[allow(clippy::too_many_arguments)]
fn on_data(
    st: &mut State,
    ctx: &Ctx,
    relay: &NodeId,
    circuit: u64,
    method: u8,
    counter: u64,
    sealed: &[u8],
    fx: &mut Vec<Effect>,
) {
    let Some(method) = super::method_from_u8(method) else {
        return;
    };
    let matches = |c: &Circuit| c.id == circuit && c.relay == *relay;
    let Some((peer, link)) = st.links.iter_mut().find(|(_, l)| {
        l.circuit.as_ref().is_some_and(matches) || l.pending_in.iter().any(|p| matches(&p.circuit))
    }) else {
        return;
    };
    let peer = peer.clone();
    let plain = if let Some(c) = link.circuit.as_mut().filter(|c| matches(c)) {
        let Some(plain) = c.open(method, counter, sealed) else {
            return;
        };
        plain
    } else {
        let i = link
            .pending_in
            .iter()
            .position(|p| matches(&p.circuit))
            .expect("matched");
        let Some(plain) = link.pending_in[i].circuit.open(method, counter, sealed) else {
            return;
        };
        let confirmed = link.pending_in.remove(i).circuit;
        link.activate(&peer, ctx, confirmed, fx);
        st.sealed_dirty = true;
        plain
    };
    // Acks are invisible to the overlay, and its pings may be dropped by the
    // relay's rate limit, so count every authenticated record as liveness.
    crate::stats::STATS.note_inbound_activity(&peer);
    if is_bye(&plain) {
        if let Some(c) = link.circuit.take() {
            let close = close_frame(ctx, c.id, CloseReason::Normal);
            fx.push(Effect::Send(c.relay, close));
        }
        if connected(ctx, &peer) {
            link.drain_since = None;
            link.stream.unacked_to_direct();
            link.stream.kick(&peer, fx);
        } else {
            disconnect(st, ctx, &peer, fx);
        }
        return;
    }
    link.stream.on_record(ctx, &peer, method, &plain, fx);
}

fn on_close(
    st: &mut State,
    ctx: &Ctx,
    relay: &NodeId,
    circuit: u64,
    reason: u8,
    fx: &mut Vec<Effect>,
) {
    for (peer, link) in st.links.iter_mut() {
        if link
            .pending_out
            .as_ref()
            .is_some_and(|p| p.circuit == circuit && p.relay == *relay)
        {
            link.pending_out = None;
            if reason == CloseReason::Refused as u8 {
                fx.push(Effect::ResolveKey(peer.clone()));
            }
            return link.open_failed(ctx, relay.clone());
        }
        if let Some(i) = link
            .pending_in
            .iter()
            .position(|p| p.circuit.id == circuit && p.circuit.relay == *relay)
        {
            link.pending_in.remove(i);
            return;
        }
        if link
            .circuit
            .as_ref()
            .is_some_and(|c| c.id == circuit && c.relay == *relay)
        {
            let cooldown = reason != CloseReason::Normal as u8;
            link.circuit_lost(peer, ctx, fx, cooldown);
            st.sealed_dirty = true;
            return;
        }
    }
}
