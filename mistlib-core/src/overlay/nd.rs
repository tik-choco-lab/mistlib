//! Opt-in room-local coordinates. Direct observations drive AOI events.
//! Third-party list entries are short-lived connection hints only.
mod selection;
mod send;
mod snapshot;
mod wire;

#[cfg(test)]
mod tests;

pub use wire::max_dimensions;

use super::message::{OVERLAY_MSG_ND_LIST as LIST, OVERLAY_MSG_ND_POSITION as POSITION};
use super::{ActionHandler, TopologyStrategy, OVERLAY_MSG_PING, OVERLAY_MSG_PONG};
use crate::config::{Config, NdRoomConfig};
use crate::signaling::Signaler;
use crate::stats::ping;
use crate::transport::Transport;
use crate::{AsyncRuntime, ConnectionState, MistError, NodeId, OverlayAction, Result};
use async_trait::async_trait;
use rand::Rng;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use web_time::{Duration, Instant};
use wire::{valid_id, Codec, Point, LIST_ROWS};

const MAX_KNOWN: usize = 1024;
const COORDINATE_BUDGET: usize = 8 * 1024 * 1024;

pub(crate) fn capacity(dimensions: usize) -> usize {
    MAX_KNOWN.min(COORDINATE_BUDGET / (4 * dimensions))
}

struct Observation {
    point: Point,
    received: Instant,
}

impl Observation {
    fn fresh(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.received) < ttl
    }
}

#[derive(Default)]
struct Link {
    generation: u64,
    last: Option<Observation>,
    writer: Arc<Mutex<send::Writer>>,
    limit: Option<u32>,
    // Charge even malformed inputs before allocating any coordinate arrays.
    window: Option<Instant>,
    positions: usize,
    list_pages: usize,
    list_rows: usize,
}

#[derive(Default)]
struct State {
    local: Option<Arc<[f32]>>,
    revision: u64,
    links: BTreeMap<String, Link>,
    hints: BTreeMap<String, Observation>,
    last_send: Option<Instant>,
    last_list: Option<Instant>,
    list_cursor: usize,
    last_balance: Option<Instant>,
    last_ping: Option<Instant>,
}

/// One instance per joined room. The dimensions, profile and TTL stay fixed
/// until leave, independently of configuration updates for future sessions.
pub struct NdStrategy {
    id: NodeId,
    session: u64,
    codec: Codec,
    radius_squared: f64,
    ttl: Duration,
    capacity: usize,
    discovery: OnceLock<Weak<dyn Signaler>>,
    pings: OnceLock<Arc<crate::stats::PingTracker>>,
    transport: OnceLock<Weak<dyn Transport>>,
    runtime: OnceLock<Arc<dyn AsyncRuntime>>,
    link_generation: AtomicU64,
    state: Mutex<State>,
}

/// Local receive time and the most recent link generation at transport
/// ingress. Neither field comes from the remote peer or the wire.
#[derive(Clone, Copy)]
pub struct Arrival {
    time: Instant,
    generation: u64,
}

fn distance_squared(a: &[f32], b: &[f32]) -> f64 {
    // Only validated, same-room points reach here. Widen before subtraction.
    debug_assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(&x, &y)| {
            let delta = f64::from(x) - f64::from(y);
            delta * delta
        })
        .sum()
}

fn due(last: &mut Option<Instant>, now: Instant, interval: f32) -> bool {
    if last.is_some_and(|time| now.saturating_duration_since(time).as_secs_f32() < interval) {
        return false;
    }
    *last = Some(now);
    true
}

impl NdStrategy {
    pub(super) fn new(
        config: &Config,
        room_id: &str,
        room: &NdRoomConfig,
        id: NodeId,
    ) -> Result<Self> {
        if !valid_id(&id) {
            return Err(MistError::Config("ND requires a non-reserved node ID of 1..64 UTF-8 bytes without control characters".into()));
        }
        let codec = Codec::new(room_id, room, config.limits.max_message_bytes);
        let capacity = capacity(codec.dimensions);
        Ok(Self {
            id,
            session: rand::thread_rng().gen_range(1..=u64::MAX),
            codec,
            radius_squared: f64::from(room.aoi_range).powi(2),
            ttl: Duration::from_secs_f32(config.limits.expire_node_seconds),
            capacity,
            discovery: OnceLock::new(),
            pings: OnceLock::new(),
            transport: OnceLock::new(),
            runtime: OnceLock::new(),
            link_generation: AtomicU64::new(0),
            state: Mutex::new(State::default()),
        })
    }

    pub fn protocol_features(&self) -> [String; 2] {
        self.codec.features()
    }

    /// Attach the session's authenticated discovery table before starting
    /// transports. A weak reference keeps the overlay out of the session's
    /// ownership graph. Standalone simulations supply pre-admitted links.
    pub fn bind_session<S: Signaler + 'static>(
        &self,
        signaler: &Arc<S>,
        network: Arc<dyn Transport>,
    ) {
        self.bind_signaler(signaler);
        self.transport.get_or_init(|| Arc::downgrade(&network));
    }

    fn bind_signaler<S: Signaler + 'static>(&self, signaler: &Arc<S>) {
        if let Some(pings) = signaler.protocols().and_then(|p| p.nd_pings()) {
            self.pings.get_or_init(|| pings.clone());
        }
        self.discovery
            .get_or_init(|| Arc::downgrade(&(signaler.clone() as Arc<dyn Signaler>)));
    }

    fn admitted(&self, id: &NodeId) -> bool {
        self.discovery.get().is_none_or(|d| Self::verified(d, id))
    }

    fn verified(discovery: &Weak<dyn Signaler>, id: &NodeId) -> bool {
        discovery.upgrade().is_some_and(|signaler| {
            signaler
                .protocols()
                .is_some_and(|table| table.admits_nd_node(id))
        })
    }

    pub fn dimensions(&self) -> usize {
        self.codec.dimensions
    }

    pub(super) fn pings(&self) -> &crate::stats::PingTracker {
        self.pings.get_or_init(Arc::default)
    }

    pub(super) fn forget_peer(&self, id: &NodeId) {
        let mut s = self.state.lock().unwrap();
        s.links.remove(&id.0);
        s.hints.remove(&id.0);
        self.pings().forget(id);
    }

    /// Replaces only the latest unsent value. No zero position is synthesized
    /// on join and an invalid update leaves the previous valid value intact.
    pub fn update_position(&self, coordinates: &[f32]) -> Result<()> {
        if !self.codec.valid(coordinates) {
            return Err(MistError::Config(format!(
                "expected {} finite coordinates with magnitude <= 1e12",
                self.dimensions()
            )));
        }
        self.state.lock().unwrap().local = Some(Arc::from(coordinates));
        Ok(())
    }

    pub(crate) fn arrival(&self) -> Arrival {
        Arrival {
            generation: self.link_generation.load(Ordering::Acquire),
            time: Instant::now(),
        }
    }

    /// Only a frame received on the current link can clear its suspect flag.
    /// Hold the same lock as forget_peer through the liveness update.
    pub(super) fn note_control_activity(&self, from: &NodeId, arrival: Arrival) -> Option<bool> {
        let state = self.state.lock().unwrap();
        let link = state.links.get(&from.0)?;
        (link.generation <= arrival.generation).then(|| self.pings().note_inbound_activity(from))
    }

    fn receive(&self, from: &NodeId, kind: u32, bytes: &[u8], now: Instant) {
        self.receive_at(
            from,
            kind,
            bytes,
            Arrival {
                time: now,
                ..self.arrival()
            },
        );
    }

    pub(super) fn receive_at(&self, from: &NodeId, kind: u32, bytes: &[u8], arrival: Arrival) {
        if !self.admitted(from) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let Some(link) = state.links.get_mut(&from.0) else {
            return;
        };
        // An event already queued when the old link ended cannot establish
        // the sender session on a replacement link with the same node ID.
        if link.generation > arrival.generation {
            return;
        }
        let now = arrival.time;
        if due(&mut link.window, now, 1.0) {
            link.positions = 0;
            link.list_pages = 0;
            link.list_rows = 0;
        }
        if kind == POSITION {
            // At most two refreshes per second are generated. Allow jitter.
            if link.positions >= 4 {
                return;
            }
            link.positions += 1;
        } else if kind == LIST {
            if !link.last.as_ref().is_some_and(|o| o.fresh(now, self.ttl)) {
                return;
            }
            if link.list_pages >= LIST_ROWS || link.list_rows >= LIST_ROWS {
                return;
            }
            link.list_pages += 1;
        }
        let Some(rows) = self.codec.decode(from, kind, bytes) else {
            return;
        };
        if kind == POSITION {
            let Some(point) = rows.into_iter().next() else {
                return;
            };
            if let Some(previous) = &link.last {
                // A different sender session is accepted after transport
                // teardown/rebind. Replays must not extend the local TTL.
                if point.session != previous.point.session
                    || point.revision <= previous.point.revision
                {
                    return;
                }
            }
            link.last = Some(Observation {
                point,
                received: now,
            });
            return;
        }
        link.list_rows += rows.len();
        if link.list_rows > LIST_ROWS {
            return;
        }
        for point in rows {
            if point.id == self.id || state.links.contains_key(&point.id.0) {
                continue;
            }
            if let Some(old) = state.hints.get(&point.id.0) {
                if old.fresh(now, self.ttl)
                    && (old.point.session != point.session || old.point.revision >= point.revision)
                {
                    continue;
                }
            } else if state.hints.len() >= self.capacity {
                continue;
            }
            state.hints.insert(
                point.id.0.clone(),
                Observation {
                    point,
                    received: now,
                },
            );
        }
    }

    fn tick_at(
        &self,
        config: &Config,
        states: &[(NodeId, ConnectionState)],
        now: Instant,
    ) -> Vec<OverlayAction> {
        let mut connected: Vec<_> = states
            .iter()
            .filter(|(id, status)| {
                *status == ConnectionState::Connected && id != &self.id && valid_id(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        connected.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        connected.dedup();
        let mut actions = Vec::new();
        let network = self.transport.get().and_then(Weak::upgrade);
        let mut limits = Vec::new();
        connected.retain(|id| {
            let limit = network.as_ref().and_then(|t| t.message_size_limit(id));
            let fits = limit.is_none_or(|n| self.dimensions() <= max_dimensions(n) as usize);
            if !fits {
                tracing::warn!(%id, ?limit, dimensions = self.dimensions(),
                    "ND position exceeds the negotiated link budget");
            }
            if fits && self.admitted(id) && limits.len() < self.capacity {
                limits.push(limit);
                true
            } else {
                actions.push(OverlayAction::Disconnect { to: id.clone() });
                false
            }
        });
        if let Some(signaler) = self.discovery.get().and_then(Weak::upgrade) {
            if let Some(table) = signaler.protocols() {
                table.protect_nd_links(&connected);
            }
        }
        let mut state = self.state.lock().unwrap();
        let s = &mut *state;
        let ids: HashSet<_> = connected.iter().map(|id| id.0.as_str()).collect();
        s.links.retain(|id, _| ids.contains(id.as_str()));
        s.hints
            .retain(|id, hint| !ids.contains(id.as_str()) && hint.fresh(now, self.ttl));
        for (id, limit) in connected.iter().zip(limits) {
            let link = s.links.entry(id.0.clone()).or_insert_with(|| Link {
                generation: self.link_generation.fetch_add(1, Ordering::Release) + 1,
                ..Link::default()
            });
            link.limit = limit;
        }

        if due(&mut s.last_ping, now, config.intervals.ping.max(0.5)) {
            self.pings().retain(|id| {
                ids.contains(id.0.as_str())
                    || states.iter().any(|(peer, status)| {
                        peer == id && *status == ConnectionState::Reconnecting
                    })
            });
            actions.extend(ping::tick_tracked(
                &self.id,
                0,
                &connected,
                config.limits.ping_timeout_count,
                self.pings(),
            ));
        }
        let Some(local) = s.local.clone() else {
            return actions;
        };

        // Rate-limit early wakeups while allowing the normal 1 s tick its
        // scheduling jitter. Every periodic refresh has a new revision even
        // if the host has not moved since its previous update.
        if due(&mut s.last_send, now, 0.5) {
            s.revision = s.revision.saturating_add(1);
            let me = Point {
                id: self.id.clone(),
                session: self.session,
                revision: s.revision,
                coordinates: Arc::clone(&local),
            };
            for to in &connected {
                let codec = self.codec.for_link(s.links[&to.0].limit);
                actions.extend(codec.send(&self.id, to, POSITION, &[&me]));
            }
        }
        actions.extend(self.lists(s, now, config.intervals.node_list.max(1.0)));
        if due(
            &mut s.last_balance,
            now,
            config.intervals.connection_balancer.max(1.0),
        ) {
            let (selection, lookup) = self.select(s, &local, states, config, now);
            actions.extend(selection);
            if !lookup.is_empty() {
                drop(state);
                if let (Some(runtime), Some(signaler)) = (
                    self.runtime.get(),
                    self.discovery.get().and_then(Weak::upgrade),
                ) {
                    runtime.spawn(Box::pin(async move {
                        signaler.request_discovery_keys(&lookup).await;
                    }));
                }
            }
        }
        actions
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl TopologyStrategy for NdStrategy {
    async fn start(
        &self,
        runtime: Arc<dyn AsyncRuntime>,
        _: Arc<Config>,
        _: Arc<dyn ActionHandler>,
    ) {
        self.runtime.get_or_init(|| runtime);
    }

    fn tick(&self, config: &Config, states: &[(NodeId, ConnectionState)]) -> Vec<OverlayAction> {
        let actions = self.tick_at(config, states, Instant::now());
        self.submit_refreshes(actions)
    }

    fn handle_message(&self, from: &NodeId, kind: u32, bytes: &[u8]) -> Vec<OverlayAction> {
        match kind {
            OVERLAY_MSG_PING => return ping::handle_ping(&self.id, from.clone(), 0, bytes),
            OVERLAY_MSG_PONG => {
                return ping::handle_tracked_pong(from.clone(), bytes, self.pings())
            }
            POSITION | LIST => self.receive(from, kind, bytes, Instant::now()),
            _ => {}
        }
        vec![]
    }

    fn on_peer_disconnected(
        &self,
        _: &Config,
        states: &[(NodeId, ConnectionState)],
    ) -> Vec<OverlayAction> {
        self.state.lock().unwrap().links.retain(|id, _| {
            states
                .iter()
                .any(|(peer, status)| peer.0 == *id && *status == ConnectionState::Connected)
        });
        vec![]
    }
}
